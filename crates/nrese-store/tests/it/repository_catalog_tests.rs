//! The repository catalogue is the store's (ADR-0007): repositories are created, changed,
//! opened again and removed without a server.

use crate::support::Writes;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, UserRules};
use nrese_store::catalog::{
    Catalog, CatalogError, DEFAULT_REPOSITORY, Effective, RepositorySettings,
};
use nrese_store::{StoreConfig, StoreService};
use std::sync::Arc;

fn open(dir: &std::path::Path) -> Catalog {
    let store = StoreService::new(StoreConfig::on_disk(dir)).expect("store");
    Catalog::open(store, ReasonerService::new(ReasonerConfig::default())).expect("catalogue")
}

fn titled(title: &str) -> RepositorySettings {
    RepositorySettings {
        title: Some(title.to_owned()),
        ..RepositorySettings::default()
    }
}

#[test]
fn repositories_outlive_the_catalogue_that_made_them() {
    let dir = tempfile::tempdir().expect("temp dir");
    {
        let catalog = open(dir.path());
        catalog
            .create("bench", titled("Benchmarks"))
            .expect("created");
        catalog
            .change(
                "bench",
                RepositorySettings {
                    reasoning: Some("rdfs".to_owned()),
                    ..titled("Benchmarks, with RDFS")
                },
            )
            .expect("changed");
        catalog
            .change(DEFAULT_REPOSITORY, titled("The default"))
            .expect("default changed");
        // Written through the repository's own pipeline, which keeps its rules registered.
        catalog
            .get("bench")
            .expect("bench")
            .pipeline
            .read()
            .execute_update_str("INSERT DATA { <urn:a> <urn:p> <urn:b> }")
            .expect("written");
    }
    // Opened again: the repositories, their settings and data are back.
    let catalog = open(dir.path());
    assert_eq!(
        catalog.list(),
        [("bench".to_owned(), Some("Benchmarks, with RDFS".to_owned()))]
    );
    assert_eq!(
        catalog.settings("bench").and_then(|s| s.reasoning),
        Some("rdfs".to_owned())
    );
    assert_eq!(
        catalog.settings(DEFAULT_REPOSITORY).and_then(|s| s.title),
        Some("The default".to_owned())
    );
    let store = catalog
        .get("bench")
        .expect("bench")
        .pipeline
        .read()
        .store()
        .clone();
    let answer = store
        .execute_query_str("ASK { <urn:a> <urn:p> <urn:b> }")
        .expect("query");
    assert!(String::from_utf8(answer.payload).unwrap().contains("true"));

    catalog.delete("bench").expect("removed");
    assert!(catalog.get("bench").is_none());
    assert!(catalog.list().is_empty());
    drop(store);
    drop(catalog);
    // Nothing left under the root but its lock file (`~lock`), and a removal a start didn't see
    // finish (a renamed directory whose files were still held) is swept at the next one.
    let root = dir.path().join("repositories");
    let left = |root: &std::path::Path| {
        std::fs::read_dir(root)
            .map(|entries| entries.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|name| name != "~lock")
            .collect::<Vec<_>>()
    };
    std::fs::create_dir_all(root.join("~trash-old-0")).unwrap();
    std::fs::write(root.join("~trash-old-0").join("file"), b"x").unwrap();
    let catalog = open(dir.path());
    assert!(catalog.list().is_empty());
    assert!(left(&root).is_empty(), "{:?}", left(&root));
}

#[test]
fn the_catalogue_refuses_what_it_cant_do() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = open(dir.path());
    let invalid =
        |result: Result<(), CatalogError>| matches!(result, Err(CatalogError::Invalid(_)));
    assert!(invalid(
        catalog.create("a/b", RepositorySettings::default())
    ));
    assert!(invalid(catalog.create(
        "x",
        RepositorySettings {
            reasoning: Some("telepathy".to_owned()),
            ..RepositorySettings::default()
        }
    )));
    assert!(matches!(
        catalog.delete(DEFAULT_REPOSITORY),
        Err(CatalogError::Invalid(_))
    ));
    // The default repository is open: its id exists.
    assert!(matches!(
        catalog.create(DEFAULT_REPOSITORY, RepositorySettings::default()),
        Err(CatalogError::Exists(_))
    ));
    // Ids differing only in case are one directory on Windows and macOS.
    assert!(matches!(
        catalog.create(
            &DEFAULT_REPOSITORY.to_uppercase(),
            RepositorySettings::default()
        ),
        Err(CatalogError::Conflict(_))
    ));
    catalog
        .create("bench", RepositorySettings::default())
        .expect("created");
    assert!(matches!(
        catalog.create("bench", RepositorySettings::default()),
        Err(CatalogError::Exists(_))
    ));
    assert!(matches!(
        catalog.create("Bench", RepositorySettings::default()),
        Err(CatalogError::Conflict(_))
    ));
    assert!(invalid(
        catalog.create("con", RepositorySettings::default())
    ));
    assert!(matches!(
        catalog.change("nowhere", RepositorySettings::default()),
        Err(CatalogError::NotFound(_))
    ));
}

#[test]
fn a_repository_keeps_its_own_query_timeout() {
    let dir = tempfile::tempdir().expect("temp dir");
    let timed = |ms| RepositorySettings {
        query_timeout_ms: Some(ms),
        ..RepositorySettings::default()
    };
    {
        let catalog = open(dir.path());
        for refused in [0, nrese_store::catalog::MAX_QUERY_TIMEOUT_MS + 1] {
            assert!(matches!(
                catalog.create("public", timed(refused)),
                Err(CatalogError::Invalid(_))
            ));
        }
        catalog.create("public", timed(10_000)).expect("created");
        let settings = catalog.settings("public").expect("settings");
        assert_eq!(
            settings.query_timeout(),
            Some(std::time::Duration::from_secs(10))
        );
    }
    // Opened again from its settings file.
    let catalog = open(dir.path());
    assert_eq!(
        catalog
            .settings("public")
            .expect("reopened")
            .query_timeout_ms,
        Some(10_000)
    );
    // A hand-written file with a timeout the API refuses doesn't open.
    let file = dir.path().join("repositories").join("broken");
    std::fs::create_dir_all(&file).expect("dir");
    std::fs::write(file.join("repository.json"), r#"{"query_timeout_ms": 0}"#).expect("file");
    drop(catalog);
    let catalog = open(dir.path());
    assert!(catalog.settings("broken").is_none());
    assert!(catalog.settings("public").is_some());
    // It is listed as unavailable, with its file and the repair, and can be removed.
    let why = catalog.unavailable("broken").expect("unavailable");
    assert!(
        why.contains("repository.json") && why.contains("Repair"),
        "{why}"
    );
    catalog.delete("broken").expect("removed");
    assert!(catalog.unavailable_list().is_empty());
}

/// A repository chooses when its queries get OWL 2 QL answers through existentials
/// (`ql_rewriting`), at once: `auto` (the server's default here) leaves `owl2-rl` with its
/// standard semantics, `on` adds them.
#[test]
fn a_repository_switches_the_ql_rewriting() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = open(dir.path());
    let rl = |ql: Option<&str>| RepositorySettings {
        reasoning: Some("owl2-rl".to_owned()),
        ql_rewriting: ql.map(str::to_owned),
        ..RepositorySettings::default()
    };
    catalog.create("rl", rl(None)).expect("created");
    // Written through the repository's own pipeline, which keeps its rules registered.
    let repository = catalog.get("rl").expect("rl");
    let store = repository.pipeline.read().store().clone();
    repository
        .pipeline
        .read()
        .execute_update_str(
            "PREFIX owl: <http://www.w3.org/2002/07/owl#>
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {
                <urn:Employee> rdfs:subClassOf [ a owl:Restriction ;
                    owl:onProperty <urn:worksFor> ; owl:someValuesFrom owl:Thing ] .
                <urn:bob> a <urn:Employee> .
             }",
        )
        .expect("written");
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)
        .expect("materialised");
    let employed = || {
        let result = store
            .execute_query_str("SELECT ?x WHERE { ?x <urn:worksFor> ?y }")
            .expect("answered");
        String::from_utf8(result.payload)
            .expect("utf-8")
            .contains("urn:bob")
    };
    assert!(!employed(), "auto: owl2-rl's own semantics");
    catalog.change("rl", rl(Some("on"))).expect("changed");
    assert!(employed(), "on: through the existential");
    catalog.change("rl", rl(Some("off"))).expect("changed");
    assert!(!employed(), "off");
    assert!(matches!(
        catalog.change("rl", rl(Some("sometimes"))),
        Err(CatalogError::Invalid(_))
    ));
}

/// A change from `owl2-dl` (whose bounds give the existentials, so no QL rewriting runs
/// under it) to `owl2-rl` with the QL rewriting on answers through the existential at once:
/// whether the setting changes with the reasoning or was on already. Specified: as
/// [`a_repository_switches_the_ql_rewriting`]'s `on`; with it `off`, no bob (the control:
/// the answer comes from the rewriting, not from stored inferences). The data is written
/// through the repository's own write path, so `owl2-dl` stays active up to the change (a
/// write path of other reasoning, as the test support's,
/// switches it off).
#[test]
fn a_change_from_owl2_dl_to_owl2_rl_keeps_the_ql_rewriting() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = open(dir.path());
    let settings = |reasoning: &str, ql: Option<&str>| RepositorySettings {
        reasoning: Some(reasoning.to_owned()),
        ql_rewriting: ql.map(str::to_owned),
        ..RepositorySettings::default()
    };
    let mut wrong = Vec::new();
    for (id, under_dl, after, bob) in [
        ("with", None, "on", true),
        ("already", Some("on"), "on", true),
        ("control", None, "off", false),
    ] {
        catalog
            .create(id, settings("owl2-dl", under_dl))
            .expect("created");
        let pipeline = std::sync::Arc::clone(&*catalog.get(id).expect("created").pipeline.read());
        let store = std::sync::Arc::clone(pipeline.store());
        pipeline
            .execute_update_str(
                "PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 INSERT DATA {
                    <urn:Employee> rdfs:subClassOf [ a owl:Restriction ;
                        owl:onProperty <urn:worksFor> ; owl:someValuesFrom owl:Thing ] .
                    <urn:bob> a <urn:Employee> .
                 }",
            )
            .expect("written");
        assert!(
            store.dl().active(),
            "{id}: owl2-dl is active before the change"
        );
        catalog
            .change(id, settings("owl2-rl", Some(after)))
            .expect("changed");
        let result = store
            .execute_query_str("SELECT ?x WHERE { ?x <urn:worksFor> ?y }")
            .expect("answered");
        let answer = String::from_utf8(result.payload).expect("utf-8");
        if answer.contains("urn:bob") != bob {
            let ruleset = store.reasoning_state().map(|state| state.ruleset);
            wrong.push(format!(
                "{id}: bob {}expected, ruleset {ruleset:?}, answer {answer}",
                if bob { "" } else { "not " }
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A change of reasoning whose inferences can't be recomputed (here: the process's memory
/// limit) leaves the old reasoning in effect, its write path open, and the old settings; the
/// stop is told as one.
#[test]
fn a_failed_reconfiguration_keeps_the_old_reasoning() {
    let store = StoreService::new(StoreConfig {
        process_memory_bytes: nrese_store::ProcessMemory::Bytes(1),
        ..StoreConfig::in_memory()
    })
    .expect("store");
    // Loaded past the pipeline: a write's pending changes draw on the process's memory, 1 byte
    // here (D16-039), and the data is the reconfiguration's, not what this tests.
    crate::support::load_past_the_pipeline(
        &store,
        "<http://e/C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://e/D> .
         <http://e/a> a <http://e/C> .",
    );
    let catalog =
        Catalog::open(store, ReasonerService::new(ReasonerConfig::default())).expect("catalogue");
    let pipeline = || Arc::clone(&*catalog.default_repository().pipeline.read());
    let before = pipeline().reasoner().mode_name();
    assert_ne!(before, "rdfs");
    let rdfs = RepositorySettings {
        reasoning: Some("rdfs".to_owned()),
        ..RepositorySettings::default()
    };
    assert!(matches!(
        catalog.change(DEFAULT_REPOSITORY, rdfs),
        Err(CatalogError::MemoryStopped { .. })
    ));
    assert_eq!(pipeline().reasoner().mode_name(), before);
    assert!(!pipeline().is_retired(), "writes go on");
    assert_eq!(
        catalog.settings(DEFAULT_REPOSITORY),
        Some(RepositorySettings::default())
    );
}

/// Two creations of one id at once: one is made, the other refused (while the first is
/// under way, or as existing after it), not both reported made with the second replacing
/// the first.
#[test]
fn concurrent_creations_of_one_id_make_one_repository() {
    let store = StoreService::new(StoreConfig::in_memory()).expect("store");
    let catalog =
        Catalog::open(store, ReasonerService::new(ReasonerConfig::default())).expect("catalogue");
    let barrier = std::sync::Barrier::new(2);
    let results: Vec<_> = std::thread::scope(|scope| {
        let create = || {
            barrier.wait();
            catalog.create("twin", RepositorySettings::default())
        };
        let handles = [scope.spawn(create), scope.spawn(create)];
        handles.map(|handle| handle.join().expect("joined")).into()
    });
    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(
        results.iter().any(|result| matches!(
            result,
            Err(CatalogError::Conflict(_) | CatalogError::Exists(_))
        )),
        "{results:?}"
    );
}

/// A removed repository whose files couldn't be deleted (held, on Windows) keeps its
/// tombstone: the next start reclaims it and never opens it again.
#[test]
fn a_removed_repository_stays_removed() {
    let dir = tempfile::tempdir().expect("temp dir");
    open(dir.path())
        .create("gone", RepositorySettings::default())
        .expect("created");
    // What a removal leaves when neither the rename nor the deletion succeeds: its
    // empty mark beside the repositories, the directory as it was.
    let root = dir.path().join("repositories");
    let repository = root.join("gone");
    std::fs::write(root.join("~deleted-gone"), b"").expect("tombstone");
    let catalog = open(dir.path());
    assert!(catalog.get("gone").is_none());
    assert!(catalog.unavailable("gone").is_none());
    assert!(!repository.exists(), "reclaimed");
    assert!(
        !root.join("~deleted-gone").exists(),
        "its tombstone goes with it"
    );
}

/// Settings that would be silently ignored are refused: unknown fields, an unknown rules
/// format, with a reasoning mode or without.
#[test]
fn settings_that_would_be_ignored_are_refused() {
    assert!(serde_json::from_str::<RepositorySettings>(r#"{"reasonning": "rdfs"}"#).is_err());
    assert!(
        serde_json::from_str::<RepositorySettings>(
            r#"{"reasoning": "custom", "rules": {"name": "r", "format": "n3", "text": "", "mode": "x"}}"#
        )
        .is_err()
    );
    let rules = |format: &str| nrese_store::catalog::RepositoryRules {
        name: "rules".to_owned(),
        format: format.to_owned(),
        text: "@prefix : <urn:> . { ?x :p ?y } => { ?y :q ?x } .".to_owned(),
    };
    let store = StoreService::new(StoreConfig::in_memory()).expect("store");
    let catalog =
        Catalog::open(store, ReasonerService::new(ReasonerConfig::default())).expect("catalogue");
    for (case, settings) in [
        (
            "unknown format",
            RepositorySettings {
                reasoning: Some("custom".to_owned()),
                rules: Some(rules("turtle")),
                ..RepositorySettings::default()
            },
        ),
        (
            "unknown format without a mode",
            RepositorySettings {
                rules: Some(rules("turtle")),
                ..RepositorySettings::default()
            },
        ),
    ] {
        assert!(
            matches!(catalog.create("r", settings), Err(CatalogError::Invalid(_))),
            "{case}"
        );
    }
    // The same rules with a mode are taken.
    catalog
        .create(
            "r",
            RepositorySettings {
                reasoning: Some("custom".to_owned()),
                rules: Some(rules("n3")),
                ..RepositorySettings::default()
            },
        )
        .expect("created");
}

/// Rules without a reasoning mode join the server's mode, in place of the server's own rules;
/// where it has none to join (`custom` is rules alone, `disabled` nothing) they run alone. So
/// it is when they are set and when the repository is opened again, for the default repository
/// and another.
#[test]
fn rules_without_a_mode_join_the_servers_mode() {
    let user = |name: &str, relation: &str| {
        let text = format!("@prefix : <urn:> . {{ ?x :p ?y }} => {{ ?y :{relation} ?x }} .");
        UserRules::n3(name, text).expect("rules")
    };
    let server_rules = Arc::new(user("server.n3", "server"));
    let own = user("own.n3", "own");
    let settings = RepositorySettings {
        rules: Some(nrese_store::catalog::RepositoryRules {
            name: own.name().to_owned(),
            format: "n3".to_owned(),
            text: own.text().to_owned(),
        }),
        ..RepositorySettings::default()
    };
    let own = Arc::new(own);
    let with = |mode, rules: Option<&Arc<UserRules>>| {
        ReasonerConfig::for_mode(mode)
            .with_rules(rules.cloned())
            .expect("a configuration")
    };
    for (server, joined) in [
        (
            with(ReasoningMode::Owl2Rl, Some(&server_rules)),
            ReasoningMode::Owl2Rl,
        ),
        (with(ReasoningMode::Rdfs, None), ReasoningMode::Rdfs),
        (
            with(ReasoningMode::Custom, Some(&server_rules)),
            ReasoningMode::Custom,
        ),
        (with(ReasoningMode::Disabled, None), ReasoningMode::Custom),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let open = || {
            let store = StoreService::new(StoreConfig::on_disk(dir.path())).expect("store");
            Catalog::open(store, ReasonerService::new(server.clone())).expect("catalogue")
        };
        let expected = with(joined, Some(&own));
        let reasoning = |catalog: &Catalog, id: &str| {
            let (_, pipeline) = catalog.observe(id).expect("it serves");
            pipeline.reasoner().config().clone()
        };
        {
            let catalog = open();
            catalog.create("r", settings.clone()).expect("created");
            catalog
                .change(DEFAULT_REPOSITORY, settings.clone())
                .expect("changed");
            assert_eq!(reasoning(&catalog, "r"), expected);
            assert_eq!(reasoning(&catalog, DEFAULT_REPOSITORY), expected);
        }
        let catalog = open();
        assert_eq!(reasoning(&catalog, "r"), expected, "opened again");
        assert_eq!(
            reasoning(&catalog, DEFAULT_REPOSITORY),
            expected,
            "opened again"
        );
    }
}

/// A reasoning mode that doesn't exist is refused, with rules beside it too: it isn't read
/// as no mode, which would run the rules under the server's. The default repository's stored
/// settings are refused where a start and the commands that open no catalogue resolve them,
/// naming the file; settings that name no mode are taken there.
#[test]
fn a_mode_that_does_not_exist_is_not_read_as_none() {
    let text = "@prefix : <urn:> . { ?x :p ?y } => { ?y :q ?x } .";
    let rules = serde_json::json!({"name": "own.n3", "format": "n3", "text": text});
    let dir = tempfile::tempdir().expect("temp dir");
    let config = StoreConfig::on_disk(dir.path());
    let own = Arc::new(UserRules::n3("own.n3", text).expect("rules"));
    for (mode, joined) in [
        (ReasoningMode::Disabled, ReasoningMode::Custom),
        (ReasoningMode::Rdfs, ReasoningMode::Rdfs),
    ] {
        let server = ReasonerConfig::for_mode(mode);
        let store = StoreService::new(StoreConfig::in_memory()).expect("store");
        let catalog =
            Catalog::open(store, ReasonerService::new(server.clone())).expect("catalogue");
        let stored = |settings: &serde_json::Value| {
            std::fs::write(dir.path().join("repository.json"), settings.to_string())
                .expect("written");
            Effective::of_default(&config, &server)
        };
        for misspelt in [
            serde_json::json!({"reasoning": "rdfz", "rules": rules}),
            serde_json::json!({"reasoning": "rdfz"}),
        ] {
            let refused = stored(&misspelt).expect_err("refused").to_string();
            assert!(
                refused.contains("no reasoning mode 'rdfz'") && refused.contains("repository.json"),
                "{mode:?}: {refused}"
            );
            let settings = serde_json::from_value(misspelt).expect("settings");
            let created = catalog.create("r", settings);
            assert!(
                matches!(&created, Err(CatalogError::Invalid(why)) if why.contains("'rdfz'")),
                "{mode:?}: {created:?}"
            );
        }
        let absent = stored(&serde_json::json!({ "rules": rules })).expect("taken");
        let expected = ReasonerConfig::for_mode(joined)
            .with_rules(Some(Arc::clone(&own)))
            .expect("a configuration");
        assert_eq!(absent.reasoning, Some(expected), "{mode:?}");
    }
}

/// A removal whose files are held (Windows: its directory open without delete sharing, so
/// that neither the rename nor the deletion succeeds) stays removed across a restart: the
/// decision is kept outside the directory it reclaims.
#[cfg(windows)]
#[test]
fn a_removal_whose_files_are_held_stays_removed_after_a_restart() {
    use std::os::windows::fs::OpenOptionsExt;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = open(dir.path());
    catalog
        .create("held", RepositorySettings::default())
        .expect("created");
    let path = dir.path().join("repositories").join("held");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(BACKUP_SEMANTICS)
        .open(&path)
        .expect("held");
    assert_eq!(
        catalog.delete("held").expect("removed"),
        nrese_store::catalog::Removal::Pending
    );
    assert!(catalog.get("held").is_none());
    drop(held);
    drop(catalog);
    let catalog = open(dir.path());
    assert!(
        catalog.get("held").is_none(),
        "the removed repository came back"
    );
    assert!(catalog.unavailable("held").is_none());
    assert!(!path.exists(), "reclaimed at the start");
}

/// The reasoning marker of a recomputation can't be written (its staging name
/// `reasoning.state.tmp` taken), so
/// the recomputation fails after it has published the new inferences: a failed change to
/// RDFS from none restores the old closure, not only the old write path.
#[test]
fn a_change_whose_recomputation_fails_after_publishing_restores_the_old_closure() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = open(dir.path());
    catalog
        .create("probe", RepositorySettings::default())
        .expect("created");
    let store = || Arc::clone(catalog.get("probe").expect("probe").pipeline.read().store());
    store()
        .execute_update_str("INSERT DATA { <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> . <urn:a> a <urn:C> }")
        .expect("written");
    let derived = || {
        String::from_utf8(
            store()
                .execute_query_str("ASK { <urn:a> a <urn:D> }")
                .expect("ask")
                .payload,
        )
        .expect("utf-8")
        .contains("true")
    };
    assert!(!derived());
    std::fs::create_dir(dir.path().join("repositories/probe/reasoning.state.tmp")).expect("taken");
    let rdfs = RepositorySettings {
        reasoning: Some("rdfs".to_owned()),
        ..RepositorySettings::default()
    };
    assert!(catalog.change("probe", rdfs).is_err());
    assert_eq!(
        catalog.settings("probe"),
        Some(RepositorySettings::default())
    );
    assert!(!derived(), "the failed change left its inferences");
    let restored = catalog.get("probe").unwrap();
    let writer = restored.pipeline.read();
    writer
        .execute_update_str("INSERT DATA { <urn:restored> a <urn:C> }")
        .unwrap();
    assert_eq!(writer.write_program_metrics(), (0, 0, 0));
    let after = |class| {
        writer
            .store()
            .execute_query_str(&format!("ASK {{ <urn:restored> a <urn:{class}> }}"))
            .unwrap()
            .payload
    };
    let boolean = |class| {
        serde_json::from_slice::<serde_json::Value>(&after(class)).unwrap()["boolean"].clone()
    };
    assert_eq!(boolean("C"), true);
    assert_eq!(boolean("D"), false);
}

/// When the old closure can't be restored either (both reasonings need the marker), the
/// repository is unavailable, with why and how to repair it: never old rules over new
/// inferences.
#[test]
fn a_change_whose_closure_cant_be_restored_makes_the_repository_unavailable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let catalog = open(dir.path());
    let rdfs = RepositorySettings {
        reasoning: Some("rdfs".to_owned()),
        ..RepositorySettings::default()
    };
    catalog.create("probe", rdfs).expect("created");
    std::fs::create_dir(dir.path().join("repositories/probe/reasoning.state.tmp")).expect("taken");
    let rl = RepositorySettings {
        reasoning: Some("owl2-rl".to_owned()),
        ..RepositorySettings::default()
    };
    assert!(catalog.change("probe", rl).is_err());
    assert!(catalog.get("probe").is_none(), "served in a mixed state");
    let why = catalog.unavailable("probe").expect("unavailable");
    assert!(why.contains("probe") && why.contains("restart"), "{why}");
}

/// A repository whose store doesn't open (here: a checkpoint that isn't one) is listed
/// unavailable with its directory and the repair, as one whose settings are refused.
#[test]
fn a_repository_whose_store_doesnt_open_says_where_and_how_to_repair_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    open(dir.path())
        .create("broken", RepositorySettings::default())
        .expect("created");
    let repository = dir.path().join("repositories").join("broken");
    std::fs::write(
        repository.join("checkpoint-00000000000000000009.nck"),
        b"not a checkpoint",
    )
    .expect("written");
    let catalog = open(dir.path());
    let why = catalog.unavailable("broken").expect("unavailable");
    assert!(
        why.contains(&repository.display().to_string()) && why.contains("Repair"),
        "{why}"
    );
}
