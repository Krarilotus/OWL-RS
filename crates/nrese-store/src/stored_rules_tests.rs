//! A repository's stored rules open as the version that accepted them read them. A GraphDB
//! ruleset could name `"x"^^rdf:langString` or `"x"@`, literals RDF doesn't have (the datatype
//! needs a language tag, and a tag isn't empty: RDF 1.2 Concepts §3.3): no program set anew
//! may, and one already stored keeps its meaning. So a store whose rules name one keeps its
//! values: an open for writing converts them only once the rules name none.
#![allow(clippy::disallowed_methods)] // literals an earlier version stored

use std::path::Path;

use nrese_engine::{EncodedQuad, QuadPattern, ReadModel, StoreFormat, TermId};
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term};
use nrese_reasoner::{ReasonerConfig, ReasonerService};

use crate::catalog::{Catalog, CatalogError, RepositoryRules, RepositorySettings, write_settings};
use crate::{MutationPipeline, ReadScope, StoreConfig, StoreService};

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

/// [`settings`] whose rules also conclude `literal` of what has a value, and state it as an axiom.
fn saying(literal: &str) -> RepositorySettings {
    let mut settings = settings(literal);
    let rules = settings.rules.as_mut().expect("rules");
    let more = format!(
        "Axioms\n{{\n  <e:axiom> <e:says> {literal}\n}}\nRules\n{{\n\
         Id: conclusion\n  s <e:p> o\n  ---\n  s <e:says> {literal}\n\n"
    );
    rules.text = rules.text.replace("Rules\n{\n", &more);
    settings
}

/// The catalogue in `dir`, its stores holding what they held: what a rule's constant matches is
/// asked of the literal as it was stored, not of the plain string an open makes of it.
fn open(dir: &Path) -> Result<Catalog, CatalogError> {
    open_as(dir, StoreFormat::AsFound)
}

fn open_as(dir: &Path, format: StoreFormat) -> Result<Catalog, CatalogError> {
    let config = StoreConfig {
        format,
        ..StoreConfig::on_disk(dir)
    };
    let store = StoreService::new(config).expect("store");
    Catalog::open(store, ReasonerService::new(ReasonerConfig::default()))
}

/// Repository `r` in `dir`, holding `value` as `e:a`'s `e:p` and `"x"` as `e:b`'s, its settings
/// file as an earlier version wrote it for a ruleset that names `named`.
fn stored(dir: &Path, value: Literal, named: &str) {
    stored_with(dir, value, &settings(named));
}

/// [`stored`] with these settings.
fn stored_with(dir: &Path, value: Literal, settings: &RepositorySettings) {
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
    write_settings(&file, settings).expect("settings");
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

/// Both language datatypes, and `"x"` of each.
fn language_datatypes() -> [(String, Literal); 2] {
    ["langString", "dirLangString"].map(|name| {
        let iri = format!("{RDF}{name}");
        let datatype = Datatype::stored(NamedNode::new_unchecked(&iri));
        (typed(&iri), Literal::new_typed_literal("x", datatype))
    })
}

/// The write path of repository `r`.
fn pipeline(catalog: &Catalog) -> std::sync::Arc<MutationPipeline> {
    std::sync::Arc::clone(&*catalog.get("r").expect("r").pipeline.read())
}

/// Every statement of `store`, the inferred ones too, sorted.
fn held(store: &StoreService) -> Vec<String> {
    let snapshot = store.engine().snapshot();
    let mut held: Vec<String> = snapshot
        .quads_for_pattern_in(ReadModel::Materialised, &QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).expect("a statement").to_string())
        .collect();
    held.sort_unstable();
    held
}

/// What a store holds whose rules are [`saying`]'s of a constant and whose `subjects` have the
/// values given: `literal` is the constant's value, and `e:is` tells who has it.
fn closure(literal: &str, subjects: &[(&str, &str)]) -> Vec<String> {
    let mut held = vec![format!("<http://e/axiom> <http://e/says> {literal}")];
    for (subject, value) in subjects {
        let subject = format!("<http://e/{subject}>");
        let which = if *value == literal { "is" } else { "not" };
        held.push(format!("{subject} <http://e/p> {value}"));
        held.push(format!("{subject} <http://e/{which}> {subject}"));
        held.push(format!("{subject} <http://e/says> {literal}"));
    }
    held.sort_unstable();
    held
}

/// The plain string, which `e:b` has beside `e:a`'s old value.
const PLAIN: &str = "\"x\"";

/// Spec: a store whose stored rules name `"x"` of a language datatype without its tag isn't
/// converted by an open for writing. Its rules match that value and tell the plain string from it,
/// in a premise and in a constraint, and conclude and state it: at each start, after a write and
/// after a rebuild, and no start derives the inferences again.
#[test]
fn a_store_whose_rules_name_an_old_literal_is_not_converted() {
    for (literal, value) in language_datatypes() {
        let dir = tempfile::tempdir().expect("temp dir");
        stored_with(dir.path(), value, &saying(&literal));
        let expected = closure(&literal, &[("a", &literal), ("b", PLAIN)]);
        let before = pipeline(&open(dir.path()).expect("catalogue"));
        assert_eq!(held(before.store()), expected);
        let revision = before.store().current_revision();
        drop(before);
        for start in 0..2 {
            let catalog = open_as(dir.path(), StoreFormat::Raised).expect("catalogue");
            let store = std::sync::Arc::clone(pipeline(&catalog).store());
            assert_eq!(held(&store), expected, "{literal}, start {start}");
            assert_eq!(store.current_revision(), revision, "{literal}");
            assert!(store.last_materialisation().is_none(), "{literal}");
        }
        let catalog = open_as(dir.path(), StoreFormat::Raised).expect("catalogue");
        let pipeline = pipeline(&catalog);
        pipeline
            .execute_update_str("INSERT DATA { <http://e/c> <http://e/p> \"x\" }")
            .expect("written");
        let expected = closure(&literal, &[("a", &literal), ("b", PLAIN), ("c", PLAIN)]);
        assert_eq!(held(pipeline.store()), expected, "{literal}, maintained");
        let program = pipeline.reasoner().config().materialised_program();
        (pipeline.store().rematerialise(program.expect("a program"))).expect("rebuilt");
        assert_eq!(held(pipeline.store()), expected, "{literal}, rebuilt");
    }
}

/// Spec: once its rules name no such value, the running store goes on with its values, and the next
/// start converts them and derives the inferences of the new rules.
#[test]
fn a_store_is_converted_at_the_start_after_its_rules_change() {
    for (literal, value) in language_datatypes() {
        let dir = tempfile::tempdir().expect("temp dir");
        stored_with(dir.path(), value, &saying(&literal));
        let catalog = open_as(dir.path(), StoreFormat::Raised).expect("catalogue");
        assert_eq!(catalog.change("r", saying(PLAIN)), Ok(()), "{literal}");
        let running = closure(PLAIN, &[("a", &literal), ("b", PLAIN)]);
        assert_eq!(held(pipeline(&catalog).store()), running, "{literal}");
        drop(catalog);
        let catalog = open_as(dir.path(), StoreFormat::Raised).expect("catalogue");
        let converted = closure(PLAIN, &[("a", PLAIN), ("b", PLAIN)]);
        assert_eq!(held(pipeline(&catalog).store()), converted, "{literal}");
    }
}

/// Spec: rules that name another datatype or an empty language tag keep no store from being
/// converted.
#[test]
fn rules_that_name_another_literal_leave_the_conversion_as_it_is() {
    for (_, value) in language_datatypes() {
        for named in [typed(TOKEN), "\"x\"@".to_owned()] {
            let dir = tempfile::tempdir().expect("temp dir");
            stored_with(dir.path(), value.clone(), &saying(&named));
            let catalog = open_as(dir.path(), StoreFormat::Raised).expect("catalogue");
            let store = std::sync::Arc::clone(pipeline(&catalog).store());
            assert_eq!(store.untagged_language_strings(), 0, "{named}");
            let held = held(&store);
            let plain = format!("<http://e/a> <http://e/p> {PLAIN}");
            assert!(held.contains(&plain), "{named}: {held:?}");
        }
    }
}

/// Spec: an image of such a store, restored beside its settings, is opened as the store itself is.
#[test]
fn a_restored_image_is_not_converted_where_the_rules_name_an_old_literal() {
    for (literal, value) in language_datatypes() {
        let [dir, backup, target] = [(); 3].map(|()| tempfile::tempdir().expect("temp dir"));
        stored_with(dir.path(), value, &saying(&literal));
        let catalog = open(dir.path()).expect("catalogue");
        (pipeline(&catalog).store())
            .backup_image(backup.path())
            .expect("image");
        let place = target.path().join("repositories").join("r");
        crate::image_backup::restore_image(backup.path(), &place).expect("restored");
        write_settings(&place.join("repository.json"), &saying(&literal)).expect("settings");
        let restored = open_as(target.path(), StoreFormat::Raised).expect("catalogue");
        let expected = closure(&literal, &[("a", &literal), ("b", PLAIN)]);
        assert_eq!(held(pipeline(&restored).store()), expected, "{literal}");
    }
}

/// Spec: a replica started from an image of such a store explains and justifies what it serves, also
/// after a record of the log, and nothing it doesn't hold.
#[test]
fn a_replica_explains_the_inferences_of_a_store_that_is_not_converted() {
    use crate::reasoning::JustificationMode;
    for (literal, value) in language_datatypes() {
        let [dir, image, target] = [(); 3].map(|()| tempfile::tempdir().expect("temp dir"));
        stored_with(dir.path(), value.clone(), &saying(&literal));
        let catalog = open_as(dir.path(), StoreFormat::Raised).expect("catalogue");
        let primary = pipeline(&catalog);
        let manifest = (primary.store())
            .replication_image(image.path())
            .expect("an image");
        let file = image.path().join(&manifest.file);
        crate::image_backup::place_image(&file, manifest, target.path(), None).expect("placed");
        let store = StoreService::new(StoreConfig {
            replica: true,
            ..StoreConfig::on_disk(target.path())
        });
        let store = std::sync::Arc::new(store.expect("the replica opens"));
        let reasoner = std::sync::Arc::clone(primary.reasoner());
        let replica = MutationPipeline::open(store, reasoner).expect("a pipeline");
        let program = replica.reasoner().config().materialised_program();
        let program = program.expect("a program");
        let named = |name: &str| NamedNode::new_unchecked(format!("http://e/{name}"));
        let proved = |subject: &str, predicate: &str, object: Term| {
            let (subject, predicate) = (named(subject), named(predicate));
            let statement = [
                subject.as_ref().into(),
                predicate.as_ref().into(),
                object.as_ref(),
            ];
            let [s, p, o] = statement;
            let explained = replica
                .store()
                .explain_statement(&program, &ReadScope::All, s, p, o)
                .expect("an answer");
            let justified = replica
                .store()
                .justify_statement(&program, &ReadScope::All, statement, JustificationMode::All)
                .expect("an answer")
                .is_some_and(|found| !found.sets.is_empty());
            assert_eq!(justified, explained.is_some(), "{literal}: {statement:?}");
            justified
        };
        let answers = |subjects: [(&str, bool); 2]| {
            for (subject, has) in subjects {
                let itself = || Term::from(named(subject));
                assert_eq!(proved(subject, "is", itself()), has, "{literal}: {subject}");
                assert_eq!(
                    proved(subject, "not", itself()),
                    !has,
                    "{literal}: {subject}"
                );
                assert!(
                    proved(subject, "says", value.clone().into()),
                    "{literal}: {subject}"
                );
            }
        };
        answers([("a", true), ("b", false)]);
        primary
            .execute_update_str("INSERT DATA { <http://e/c> <http://e/p> \"x\" }")
            .expect("written");
        let after = replica.store().current_revision();
        let log = (primary.store())
            .replication_log(after, 1 << 20)
            .expect("a log");
        let stop = nrese_exec::stop::StopSource::none();
        (replica.store())
            .apply_replication_log(&log.frames, &log.expectation(after), &stop)
            .expect("applied");
        answers([("a", true), ("c", false)]);
    }
}

/// Spec: the default repository's rules keep its own store from being converted, not another
/// repository's, whose rules name no such value.
#[test]
fn the_default_repositorys_rules_keep_no_other_store() {
    for (literal, value) in language_datatypes() {
        let dir = tempfile::tempdir().expect("temp dir");
        stored_with(dir.path(), value, &saying(PLAIN));
        let store = StoreService::new(StoreConfig {
            rules_name_untagged: true,
            ..StoreConfig::on_disk(dir.path())
        });
        let reasoner = ReasonerService::new(ReasonerConfig::default());
        let catalog = Catalog::open(store.expect("store"), reasoner).expect("catalogue");
        let converted = closure(PLAIN, &[("a", PLAIN), ("b", PLAIN)]);
        assert_eq!(held(pipeline(&catalog).store()), converted, "{literal}");
    }
}
