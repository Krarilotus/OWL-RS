//! A repository's stored rules open as the version that accepted them read them. A GraphDB
//! ruleset could name `"x"^^rdf:langString` or `"x"@`, literals RDF doesn't have (the datatype
//! needs a language tag, and a tag isn't empty: RDF 1.2 Concepts §3.3): no program set anew
//! may, and one already stored keeps its meaning.
#![allow(clippy::disallowed_methods)] // literals an earlier version stored

use std::path::Path;

use nrese_engine::{EncodedQuad, TermId};
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad};
use nrese_reasoner::{ReasonerConfig, ReasonerService};

use crate::catalog::{Catalog, CatalogError, RepositoryRules, RepositorySettings, write_settings};
use crate::{StoreConfig, StoreService};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const TOKEN: &str = "http://www.w3.org/2001/XMLSchema#token";

/// `"x"` of `datatype`, as a ruleset spells it.
fn typed(datatype: &str) -> String {
    format!("\"x\"^^<{datatype}>")
}

/// Rules that name `literal` in a premise (what has it `e:is`) and in a constraint (what has
/// any other value `e:not`).
fn settings(literal: &str) -> RepositorySettings {
    RepositorySettings {
        reasoning: Some("custom".to_owned()),
        rules: Some(RepositoryRules {
            name: "user.pie".to_owned(),
            format: "pie".to_owned(),
            text: format!(
                "Prefices\n{{\n  e : http://e/\n}}\nRules\n{{\n\
                 Id: premise\n  s <e:p> {literal}\n  ---\n  s <e:is> s\n\n\
                 Id: constraint\n  s <e:p> o [Constraint o != {literal}]\n  ---\n  s <e:not> s\n}}\n"
            ),
        }),
        ..RepositorySettings::default()
    }
}

/// The catalogue in `dir`, its stores holding what they held: what a rule's constant matches is
/// asked of the literal as it was stored, not of the plain string an open makes of it.
fn open(dir: &Path) -> Result<Catalog, CatalogError> {
    let config = StoreConfig {
        format: crate::StoreFormat::AsFound,
        ..StoreConfig::on_disk(dir)
    };
    let store = StoreService::new(config).expect("store");
    Catalog::open(store, ReasonerService::new(ReasonerConfig::default()))
}

/// Repository `r` in `dir`, holding `value` as `e:a`'s `e:p` and `"x"` as `e:b`'s, its settings
/// file as an earlier version wrote it for a ruleset that names `named`.
fn stored(dir: &Path, value: Literal, named: &str) {
    let catalog = open(dir).expect("catalogue");
    let plain = RepositorySettings::default();
    catalog.create("r", plain).expect("created");
    let iri = |text: &str| NamedNode::new_unchecked(text);
    let store = StoreService::clone(catalog.get("r").expect("r").pipeline.read().store());
    let mut tx = store.engine().transaction();
    for (subject, value) in [
        ("http://e/a", value),
        ("http://e/b", Literal::new_simple_literal("x")),
    ] {
        let quad = Quad::new(
            iri(subject),
            iri("http://e/p"),
            value,
            GraphName::DefaultGraph,
        );
        // As an earlier version stored it: a new statement's insert takes no such literal.
        let by_id = EncodedQuad {
            subject: tx.intern(quad.subject.as_ref().into()),
            predicate: tx.intern(quad.predicate.as_ref().into()),
            object: tx.intern(quad.object.as_ref()),
            graph: TermId::DEFAULT_GRAPH,
        };
        tx.insert_encoded(by_id);
    }
    tx.commit().expect("commit");
    let file = dir.join("repositories").join("r").join("repository.json");
    write_settings(&file, &settings(named)).expect("settings");
}

/// Spec: a stored ruleset opens with its repository, and its constant matches the stored
/// literal in a premise and tells others apart in a constraint, as when it was accepted.
/// Setting the repository's title is no change of its rules. A ruleset set anew, on it or on
/// another repository, is refused with the rule and the literal; so is no other datatype or tag.
#[test]
fn a_stored_ruleset_opens_and_keeps_its_meaning_and_a_new_one_is_refused() {
    let of = |datatype: &str| {
        let iri = NamedNode::new_unchecked(datatype);
        let value = Literal::new_typed_literal("x", Datatype::stored(iri));
        (value, typed(datatype))
    };
    let tagged = |tag: &str| {
        let value = Literal::new_language_tagged_literal_unchecked("x", tag);
        (value, format!("\"x\"@{tag}"))
    };
    for ((value, literal), new) in [
        (of(TOKEN), true),
        (of(&format!("{RDF}langString")), false),
        (of(&format!("{RDF}dirLangString")), false),
        (tagged("en"), true),
        (tagged(""), false),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        stored(dir.path(), value, &literal);
        let catalog = open(dir.path()).expect("catalogue");
        assert_eq!(catalog.unavailable("r"), None, "{literal}");
        let holds = |statement: &str| {
            let store = StoreService::clone(catalog.get("r").expect("r").pipeline.read().store());
            let answer = store
                .execute_query_str(&format!("PREFIX e: <http://e/> ASK {{ {statement} }}"))
                .expect("an answer");
            String::from_utf8(answer.payload).unwrap().contains("true")
        };
        let derived = [
            "e:a e:is e:a",
            "e:b e:is e:b",
            "e:a e:not e:a",
            "e:b e:not e:b",
        ]
        .map(holds);
        assert_eq!(derived, [true, false, false, true], "{literal}");

        let titled = |now: &RepositorySettings| {
            Ok(RepositorySettings {
                title: Some("A title".to_owned()),
                ..now.clone()
            })
        };
        assert_eq!(catalog.patch("r", titled), Ok(()), "{literal}");
        let mut changed = settings(&literal);
        if let Some(rules) = &mut changed.rules {
            rules.text.push('\n');
        }
        for (what, outcome) in [
            ("changed", catalog.change("r", changed)),
            ("created", catalog.create("s", settings(&literal))),
        ] {
            match outcome {
                Ok(()) => assert!(new, "{what}: {literal} is accepted"),
                Err(CatalogError::Invalid(why)) => assert!(
                    !new && why.contains("premise")
                        && literal
                            .split("^^")
                            .all(|part| why.contains(part.trim_matches(['<', '>']))),
                    "{what}: {why}"
                ),
                Err(other) => panic!("{what}: {other:?}"),
            }
        }
    }
}

/// Spec: the configuration settings give a caller reads their rules as new ones: an axiom of
/// either language datatype is refused, by name, and one of another datatype is taken.
#[test]
fn a_configuration_made_from_settings_takes_no_language_datatype() {
    let configured = |datatype: &str| {
        let mut settings = settings("\"x\"");
        if let Some(rules) = &mut settings.rules {
            rules.text = format!("Axioms\n{{\n  <urn:s> <urn:p> {}\n}}\n", typed(datatype));
        }
        settings.reasoner_config(&ReasonerConfig::default())
    };
    for name in ["langString", "dirLangString"] {
        let datatype = format!("{RDF}{name}");
        let refused = configured(&datatype).expect_err(name);
        assert!(refused.contains(&datatype), "{refused}");
    }
    let config = configured(TOKEN).expect("another datatype");
    assert!(config.is_some_and(|config| config.rules.is_some()));
}

/// Spec: the default repository's stored ruleset opens too.
#[test]
fn the_default_repositorys_stored_ruleset_opens() {
    let dir = tempfile::tempdir().expect("temp dir");
    drop(open(dir.path()).expect("catalogue"));
    let named = typed(&format!("{RDF}langString"));
    write_settings(&dir.path().join("repository.json"), &settings(&named)).expect("settings");
    assert_eq!(open(dir.path()).err(), None);
}

/// Spec: U+0000 is in no IRI (RFC 3987 §2.2), and a dictionary key separates a datatype from
/// its text with it: a stored ruleset that names a datatype holding one could only give
/// another literal, so its repository is unavailable, with the rule named.
#[test]
fn a_stored_ruleset_whose_datatype_holds_a_separator_does_not_open() {
    let dir = tempfile::tempdir().expect("temp dir");
    let named = typed(&format!("{RDF}langString\0z"));
    stored(dir.path(), Literal::new_simple_literal("x"), &named);
    let why = open(dir.path()).expect("catalogue").unavailable("r");
    assert!(
        why.as_ref().is_some_and(|why| why.contains("premise")),
        "{why:?}"
    );
}

/// Spec (`crate::removal`): what a start does with a repository marked for removal is decided
/// from the mark, before its settings are read: this version's mark deletes it, an earlier
/// version's holds it as it is, and trash is no repository. Its stored ruleset, which could not
/// open, is no reason given for any of them.
#[test]
fn the_rules_of_a_repository_marked_for_removal_are_not_read() {
    use crate::removal::{held_path, mark_path};
    let named = typed(&format!("{RDF}langString\0z"));
    for what in ["decided", "held", "trash"] {
        let dir = tempfile::tempdir().expect("temp dir");
        stored(dir.path(), Literal::new_simple_literal("x"), &named);
        let root = dir.path().join("repositories");
        let settings = root.join("r").join("repository.json");
        let before = std::fs::read(&settings).expect("settings");
        match what {
            "decided" => std::fs::write(mark_path(&root, "r"), ""),
            "held" => std::fs::write(held_path(&root, "r"), ""),
            _ => std::fs::rename(root.join("r"), root.join("~trash-r-0")),
        }
        .expect(what);
        let catalog = open(dir.path()).expect("catalogue");
        assert!(catalog.get("r").is_none(), "{what}: opened");
        if what == "held" {
            let why = catalog.unavailable("r").expect(what);
            assert!(why.starts_with("held") && !why.contains("premise"), "{why}");
            assert_eq!(std::fs::read(&settings).expect(what), before, "{what}");
        } else {
            let listed = catalog.unavailable_list();
            assert!(listed.is_empty(), "{what}: {listed:?}");
            let left = ["r", "~trash-r-0"].map(|name| root.join(name).exists());
            assert_eq!(left, [false; 2], "{what}: files left");
        }
    }
}
