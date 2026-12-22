//! A repository's stored rules open as the version that accepted them read them. A GraphDB
//! ruleset could name `"x"^^rdf:langString`, a literal RDF doesn't have (its datatype needs a
//! language tag, RDF 1.2 Concepts §3.3): no program set anew may, and one already stored keeps
//! its meaning.
#![allow(clippy::disallowed_methods)] // literals an earlier version stored

use std::path::Path;

use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad};
use nrese_reasoner::{ReasonerConfig, ReasonerService};

use crate::catalog::{Catalog, CatalogError, RepositoryRules, RepositorySettings, write_settings};
use crate::{StoreConfig, StoreService};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const TOKEN: &str = "http://www.w3.org/2001/XMLSchema#token";

/// Rules that name `"x"` of `datatype` in a premise (what has it `e:is`) and in a constraint
/// (what has any other value `e:not`).
fn settings(datatype: &str) -> RepositorySettings {
    let literal = format!("\"x\"^^<{datatype}>");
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

fn open(dir: &Path) -> Result<Catalog, CatalogError> {
    let store = StoreService::new(StoreConfig::on_disk(dir)).expect("store");
    Catalog::open(store, ReasonerService::new(ReasonerConfig::default()))
}

/// Repository `r` in `dir`, holding `e:a e:p "x"^^<datatype>` and `e:b e:p "x"`, its settings
/// file as an earlier version wrote it for a ruleset that names `named`.
fn stored(dir: &Path, datatype: &str, named: &str) {
    let catalog = open(dir).expect("catalogue");
    let plain = RepositorySettings::default();
    catalog.create("r", plain).expect("created");
    let iri = |text: &str| NamedNode::new_unchecked(text);
    let store = StoreService::clone(catalog.get("r").expect("r").pipeline.read().store());
    let mut tx = store.engine().transaction();
    for (subject, value) in [
        (
            "http://e/a",
            Literal::new_typed_literal("x", Datatype::stored(iri(datatype))),
        ),
        ("http://e/b", Literal::new_simple_literal("x")),
    ] {
        let quad = Quad::new(
            iri(subject),
            iri("http://e/p"),
            value,
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().expect("commit");
    let file = dir.join("repositories").join("r").join("repository.json");
    write_settings(&file, &settings(named)).expect("settings");
}

/// Spec: a stored ruleset opens with its repository, and its constant matches the stored
/// literal in a premise and tells others apart in a constraint, as when it was accepted.
/// Setting the repository's title is no change of its rules. A ruleset set anew, on it or on
/// another repository, is refused with the rule and the literal; so is no other datatype.
#[test]
fn a_stored_ruleset_opens_and_keeps_its_meaning_and_a_new_one_is_refused() {
    let languages = ["langString", "dirLangString"].map(|name| format!("{RDF}{name}"));
    for (datatype, new) in [
        (TOKEN, true),
        (languages[0].as_str(), false),
        (languages[1].as_str(), false),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        stored(dir.path(), datatype, datatype);
        let catalog = open(dir.path()).expect("catalogue");
        assert_eq!(catalog.unavailable("r"), None, "{datatype}");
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
        assert_eq!(derived, [true, false, false, true], "{datatype}");

        let titled = |now: &RepositorySettings| {
            Ok(RepositorySettings {
                title: Some("A title".to_owned()),
                ..now.clone()
            })
        };
        assert_eq!(catalog.patch("r", titled), Ok(()), "{datatype}");
        let mut changed = settings(datatype);
        if let Some(rules) = &mut changed.rules {
            rules.text.push('\n');
        }
        for (what, outcome) in [
            ("changed", catalog.change("r", changed)),
            ("created", catalog.create("s", settings(datatype))),
        ] {
            match outcome {
                Ok(()) => assert!(new, "{what}: {datatype} is accepted"),
                Err(CatalogError::Invalid(why)) => assert!(
                    !new && why.contains("premise")
                        && why.contains("\"x\"")
                        && why.contains(datatype),
                    "{what}: {why}"
                ),
                Err(other) => panic!("{what}: {other:?}"),
            }
        }
    }
}

/// Spec: the default repository's stored ruleset opens too.
#[test]
fn the_default_repositorys_stored_ruleset_opens() {
    let dir = tempfile::tempdir().expect("temp dir");
    drop(open(dir.path()).expect("catalogue"));
    let named = format!("{RDF}langString");
    write_settings(&dir.path().join("repository.json"), &settings(&named)).expect("settings");
    assert_eq!(open(dir.path()).err(), None);
}

/// Spec: U+0000 is in no IRI (RFC 3987 §2.2), and a dictionary key separates a datatype from
/// its text with it: a stored ruleset that names a datatype holding one could only give
/// another literal, so its repository is unavailable, with the rule named.
#[test]
fn a_stored_ruleset_whose_datatype_holds_a_separator_does_not_open() {
    let dir = tempfile::tempdir().expect("temp dir");
    stored(dir.path(), TOKEN, &format!("{RDF}langString\0z"));
    let why = open(dir.path()).expect("catalogue").unavailable("r");
    assert!(
        why.as_ref().is_some_and(|why| why.contains("premise")),
        "{why:?}"
    );
}
