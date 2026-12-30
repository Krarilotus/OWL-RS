use std::collections::BTreeSet;

use nrese_rdf::{GraphName, NamedNode};

use super::*;
use crate::{StoreConfig, SystemStore};

mod publication;
mod sessions;

/// The system store beside an on-disk repository in `dir`, opened as a server opens it.
fn durable(dir: &std::path::Path) -> SystemStore {
    let runtime = std::sync::Arc::new(crate::Runtime::new(0, 0));
    SystemStore::beside(&StoreConfig::on_disk(dir), runtime).unwrap()
}

fn named(iri: &str) -> GraphName {
    GraphName::NamedNode(NamedNode::new_unchecked(iri))
}

fn roles(names: &[&str]) -> Principal {
    Principal {
        user: None,
        roles: names.iter().map(|r| (*r).to_owned()).collect(),
        admin: false,
    }
}

fn user(name: &str) -> Principal {
    Principal {
        user: Some(name.to_owned()),
        ..Principal::default()
    }
}

fn admin() -> Principal {
    Principal {
        admin: true,
        ..Principal::default()
    }
}

fn rule(name: &str, read: &[&str], write: &[&str], default_graph: DefaultGraphRight) -> RoleRule {
    RoleRule {
        name: name.to_owned(),
        read: read.iter().map(|s| (*s).to_owned()).collect(),
        write: write.iter().map(|s| (*s).to_owned()).collect(),
        deny: Vec::new(),
        default_graph,
        service: false,
    }
}

/// The policy of the server's access tests: an analyst and an editor.
fn policy() -> AccessPolicy {
    AccessPolicy {
        default: Fallback::Deny,
        inferred: Inferred::Hidden,
        roles: vec![
            rule(
                "analyst",
                &["https://kg.example/public/*", "https://kg.example/sales"],
                &["https://kg.example/analyst/*"],
                DefaultGraphRight::Read,
            ),
            rule(
                "editor",
                &[],
                &["https://kg.example/public/*"],
                DefaultGraphRight::None,
            ),
        ],
    }
}

fn enforced() -> AccessState {
    let mut state = AccessState::new("urn:nrese:");
    state.apply(&admin(), Change::Import(policy())).unwrap();
    state
}

#[test]
fn without_enforcement_everyone_is_unrestricted() {
    let state = AccessState::new("urn:nrese:");
    assert!(state.view(&roles(&["guest"]), "nrese").reads_everything());
    assert!(!state.grants_read(&user("alice")));
    assert!(!state.grants_write(&user("alice")));
}

#[test]
fn roles_union_their_rules_and_a_deny_wins() {
    let mut state = enforced();
    let analyst = state.view(&roles(&["analyst"]), "nrese");
    assert!(analyst.can_read(&named("https://kg.example/public/x")));
    assert!(analyst.can_read(&named("https://kg.example/sales")));
    assert!(!analyst.can_read(&named("https://kg.example/sales/2")));
    assert!(analyst.can_read(&named("https://kg.example/analyst/notes")));
    assert!(analyst.can_read(&GraphName::DefaultGraph));
    assert!(!analyst.can_write(&GraphName::DefaultGraph));
    assert!(!analyst.can_write(&named("https://kg.example/public/x")));
    assert!(!analyst.sees_inferred());
    let both = state.view(&roles(&["analyst", "editor"]), "nrese");
    assert!(both.can_write(&named("https://kg.example/public/x")));
    let stranger = state.view(&roles(&["guest"]), "nrese");
    assert!(!stranger.can_read(&GraphName::DefaultGraph));
    assert!(state.view(&admin(), "nrese").reads_everything());

    let mut contractor = rule("contractor", &[], &[], DefaultGraphRight::Deny);
    contractor.deny = vec!["https://kg.example/public/hr/*".to_owned()];
    state.apply(&admin(), Change::PutRole(contractor)).unwrap();
    let view = state.view(&roles(&["analyst", "editor", "contractor"]), "nrese");
    assert!(view.can_read(&named("https://kg.example/public/x")));
    assert!(!view.can_read(&named("https://kg.example/public/hr/salaries")));
    assert!(!view.can_write(&named("https://kg.example/public/hr/salaries")));
    assert!(!view.can_read(&GraphName::DefaultGraph));

    let settings = SettingsPatch {
        fallback: Some(Fallback::Allow),
        inferred: Some(Inferred::Visible),
        ..SettingsPatch::default()
    };
    state.apply(&admin(), Change::Settings(settings)).unwrap();
    assert!(state.view(&roles(&["guest"]), "nrese").reads_everything());
    assert!(state.view(&roles(&["analyst"]), "nrese").sees_inferred());
}

#[test]
fn every_user_has_a_personal_space_only_it_writes() {
    let mut state = enforced();
    let alice_space = state.prefix("~alice");
    assert_eq!(alice_space, "urn:nrese:space/alice/");
    let draft = named(&format!("{alice_space}drafts"));
    let alice = state.view(&user("alice"), "nrese");
    assert!(alice.can_write(&draft));
    assert!(alice.can_read(&draft));
    assert!(!alice.can_read(&GraphName::DefaultGraph));
    let bob = state.view(&user("bob"), "nrese");
    assert!(!bob.can_read(&draft));
    // A named user may read and write (its personal space at least).
    assert!(state.grants_read(&user("bob")) && state.grants_write(&user("bob")));
    assert!(!state.grants_write(&roles(&["guest"])));

    // Shared with viewers only, by its user alone.
    let share = |level| Change::SetMember {
        workspace: "~alice".to_owned(),
        user: "bob".to_owned(),
        level: Some(level),
    };
    assert!(matches!(
        state.apply(&user("bob"), share(Level::Viewer)),
        Err(AccessError::Forbidden(_))
    ));
    assert!(matches!(
        state.apply(&user("alice"), share(Level::Editor)),
        Err(AccessError::Invalid(_))
    ));
    state.apply(&user("alice"), share(Level::Viewer)).unwrap();
    let bob = state.view(&user("bob"), "nrese");
    assert!(bob.can_read(&draft));
    assert!(!bob.can_write(&draft));
    // Names are encoded in prefixes.
    assert_eq!(state.prefix("~a|b"), "urn:nrese:space/a%7Cb/");
}

#[test]
fn workspaces_have_owners_editors_and_viewers() {
    let mut state = enforced();
    let create = Change::PutWorkspace {
        name: "project".to_owned(),
        title: Some(Some("Project".to_owned())),
        repository: None,
        graphs: None,
    };
    state.apply(&user("alice"), create.clone()).unwrap();
    assert_eq!(
        state.workspaces["project"].members.get("alice"),
        Some(&Level::Owner)
    );
    // Someone else can't change it, nor take graphs in without being an administrator.
    assert!(state.apply(&user("bob"), create).is_err());
    let take_in = Change::PutWorkspace {
        name: "project".to_owned(),
        title: None,
        repository: None,
        graphs: Some(vec!["https://kg.example/secret/*".to_owned()]),
    };
    assert!(matches!(
        state.apply(&user("alice"), take_in.clone()),
        Err(AccessError::Forbidden(_))
    ));
    state.apply(&admin(), take_in).unwrap();
    let member = |name: &str, level| Change::SetMember {
        workspace: "project".to_owned(),
        user: name.to_owned(),
        level,
    };
    state
        .apply(&user("alice"), member("bob", Some(Level::Editor)))
        .unwrap();
    state
        .apply(&user("alice"), member("carol", Some(Level::Viewer)))
        .unwrap();
    assert!(
        state
            .apply(&user("bob"), member("dave", Some(Level::Viewer)))
            .is_err()
    );
    let graph = named(&format!("{}data", state.prefix("project")));
    let secret = named("https://kg.example/secret/x");
    let bob = state.view(&user("bob"), "nrese");
    assert!(bob.can_write(&graph) && bob.can_write(&secret));
    let carol = state.view(&user("carol"), "nrese");
    assert!(carol.can_read(&graph) && !carol.can_write(&graph));
    assert!(!state.view(&user("dave"), "nrese").can_read(&graph));
    // The last owner can't leave.
    assert!(matches!(
        state.apply(&user("alice"), member("alice", None)),
        Err(AccessError::Conflict(_))
    ));
    assert_eq!(
        state.workspaces["project"].members.get("alice"),
        Some(&Level::Owner)
    );
    // A workspace in one repository only.
    state
        .apply(
            &admin(),
            Change::PutWorkspace {
                name: "project".to_owned(),
                title: None,
                repository: Some(Some("other".to_owned())),
                graphs: None,
            },
        )
        .unwrap();
    assert!(!state.view(&user("bob"), "nrese").can_read(&graph));
    assert!(state.view(&user("bob"), "other").can_read(&graph));
    // A deny in a role still wins over a membership.
    let mut deny = rule("no-secrets", &[], &[], DefaultGraphRight::None);
    deny.deny = vec!["https://kg.example/secret/*".to_owned()];
    state.apply(&admin(), Change::PutRole(deny)).unwrap();
    state
        .apply(
            &admin(),
            Change::PutUser {
                name: "bob".to_owned(),
                admin: None,
                roles: Some(BTreeSet::from(["no-secrets".to_owned()])),
                password_hash: None,
            },
        )
        .unwrap();
    assert!(!state.view(&user("bob"), "other").can_read(&secret));
}

#[test]
fn users_change_their_own_password_only() {
    let mut state = enforced();
    let password = |name: &str| Change::PutUser {
        name: name.to_owned(),
        admin: None,
        roles: None,
        password_hash: Some(Some("$argon2id$hash".to_owned())),
    };
    state.apply(&user("alice"), password("alice")).unwrap();
    assert!(state.apply(&user("alice"), password("bob")).is_err());
    let promote = Change::PutUser {
        name: "alice".to_owned(),
        admin: Some(true),
        roles: None,
        password_hash: None,
    };
    assert!(state.apply(&user("alice"), promote.clone()).is_err());
    state.apply(&admin(), promote).unwrap();
    assert!(state.is_admin(&user("alice")));
    assert!(state.view(&user("alice"), "nrese").reads_everything());
}

#[test]
fn the_state_round_trips_through_rdf() {
    let mut state = enforced();
    state
        .apply(
            &user("alice"),
            Change::PutWorkspace {
                name: "project".to_owned(),
                title: Some(Some("A \"project\"\nwith lines".to_owned())),
                repository: Some(Some("nrese".to_owned())),
                graphs: None,
            },
        )
        .unwrap();
    for (name, level) in [("bob", Level::Editor), ("c|d", Level::Viewer)] {
        state
            .apply(
                &user("alice"),
                Change::SetMember {
                    workspace: "project".to_owned(),
                    user: name.to_owned(),
                    level: Some(level),
                },
            )
            .unwrap();
    }
    state
        .apply(
            &admin(),
            Change::PutUser {
                name: "alice".to_owned(),
                admin: Some(false),
                roles: Some(BTreeSet::from(["analyst".to_owned()])),
                password_hash: Some(Some("$argon2id$v=19$x".to_owned())),
            },
        )
        .unwrap();
    let graph = rdf::iri(STATE_GRAPH);
    let decoded = rdf::decode(&rdf::encode(&state, &graph), "urn:nrese:");
    assert_eq!(decoded, state);
}

#[test]
fn changes_are_kept_with_their_history_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let store = durable(dir.path());
        AccessControl::open(store, "urn:nrese:").unwrap()
    };
    {
        let control = open();
        assert!(control.is_new());
        assert!(matches!(
            control.apply(&admin(), Change::Import(policy()), "  "),
            Err(AccessError::Invalid(_))
        ));
        control
            .apply(
                &admin(),
                Change::Import(policy()),
                "the policy file at start",
            )
            .unwrap();
        control
            .apply(
                &user("alice"),
                Change::PutWorkspace {
                    name: "project".to_owned(),
                    title: None,
                    repository: None,
                    graphs: None,
                },
                "project start",
            )
            .unwrap();
        control
            .apply(
                &admin(),
                Change::PutUser {
                    name: "alice".to_owned(),
                    admin: None,
                    roles: None,
                    password_hash: Some(Some("$argon2id$secret".to_owned())),
                },
                "local login",
            )
            .unwrap();
        // A refused change leaves no trace.
        assert!(
            control
                .apply(
                    &user("bob"),
                    Change::RemoveWorkspace("project".to_owned()),
                    "mine now"
                )
                .is_err()
        );
    }
    let control = open();
    assert!(!control.is_new());
    let state = control.state();
    assert!(state.settings.enforced);
    assert_eq!(state.roles.len(), 2);
    assert_eq!(
        state.workspaces["project"].members.get("alice"),
        Some(&Level::Owner)
    );
    let history = control.history(10).unwrap();
    let summary: Vec<(u64, &str, &str)> = history
        .iter()
        .map(|r| (r.number, r.author.as_str(), r.reason.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            (3, "administrator", "local login"),
            (2, "alice", "project start"),
            (1, "administrator", "the policy file at start"),
        ]
    );
    assert!(history[1].added.iter().any(|l| l.contains("Workspace")));
    assert!(history[1].removed.is_empty());
    // Password hashes are not kept in the history.
    assert!(history[0].added.iter().all(|l| !l.contains("secret")));
    assert!(history[0].time.ends_with('Z') && history[0].time.len() == 20);
    // The next change continues the numbering.
    let record = control
        .apply(
            &admin(),
            Change::RemoveRole("editor".to_owned()),
            "no editors",
        )
        .unwrap();
    assert_eq!(record.number, 4);
    assert!(record.removed.iter().any(|l| l.contains("editor")));
}

#[test]
fn local_logins_check_passwords_open_sessions_and_throttle_failures() {
    let store = SystemStore::new(StoreConfig::in_memory()).unwrap();
    let limits = LoginLimits {
        failures: 3,
        ..LoginLimits::default()
    };
    let control = AccessControl::open_with(store, "urn:nrese:", limits).unwrap();
    assert!(matches!(
        control.password_hash("short"),
        Err(AccessError::Invalid(_))
    ));
    let hash = control.password_hash("correct horse battery").unwrap();
    assert!(hash.as_deref().unwrap().starts_with("$argon2id$"));
    assert!(verify_password(
        "correct horse battery",
        hash.as_deref().unwrap()
    ));
    let set_password = |hash: Option<String>| Change::PutUser {
        name: "alice".to_owned(),
        admin: None,
        roles: None,
        password_hash: Some(hash),
    };
    control
        .apply(&admin(), set_password(hash), "a local login")
        .unwrap();
    let principal = control
        .login("alice", "correct horse battery", None)
        .unwrap();
    assert_eq!(principal.user.as_deref(), Some("alice"));
    // Verified once, remembered: the same answer again.
    assert!(
        control
            .login("alice", "correct horse battery", None)
            .is_ok()
    );
    assert!(matches!(
        control.login("alice", "wrong", None),
        Err(AccessError::Forbidden(_))
    ));
    assert!(
        control
            .login("nobody", "correct horse battery", None)
            .is_err()
    );
    let (token, lifetime) = control
        .open_session("alice", "correct horse battery", None)
        .unwrap();
    assert!(token.starts_with(SESSION_PREFIX));
    assert_eq!(lifetime.as_secs(), 12 * 3600);
    assert_eq!(
        control.session(&token).and_then(|p| p.user).as_deref(),
        Some("alice")
    );
    assert!(control.session("nrese-session.forged").is_none());
    // A new password ends the sessions and the old password.
    let new = control.password_hash("another long secret").unwrap();
    control
        .apply(&user("alice"), set_password(new), "rotated")
        .unwrap();
    assert!(control.session(&token).is_none());
    assert!(
        control
            .login("alice", "correct horse battery", None)
            .is_err()
    );
    // A success clears the count; past three failures, the next attempt waits, even
    // with the right password.
    for _ in 0..2 {
        assert!(control.login("alice", "guess", None).is_err());
    }
    assert!(matches!(
        control.login("alice", "another long secret", None),
        Err(AccessError::Throttled(_))
    ));
}

/// Failed logins are counted per user name and client address:
/// guesses from one address don't lock the user out elsewhere; an address that
/// guesses many names waits too; and the counts are bounded, names without a login counted
/// like the others. That refusing a name without a login does a wrong password's work is
/// `login::tests::unknown_names_are_refused_like_wrong_passwords`.
#[test]
fn failed_logins_slow_down_the_guesser_not_the_user() {
    use std::net::IpAddr;
    let store = SystemStore::new(StoreConfig::in_memory()).unwrap();
    let limits = LoginLimits {
        failures: 2,
        address_failures: 4,
        tracked: 5,
        ..LoginLimits::default()
    };
    let control = AccessControl::open_with(store, "urn:nrese:", limits).unwrap();
    let hash = control.password_hash("correct horse battery").unwrap();
    control
        .apply(
            &admin(),
            Change::PutUser {
                name: "alice".to_owned(),
                admin: None,
                roles: None,
                password_hash: Some(hash),
            },
            "a local login",
        )
        .unwrap();
    let address = |text: &str| Some(text.parse::<IpAddr>().unwrap());
    let (attacker, alice_at) = (address("203.0.113.7"), address("198.51.100.2"));
    for _ in 0..2 {
        assert!(matches!(
            control.login("alice", "guess", attacker),
            Err(AccessError::Forbidden(_))
        ));
    }
    // The guesser waits, even with the right password; alice, elsewhere, doesn't.
    assert!(matches!(
        control.login("alice", "correct horse battery", attacker),
        Err(AccessError::Throttled(_))
    ));
    assert!(
        control
            .login("alice", "correct horse battery", alice_at)
            .is_ok()
    );
    // Many names from one address: past four failures over all names, that address waits
    // for any name; another address doesn't.
    let sprayer = address("192.0.2.9");
    for name in ["bob", "carol", "dave", "erin"] {
        assert!(matches!(
            control.login(name, "guess", sprayer),
            Err(AccessError::Forbidden(_))
        ));
    }
    assert!(matches!(
        control.login("frank", "guess", sprayer),
        Err(AccessError::Throttled(_))
    ));
    assert!(matches!(
        control.login("frank", "guess", alice_at),
        Err(AccessError::Forbidden(_))
    ));
    // Bounded: many names from many addresses keep at most `tracked` counts each.
    for i in 0..20 {
        let _ = control.login(
            &format!("user{i}"),
            "guess",
            address(&format!("10.0.0.{i}")),
        );
    }
    let (pairs, addresses) = control.login_failures_tracked();
    assert!(pairs <= 5 && addresses <= 5, "{pairs} {addresses}");
}

/// A user name with a character an IRI can't hold (`|`) has a personal space for queries
/// too (the review of 3 October 2026, A5): the query's resource encodes it.
#[test]
fn a_user_name_with_a_bar_saves_queries() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let store = durable(dir.path());
        AccessControl::open(store, "urn:nrese:").unwrap()
    };
    let draft = QueryDraft {
        query: "ASK {}".to_owned(),
        ..QueryDraft::default()
    };
    let namespaces = crate::NamespaceMap::new();
    let tenant = user("alice|tenant");
    open()
        .save_query(&tenant, "~alice|tenant", "q", draft, &namespaces)
        .unwrap();
    let control = open();
    let saved = control.saved_queries(&tenant);
    assert_eq!(
        saved
            .iter()
            .map(|q| (q.space.as_str(), q.name.as_str()))
            .collect::<Vec<_>>(),
        [("~alice|tenant", "q")]
    );
    control.delete_query(&tenant, "~alice|tenant", "q").unwrap();
    drop(control);
    assert!(open().saved_queries(&tenant).is_empty());
}

/// Saved queries live in spaces: a personal space's owner and those it shares with read
/// them; editors and owners of a workspace change its queries; they outlive a restart and
/// are checked to parse (with the repository's prefixes) before they are stored.
#[test]
fn saved_queries_belong_to_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let store = durable(dir.path());
        AccessControl::open(store, "urn:nrese:").unwrap()
    };
    let draft = |query: &str| QueryDraft {
        query: query.to_owned(),
        title: Some("Everything".to_owned()),
        ..QueryDraft::default()
    };
    let namespaces = crate::NamespaceMap::from([("ex".to_owned(), "urn:ex:".to_owned())]);
    {
        let control = open();
        let alice = user("alice");
        // In her personal space, with a prefix the repository binds.
        let saved = control
            .save_query(
                &alice,
                "~alice",
                "all",
                draft("SELECT * { ?s ex:p ?o }"),
                &namespaces,
            )
            .unwrap();
        assert_eq!(
            (saved.author.as_str(), saved.title.as_deref()),
            ("alice", Some("Everything"))
        );
        // Neither a query nor an update; a bad name; someone else's space.
        assert!(matches!(
            control.save_query(&alice, "~alice", "bad", draft("SELECT * {"), &namespaces),
            Err(AccessError::Invalid(_))
        ));
        assert!(matches!(
            control.save_query(&alice, "~alice", "a/b", draft("ASK {}"), &namespaces),
            Err(AccessError::Invalid(_))
        ));
        assert!(matches!(
            control.save_query(&user("bob"), "~alice", "mine", draft("ASK {}"), &namespaces),
            Err(AccessError::Forbidden(_))
        ));
        // Bob sees nothing of hers until she shares her space with him.
        assert!(control.saved_queries(&user("bob")).is_empty());
        assert!(matches!(
            control.saved_query(&user("bob"), "~alice", "all"),
            Err(AccessError::NotFound(_))
        ));
        control
            .apply(
                &alice,
                Change::SetMember {
                    workspace: "~alice".to_owned(),
                    user: "bob".to_owned(),
                    level: Some(Level::Viewer),
                },
                "review",
            )
            .unwrap();
        assert_eq!(control.saved_queries(&user("bob")).len(), 1);
        // A viewer reads, doesn't remove.
        assert!(matches!(
            control.delete_query(&user("bob"), "~alice", "all"),
            Err(AccessError::Forbidden(_))
        ));
        // An update is a query to keep too.
        control
            .save_query(
                &alice,
                "~alice",
                "clear",
                draft("CLEAR DEFAULT"),
                &namespaces,
            )
            .unwrap();
    }
    // After a restart.
    let control = open();
    let mine = control.saved_queries(&user("alice"));
    assert_eq!(
        mine.iter().map(|q| q.name.as_str()).collect::<Vec<_>>(),
        ["all", "clear"]
    );
    assert_eq!(mine[0].query, "SELECT * { ?s ex:p ?o }");
    control
        .delete_query(&user("alice"), "~alice", "all")
        .unwrap();
    assert!(matches!(
        control.saved_query(&user("alice"), "~alice", "all"),
        Err(AccessError::NotFound(_))
    ));
    // No such workspace.
    assert!(matches!(
        control.save_query(&admin(), "nowhere", "q", draft("ASK {}"), &namespaces),
        Err(AccessError::NotFound(_))
    ));
}

/// A saved query's check holds nothing at the server once it is done, as an exact charge
/// held nothing: what its parse reserved ahead (its grant's spare, its envelope's credit)
/// went back before the query is written, whether it parsed as a query or, on the second
/// reading, as an update.
#[test]
fn a_saved_querys_check_holds_nothing_at_the_server_once_done() {
    let dir = tempfile::tempdir().unwrap();
    let store = durable(dir.path());
    let control = AccessControl::open(store, "urn:nrese:").unwrap();
    let draft = |query: &str| QueryDraft {
        query: query.to_owned(),
        ..QueryDraft::default()
    };
    // Prefixed names: the parse charges each IRI it builds from one.
    let namespaces = crate::NamespaceMap::from([("ex".to_owned(), "urn:ex:".to_owned())]);
    let shared = nrese_exec::SharedBudget::new(1 << 30);
    let memory = nrese_exec::Envelope::new(Some(64 << 20), Some(std::sync::Arc::clone(&shared)));
    let alice = user("alice");
    for (name, text) in [
        ("query", "SELECT * { ?s ex:p ?o }"),
        ("update", "INSERT DATA { ex:s ex:p ex:o }"),
    ] {
        control
            .save_query_within(&alice, "~alice", name, draft(text), &namespaces, &memory)
            .unwrap();
        assert_eq!(
            shared.used(),
            0,
            "the server holds nothing after the {name}'s check"
        );
    }
}

/// Spec: a role's entry `*` is every graph. Where one of the requester's rules denies a
/// graph, the view stays a limited one: `*` reads every named graph but the denied one, and
/// the default graph only as the rule's `default_graph` says. A deny in another of the
/// requester's roles limits it as well: `*` in one role's `write`, brought by the policy
/// import, beside `default_graph = "deny"` in another, writes every named graph and no
/// default graph. `*` in `read` alone reads every graph, the inferred statements too, and
/// writes nothing.
#[test]
fn every_graph_is_limited_by_a_deny_and_read_alone_writes_nothing() {
    let mut state = enforced();
    let mut every = rule("every", &["*"], &["*"], DefaultGraphRight::None);
    every.deny = vec!["https://kg.example/hr".to_owned()];
    state.apply(&admin(), Change::PutRole(every)).unwrap();
    let denied = state.view(&roles(&["every"]), "nrese");
    assert!(!denied.reads_everything());
    assert!(denied.can_read(&named("https://kg.example/sales")));
    assert!(denied.can_write(&named("urn:x:notes")));
    assert!(!denied.can_read(&named("https://kg.example/hr")));
    assert!(!denied.can_write(&named("https://kg.example/hr")));
    assert!(!denied.can_read(&GraphName::DefaultGraph));

    let reader = rule("reader", &["*"], &[], DefaultGraphRight::None);
    state.apply(&admin(), Change::PutRole(reader)).unwrap();
    let reader = state.view(&roles(&["reader"]), "nrese");
    assert!(reader.reads_everything() && reader.sees_inferred());
    assert!(!reader.can_write(&named("https://kg.example/sales")));
    assert!(!reader.can_write(&GraphName::DefaultGraph));

    let import = AccessPolicy {
        roles: vec![
            rule("writer", &[], &["*"], DefaultGraphRight::None),
            rule("kept-out", &[], &[], DefaultGraphRight::Deny),
        ],
        ..AccessPolicy::default()
    };
    state.apply(&admin(), Change::Import(import)).unwrap();
    assert!(state.view(&roles(&["writer"]), "nrese").reads_everything());
    let both = state.view(&roles(&["writer", "kept-out"]), "nrese");
    assert!(!both.reads_everything());
    assert!(both.can_write(&named("https://kg.example/sales")));
    assert!(!both.can_read(&GraphName::DefaultGraph));
    assert!(!both.can_write(&GraphName::DefaultGraph));
}

/// Spec: `*` is a role's `read` and `write` entry only: a role's `deny` and a workspace's
/// graphs refuse it, as before, and nothing of the state changes.
#[test]
fn a_deny_and_a_workspace_refuse_every_graph() {
    let mut state = enforced();
    let mut denying = rule("denying", &[], &[], DefaultGraphRight::None);
    denying.deny = vec!["*".to_owned()];
    let refused = state.apply(&admin(), Change::PutRole(denying.clone()));
    assert!(
        matches!(refused, Err(AccessError::Invalid(_))),
        "{refused:?}"
    );
    let import = AccessPolicy {
        roles: vec![denying],
        ..AccessPolicy::default()
    };
    let refused = state.apply(&admin(), Change::Import(import));
    assert!(
        matches!(refused, Err(AccessError::Invalid(_))),
        "{refused:?}"
    );
    let workspace = Change::PutWorkspace {
        name: "project".to_owned(),
        title: None,
        repository: None,
        graphs: Some(vec!["*".to_owned()]),
    };
    let refused = state.apply(&admin(), workspace);
    assert!(
        matches!(refused, Err(AccessError::Invalid(_))),
        "{refused:?}"
    );
    assert_eq!(state.export(), enforced().export());
    assert!(!state.workspaces.contains_key("project"));
}

/// A role may grant `SERVICE`; its users' views carry it, and the grant is kept.
#[test]
fn roles_grant_service_and_keep_it() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let store = durable(dir.path());
        AccessControl::open(store, "urn:nrese:").unwrap()
    };
    {
        let control = open();
        control
            .apply(
                &admin(),
                Change::Import(AccessPolicy {
                    roles: vec![
                        RoleRule {
                            service: true,
                            ..rule("federator", &["urn:g:*"], &[], DefaultGraphRight::None)
                        },
                        rule("reader", &["urn:g:*"], &[], DefaultGraphRight::None),
                    ],
                    ..AccessPolicy::default()
                }),
                "federation for some",
            )
            .unwrap();
    }
    let state = open().state();
    let service = |role: &str| {
        state
            .view(&roles(&[role]), "nrese")
            .read
            .is_some_and(|read| read.service)
    };
    assert!(service("federator"));
    assert!(!service("reader"));
}

mod identity;
