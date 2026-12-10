//! The reasoner's closure tests against the naive oracle (crate-internal: they use the
//! `naive` oracle, which is built for tests only).

use std::collections::HashSet;

use super::batch::{self, Schema};
use super::ir::{Violations, Vocabulary};
use super::lists::ListVocabulary;
use super::naive::{Triple, Violation, materialise};
use super::rulesets::Ruleset;
use super::vocabulary::LocalVocabulary;

mod attempted;
mod boundaries;
mod commit_cost;
mod equality_shapes;
mod list_tables;
mod ontology_generator;
mod sources;
mod stops;
mod support_refusal;

use ontology_generator::{ontology_with, random_ontology, rng};

/// The check tier (`NRESE_CHECK_TIER`): `landing` (the default) or `nightly`.
pub(crate) fn nightly() -> bool {
    match std::env::var("NRESE_CHECK_TIER").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("landing") => false,
        Ok("nightly") => true,
        Ok(other) => panic!("NRESE_CHECK_TIER={other:?}: expected `landing` or `nightly`"),
        Err(error) => panic!("NRESE_CHECK_TIER: {error}"),
    }
}

/// A `sameAs` class of a blank node and an IRI is represented by the IRI, whatever their
/// numbers within their kinds: the largest IRI id against the smallest blank node's. The
/// key rule's exemption over representatives rests on it (`owl2-dl`'s `prp-key` keeps
/// blank nodes out on the representative).
#[test]
fn a_class_with_an_iri_has_an_iri_representative() {
    use nrese_engine::{TermId, TermKind};
    let iri = TermId::kind_range(TermKind::Iri).1.raw();
    let blank = TermId::kind_range(TermKind::BlankNode).0.raw();
    let mut classes = super::representatives::EqualityClasses::default();
    classes.union(blank, iri);
    assert_eq!(classes.representative(blank), iri);
}

/// `owl2-dl`'s key binds named individuals only; over representatives it runs on them, not
/// over the classes' members (the exemption in `representatives::over_classes`). Spec: the
/// closure is the one the key gives over the members (`Guard::OverClasses`). Generated
/// `sameAs` classes of 1 to 8 members, all named, all anonymous, one named among
/// anonymous ones, or drawn, are the instances and the object values of a key of one to
/// three object and data properties. Blank nodes take the engine's blank-node ids, which
/// sort after its IRIs and are the range the exemption keeps out; the exemption must be
/// taken in every case, and both ways of the key must occur: instances equated, and
/// instances agreeing on every value kept apart by an anonymous class.
#[test]
fn a_named_only_key_over_representatives_answers_as_over_the_classes() {
    use super::representatives::{self, RepresentativeClosure, keys_exempted, keys_over_classes};
    let mut next = rng(0x6b65_795f_2026_1116);
    let (mut equated, mut kept_apart, mut exempted) = (0, 0, 0);
    for case in 0..300 {
        let mut vocabulary = LocalVocabulary::default();
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let (low, high) = nrese_engine::TermId::kind_range(nrese_engine::TermKind::BlankNode);
        let blank_nodes = (low.raw(), high.raw());
        let lists = ListVocabulary::new(&mut vocabulary).named_keys(Some(blank_nodes));
        let schema = Schema::owl(&mut vocabulary);
        let (rdf, owl) = (super::ir::RDF, super::ir::OWL);
        let integer = format!("{}integer", super::ir::XSD);
        let mut iri = |name: String| vocabulary.iri(&name);
        let [ty, same_as, has_key, first, rest, nil, class] = [
            format!("{rdf}type"),
            format!("{owl}sameAs"),
            format!("{owl}hasKey"),
            format!("{rdf}first"),
            format!("{rdf}rest"),
            format!("{rdf}nil"),
            format!("{EX}K"),
        ]
        .map(&mut iri);
        let mut blank = blank_nodes.0;
        // Classes 0 to 2 hold the instances, 3 to 5 the object values.
        let mut classes: Vec<Vec<u64>> = Vec::new();
        for c in 0..6 {
            let (size, mode) = (1 + next(8), next(4));
            let mut members = Vec::new();
            for m in 0..size {
                members.push(match (mode, m + 1 == size, next(2)) {
                    (0, ..) | (2, true, _) | (3, _, 0) => iri(format!("{EX}t{c}x{m}")),
                    _ => {
                        blank += 1;
                        blank
                    }
                });
            }
            classes.push(members);
        }
        let mut input: Vec<Triple> = classes
            .iter()
            .flat_map(|members| members.windows(2).map(|w| [w[1], same_as, w[0]]))
            .collect();
        let width = 1 + next(3);
        let mut properties: Vec<(u64, bool)> = Vec::new();
        for k in 0..width {
            properties.push((iri(format!("{EX}p{k}")), next(2) == 0));
        }
        let cells: Vec<u64> = (0..width).map(|k| iri(format!("{EX}l{k}"))).collect();
        let literals: Vec<u64> = (0..2)
            .map(|v| vocabulary.literal(&v.to_string(), &integer))
            .collect();
        input.push([class, has_key, cells[0]]);
        for (k, &(property, _)) in properties.iter().enumerate() {
            input.push([cells[k], first, property]);
            input.push([cells[k], rest, cells.get(k + 1).copied().unwrap_or(nil)]);
        }
        // Each instance: its class, a member of it, and per property which value: a class
        // (object; a member of it is the value) or a literal (data).
        let mut instances: Vec<(usize, u64, Vec<usize>)> = Vec::new();
        for _ in 0..6 {
            let c = next(3);
            let x = classes[c][next(classes[c].len())];
            input.push([x, ty, class]);
            let mut chosen = Vec::new();
            for &(property, data) in &properties {
                let v = if data { next(2) } else { 3 + next(3) };
                let value = match data {
                    true => literals[v],
                    false => classes[v][next(classes[v].len())],
                };
                input.push([x, property, value]);
                chosen.push(v);
            }
            instances.push((c, x, chosen));
        }
        let closure = || representatives::materialise(&input, &rules, Some(&lists), &schema);
        let expanded = |closure: &RepresentativeClosure| -> std::collections::BTreeSet<Triple> {
            closure
                .facts
                .iter()
                .flat_map(|&f| closure.classes.expand(f))
                .collect()
        };
        let before = keys_exempted();
        let (exempt, over_classes) = (closure(), keys_over_classes(closure));
        exempted += usize::from(keys_exempted() > before);
        assert_eq!(
            expanded(&exempt),
            expanded(&over_classes),
            "case {case}: {input:?}"
        );
        for (i, (c, x, values)) in instances.iter().enumerate() {
            for (d, y, others) in &instances[i + 1..] {
                let agree = values == others;
                if c != d && agree {
                    let one =
                        exempt.classes.representative(*x) == exempt.classes.representative(*y);
                    (equated, kept_apart) =
                        (equated + usize::from(one), kept_apart + usize::from(!one));
                }
            }
        }
    }
    assert_eq!(exempted, 300, "cases with the exemption taken");
    assert!(equated > 50 && kept_apart > 50, "{equated} {kept_apart}");
}

const EX: &str = "http://example.com/";

/// Parses `s p o` lines of prefixed names (`ex:`, `rdf:`, `rdfs:`, `owl:`); `_:x` are
/// blank nodes and `"…"^^<…>` literals (without spaces) are taken as they are.
/// An unlimited working budget, for the support-set evaluations' derivations.
fn scratch() -> std::sync::Arc<nrese_exec::Budget> {
    std::sync::Arc::new(nrese_exec::Budget::unlimited())
}

fn load(vocabulary: &mut LocalVocabulary, text: &str) -> Vec<Triple> {
    let term = |v: &mut LocalVocabulary, t: &str| -> u64 {
        if t.starts_with("_:") || t.starts_with('"') {
            return v.term(t);
        }
        let (prefix, local) = t.split_once(':').unwrap();
        let ns = match prefix {
            "ex" => EX,
            "rdf" => super::ir::RDF,
            "rdfs" => super::ir::RDFS,
            "owl" => super::ir::OWL,
            other => panic!("prefix {other}"),
        };
        v.iri(&format!("{ns}{local}"))
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            [
                term(vocabulary, parts[0]),
                term(vocabulary, parts[1]),
                term(vocabulary, parts[2]),
            ]
        })
        .collect()
}

/// `eq-ref`'s consequences for consistency without materialising `x sameAs x`: an
/// individual different from itself, and an AllDifferent list naming one individual
/// twice, are inconsistent.
#[test]
fn reflexive_equality_is_checked_without_materialising_it() {
    let (_, derived, violations) = closure("ex:x owl:differentFrom ex:x");
    assert_eq!(violations, vec!["eq-diff1".to_owned()]);
    assert!(derived.is_empty(), "no reflexive sameAs is materialised");
    for property in ["members", "distinctMembers"] {
        let (_, _, violations) = closure(&format!(
            "_:d rdf:type owl:AllDifferent
             _:d owl:{property} _:l1
             _:l1 rdf:first ex:a
             _:l1 rdf:rest _:l2
             _:l2 rdf:first ex:a
             _:l2 rdf:rest rdf:nil"
        ));
        assert!(
            violations.iter().any(|v| v.starts_with("eq-diff")),
            "{property}: {violations:?}"
        );
    }
    // Different individuals in an AllDifferent list are fine.
    let (_, _, violations) = closure(
        "_:d rdf:type owl:AllDifferent
         _:d owl:members _:l1
         _:l1 rdf:first ex:a
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:b
         _:l2 rdf:rest rdf:nil",
    );
    assert!(violations.is_empty(), "{violations:?}");
}

/// Lists of any length are reasoned with (the audit of 2 October: a cap of 100
/// members skipped long `owl:AllDifferent` lists and missed inconsistencies). The
/// pairwise axioms over long lists are one rule each, checked through the members'
/// index; the rest expand as before.
#[test]
fn long_lists_are_reasoned_with_not_skipped() {
    let n = 300;
    let list = |name: &str, members: &[String]| -> String {
        let mut lines = String::new();
        for (i, member) in members.iter().enumerate() {
            let next = match i + 1 == members.len() {
                true => "rdf:nil".to_owned(),
                false => format!("_:{name}{}", i + 1),
            };
            lines.push_str(&format!(
                "_:{name}{i} rdf:first {member}\n_:{name}{i} rdf:rest {next}\n"
            ));
        }
        lines
    };
    let people: Vec<String> = (0..n).map(|i| format!("ex:p{i}")).collect();
    for (property, rule) in [("members", "eq-diff2"), ("distinctMembers", "eq-diff3")] {
        let axiom = format!(
            "_:d rdf:type owl:AllDifferent\n_:d owl:{property} _:l0\n{}",
            list("l", &people)
        );
        let (_, _, violations) = closure(&axiom);
        assert!(violations.is_empty(), "{property}: {violations:?}");
        // The pair (both ways), and the member sequence equality makes, in which p250
        // stands twice.
        let (_, _, violations) = closure(&format!("{axiom}ex:p7 owl:sameAs ex:p250\n"));
        assert!(
            !violations.is_empty() && violations.iter().all(|v| v == rule),
            "{property}: {violations:?}"
        );
        // An individual listed twice is inconsistent by itself.
        let mut twice = people.clone();
        twice.push("ex:p3".to_owned());
        let axiom = format!(
            "_:d rdf:type owl:AllDifferent\n_:d owl:{property} _:l0\n{}",
            list("l", &twice)
        );
        let (_, _, violations) = closure(&axiom);
        assert!(
            violations.contains(&rule.to_owned()),
            "{property}: {violations:?}"
        );
    }
    let classes: Vec<String> = (0..n).map(|i| format!("ex:C{i}")).collect();
    let disjoint = format!(
        "_:d rdf:type owl:AllDisjointClasses\n_:d owl:members _:l0\n{}",
        list("l", &classes)
    );
    let (_, _, violations) = closure(&format!("{disjoint}ex:x rdf:type ex:C1\n"));
    assert!(violations.is_empty(), "{violations:?}");
    let (_, _, violations) = closure(&format!(
        "{disjoint}ex:x rdf:type ex:C1\nex:x rdf:type ex:C299\n"
    ));
    assert_eq!(violations, vec!["cax-adc".to_owned()]);
    let properties: Vec<String> = (0..n).map(|i| format!("ex:q{i}")).collect();
    let disjoint = format!(
        "_:d rdf:type owl:AllDisjointProperties\n_:d owl:members _:l0\n{}",
        list("l", &properties)
    );
    let (_, _, violations) = closure(&format!("{disjoint}ex:x ex:q5 ex:y\nex:x ex:q200 ex:y\n"));
    assert_eq!(violations, vec!["prp-adp".to_owned()]);
    // Linear axioms over long lists: an enumeration and a union.
    let (vocabulary, derived, _) = closure(&format!(
        "ex:E owl:oneOf _:l0\n{}ex:U owl:unionOf _:m0\n{}ex:x rdf:type ex:C123\n",
        list("l", &people),
        list("m", &classes)
    ));
    let mut vocabulary = vocabulary;
    let ty = vocabulary.iri(&format!("{}type", super::ir::RDF));
    let id = |v: &mut LocalVocabulary, local: &str| v.iri(&format!("{EX}{local}"));
    let (p299, e, x, u) = (
        id(&mut vocabulary, "p299"),
        id(&mut vocabulary, "E"),
        id(&mut vocabulary, "x"),
        id(&mut vocabulary, "U"),
    );
    assert!(derived.contains(&[p299, ty, e]), "cls-oo over 300 members");
    assert!(derived.contains(&[x, ty, u]), "cls-uni over 300 members");
}

/// The schema is closed before the instance data (batch), and that pre-closure derives
/// `ex:a rdf:type ex:C` from the enumeration alone, which the data also asserts: it
/// must not be reported as derived (`both` checks that, and batch = naive).
#[test]
fn schema_pre_closure_does_not_report_asserted_facts() {
    let (mut vocabulary, derived, _) = closure(
        "ex:C owl:equivalentClass _:e
         _:e owl:oneOf _:l1
         _:l1 rdf:first ex:a
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:b
         _:l2 rdf:rest rdf:nil
         ex:a rdf:type ex:C",
    );
    let mut fact = |s: &str, o: &str| {
        use super::ir::Vocabulary;
        [
            vocabulary.iri(&format!("{EX}{s}")),
            vocabulary.iri(&format!("{}type", super::ir::RDF)),
            vocabulary.iri(&format!("{EX}{o}")),
        ]
    };
    assert!(derived.contains(&fact("b", "C")));
    assert!(!derived.contains(&fact("a", "C")), "asserted");
}

/// The naive closure of `text`, after checking that the batch executor agrees.
fn closure(text: &str) -> (LocalVocabulary, HashSet<Triple>, Vec<String>) {
    let mut vocabulary = LocalVocabulary::default();
    let input = load(&mut vocabulary, text);
    let (derived, violations) = both(&mut vocabulary, &input);
    (
        vocabulary,
        derived,
        violations.into_iter().map(|v| v.rule).collect(),
    )
}

/// Runs both executors on `input` and asserts that they agree.
fn both(vocabulary: &mut LocalVocabulary, input: &[Triple]) -> (HashSet<Triple>, Vec<Violation>) {
    both_with(Ruleset::Owl2Rl, vocabulary, input)
}

/// [`both`] for any ruleset.
fn both_with(
    ruleset: Ruleset,
    vocabulary: &mut LocalVocabulary,
    input: &[Triple],
) -> (HashSet<Triple>, Vec<Violation>) {
    let rules = ruleset.rules(vocabulary).unwrap();
    let lists = ListVocabulary::new(vocabulary);
    let lists = ruleset.has_list_rules().then_some(&lists);
    let schema = Schema::owl(vocabulary);
    let naive = materialise(input, &rules, lists);
    let batch = batch::materialise(input, &rules, lists, &schema);
    // The grouped entry point (what the store uses) derives the same.
    let mut sorted: Vec<Triple> = input.to_vec();
    sorted.sort_unstable_by_key(|&[s, p, o]| (p, o, s));
    sorted.dedup();
    let mut groups: Vec<(u64, Vec<(u64, u64)>)> = Vec::new();
    for [s, p, o] in sorted {
        match groups.last_mut() {
            Some((last, pairs)) if *last == p => pairs.push((o, s)),
            _ => groups.push((p, vec![(o, s)])),
        }
    }
    let grouped = batch::materialise_grouped(groups, &rules, lists, &schema);
    let mut expected: Vec<Triple> = naive.derived.iter().copied().collect();
    expected.sort_unstable();
    if expected != batch.derived {
        let text = |t: &Triple| {
            let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
            format!("{s} {p} {o}")
        };
        let missing: Vec<String> = expected
            .iter()
            .filter(|t| batch.derived.binary_search(t).is_err())
            .take(8)
            .map(text)
            .collect();
        let extra: Vec<String> = batch
            .derived
            .iter()
            .filter(|t| !naive.derived.contains(*t))
            .take(8)
            .map(text)
            .collect();
        let input: Vec<String> = input.iter().map(text).collect();
        panic!("batch differs: missing {missing:#?}, extra {extra:#?}, input {input:#?}");
    }
    let mut violations = naive.violations;
    violations.sort_by(|a, b| (&a.rule, &a.bindings).cmp(&(&b.rule, &b.bindings)));
    assert_eq!(violations, batch.violations.to_vec(), "violations differ");
    // Derived facts never include asserted ones (the schema pre-closure must filter).
    let asserted: HashSet<Triple> = input.iter().copied().collect();
    assert!(
        batch.derived.iter().all(|t| !asserted.contains(t)),
        "asserted fact reported as derived"
    );
    assert_eq!(grouped.derived, batch.derived, "grouped input");
    // The relations kept without their object order are never looked up by object.
    assert_eq!(batch.counters.lookups_without_order, 0);
    assert_eq!(grouped.counters.lookups_without_order, 0);
    assert_eq!(grouped.violations, batch.violations, "grouped input");
    assert!(batch.violations.complete(), "an unlimited list is complete");
    (naive.derived, violations)
}

fn has(vocabulary: &mut LocalVocabulary, derived: &HashSet<Triple>, fact: &str) -> bool {
    let triple = load(vocabulary, fact)[0];
    derived.contains(&triple)
}

/// Every profile parses, adds only OWL 2 RL rules that exist, and derives what its
/// definition says and not what the next profile adds.
#[test]
fn profiles_derive_what_they_define() {
    use super::rulesets::ALL;
    let mut vocabulary = LocalVocabulary::default();
    let owl: Vec<String> = Ruleset::Owl2Rl
        .rules(&mut vocabulary)
        .unwrap()
        .into_iter()
        .map(|rule| rule.name)
        .collect();
    for ruleset in ALL {
        let rules = ruleset.rules(&mut vocabulary).unwrap();
        assert!(!rules.is_empty(), "{}", ruleset.name());
        for name in ruleset.owl_rules().unwrap_or_default() {
            assert!(
                owl.contains(&name.to_string()),
                "{name} in {}",
                ruleset.name()
            );
        }
        assert_eq!(Ruleset::from_name(ruleset.name()), Some(ruleset));
    }
    assert_eq!(
        Ruleset::RdfsFull
            .axiom_triples(&mut vocabulary)
            .unwrap()
            .len(),
        50
    );
    // OWL 2 Profiles §4.3: dt-type1 declares 32 datatypes, prp-ap declares nine
    // annotation properties, and cls-thing and cls-nothing1 declare two classes.
    assert_eq!(
        Ruleset::Owl2Rl
            .axiom_triples(&mut vocabulary)
            .unwrap()
            .len(),
        32 + 9 + 2
    );

    let data = "ex:Cat rdfs:subClassOf ex:Animal
         ex:tom rdf:type ex:Cat
         ex:owns rdfs:domain ex:Person
         ex:alice ex:owns ex:tom
         ex:ancestor rdf:type owl:TransitiveProperty
         ex:a ex:ancestor ex:b
         ex:b ex:ancestor ex:c
         ex:tom owl:sameAs ex:thomas
         ex:HasPet owl:someValuesFrom owl:Thing
         ex:HasPet owl:onProperty ex:owns
         ex:Owner owl:hasValue ex:tom
         ex:Owner owl:onProperty ex:owns
         ex:Cat owl:disjointWith ex:Person
         ex:tom rdf:type ex:Person";
    let run = |ruleset: Ruleset| {
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, data);
        let (derived, violations) = both_with(ruleset, &mut vocabulary, &input);
        let has = |fact: &str| {
            let triple = load(&mut vocabulary.clone(), fact)[0];
            derived.contains(&triple)
        };
        let facts = [
            "ex:tom rdf:type ex:Animal",
            "ex:alice rdf:type ex:Person",
            "ex:owns rdf:type rdf:Property",
            "ex:tom rdf:type rdfs:Resource",
            "ex:a ex:ancestor ex:c",
            "ex:thomas rdf:type ex:Cat",
            "ex:alice rdf:type ex:HasPet",
            "ex:alice rdf:type ex:Owner",
        ]
        .map(has);
        (facts, !violations.is_empty())
    };
    // subclass, domain, rdfD2, rdfs4a, transitivity, sameAs, someValuesFrom Thing,
    // hasValue; and whether the disjointness is a violation.
    let t = true;
    let f = false;
    assert_eq!(run(Ruleset::Rdfs), ([t, t, f, f, f, f, f, f], f));
    assert_eq!(run(Ruleset::RdfsFull), ([t, t, t, t, f, f, f, f], f));
    assert_eq!(run(Ruleset::RdfsPlus), ([t, t, f, f, t, t, f, f], f));
    assert_eq!(run(Ruleset::OwlHorst), ([t, t, f, f, t, t, t, t], f));
    assert_eq!(run(Ruleset::Owl2Ql), ([t, t, f, f, f, f, t, f], f));
    assert_eq!(run(Ruleset::Owl2Rl), ([t, t, f, f, t, t, t, t], t));
}

/// OWL 2 QL has reflexive properties (RL hasn't): every term used as an individual is
/// related to itself, and nothing else is. OWL2Bench QL's q01 missed these pairs
/// (office batch B, 5 October 2026).
#[test]
fn a_reflexive_property_relates_every_individual_to_itself_under_ql() {
    let data = "ex:knows rdf:type owl:ReflexiveProperty
         ex:C rdf:type owl:Class
         ex:a rdf:type ex:C
         ex:q rdf:type owl:ObjectProperty
         ex:b ex:q ex:c
         ex:d rdf:type owl:DatatypeProperty
         ex:e ex:d \"v\"^^<http://www.w3.org/2001/XMLSchema#string>
         ex:f rdf:type owl:NamedIndividual";
    let run = |ruleset: Ruleset| {
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, data);
        let (derived, _) = both_with(ruleset, &mut vocabulary, &input);
        let knows = vocabulary.iri(&format!("{EX}knows"));
        let mut selves: Vec<String> = derived
            .iter()
            .filter(|t| t[1] == knows)
            .map(|t| {
                assert_eq!(t[0], t[2], "only pairs of a term with itself");
                vocabulary.text(t[0]).to_owned()
            })
            .collect();
        selves.sort();
        selves
    };
    let expected: Vec<String> = ["a", "b", "c", "e", "f"]
        .iter()
        .map(|local| format!("<{EX}{local}>"))
        .collect();
    assert_eq!(run(Ruleset::Owl2Ql), expected);
    assert!(run(Ruleset::Owl2Rl).is_empty());
}

/// Random small ontologies: the batch executor equals the naive one under every
/// profile.
/// By default, this test replays fixed derivations in every profile. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it draws 60 per profile.
#[test]
fn every_profile_batch_equals_naive() {
    let mut next = rng(0x5851_F42D_4C95_7F2D);
    let cases = test_cases(20, 60);
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    for ruleset in super::rulesets::ALL {
        let mut derived = 0;
        let planned = if pinned {
            ONTOLOGY_WITNESSES.len() as u64
        } else {
            cases
        };
        let covered = |derived: usize| derived as u64 > planned.saturating_mul(2);
        for case in 0.. {
            if (pinned && case == cases) || (!pinned && !draws_on(case, cases, covered(derived))) {
                break;
            }
            let lines = families.input(
                &mut next,
                pinned && ONTOLOGY_WITNESSES.contains(&(case as usize)),
            );
            if pinned && !ONTOLOGY_WITNESSES.contains(&(case as usize)) {
                continue;
            }
            let mut vocabulary = LocalVocabulary::default();
            let input = load(&mut vocabulary, &lines.join("\n"));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                both_with(ruleset, &mut vocabulary, &input)
            }));
            let Ok((d, _)) = result else {
                panic!("{} case {case}:\n{}", ruleset.name(), lines.join("\n"));
            };
            derived += d.len();
        }
        // The cases must derive something (a fair share: 60 small ontologies give
        // 200 or more under the fixed seed, down to about 150 under others).
        assert!(covered(derived), "{}: {derived}", ruleset.name());
    }
    if pinned {
        families.assert_complete();
    }
}

#[test]
fn owl2_rl_parses_and_every_rule_is_safe() {
    let mut vocabulary = LocalVocabulary::default();
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    // Tables 4 (6 rules), 5 (16), 6 (13), 7 (4) and 9 (18); list rules come from `lists`.
    // Plus the reflexive eq-diff1 (x differentFrom x), eq-ref's consistency part, and the
    // empty-owl:Thing check beyond the tables (cls-thing-empty).
    assert_eq!(rules.len(), 59);
    assert!(rules.iter().any(|r| r.name == "cls-maxqc4"));
    Ruleset::Rdfs.rules(&mut vocabulary).unwrap();
}

#[test]
fn hierarchies_domains_and_property_axioms() {
    let (mut v, d, violations) = closure(
        "ex:Cat rdfs:subClassOf ex:Mammal
         ex:Mammal rdfs:subClassOf ex:Animal
         ex:tom rdf:type ex:Cat
         ex:owns rdfs:domain ex:Person
         ex:alice ex:owns ex:tom
         ex:ancestor rdf:type owl:TransitiveProperty
         ex:a ex:ancestor ex:b
         ex:b ex:ancestor ex:c
         ex:knows rdf:type owl:SymmetricProperty
         ex:a ex:knows ex:b
         ex:hasPet owl:inverseOf ex:petOf
         ex:alice ex:hasPet ex:tom
         ex:rex ex:petOf ex:carl
         ex:owns rdfs:range ex:Possession
         ex:Kitty owl:equivalentClass ex:Cat
         ex:felix rdf:type ex:Kitty
         ex:likes owl:equivalentProperty ex:fondOf
         ex:a ex:likes ex:d
         ex:c ex:fondOf ex:e
         ex:p1 rdfs:subPropertyOf ex:p2
         ex:p2 rdfs:subPropertyOf ex:p3
         ex:a ex:p1 ex:b",
    );
    let missing: Vec<&str> = [
        "ex:tom rdf:type ex:Mammal",
        "ex:tom rdf:type ex:Animal",
        "ex:Cat rdfs:subClassOf ex:Animal",
        "ex:alice rdf:type ex:Person",
        "ex:tom rdf:type ex:Possession",
        "ex:a ex:ancestor ex:c",
        "ex:b ex:knows ex:a",
        "ex:tom ex:petOf ex:alice",
        "ex:carl ex:hasPet ex:rex",
        "ex:felix rdf:type ex:Cat",
        "ex:tom rdf:type ex:Kitty",
        "ex:a ex:fondOf ex:d",
        "ex:c ex:likes ex:e",
        "ex:p1 rdfs:subPropertyOf ex:p3",
        "ex:a ex:p3 ex:b",
    ]
    .into_iter()
    .filter(|fact| !has(&mut v, &d, fact))
    .collect();
    assert!(missing.is_empty(), "missing {missing:?}");
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn list_axioms_chains_intersections_unions_keys() {
    let (mut v, d, _) = closure(
        "ex:uncle owl:propertyChainAxiom _:l1
         _:l1 rdf:first ex:parent
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:brother
         _:l2 rdf:rest rdf:nil
         ex:x ex:parent ex:y
         ex:y ex:brother ex:z
         ex:greatUncle owl:propertyChainAxiom _:g1
         _:g1 rdf:first ex:parent
         _:g1 rdf:rest _:g2
         _:g2 rdf:first ex:parent
         _:g2 rdf:rest _:g3
         _:g3 rdf:first ex:brother
         _:g3 rdf:rest rdf:nil
         ex:w ex:parent ex:x
         ex:Mother owl:intersectionOf _:i1
         _:i1 rdf:first ex:Woman
         _:i1 rdf:rest _:i2
         _:i2 rdf:first ex:Parent
         _:i2 rdf:rest rdf:nil
         ex:ann rdf:type ex:Woman
         ex:ann rdf:type ex:Parent
         ex:Pet owl:unionOf _:u1
         _:u1 rdf:first ex:Cat
         _:u1 rdf:rest _:u2
         _:u2 rdf:first ex:Dog
         _:u2 rdf:rest rdf:nil
         ex:rex rdf:type ex:Dog
         ex:Person owl:hasKey _:k1
         _:k1 rdf:first ex:ssn
         _:k1 rdf:rest rdf:nil
         ex:p1 rdf:type ex:Person
         ex:p2 rdf:type ex:Person
         ex:p1 ex:ssn ex:n42
         ex:p2 ex:ssn ex:n42",
    );
    let missing: Vec<&str> = [
        "ex:x ex:uncle ex:z",
        "ex:w ex:greatUncle ex:z",
        "ex:ann rdf:type ex:Mother",
        "ex:Mother rdfs:subClassOf ex:Woman",
        "ex:rex rdf:type ex:Pet",
        "ex:Dog rdfs:subClassOf ex:Pet",
        "ex:p1 owl:sameAs ex:p2",
    ]
    .into_iter()
    .filter(|fact| !has(&mut v, &d, fact))
    .collect();
    assert!(missing.is_empty(), "missing {missing:?}");
}

#[test]
fn equality_and_consistency() {
    let (mut v, d, violations) = closure(
        "ex:hasMother rdf:type owl:FunctionalProperty
         ex:bob ex:hasMother ex:m1
         ex:bob ex:hasMother ex:m2
         ex:m1 ex:name ex:n
         ex:ssn rdf:type owl:InverseFunctionalProperty
         ex:p ex:ssn ex:n42
         ex:q ex:ssn ex:n42
         ex:a owl:sameAs ex:b
         ex:b owl:sameAs ex:c
         ex:Cat owl:disjointWith ex:Dog
         ex:odd rdf:type ex:Cat
         ex:odd rdf:type ex:Dog",
    );
    let missing: Vec<&str> = [
        "ex:m1 owl:sameAs ex:m2",
        "ex:m2 ex:name ex:n",
        "ex:p owl:sameAs ex:q",
        "ex:c owl:sameAs ex:a",
    ]
    .into_iter()
    .filter(|fact| !has(&mut v, &d, fact))
    .collect();
    assert!(missing.is_empty(), "missing {missing:?}");
    assert_eq!(violations, vec!["cax-dw".to_owned()]);
}

/// Each consistency rule on its own (the v1 reasoner's scenarios): the violation names
/// it, also where the facts it needs are inferred.
#[test]
fn consistency_rules_name_their_violation() {
    let cases = [
        (
            "cax-dw",
            "ex:Child rdfs:subClassOf ex:Parent
             ex:Parent owl:disjointWith ex:Other
             ex:p rdfs:domain ex:Other
             ex:alice ex:p ex:spec
             ex:alice rdf:type ex:Child",
        ),
        (
            "cls-nothing2",
            "ex:Impossible rdfs:subClassOf owl:Nothing
             ex:alice rdf:type ex:Impossible",
        ),
        (
            "eq-diff1",
            "ex:alice owl:sameAs ex:alicia
             ex:alicia owl:sameAs ex:ally
             ex:alice owl:differentFrom ex:ally",
        ),
        (
            "prp-irp",
            "ex:p rdf:type owl:IrreflexiveProperty
             ex:alice ex:p ex:alice",
        ),
        (
            "prp-asyp",
            "ex:p rdf:type owl:AsymmetricProperty
             ex:alice ex:p ex:bob
             ex:bob ex:p ex:alice",
        ),
        (
            "prp-pdw",
            "ex:p1 rdfs:subPropertyOf ex:p
             ex:q1 rdfs:subPropertyOf ex:q
             ex:p owl:propertyDisjointWith ex:q
             ex:alice ex:p1 ex:bob
             ex:alice ex:q1 ex:bob",
        ),
    ];
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|&(rule, data)| {
            let (_, _, mut violations) = closure(data);
            violations.sort();
            violations.dedup();
            (violations != [rule]).then(|| format!("{rule}: {violations:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn malformed_lists_are_diagnosed_not_truncated() {
    let mut vocabulary = LocalVocabulary::default();
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let input = load(
        &mut vocabulary,
        "ex:C owl:intersectionOf _:a
         _:a rdf:first ex:A
         _:a rdf:rest _:b
         _:b rdf:first ex:B
         ex:D owl:unionOf _:c
         _:c rdf:first ex:A
         _:c rdf:rest _:c",
    );
    let result = materialise(&input, &rules, Some(&lists));
    let problems: Vec<(&str, &str)> = result
        .diagnostics
        .iter()
        .map(|d| (d.rules, d.problem.kind()))
        .collect();
    assert_eq!(
        problems,
        [("cls-int", "malformed-list"), ("cls-uni", "cyclic-list")]
    );
    let b = vocabulary.term("_:b");
    assert_eq!(result.diagnostics[0].problem.node(), Some(b));
    assert!(
        result
            .derived
            .iter()
            .all(|t| t[1] != vocabulary.iri(&format!("{}subClassOf", super::ir::RDFS)))
    );
    let batch = batch::materialise(&input, &rules, Some(&lists), &Schema::owl(&mut vocabulary));
    assert_eq!(batch.diagnostics, result.diagnostics);
}

/// A stopped update ends at its next check with `Interrupted`, wherever the stop comes:
/// between rounds, in a job morsel, in proofs, rederivation or the consistency phase.
#[test]
fn stopped_updates_are_interrupted() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::delta::{Interrupted, MemoryBase, Rules, update, update_until};
    let mut vocabulary = LocalVocabulary::default();
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: Some(&lists),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let mut text: Vec<String> = (0..30)
        .map(|i| format!("ex:C{i} rdfs:subClassOf ex:C{}", i + 1))
        .collect();
    text.extend((0..300).map(|j| format!("ex:x{j} rdf:type ex:D")));
    text.push("ex:C0 owl:disjointWith ex:E".to_owned());
    let mut asserted = load(
        &mut vocabulary,
        &text.join(
            "
",
        ),
    );
    asserted.sort_unstable();
    let inferred = batch::materialise(&asserted, &rules, Some(&lists), &schema).derived;
    let added = load(&mut vocabulary, "ex:D rdfs:subClassOf ex:C0");
    asserted.extend(&added);
    asserted.sort_unstable();
    let base = MemoryBase::new(&asserted, &inferred);
    let full = update(&base, &added, &[], compiled, None);
    assert!(full.insert.len() > 300 * 30, "{}", full.insert.len());

    let polls = AtomicUsize::new(0);
    let counting = || {
        polls.fetch_add(1, Ordering::Relaxed);
        false
    };
    let counted = update_until(&base, &added, &[], compiled, None, &counting).expect("runs");
    assert_eq!(counted.insert, full.insert);
    let n = polls.load(Ordering::Relaxed);
    assert!(n > 10, "{n} polls");
    for k in [0, 1, n / 2, n - 1] {
        let seen = AtomicUsize::new(0);
        let stop = || seen.fetch_add(1, Ordering::Relaxed) >= k;
        let result = update_until(&base, &added, &[], compiled, None, &stop);
        assert_eq!(
            result.err(),
            Some(Interrupted::default()),
            "stop at poll {k} of {n}"
        );
    }
}

/// DC-07: the process limit's stop holds for the rest of the
/// materialisation. One reading over the limit, or unread, then readings under it, at any
/// poll: the run ends with that cause, or (past the last poll) has the join's fact; never a
/// result without the fact a skipped morsel would have made. Every poll is checked for the
/// fact before any stop's cause, so a missing fact is what fails first.
#[test]
fn a_memory_stop_holds_for_the_rest_of_the_materialisation() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::eval::{NEVER, OperationStop};
    use super::ir::parse_rules;
    use nrese_exec::memory::MemoryStopCause;
    let mut vocabulary = LocalVocabulary::default();
    let input = load(&mut vocabulary, "ex:a rdfs:p ex:b\nex:b rdfs:r ex:c");
    let rules = parse_rules(
        "join: (?s rdfs:p ?o), (?o rdfs:r ?z) -> (?s rdfs:q ?z)",
        &mut vocabulary,
    )
    .unwrap();
    let schema = Schema::owl(&mut vocabulary);
    let fact = load(&mut vocabulary, "ex:a rdfs:q ex:c")[0];
    let polls = AtomicUsize::new(0);
    let counting = || {
        polls.fetch_add(1, Ordering::Relaxed);
        None
    };
    let whole = batch::materialise_owned_with(
        input.clone(),
        &rules,
        None,
        &schema,
        &OperationStop::with_poll(NEVER, &counting),
    )
    .expect("runs");
    assert!(whole.derived.contains(&fact));
    let n = polls.load(Ordering::Relaxed);
    assert!(n > 2, "{n} polls");
    let mut causes = Vec::new();
    for cause in [MemoryStopCause::OverLimit, MemoryStopCause::Unread] {
        for k in 0..=n {
            let seen = AtomicUsize::new(0);
            let once = || (seen.fetch_add(1, Ordering::Relaxed) == k).then_some(cause);
            let stop = OperationStop::with_poll(NEVER, &once);
            match batch::materialise_owned_with(input.clone(), &rules, None, &schema, &stop) {
                Ok(closure) => assert!(
                    closure.derived.contains(&fact),
                    "{cause:?} at poll {k} of {n}: finished without the join's fact"
                ),
                Err(stopped) => causes.push((cause, k, stopped.memory)),
            }
        }
    }
    for (cause, k, named) in causes {
        assert_eq!(named, Some(cause), "poll {k} of {n}");
    }
}

/// P2-C4: the consistency check polls its operation's stop, between morsels and within a
/// driver's firings (a rule over independent atoms fires n³ times on n facts each), and a
/// stop it sees ends the run: whichever poll it fires at, the run either stops or lists
/// every violation, complete; never a shorter list taken for the whole.
#[test]
fn the_consistency_check_polls_the_stop_and_never_reports_a_stopped_list() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::ir::parse_rules;
    let mut vocabulary = LocalVocabulary::default();
    let check = parse_rules(
        "check: (?a rdfs:p ?x), (?b rdfs:q ?y), (?c rdfs:r ?z) -> false",
        &mut vocabulary,
    )
    .unwrap();
    let schema = Schema::owl(&mut vocabulary);
    // n facts on each of p, q and r: n³ firings, all from one morsel of n drivers.
    let mut input_of = |n: usize| {
        let mut text = String::new();
        for p in ["p", "q", "r"] {
            for i in 0..n {
                text.push_str(&format!("ex:{p}s{i} rdfs:{p} ex:{p}o{i}\n"));
            }
        }
        load(&mut vocabulary, &text)
    };
    let (small, large) = (input_of(20), input_of(40));
    let polls_of = |input: &[Triple]| {
        let polls = AtomicUsize::new(0);
        let counting = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let closure =
            batch::materialise_owned_until(input.to_vec(), &check, None, &schema, &counting)
                .expect("never stopped");
        (closure, polls.load(Ordering::Relaxed))
    };
    let (whole, polls) = polls_of(&small);
    assert_eq!(whole.violations.at_least(), 20 * 20 * 20);
    assert!(whole.violations.complete());
    // Within the walk, a poll per 4,096 firings: 8,000 firings poll once there, 64,000
    // fifteen times; everything else the run polls is the same for both inputs (one
    // morsel, no rule that derives).
    let (_, polls_large) = polls_of(&large);
    assert!(
        polls_large >= polls + (64_000 / 4_096 - 8_000 / 4_096),
        "{polls} polls at 8,000 firings, {polls_large} at 64,000"
    );
    let input = small;
    for k in 0..=polls {
        let seen = AtomicUsize::new(0);
        let from_k = || seen.fetch_add(1, Ordering::Relaxed) >= k;
        if let Ok(closure) =
            batch::materialise_owned_until(input.clone(), &check, None, &schema, &from_k)
        {
            assert!(
                closure.violations.complete() && closure.violations == whole.violations,
                "stopped at poll {k} of {polls}: a list of {} taken for the whole",
                closure.violations.at_least()
            );
        }
    }
}

/// Once the list has refused, no further consistency job runs. An
/// empty-body rule (its schema atom grounded) that violates under a budget of 0 refuses
/// before the jobs; a three-atom rule queued before it, whose guard never holds, would
/// still walk its drivers, two morsels (one stop poll each) of 5,000 drivers, without
/// ever firing. Its polls are the measure: with the check after the refusal there are
/// none, so the run polls as often as one without that rule.
#[test]
fn no_consistency_job_runs_after_the_list_refused() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::ir::parse_rules;
    let mut vocabulary = LocalVocabulary::default();
    // The rules' parser knows rdf:, rdfs:, owl: and xsd: only: the constants are owl: names.
    let mut text =
        String::from("owl:A rdfs:subClassOf owl:B\nex:q0 rdfs:q ex:y\nex:r0 rdfs:r ex:z\n");
    for i in 0..5_000 {
        text.push_str(&format!("ex:p{i} rdfs:p owl:same\n"));
    }
    let input = load(&mut vocabulary, &text);
    let walk = "walk: (?a rdfs:p ?x), (?b rdfs:q ?y), (?c rdfs:r ?z), ?x != owl:same -> false\n";
    let empty = "empty: (owl:A rdfs:subClassOf owl:B) -> false\n";
    let with_walk = parse_rules(&format!("{walk}{empty}"), &mut vocabulary).unwrap();
    let without = parse_rules(empty, &mut vocabulary).unwrap();
    let schema = Schema::owl(&mut vocabulary);
    let mut sorted = input.clone();
    sorted.sort_unstable_by_key(|&[s, p, o]| (p, o, s));
    sorted.dedup();
    let mut groups: Vec<(u64, Vec<(u64, u64)>)> = Vec::new();
    for [s, p, o] in sorted {
        match groups.last_mut() {
            Some((last, pairs)) if *last == p => pairs.push((o, s)),
            _ => groups.push((p, vec![(o, s)])),
        }
    }
    let polls_of = |rules: &[super::ir::Rule]| {
        let polls = AtomicUsize::new(0);
        let counting = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let memory = Arc::new(nrese_exec::Budget::new(0));
        let closure = batch::materialise_grouped_within(
            groups.clone(),
            rules,
            None,
            &schema,
            &counting,
            &memory,
        )
        .expect("never stopped");
        assert!(!closure.violations.complete() && !closure.violations.consistent());
        polls.load(Ordering::Relaxed)
    };
    assert_eq!(
        polls_of(&with_walk),
        polls_of(&without),
        "the refused list's check went on to walk a job"
    );
}

/// DC-07 S2: an operation's stop keeps the memory's cause of the moment it fired, whatever
/// the limit reads since; one its caller fired has none.
#[test]
fn an_operation_keeps_the_cause_that_stopped_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::eval::{NEVER, OperationStop};
    use nrese_exec::memory::MemoryStopCause;
    let readings = [
        Some(MemoryStopCause::Unread),
        None,
        Some(MemoryStopCause::OverLimit),
    ];
    let at = AtomicUsize::new(0);
    let poll = || readings[at.fetch_add(1, Ordering::Relaxed).min(2)];
    let stop = OperationStop::with_poll(NEVER, &poll);
    assert!(stop.fired(), "unread: stopped");
    assert!(
        stop.fired(),
        "and stays stopped when the next reading is under"
    );
    assert!(stop.fired());
    assert_eq!(stop.interrupted().memory, Some(MemoryStopCause::Unread));
    let cancelled = || true;
    let stop = OperationStop::with_poll(&cancelled, &poll);
    assert!(stop.fired());
    assert_eq!(stop.interrupted().memory, None, "its caller stopped it");
}

/// A commit reports the list axioms it made uninstantiable, and only those: a broken
/// list already in the state isn't reported again.
#[test]
fn commits_report_the_list_problems_they_introduce() {
    use super::delta::{MemoryBase, Rules, program, update};
    use super::lists::ListProblem;
    let mut vocabulary = LocalVocabulary::default();
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: Some(&lists),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let mut asserted = load(
        &mut vocabulary,
        "ex:D owl:unionOf ex:c
         ex:c rdf:first ex:A
         ex:c rdf:rest ex:c
         ex:x ex:p ex:y",
    );
    asserted.sort_unstable();
    let inferred = batch::materialise(&asserted, &rules, Some(&lists), &schema).derived;
    let old = program(&MemoryBase::new(&asserted, &inferred), compiled);
    assert_eq!(old.list_diagnostics.len(), 1, "the cyclic list");
    let ex_a = vocabulary.iri(&format!("{EX}a"));

    let mut commit = |asserted: &mut Vec<Triple>, text: &str, cache| {
        let added = load(&mut vocabulary, text);
        asserted.extend(&added);
        asserted.sort_unstable();
        let base = MemoryBase::new(asserted, &inferred);
        update(&base, &added, &[], compiled, Some(cache))
    };
    let broken = commit(
        &mut asserted,
        "ex:C owl:intersectionOf ex:a
         ex:a rdf:first ex:A",
        &old,
    );
    assert_eq!(
        broken
            .diagnostics
            .iter()
            .map(|d| (d.rules, d.problem))
            .collect::<Vec<_>>(),
        [("cls-int", ListProblem::Malformed { node: ex_a })]
    );
    let after = broken.program.expect("list facts changed the program");
    assert_eq!(after.list_diagnostics.len(), 2);
    let unrelated = commit(&mut asserted, "ex:y ex:p ex:z", &after);
    assert!(
        unrelated.diagnostics.is_empty(),
        "{:?}",
        unrelated.diagnostics
    );
}

#[test]
fn equality_gives_lists_several_member_sequences() {
    // eq-rep-o copies `_:a rdf:first ex:Woman` to `ex:Female`; both paths are lists.
    let (mut v, d, violations) = closure(
        "ex:Woman owl:sameAs ex:Female
         ex:Mother owl:intersectionOf _:a
         _:a rdf:first ex:Woman
         _:a rdf:rest _:b
         _:b rdf:first ex:Parent
         _:b rdf:rest rdf:nil
         _:d rdf:type owl:AllDifferent
         _:d owl:distinctMembers _:l
         _:l rdf:first ex:ann
         _:l rdf:rest _:m
         _:m rdf:first ex:bob
         _:m rdf:rest rdf:nil
         ex:bob owl:sameAs ex:robert",
    );
    assert!(has(&mut v, &d, "ex:Mother rdfs:subClassOf ex:Female"));
    assert!(has(&mut v, &d, "ex:Mother rdfs:subClassOf ex:Woman"));
    assert!(violations.is_empty(), "{violations:?}");
}

/// Whether a random test replays its pinned witnesses: only with no tier, no seed
/// (`NRESE_FUZZ_SEED`) and no count (`NRESE_FUZZ_CASES`). Any of them gives the full draw.
pub(super) fn pinned_cases() -> bool {
    !nightly()
        && std::env::var_os("NRESE_FUZZ_CASES").is_none()
        && std::env::var_os("NRESE_FUZZ_SEED").is_none()
}

/// A random test's count: `default` for its pinned witnesses, else the full one. A seeded
/// run is the full draw from that seed; `NRESE_FUZZ_CASES` changes nothing here.
pub(super) fn test_cases(default: u64, full: u64) -> u64 {
    if pinned_cases() { default } else { full }
}

/// [`test_cases`], with `NRESE_FUZZ_CASES` setting the count: only for the three tests
/// that read it before the check tiers.
fn fuzz_cases(default: u64, full: u64) -> u64 {
    std::env::var("NRESE_FUZZ_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| test_cases(default, full))
}

// Case 0 gave the profile, hidden-class and representative reds; case 17 gave the listing
// red. They are positions within each ruleset's share of the stream: the default form
// draws 20 cases per ruleset, so only the first ruleset's are the full form's same cases.
const ONTOLOGY_WITNESSES: [usize; 14] = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 16, 17, 19];

/// Whether a random test that has drawn `drawn` cases draws another: every one of the
/// `cases` it plans, then more (up to ten times as many) while it lacks the coverage its last
/// assertion asks for, so that its coverage never depends on the seed's luck (seed 66810 of
/// the SPARQL differential tests, 12 October 2026; the NI fuzz test's fix, `a901e34`).
fn draws_on(drawn: u64, cases: u64, covered: bool) -> bool {
    drawn < cases || (!covered && drawn < cases * 10)
}

#[derive(Default)]
struct OntologyFamilies(std::collections::BTreeMap<&'static str, (usize, u16)>);

impl OntologyFamilies {
    fn input(&mut self, next: &mut dyn FnMut(usize) -> usize, witness: bool) -> Vec<String> {
        if !witness {
            return random_ontology(next);
        }
        ontology_with(next, |name, size, choice| {
            self.0.entry(name).or_insert((size, 0)).1 |= 1 << choice;
        })
    }

    fn extend(&mut self, other: Self) {
        for (name, (size, observed)) in other.0 {
            self.0.entry(name).or_insert((size, 0)).1 |= observed;
        }
    }

    fn assert_complete(&self) {
        assert_eq!(self.0.len(), 8, "generator families: {:?}", self.0.keys());
        for (&name, &(size, observed)) in &self.0 {
            assert_eq!(
                observed.count_ones() as usize,
                size,
                "missing {name} witness: {observed:b}"
            );
        }
    }
}

/// Unnamed union classes (W7): on random ontologies whose domains and ranges are
/// anonymous unions, some also used where memberships are consumed, the closure with
/// the hidden classes' memberships left out is the full closure without them, under
/// every ruleset; classes that are consumed are never hidden.
/// By default, this test replays fixed hidden-class witnesses in each profile. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it draws 60 per ruleset.
#[test]
fn hidden_unnamed_classes_leave_the_rest_of_the_closure() {
    use super::unnamed::{UnnamedVocabulary, hidden_classes_in};
    let mut next = rng(0x000D_DBA1_1C1A_55E5);
    let (mut hidden_total, mut dropped_total) = (0, 0);
    let cases = test_cases(20, 60) as usize;
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    let planned = if pinned {
        ONTOLOGY_WITNESSES.len()
    } else {
        cases
    };
    let floor = planned.saturating_mul(5);
    let covered =
        |hidden_total: usize, dropped_total: usize| hidden_total > floor && dropped_total > floor;
    // Rounds over the rulesets until their cases cover enough, at most ten: coverage
    // never depends on the seed.
    for round in 0.. {
        if (pinned && round > 0) || !draws_on(round, 1, covered(hidden_total, dropped_total)) {
            break;
        }
        for ruleset in super::rulesets::ALL {
            for case in 0..cases {
                let mut lines =
                    families.input(&mut next, pinned && ONTOLOGY_WITNESSES.contains(&case));
                for u in 0..1 + next(4) {
                    let head = format!("_:u{u}l0");
                    lines.push(format!("_:u{u} owl:unionOf {head}"));
                    for m in 0..2 {
                        lines.push(format!("_:u{u}l{m} rdf:first ex:C{}", next(5)));
                        let rest = if m == 1 {
                            "rdf:nil".to_owned()
                        } else {
                            format!("_:u{u}l{}", m + 1)
                        };
                        lines.push(format!("_:u{u}l{m} rdf:rest {rest}"));
                    }
                    if next(2) == 0 {
                        lines.push(format!("_:u{u} rdf:type owl:Class"));
                    }
                    let axiom = ["rdfs:domain", "rdfs:range"][next(2)];
                    lines.push(format!("ex:p{} {axiom} _:u{u}", next(4)));
                    // Now and then a use that consumes the memberships.
                    match next(6) {
                        0 => lines.push(format!("_:u{u} rdfs:subClassOf ex:C{}", next(5))),
                        1 => lines.push(format!("ex:C{} owl:disjointWith _:u{u}", next(5))),
                        _ => {}
                    }
                }
                for _ in 0..next(8) {
                    lines.push(format!("ex:i{} ex:p{} ex:i{}", next(6), next(4), next(6)));
                }
                if pinned && !ONTOLOGY_WITNESSES.contains(&case) {
                    continue;
                }
                let mut vocabulary = LocalVocabulary::default();
                let input = load(
                    &mut vocabulary,
                    &lines.join(
                        "
",
                    ),
                );
                let unnamed = UnnamedVocabulary::new(&mut vocabulary);
                let names = vocabulary.clone();
                let rules = ruleset.rules(&mut vocabulary).unwrap();
                let things = super::unnamed::members_are_things(&ruleset.into()).unwrap();
                let hidden = hidden_classes_in(
                    &input,
                    &unnamed,
                    &|id| names.text(id).starts_with("_:"),
                    things,
                );
                let lists = ListVocabulary::new(&mut vocabulary);
                let lists = ruleset.has_list_rules().then_some(&lists);
                let schema = Schema::owl(&mut vocabulary);
                let full = batch::materialise(&input, &rules, lists, &schema);
                let rdf_type = vocabulary.iri(&format!("{}type", super::ir::RDF));
                let expected: HashSet<Triple> = full
                    .derived
                    .iter()
                    .copied()
                    .filter(|t| !(t[1] == rdf_type && hidden.contains_key(&t[2])))
                    .collect();
                let dropped = full.derived.len() - expected.len();
                let schema = Schema::owl(&mut vocabulary).hiding(hidden.clone());
                let lean = batch::materialise(&input, &rules, lists, &schema);
                let got: HashSet<Triple> = lean.derived.iter().copied().collect();
                if got != expected {
                    let text = |t: &Triple| {
                        let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
                        format!("{s} {p} {o}")
                    };
                    let missing: Vec<String> =
                        expected.difference(&got).take(6).map(text).collect();
                    let extra: Vec<String> = got.difference(&expected).take(6).map(text).collect();
                    panic!(
                        "{} case {case}: missing {missing:#?} extra {extra:#?}
{}",
                        ruleset.name(),
                        lines.join(
                            "
"
                        )
                    );
                }
                assert_eq!(
                    lean.violations
                        .iter()
                        .map(|(rule, _)| rule)
                        .collect::<Vec<_>>(),
                    full.violations
                        .iter()
                        .map(|(rule, _)| rule)
                        .collect::<Vec<_>>(),
                    "{} case {case}",
                    ruleset.name()
                );
                // A consumed class is never hidden.
                for &class in hidden.keys() {
                    let consumed = input.iter().any(|t| {
                        (t[0] == class && t[1] != unnamed.union_of() && t[1] != rdf_type)
                            || (t[2] == class && vocabulary.text(t[1]).contains("disjointWith"))
                    });
                    assert!(!consumed, "{}", vocabulary.text(class));
                }
                hidden_total += hidden.len();
                dropped_total += dropped;
            }
        }
    }
    assert!(
        covered(hidden_total, dropped_total),
        "{hidden_total} {dropped_total}"
    );
    if pinned {
        families.assert_complete();
    }
}

/// Equality by representatives: on random ontologies with extra `sameAs` and data,
/// under every ruleset with equality, the representative closure expanded is exactly
/// the replicated closure, and the same consistency rules fire.
/// By default, this test replays fixed witnesses in each equality profile. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it draws 120 per equality ruleset.
#[test]
fn representatives_expand_to_the_replicated_closure() {
    use super::representatives;
    let mut next = rng(0x1234_5678_9ABC_DEF1);
    let (mut classes_seen, mut merges) = (0, 0);
    let cases = test_cases(20, 120) as usize;
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    let planned = if pinned {
        ONTOLOGY_WITNESSES.len()
    } else {
        cases
    };
    let floor = planned.saturating_mul(5) / 4;
    let covered = |classes_seen: usize, merges: usize| classes_seen > floor && merges > floor;
    // Rounds over the rulesets until their cases cover enough, at most ten: coverage
    // never depends on the seed.
    for round in 0.. {
        if (pinned && round > 0) || !draws_on(round, 1, covered(classes_seen, merges)) {
            break;
        }
        for ruleset in [Ruleset::Owl2Rl, Ruleset::RdfsPlus, Ruleset::OwlHorst] {
            for case in 0..cases {
                let mut lines =
                    families.input(&mut next, pinned && ONTOLOGY_WITNESSES.contains(&case));
                for _ in 0..next(6) {
                    lines.push(format!("ex:i{} owl:sameAs ex:i{}", next(6), next(6)));
                }
                for _ in 0..next(10) {
                    lines.push(format!("ex:i{} ex:p{} ex:i{}", next(6), next(4), next(6)));
                }
                // Equal properties and classes (punning), now and then.
                if next(3) == 0 {
                    lines.push(format!("ex:p{} owl:sameAs ex:p{}", next(4), next(4)));
                }
                if next(4) == 0 {
                    lines.push(format!("ex:C{} owl:sameAs ex:C{}", next(5), next(5)));
                }
                if pinned && !ONTOLOGY_WITNESSES.contains(&case) {
                    continue;
                }
                let mut vocabulary = LocalVocabulary::default();
                let input = load(
                    &mut vocabulary,
                    &lines.join(
                        "
",
                    ),
                );
                let rules = ruleset.rules(&mut vocabulary).unwrap();
                let lists = ListVocabulary::new(&mut vocabulary);
                let lists = ruleset.has_list_rules().then_some(&lists);
                let schema = Schema::owl(&mut vocabulary);
                let replicated = batch::materialise(&input, &rules, lists, &schema);
                let mut expected: HashSet<Triple> = input.iter().copied().collect();
                expected.extend(replicated.derived.iter().copied());
                let closure = representatives::materialise(&input, &rules, lists, &schema);
                let expanded: HashSet<Triple> = closure
                    .facts
                    .iter()
                    .flat_map(|&f| closure.classes.expand(f))
                    .collect();
                if expanded != expected {
                    let text = |t: &Triple| {
                        let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
                        format!("{s} {p} {o}")
                    };
                    let missing: Vec<String> =
                        expected.difference(&expanded).take(6).map(text).collect();
                    let extra: Vec<String> =
                        expanded.difference(&expected).take(6).map(text).collect();
                    panic!(
                        "{} case {case}: missing {missing:#?} extra {extra:#?}
{}",
                        ruleset.name(),
                        lines.join(
                            "
"
                        )
                    );
                }
                let rules_fired = |v: &Violations| -> std::collections::BTreeSet<String> {
                    v.iter().map(|(rule, _)| rule.to_owned()).collect()
                };
                assert_eq!(
                    rules_fired(&closure.violations),
                    rules_fired(&replicated.violations),
                    "{} case {case}
{}",
                    ruleset.name(),
                    lines.join(
                        "
"
                    )
                );
                classes_seen += usize::from(!closure.classes.is_empty());
                merges += closure.merges;
                // The representative closure is never larger.
                assert!(closure.facts.len() <= expected.len());
            }
        }
    }
    assert!(covered(classes_seen, merges), "{classes_seen} {merges}");
    if pinned {
        families.assert_complete();
    }
}

/// The facts an equality merge makes stale are collected one of two ways (batch.rs,
/// `Representatives::rewrites`): looked up term by term and probed one by one, or, for a
/// merge of many terms, by one scan of the store, then sorted and kept in one forward pass.
/// Spec: the way changes no answer. On random ontologies with equalities (in the input
/// and derived later through a functional property; equal properties and classes, so
/// predicates and rule constants lose their place), each listing's facts, the classes, the
/// violations and the merges are the same both ways, and no listing holds a fact twice (a
/// held fact let into a round's new facts is listed again). Varied by `NRESE_FUZZ_SEED`.
/// By default, this test replays fixed merger witnesses in all three listing modes. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it checks 150.
#[test]
fn a_merge_s_rewrites_answer_the_same_scanned_or_looked_up() {
    use super::eval::NEVER;
    let mut next = rng(0x5ca7_7e57_2026_1112);
    let mut merges = 0;
    let cases = test_cases(20, 150) as usize;
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    let planned = if pinned {
        ONTOLOGY_WITNESSES.len()
    } else {
        cases
    };
    for case in 0..cases {
        let mut lines = families.input(&mut next, pinned && ONTOLOGY_WITNESSES.contains(&case));
        lines.push("ex:f rdf:type owl:FunctionalProperty".to_owned());
        for _ in 0..next(6) {
            lines.push(format!("ex:i{} owl:sameAs ex:i{}", next(6), next(6)));
        }
        for _ in 0..next(4) {
            lines.push(format!("ex:i{} ex:f ex:i{}", next(6), next(6)));
        }
        for _ in 0..next(10) {
            lines.push(format!("ex:i{} ex:p{} ex:i{}", next(6), next(4), next(6)));
        }
        if next(3) == 0 {
            lines.push(format!("ex:p{} owl:sameAs ex:p{}", next(4), next(4)));
        }
        if next(4) == 0 {
            lines.push(format!("ex:C{} owl:sameAs ex:C{}", next(5), next(5)));
        }
        if pinned && !ONTOLOGY_WITNESSES.contains(&case) {
            continue;
        }
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, &lines.join("\n"));
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let schema = Schema::owl(&mut vocabulary);
        for listing in [
            batch::Listing::Representatives,
            batch::Listing::Stored,
            batch::Listing::Expanded,
        ] {
            let [scanned, looked_up] = [true, false].map(|scan| {
                let result = batch::collecting_by_scan(scan, || {
                    batch::materialise_representatives_until(
                        batch::Input::Facts(input.clone()),
                        &rules,
                        None,
                        &schema,
                        listing,
                        NEVER,
                    )
                    .expect("never stopped")
                });
                let mut classes: Vec<(u64, Vec<u64>)> = result
                    .classes
                    .classes()
                    .map(|(r, members)| (r, members.to_vec()))
                    .collect();
                classes.sort_unstable();
                let mut violations = result.violations.to_vec();
                violations.sort_unstable_by_key(|v| format!("{v:?}"));
                (result.derived, classes, violations, result.merges)
            });
            let context = || format!("case {case}, {listing:?}\n{}", lines.join("\n"));
            assert_eq!(scanned, looked_up, "{}", context());
            assert!(
                scanned.0.windows(2).all(|pair| pair[0] != pair[1]),
                "a fact listed twice: {}",
                context()
            );
            merges += looked_up.3;
        }
    }
    assert!(
        merges > planned,
        "{merges} merges: too few to tell the ways apart"
    );
    if pinned {
        families.assert_complete();
    }
}

/// Equality by representatives ends when a rule head names a constant that isn't its
/// class's representative, and the rewritten fact feeds a rule joining on the
/// representative. Found by the DL bounds (U1's Skolem constants, 4 October 2026): the
/// head re-derived `x p constant` in every round, which counted as new, and the closure
/// never ended.
#[test]
fn a_head_constant_that_is_no_representative_ends_the_closure() {
    use super::ir::parse_rules;
    use super::representatives;
    let mut vocabulary = LocalVocabulary::default();
    // ex:a is interned first: it represents its class with owl:Thing.
    let input = load(
        &mut vocabulary,
        "ex:a owl:sameAs owl:Thing
         ex:a rdf:type owl:Restriction
         ex:s rdf:type owl:Class",
    );
    let text = [
        "eq-sym:   (?x owl:sameAs ?y) -> (?y owl:sameAs ?x)",
        "eq-trans: (?x owl:sameAs ?y), (?y owl:sameAs ?z) -> (?x owl:sameAs ?z)",
        "eq-rep-s: (?s owl:sameAs ?t), (?s ?p ?o) -> (?t ?p ?o)",
        "eq-rep-p: (?p owl:sameAs ?q), (?s ?p ?o) -> (?s ?q ?o)",
        "eq-rep-o: (?o owl:sameAs ?t), (?s ?p ?o) -> (?s ?p ?t)",
        "head: (?x rdf:type owl:Class) -> (?x rdfs:seeAlso owl:Thing), (?x owl:sameAs ?x)",
        "join: (?x rdfs:seeAlso ?y), (?y rdf:type owl:Restriction) -> (?x rdf:type owl:DeprecatedClass)",
    ];
    let rules = parse_rules(&text.join("\n"), &mut vocabulary).unwrap();
    let schema = Schema::owl(&mut vocabulary);
    let replicated = batch::materialise(&input, &rules, None, &schema);
    let mut expected: HashSet<Triple> = input.iter().copied().collect();
    expected.extend(replicated.derived.iter().copied());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let stop = move || std::time::Instant::now() >= deadline;
    let closure = representatives::materialise_until(&input, &rules, None, &schema, &stop)
        .expect("the closure ends");
    let expanded: HashSet<Triple> = closure
        .facts
        .iter()
        .flat_map(|&f| closure.classes.expand(f))
        .collect();
    assert_eq!(expanded, expected);
    let deprecated = [
        vocabulary.iri(&format!("{EX}s")),
        vocabulary.iri(&format!("{}type", super::ir::RDF)),
        vocabulary.iri(&format!("{}DeprecatedClass", super::ir::OWL)),
    ];
    assert!(closure.facts.contains(&deprecated));
    assert!(
        closure
            .facts
            .iter()
            .all(|&t| closure.classes.rewrite(t) == t),
        "every fact is over representatives"
    );
}

/// G13 of the investigation of 6 October 2026, as it describes it: rule heads name
/// constants that aren't their class's representative and derive `rep sameAs c` (and
/// facts over `c`) in every pass, and a rule joins on the representative. The closure
/// ends after the pass that merges and one that confirms, with the replicated closure's
/// facts. (Fixed by da4e92c before the investigation's commit; kept as its reproduction.)
#[test]
fn head_constants_deriving_their_own_class_end_the_closure() {
    use super::ir::parse_rules;
    use super::representatives;
    let mut vocabulary = LocalVocabulary::default();
    // (The rule parser knows the OWL namespace, not ex:, so the constants live there.)
    // owl:a is interned first: it represents its class with owl:b and owl:c.
    let input = load(
        &mut vocabulary,
        "owl:a owl:sameAs owl:b
         ex:x rdf:type owl:K
         ex:y owl:q owl:c",
    );
    let text = [
        "eq-sym:   (?x owl:sameAs ?y) -> (?y owl:sameAs ?x)",
        "eq-trans: (?x owl:sameAs ?y), (?y owl:sameAs ?z) -> (?x owl:sameAs ?z)",
        "eq-rep-s: (?s owl:sameAs ?t), (?s ?p ?o) -> (?t ?p ?o)",
        "eq-rep-p: (?p owl:sameAs ?q), (?s ?p ?o) -> (?s ?q ?o)",
        "eq-rep-o: (?o owl:sameAs ?t), (?s ?p ?o) -> (?s ?p ?t)",
        "skolem: (?x rdf:type owl:K) -> (owl:a owl:sameAs owl:b), (owl:b owl:sameAs owl:c), (?x owl:p owl:c)",
        "join: (?x owl:p owl:a), (?y owl:q owl:a) -> (?x owl:r ?y)",
    ];
    let rules = parse_rules(&text.join("\n"), &mut vocabulary).unwrap();
    let schema = Schema::owl(&mut vocabulary);
    let replicated = batch::materialise(&input, &rules, None, &schema);
    let mut expected: HashSet<Triple> = input.iter().copied().collect();
    expected.extend(replicated.derived.iter().copied());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let stop = move || std::time::Instant::now() >= deadline;
    let closure = representatives::materialise_until(&input, &rules, None, &schema, &stop)
        .expect("the closure ends");
    let expanded: HashSet<Triple> = closure
        .facts
        .iter()
        .flat_map(|&f| closure.classes.expand(f))
        .collect();
    assert_eq!(expanded, expected);
    let joined = load(&mut vocabulary, "ex:x owl:r ex:y")[0];
    assert!(
        closure.facts.contains(&joined),
        "the join on the representative"
    );
    assert!(closure.passes <= 3, "{} passes", closure.passes);
}

/// Closed rule families (`cax-sco`, `prp-spo1`) don't read the part of the delta they
/// produced: on deep class and property hierarchies, with an equivalence cycle, types
/// that domains and ranges produce deep in the hierarchy, and a property under
/// `rdf:type` (`prp-spo1` producing into the relation whose closed part `cax-sco` owns),
/// the batch closure equals the naive one.
#[test]
fn closed_families_skip_their_own_output_exactly() {
    let mut lines: Vec<String> = Vec::new();
    for i in 0..40 {
        lines.push(format!("ex:C{} rdfs:subClassOf ex:C{i}", i + 1));
    }
    lines.push("ex:C20 owl:equivalentClass ex:E".to_owned());
    lines.push("ex:E rdfs:subClassOf ex:C25".to_owned());
    lines.push("ex:B rdfs:subClassOf ex:C33".to_owned());
    for i in 0..8 {
        lines.push(format!("ex:p{} rdfs:subPropertyOf ex:p{i}", i + 1));
    }
    lines.extend(
        [
            "ex:p3 rdfs:domain ex:C38",
            "ex:p6 rdfs:range ex:B",
            "ex:q rdfs:subPropertyOf rdf:type",
            "ex:p0 owl:inverseOf ex:r",
            "ex:r rdfs:domain ex:C30",
            "ex:a rdf:type ex:C40",
            "ex:b rdf:type ex:C10",
            "ex:c ex:p8 ex:d",
            "ex:e ex:q ex:C39",
            "ex:f ex:p5 ex:a",
        ]
        .map(str::to_owned),
    );
    let (mut vocabulary, derived, _) = closure(&lines.join("\n"));
    for fact in [
        "ex:a rdf:type ex:C0",
        "ex:c rdf:type ex:C0",
        "ex:d rdf:type ex:C0",
        "ex:e rdf:type ex:C0",
        "ex:c ex:p0 ex:d",
        "ex:a rdf:type ex:E",
    ] {
        assert!(has(&mut vocabulary, &derived, fact), "{fact}");
    }
}

/// The fuzz campaign's `NRESE_FUZZ_SEED=36` (owl2-rl case 96), reduced: two equal
/// properties, `p3` (interned first) representing `p0`, and the chain `p3 ∘ p3 ⊑ p0`
/// stated on `p0`: the axiom is over the representative only once equality rewrote it,
/// in the second round, and its transitivity rule must then still be registered (delta
/// grounding used to leave transitivity rules to full grounding).
#[test]
fn chains_over_equal_properties_close_under_representatives() {
    use super::representatives;
    let text = "_:l rdf:first ex:p3
         _:l rdf:rest _:m
         _:m rdf:first ex:p3
         _:m rdf:rest rdf:nil
         ex:p0 owl:propertyChainAxiom _:l
         ex:p3 owl:inverseOf ex:p0
         ex:i0 ex:p3 ex:i3
         ex:p0 owl:sameAs ex:p3";
    let mut vocabulary = LocalVocabulary::default();
    let input = load(&mut vocabulary, text);
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let replicated = batch::materialise(&input, &rules, Some(&lists), &schema);
    let mut expected: HashSet<Triple> = input.iter().copied().collect();
    expected.extend(replicated.derived.iter().copied());
    let closure = representatives::materialise(&input, &rules, Some(&lists), &schema);
    let expanded: HashSet<Triple> = closure
        .facts
        .iter()
        .flat_map(|&f| closure.classes.expand(f))
        .collect();
    let reflexive = load(&mut vocabulary, "ex:i0 ex:p0 ex:i0")[0];
    assert!(
        expected.contains(&reflexive),
        "the replicated closure has it"
    );
    assert_eq!(expanded, expected);
}

/// A rule's guards over representatives hold where members of their classes satisfy them
/// together, as over the replicated closure: `?x log:notEqualTo ?y` holds for a class of
/// two (its members differ), whether the class is there from the start or forms in a
/// later round, and three terms that differ pairwise don't fit in it. The representative
/// closure expanded is the replicated closure and the same consistency rules fire, so
/// maintenance (DRed, over every identity) equals full rematerialisation
/// (reasoning-semantics.md, "Maintenance").
#[test]
fn guards_over_a_class_hold_where_its_members_satisfy_them() {
    use super::representatives;
    let prefixes = "@prefix ex: <http://example.com/> . \
        @prefix log: <http://www.w3.org/2000/10/swap/log#> . \
        @prefix owl: <http://www.w3.org/2002/07/owl#> . \
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .";
    let one_class = "ex:a owl:sameAs ex:b\nex:a ex:p ex:b";
    // `ex:a ex:p ex:a` holds before the functional property makes ex:a and ex:b one class.
    let later = "ex:a ex:p ex:a
        ex:fp rdf:type owl:FunctionalProperty
        ex:s ex:fp ex:a
        ex:s ex:fp ex:b";
    // The same over a schema fact, which grounding reads.
    let later_schema = "ex:a rdfs:subClassOf ex:a
        ex:fp rdf:type owl:FunctionalProperty
        ex:s ex:fp ex:a
        ex:s ex:fp ex:b";
    for (rule, data) in [
        (
            "{ ?x ex:p ?y . ?x log:notEqualTo ?y } => { ex:bad a owl:Nothing } .",
            one_class,
        ),
        (
            "{ ?x ex:p ?y . ?x log:notEqualTo ?y } => false .",
            one_class,
        ),
        (
            "{ ?x ex:p ?y . ?x log:notEqualTo ?y } => { ?x ex:twin ?y } .",
            later,
        ),
        (
            "{ ?x rdfs:subClassOf ex:a . ?x log:notEqualTo ex:a } => { ex:bad a owl:Nothing } .",
            later_schema,
        ),
        (
            "{ ?x ex:p ?y . ?y ex:p ?z .
               ?x log:notEqualTo ?y . ?y log:notEqualTo ?z . ?x log:notEqualTo ?z }
             => { ex:bad a owl:Nothing } .",
            one_class,
        ),
    ] {
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, data);
        let mut rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let text = format!("{prefixes}\n{rule}\n");
        rules.extend(
            super::n3::compile("guards.n3", &text, &mut vocabulary)
                .unwrap()
                .rules,
        );
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let replicated = batch::materialise(&input, &rules, Some(&lists), &schema);
        let mut expected: HashSet<Triple> = input.iter().copied().collect();
        expected.extend(replicated.derived.iter().copied());
        let closure = representatives::materialise(&input, &rules, Some(&lists), &schema);
        let expanded: HashSet<Triple> = closure
            .facts
            .iter()
            .flat_map(|&f| closure.classes.expand(f))
            .collect();
        assert_eq!(expanded, expected, "{rule}");
        let fired = |v: &Violations| -> std::collections::BTreeSet<String> {
            v.iter().map(|(rule, _)| rule.to_owned()).collect()
        };
        assert_eq!(
            fired(&closure.violations),
            fired(&replicated.violations),
            "{rule}"
        );
    }
}

/// Maintenance keeps what schema facts alone derive, under every plan: after a split, the
/// recomputed region gets back a fact whose rule instance has no body (`ex:C ⊑ ex:C` gives
/// `ex:C ≡ ex:C` by scm-eqc2), as DRed and rematerialisation do (reasoning-semantics.md,
/// "Maintenance"). Recompute lost it: its check whether what remains derives a fact asked
/// only the rules with a body.
#[test]
fn maintenance_keeps_what_schema_facts_alone_derive() {
    use super::delta::policy::{Plan, Policy};
    use super::delta::{MemoryBase, Rules, update_with};

    let mut vocabulary = LocalVocabulary::default();
    let mut asserted = load(
        &mut vocabulary,
        "ex:C rdfs:subClassOf ex:C\nex:C owl:sameAs ex:D",
    );
    asserted.sort_unstable();
    let equality = load(&mut vocabulary, "ex:C owl:sameAs ex:D")[0];
    let kept = load(&mut vocabulary, "ex:C owl:equivalentClass ex:C")[0];
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: Some(&lists),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let closure =
        |asserted: &[Triple]| batch::materialise(asserted, &rules, Some(&lists), &schema).derived;
    let before = closure(&asserted);
    let after: Vec<Triple> = asserted
        .iter()
        .copied()
        .filter(|&t| t != equality)
        .collect();
    let expected = closure(&after);
    assert!(expected.binary_search(&kept).is_ok(), "rematerialised");
    for force in [None, Some(Plan::Recompute), Some(Plan::Dred)] {
        let stack: Vec<Triple> = before
            .iter()
            .copied()
            .filter(|t| after.binary_search(t).is_err())
            .collect();
        let base = MemoryBase::new(&after, &stack);
        let policy = Policy {
            force,
            ..Policy::default()
        };
        let result = update_with(
            &base,
            &[],
            std::slice::from_ref(&equality),
            compiled,
            None,
            crate::eval::NEVER,
            policy,
        )
        .expect("never stopped");
        if let Some(plan) = force {
            assert_eq!(result.policy.plan, plan, "the plan forced");
        }
        let removal: HashSet<Triple> = result.remove.iter().copied().collect();
        let mut maintained: Vec<Triple> = stack
            .into_iter()
            .filter(|t| !removal.contains(t))
            .chain(result.insert)
            .collect();
        maintained.sort_unstable();
        maintained.dedup();
        assert_eq!(
            maintained, expected,
            "{force:?} (plan {:?})",
            result.policy.plan
        );
    }
}

/// Maintenance of rules whose guards see `owl:sameAs` classes equals rematerialisation,
/// which runs over representatives (startup, the catalog, the draft check), after every
/// change of random deletes and re-inserts, under each plan of the maintenance policy:
/// classes that hold from the start, form through a functional property, and split when
/// an equality or the fact that formed one goes; an equality between the property a
/// guarded rule joins on and another; a guard on a variable that grounding binds from a
/// schema fact, alone (decided while grounding) and against one a later join binds
/// (decided then, with the value grounding kept), also for a term in no class (`ex:F`).
/// DRed maintains every identity, so its closure is the replicated one, and the
/// representative closure expanded must be that too (reasoning-semantics.md,
/// "Maintenance").
#[test]
fn guarded_maintenance_equals_rematerialisation_over_representatives() {
    use super::delta::policy::{Plan, Policy};
    use super::delta::{MemoryBase, Rules, update_with};
    use super::representatives;

    let mut vocabulary = LocalVocabulary::default();
    let pool = load(
        &mut vocabulary,
        "ex:a owl:sameAs ex:b
         ex:b owl:sameAs ex:c
         ex:a ex:p ex:b
         ex:c ex:q ex:a
         ex:q owl:sameAs ex:p
         ex:fp rdf:type owl:FunctionalProperty
         ex:s ex:fp ex:d
         ex:s ex:fp ex:e
         ex:d ex:p ex:d
         ex:C rdfs:subClassOf ex:C
         ex:C owl:sameAs ex:D
         ex:E rdfs:subClassOf ex:D
         ex:C ex:in ex:C
         ex:F rdfs:subClassOf ex:F
         ex:F ex:in ex:F",
    );
    let guarded = "@prefix ex: <http://example.com/> . \
        @prefix log: <http://www.w3.org/2000/10/swap/log#> . \
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        { ?x ex:p ?y . ?x log:notEqualTo ?y } => { ?x ex:twin ?y } .
        { ?x rdfs:subClassOf ?c . ?x log:notEqualTo ?c } => { ?x ex:strictly ?c } .
        { ?c rdfs:subClassOf ?d . ?x ex:in ?c . ?x log:notEqualTo ?c } => { ?x ex:under ?d } .";
    let mut rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    rules.extend(
        super::n3::compile("guards.n3", guarded, &mut vocabulary)
            .unwrap()
            .rules,
    );
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let same_as = vocabulary.iri(&format!("{}sameAs", super::ir::OWL));
    let (twin, strictly, under) = (
        vocabulary.iri(&format!("{EX}twin")),
        vocabulary.iri(&format!("{EX}strictly")),
        vocabulary.iri(&format!("{EX}under")),
    );
    let compiled = Rules {
        rules: &rules,
        lists: Some(&lists),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let replicated =
        |asserted: &[Triple]| batch::materialise(asserted, &rules, Some(&lists), &schema).derived;
    let over_representatives = |asserted: &[Triple]| -> Vec<Triple> {
        let closure = representatives::materialise(asserted, &rules, Some(&lists), &schema);
        let mut inferred: Vec<Triple> = closure
            .facts
            .iter()
            .flat_map(|&f| closure.classes.expand(f))
            .filter(|t| asserted.binary_search(t).is_err())
            .collect();
        inferred.sort_unstable();
        inferred.dedup();
        inferred
    };
    // Steps that deleted an equality, and that changed what the guarded rules conclude.
    let (mut splits, mut guarded_changes) = (0, 0);
    for policy in [
        Policy::default(),
        Policy::forcing(Plan::Dred),
        Policy::forcing(Plan::Recompute),
    ] {
        let mut next = rng(0x2026_1028_0022);
        let mut asserted: Vec<Triple> = pool.clone();
        asserted.sort_unstable();
        let mut inferred = replicated(&asserted);
        for step in 0..40 {
            let fact = pool[next(pool.len())];
            let deleting = asserted.binary_search(&fact).is_ok();
            let mut after: Vec<Triple> = asserted.iter().copied().filter(|&t| t != fact).collect();
            if !deleting {
                after.push(fact);
                after.sort_unstable();
            }
            let stack: Vec<Triple> = inferred
                .iter()
                .copied()
                .filter(|t| after.binary_search(t).is_err())
                .collect();
            let base = MemoryBase::new(&after, &stack);
            let new = !deleting && inferred.binary_search(&fact).is_err();
            let (ins, del): (&[Triple], &[Triple]) = if deleting {
                (&[], std::slice::from_ref(&fact))
            } else if new {
                (std::slice::from_ref(&fact), &[])
            } else {
                (&[], &[])
            };
            let result = update_with(&base, ins, del, compiled, None, crate::eval::NEVER, policy)
                .expect("never stopped");
            let removal: HashSet<Triple> = result.remove.iter().copied().collect();
            let mut maintained: Vec<Triple> = stack
                .into_iter()
                .filter(|t| !removal.contains(t))
                .chain(result.insert)
                .collect();
            maintained.sort_unstable();
            maintained.dedup();
            assert_eq!(
                maintained,
                replicated(&after),
                "{policy:?}, step {step}: against the replicated closure"
            );
            assert_eq!(
                maintained,
                over_representatives(&after),
                "{policy:?}, step {step}: against the representative closure"
            );
            splits += usize::from(deleting && fact[1] == same_as);
            let concluded = |closure: &[Triple]| -> Vec<Triple> {
                closure
                    .iter()
                    .copied()
                    .filter(|t| [twin, strictly, under].contains(&t[1]))
                    .collect()
            };
            guarded_changes += usize::from(concluded(&maintained) != concluded(&inferred));
            inferred = maintained;
            asserted = after;
        }
    }
    assert!(
        splits >= 3 && guarded_changes >= 3,
        "{splits} splits, {guarded_changes} changes of the guarded conclusions"
    );
}

/// Equality-heavy data: the batch executor's equality module equals the generic
/// `eq-rep-*` rules of the naive evaluator (chains of `sameAs` that merge classes over
/// several rounds, equal predicates, equal objects).
#[test]
fn equality_module_equals_the_generic_rules() {
    let mut lines = Vec::new();
    for i in 0..11 {
        lines.push(format!("ex:a{i} owl:sameAs ex:a{}", i + 1));
    }
    for i in 0..4 {
        lines.push(format!("ex:b{i} owl:sameAs ex:b{}", i + 1));
    }
    lines.extend(
        [
            "ex:a3 ex:knows ex:b2",
            "ex:b0 ex:p ex:a7",
            "ex:p owl:sameAs ex:q",
            "ex:q rdfs:domain ex:C",
            "ex:a11 rdf:type ex:D",
            "ex:D rdfs:subClassOf ex:E",
            "ex:b4 owl:sameAs ex:a0",
        ]
        .map(str::to_owned),
    );
    let (_, derived, _) = closure(&lines.join(
        "
",
    ));
    assert!(derived.len() > 1000, "{}", derived.len());
}

/// The delta executor's equality module under random deletes and re-inserts of an
/// equality-heavy ontology: equal to rematerialisation after every change, under each
/// plan of the maintenance policy (B3a: classes a deletion splits recomputed, or DRed
/// over them).
/// By default, this test replays 20 fixed edits under each policy. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it draws 60 per policy.
#[test]
fn delta_equality_equals_rematerialisation() {
    use super::delta::policy::{Plan, Policy};
    use super::delta::{MemoryBase, Rules, update_with};

    let mut lines = Vec::new();
    for i in 0..7 {
        lines.push(format!("ex:a{i} owl:sameAs ex:a{}", i + 1));
    }
    for i in 0..3 {
        lines.push(format!("ex:b{i} owl:sameAs ex:b{}", i + 1));
    }
    lines.extend(
        [
            "ex:a3 ex:knows ex:b2",
            "ex:b0 ex:p ex:a7",
            "ex:p owl:sameAs ex:q",
            "ex:q rdfs:domain ex:C",
            "ex:a7 rdf:type ex:D",
            "ex:D rdfs:subClassOf ex:E",
            "ex:b3 owl:sameAs ex:a0",
            "ex:knows rdf:type owl:SymmetricProperty",
        ]
        .map(str::to_owned),
    );
    let mut vocabulary = LocalVocabulary::default();
    let pool = load(
        &mut vocabulary,
        &lines.join(
            "
",
        ),
    );
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: Some(&lists),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let closure =
        |asserted: &[Triple]| batch::materialise(asserted, &rules, Some(&lists), &schema).derived;
    let pinned = pinned_cases();
    for policy in [
        Policy::default(),
        Policy::forcing(Plan::Dred),
        Policy::forcing(Plan::Recompute),
    ] {
        let mut next = rng(7);
        let mut asserted: Vec<Triple> = pool.clone();
        asserted.sort_unstable();
        let mut inferred = closure(&asserted);
        let mut recomputed = 0;
        let mut kinds = HashSet::new();
        for step in 0..test_cases(20, 60) {
            let fact = pool[next(pool.len())];
            let deleting = asserted.binary_search(&fact).is_ok();
            let mut after: Vec<Triple> = asserted.iter().copied().filter(|&t| t != fact).collect();
            if !deleting {
                after.push(fact);
                after.sort_unstable();
            }
            let stack: Vec<Triple> = inferred
                .iter()
                .copied()
                .filter(|t| after.binary_search(t).is_err())
                .collect();
            let base = MemoryBase::new(&after, &stack);
            let new = !deleting && inferred.binary_search(&fact).is_err();
            let (ins, del): (&[Triple], &[Triple]) = if deleting {
                (&[], std::slice::from_ref(&fact))
            } else if new {
                (std::slice::from_ref(&fact), &[])
            } else {
                (&[], &[])
            };
            let result = update_with(&base, ins, del, compiled, None, crate::eval::NEVER, policy)
                .expect("never stopped");
            recomputed += usize::from(result.policy.plan == Plan::Recompute);
            let removal: HashSet<Triple> = result.remove.iter().copied().collect();
            let mut maintained: Vec<Triple> = stack
                .into_iter()
                .filter(|t| !removal.contains(t))
                .chain(result.insert)
                .collect();
            maintained.sort_unstable();
            maintained.dedup();
            assert_eq!(maintained, closure(&after), "{policy:?}, step {step}");
            kinds.insert((fact[1] == schema.same_as(), deleting));
            inferred = maintained;
            asserted = after;
        }
        match policy.force {
            Some(Plan::Dred) => assert_eq!(recomputed, 0),
            _ => assert!(recomputed > 0, "{policy:?}: no change recomputed a class"),
        }
        if pinned {
            assert_eq!(
                kinds,
                HashSet::from([(false, false), (false, true), (true, false), (true, true)]),
                "{policy:?} must replay both edits of equality and other facts",
            );
        }
    }
}

/// A materialisation stops when asked, at any poll, and a stop that never fires
/// changes nothing (completion plan 1.7).
#[test]
fn materialisation_stops_when_asked() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut next = rng(77);
    // An ontology whose materialisation asks often enough to be stopped at several points:
    // most do, and a seed that draws one that doesn't draws another (at most ten), so
    // that the test never depends on the seed's luck.
    let mut drawn = 0;
    let (groups, rules, lists, schema, total) = loop {
        drawn += 1;
        let lines = random_ontology(&mut next);
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, &lines.join("\n"));
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let mut groups: Vec<(u64, Vec<(u64, u64)>)> = Vec::new();
        let mut sorted = input.clone();
        sorted.sort_unstable_by_key(|&[s, p, o]| (p, o, s));
        sorted.dedup();
        for [s, p, o] in sorted {
            match groups.last_mut() {
                Some((last, pairs)) if *last == p => pairs.push((o, s)),
                _ => groups.push((p, vec![(o, s)])),
            }
        }
        let full = batch::materialise(&input, &rules, Some(&lists), &schema);
        let polls = AtomicUsize::new(0);
        let count = || {
            polls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let again =
            batch::materialise_grouped_until(groups.clone(), &rules, Some(&lists), &schema, &count)
                .expect("never stopped");
        assert_eq!(again.derived, full.derived);
        let total = polls.load(Ordering::Relaxed);
        if total > 2 || drawn == 10 {
            break (groups, rules, lists, schema, total);
        }
    };
    assert!(total > 2, "{total} polls in {drawn} ontologies");
    for at in [0, 1, total / 2] {
        let seen = AtomicUsize::new(0);
        let stop = || seen.fetch_add(1, Ordering::Relaxed) >= at;
        assert!(
            batch::materialise_grouped_until(groups.clone(), &rules, Some(&lists), &schema, &stop)
                .is_err(),
            "stopped at poll {at}"
        );
    }
}

/// Random small ontologies: the batch executor equals the naive one.
/// By default, this test checks the first 100 fixed ontologies, witnesses for eight consistency rules and every generator family. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it draws 400.
#[test]
fn batch_equals_naive_on_random_ontologies() {
    let mut next = rng(0x9E37_79B9_7F4A_7C15);
    let (mut derived, mut violations, mut rules) =
        (0, 0, std::collections::BTreeSet::<String>::new());
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    let cases = test_cases(100, 400);
    let floor = (cases.saturating_mul(75) / 2) as usize;
    let covered = |derived: usize, rules: usize| derived > floor && rules >= 8;
    for case in 0.. {
        if !draws_on(case, cases, covered(derived, rules.len())) {
            break;
        }
        // A case's witnesses count only once its comparison has passed.
        let mut case_families = OntologyFamilies::default();
        let lines = case_families.input(&mut next, pinned);
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, &lines.join("\n"));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            both(&mut vocabulary, &input)
        }));
        let Ok((d, v)) = result else {
            panic!("case {case}:\n{}", lines.join("\n"));
        };
        families.extend(case_families);
        derived += d.len();
        violations += v.len();
        rules.extend(v.into_iter().map(|v| v.rule));
    }
    // The cases exercise derivations and a spread of consistency rules (over 20 000
    // derivations under the fixed seed, down to about 19 000 under others).
    assert!(
        covered(derived, rules.len()),
        "{derived} derived, {violations} violations of {rules:?}"
    );
    if pinned {
        families.assert_complete();
        for rule in [
            "cax-dw",
            "cls-com",
            "cls-maxc1",
            "cls-nothing2",
            "eq-diff1",
            "prp-asyp",
            "prp-irp",
            "prp-pdw",
        ] {
            assert!(
                rules.contains(rule),
                "missing consistency witness for {rule}"
            );
        }
    }
}

/// List axioms edited under the delta executor: its list
/// rules follow the list's current members, as a rematerialisation's do, and commits
/// that touch list facts don't pile up copies of the list-derived consistency rules.
/// Both for short lists (a rule per pair) and long ones (one rule asking the members'
/// index).
#[test]
fn list_rules_follow_list_edits_under_the_delta_executor() {
    use super::delta::{MemoryBase, Rules, program, update};

    for n in [3, super::lists::PAIRWISE_MEMBERS + 50] {
        let mut vocabulary = LocalVocabulary::default();
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let compiled = Rules {
            rules: &rules,
            lists: Some(&lists),
            schema: &schema,
            equality: crate::representatives::same_as(&rules, schema.same_as()),
        };
        let closure =
            |asserted: &[Triple]| batch::materialise(asserted, &rules, Some(&lists), &schema);
        // AllDifferent(p0 … p(n-1)); the last member is `c` of the review's example.
        let mut text = "_:d rdf:type owl:AllDifferent\n_:d owl:members _:l0\n".to_owned();
        for i in 0..n {
            let next = match i + 1 == n {
                true => "rdf:nil".to_owned(),
                false => format!("_:l{}", i + 1),
            };
            text.push_str(&format!(
                "_:l{i} rdf:first ex:p{i}\n_:l{i} rdf:rest {next}\n"
            ));
        }
        let mut asserted = load(&mut vocabulary, &text);
        asserted.sort_unstable();
        let mut inferred = closure(&asserted).derived;
        let mut cache = program(&MemoryBase::new(&asserted, &inferred), compiled);
        // One commit through the cached program; checked against a rematerialisation.
        // Returns the violations the commit reported and the number of consistency
        // rules of the program after it.
        let mut commit = |insert: &str, delete: &str, step: &str| -> (Vec<String>, usize) {
            let insert = load(&mut vocabulary, insert);
            let delete = load(&mut vocabulary, delete);
            let mut after: Vec<Triple> = asserted
                .iter()
                .copied()
                .filter(|f| !delete.contains(f))
                .chain(insert.iter().copied())
                .collect();
            after.sort_unstable();
            after.dedup();
            let new: Vec<Triple> = insert
                .iter()
                .copied()
                .filter(|f| inferred.binary_search(f).is_err())
                .collect();
            let stack: Vec<Triple> = inferred
                .iter()
                .copied()
                .filter(|f| after.binary_search(f).is_err())
                .collect();
            let result = update(
                &MemoryBase::new(&after, &stack),
                &new,
                &delete,
                compiled,
                Some(&cache),
            );
            let expected = closure(&after);
            let removal: HashSet<Triple> = result.remove.iter().copied().collect();
            let mut maintained: Vec<Triple> = stack
                .iter()
                .copied()
                .filter(|f| !removal.contains(f))
                .chain(result.insert.iter().copied())
                .collect();
            maintained.sort_unstable();
            maintained.dedup();
            assert_eq!(maintained, expected.derived, "n = {n}, {step}");
            let reported: HashSet<(&str, &[u64])> = result.violations.iter().collect();
            let holds: HashSet<(&str, &[u64])> = expected.violations.iter().collect();
            assert!(reported.is_subset(&holds), "n = {n}, {step}: {reported:?}");
            if let Some(program) = result.program {
                cache = program;
            }
            asserted = after;
            inferred = expected.derived;
            let rules = result
                .violations
                .iter()
                .map(|(rule, _)| rule.to_owned())
                .collect();
            (rules, cache.consistency.len())
        };
        // c leaves the list; then `p0 sameAs c` is consistent.
        let (last, before) = (n - 1, n - 2);
        let (reported, _) = commit(
            &format!("_:l{before} rdf:rest rdf:nil"),
            &format!(
                "_:l{before} rdf:rest _:l{last}\n_:l{last} rdf:first ex:p{last}\n_:l{last} rdf:rest rdf:nil"
            ),
            "c removed",
        );
        assert!(reported.is_empty(), "n = {n}: {reported:?}");
        let (reported, _) = commit(&format!("ex:p0 owl:sameAs ex:p{last}"), "", "p0 sameAs c");
        assert!(reported.is_empty(), "n = {n}, c is no member: {reported:?}");
        // Commits touching other lists leave the consistency rules as they are.
        let (_, settled) = commit("ex:x ex:p ex:y", "", "no list");
        for i in 0..5 {
            let (_, now) = commit(
                &format!(
                    "ex:U{i} owl:unionOf _:u{i}\n_:u{i} rdf:first ex:A{i}\n_:u{i} rdf:rest rdf:nil"
                ),
                "",
                "another list",
            );
            assert_eq!(
                now, settled,
                "n = {n}: list commit {i} added consistency rules"
            );
        }
        // A pair still in the list is inconsistent.
        let (reported, _) = commit("ex:p0 owl:sameAs ex:p1", "", "p0 sameAs p1");
        assert!(
            reported.iter().any(|rule| rule == "eq-diff2"),
            "n = {n}: {reported:?}"
        );
    }
}

/// The default cap on sets per fact (`reasoner.support_sets`, nrese-store `config.rs`).
const DEFAULT_SUPPORT_SETS: usize = 16;

/// Statements placed in graphs, a `statement @graph` a line, as the oracles print a case;
/// their terms are interned in the order given.
fn placed_in(vocabulary: &mut LocalVocabulary, text: &str) -> Vec<(Triple, u32)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|line| {
            let (statement, graph) = line.rsplit_once(" @").expect("a statement @graph");
            let graph = graph.parse().expect("a graph number");
            (load(vocabulary, statement)[0], graph)
        })
        .collect()
}

/// A case of the support sets' oracle with a property chain `p2 ∘ p2 ⊑ p2` from a list
/// axiom over `p2` facts (`ex:i1 ex:p2 ex:i5`, `ex:i5 ex:p2 ex:i3`): where the chain doesn't
/// make `p2` transitive, the reader of every graph is shown the wrong `ex:p2` facts. Drawn
/// once as case 29 of [`support_sets_against_closures`]; fixed here, whatever the
/// generator draws.
const CHAIN_SUPPORTS: &str = r#"ex:C1 owl:complementOf ex:C1 @0
_:l1a rdf:first ex:p2 @1
_:l1a rdf:rest _:l1b @2
_:l1b rdf:first ex:p1 @2
_:l1b rdf:rest rdf:nil @0
ex:C4 owl:hasKey _:l1a @2
ex:i0 rdf:type ex:C4 @0
ex:C4 owl:complementOf ex:C3 @0
ex:p1 rdfs:domain ex:C2 @0
ex:C4 rdfs:subClassOf ex:C2 @2
ex:C4 rdfs:subClassOf ex:C2 @2
ex:i2 ex:p2 ex:i3 @1
ex:i5 ex:p0 ex:i0 @0
ex:i5 ex:p0 ex:i0 @1
ex:i1 rdf:type ex:C4 @2
ex:i4 ex:p1 ex:i1 @2
ex:C4 rdfs:subClassOf ex:C4 @2
ex:C4 rdfs:subClassOf ex:C4 @2
_:l11a rdf:first ex:C3 @2
_:l11a rdf:rest _:l11b @2
_:l11b rdf:first ex:C2 @1
_:l11b rdf:rest rdf:nil @2
ex:C3 owl:intersectionOf _:l11a @0
ex:p0 owl:equivalentProperty ex:p1 @2
ex:C4 owl:onProperty ex:p3 @1
ex:C4 owl:maxCardinality "0"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> @1
ex:C2 owl:onProperty ex:p3 @0
ex:C2 owl:hasValue ex:i0 @2
ex:i0 ex:p1 ex:i2 @0
ex:i0 ex:p1 ex:i2 @2
ex:C3 owl:complementOf ex:C4 @1
ex:i3 rdf:type ex:C4 @0
ex:C1 rdfs:subClassOf ex:C2 @2
ex:p1 rdfs:domain ex:C0 @0
ex:C2 owl:equivalentClass ex:C2 @0
ex:i5 owl:sameAs ex:i0 @0
ex:i5 owl:sameAs ex:i0 @1
ex:p2 rdfs:range ex:C4 @2
ex:i3 rdf:type ex:C0 @2
ex:i4 ex:p0 ex:i1 @1
ex:i4 ex:p0 ex:i1 @0
ex:i1 ex:p2 ex:i5 @1
ex:i5 ex:p2 ex:i3 @1
ex:i2 ex:p0 ex:i1 @1
ex:p1 rdf:type owl:InverseFunctionalProperty @2
ex:C2 owl:onProperty ex:p2 @0
ex:C2 owl:hasValue ex:i1 @2
_:l30a rdf:first ex:p2 @1
_:l30a rdf:rest _:l30b @2
_:l30b rdf:first ex:p2 @2
_:l30b rdf:rest rdf:nil @0
ex:p2 owl:propertyChainAxiom _:l30a @2
ex:i0 rdf:type ex:C4 @1"#;

/// A case of the support set updates' oracle with a property chain `p2 ∘ p2 ⊑ p2` from a
/// list axiom, as placed before its change; the change moves two statements to the next
/// graph, one of them a list fact of the chain, and places another of them in a second
/// graph ([`support_set_updates_against_recomputation`]). Where the chain makes `p2`
/// transitive the update refuses the change (a recomputation answers it); where it doesn't,
/// the update serves it and every graph's reader is shown too little. Drawn once as case
/// 70; fixed here, whatever the generator draws.
const CHAIN_UPDATE: &str = r#"ex:i0 ex:p3 ex:i4 @1
_:l1a rdf:first ex:p2 @0
_:l1a rdf:rest _:l1b @0
_:l1b rdf:first ex:p2 @0
_:l1b rdf:rest rdf:nil @2
ex:p2 owl:propertyChainAxiom _:l1a @0
ex:C4 owl:onProperty ex:p1 @1
ex:C4 owl:maxCardinality "0"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> @2
ex:i5 ex:p0 ex:i2 @2
ex:C4 rdfs:subClassOf ex:C2 @0
ex:p3 rdfs:domain ex:C1 @2
ex:C4 owl:complementOf ex:C1 @2
ex:p3 rdfs:subPropertyOf ex:p2 @1
ex:C4 owl:complementOf ex:C4 @1
ex:C0 rdfs:subClassOf ex:C1 @1
ex:i3 rdf:type ex:C1 @1
ex:i4 ex:p2 ex:i3 @0
ex:p1 rdf:type owl:IrreflexiveProperty @0
ex:C2 owl:onProperty ex:p0 @0
ex:C2 owl:hasValue ex:i0 @2
_:l14a rdf:first ex:C0 @1
_:l14a rdf:rest _:l14b @2
_:l14b rdf:first ex:C1 @2
_:l14b rdf:rest rdf:nil @1
ex:C0 owl:intersectionOf _:l14a @2
ex:i3 owl:differentFrom ex:i5 @1
ex:p3 rdf:type owl:ObjectProperty @0
ex:p3 rdfs:subPropertyOf ex:p0 @0
ex:p1 rdfs:domain ex:C1 @1
ex:C4 owl:onProperty ex:p2 @0
ex:C4 owl:maxCardinality "1"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> @2
ex:p2 rdfs:range ex:C0 @2"#;

/// One case of the support graph sets' oracle, under OWL 2 RL: statements `placed` in
/// graphs (numbered below 64). For each cap of `caps` and each reader of `readers` (a mask
/// of graphs), what the reader is decided to see (by its kept sets where they decide, by
/// `graph_sets::closure_within` where a fact is marked truncated) equals a fresh
/// materialisation of the statements it reads; and a fact left unmarked kept every set.
/// Returns the readers checked, the marked facts met, and the facts the closure decided
/// visible.
#[expect(clippy::too_many_arguments)]
fn check_supports(
    vocabulary: &LocalVocabulary,
    rules: &[super::ir::Rule],
    lists: &ListVocabulary,
    schema: &Schema,
    placed: &[(Triple, u32)],
    readers: &[u64],
    caps: &[usize],
    case: &str,
) -> [u64; 3] {
    use super::delta::{MemoryBase, Rules, program};
    use super::graph_sets::{Annotation, InGraphs, Limits, closure_within, support_sets};
    let compiled = Rules {
        rules,
        lists: Some(lists),
        schema,
        equality: crate::representatives::same_as(rules, schema.same_as()),
    };
    let closure = |facts: &[Triple]| {
        let mut all = batch::materialise(facts, rules, Some(lists), schema).derived;
        all.extend_from_slice(facts);
        all.sort_unstable();
        all.dedup();
        all
    };
    let mut asserted: Vec<Triple> = placed.iter().map(|&(f, _)| f).collect();
    asserted.sort_unstable();
    asserted.dedup();
    let full = closure(&asserted);
    let inferred: Vec<Triple> = full
        .iter()
        .copied()
        .filter(|f| asserted.binary_search(f).is_err())
        .collect();
    let ground = program(&MemoryBase::new(&asserted, &inferred), compiled);
    let pairs = {
        let mut pairs = placed.to_vec();
        pairs.sort_unstable();
        pairs.dedup();
        pairs
    };
    let graphs_of = InGraphs(&pairs);
    let text = |t: &Triple| {
        let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
        format!("{s} {p} {o}")
    };
    let every = support_sets(
        &full,
        &ground,
        &[],
        &graphs_of,
        usize::MAX,
        Limits::unlimited(&scratch()),
    )
    .unwrap();
    // Each reader's statements and their fresh closure, the same under every cap: made once.
    let fresh: Vec<(u64, Vec<Triple>, Vec<Triple>)> = readers
        .iter()
        .map(|&readable| {
            let mut data: Vec<Triple> = placed
                .iter()
                .filter(|&&(_, g)| readable & (1 << g) != 0)
                .map(|&(f, _)| f)
                .collect();
            data.sort_unstable();
            data.dedup();
            let expected = closure(&data);
            (readable, data, expected)
        })
        .collect();
    let mut counts = [0u64; 3];
    for &cap in caps {
        let sets = support_sets(
            &full,
            &ground,
            &[],
            &graphs_of,
            cap,
            Limits::unlimited(&scratch()),
        )
        .unwrap();
        for (fact, kept) in &sets {
            match kept.truncated {
                true => counts[1] += 1,
                false => assert_eq!(
                    kept.sets,
                    every[fact].sets,
                    "{case}, cap {cap}: {} is unmarked but lost sets",
                    text(fact)
                ),
            }
        }
        for (readable, data, expected) in &fresh {
            let readable = *readable;
            let reads = |graph: u32| readable & (1 << graph) != 0;
            let fits = |kept: &Annotation| kept.sets.iter().any(|set| set.graphs().all(reads));
            let undecided = full.iter().any(|f| {
                sets.get(f)
                    .is_some_and(|kept| kept.truncated && !fits(kept))
            });
            let within = undecided.then(|| {
                let read = |fact: Triple, _: &crate::eval::Poller<'_>| {
                    Ok(data.binary_search(&fact).is_ok())
                };
                closure_within(&full, &ground, &[], &read, Limits::unlimited(&scratch())).unwrap()
            });
            let visible: Vec<Triple> = full
                .iter()
                .copied()
                .filter(|f| match sets.get(f) {
                    Some(kept) if fits(kept) => true,
                    Some(kept) if kept.truncated => {
                        let held = within.as_ref().expect("undecided").contains_key(f);
                        counts[2] += u64::from(held);
                        held
                    }
                    _ => false,
                })
                .collect();
            if visible != *expected {
                let wrong: Vec<Triple> = visible
                    .iter()
                    .filter(|f| expected.binary_search(f).is_err())
                    .chain(
                        expected
                            .iter()
                            .filter(|f| visible.binary_search(f).is_err()),
                    )
                    .copied()
                    .collect();
                // Each wrong fact's one-step derivations, with its premises' sets.
                let store = super::batch::Store::new(full.clone());
                let why: Vec<String> = wrong
                    .iter()
                    .flat_map(|&f| {
                        ground
                            .unpolled()
                            .named_derivations(&store, f, 20)
                            .into_iter()
                            .map(move |d| (f, d))
                    })
                    .map(|(f, (rule, body))| {
                        let premises: Vec<String> = body
                            .iter()
                            .map(|b| format!("{} {:?}", text(b), sets.get(b)))
                            .collect();
                        format!("{} <- {rule}: {}", text(&f), premises.join(" ; "))
                    })
                    .collect();
                let ontology: Vec<String> = placed
                    .iter()
                    .map(|(f, g)| format!("{} @{g}", text(f)))
                    .collect();
                panic!(
                    "{case}, cap {cap}, graphs {readable:b}: wrong {:#?}\nwhy {why:#?}\nontology:\n{}",
                    wrong.iter().map(text).collect::<Vec<_>>(),
                    ontology.join("\n")
                );
            }
            counts[0] += 1;
        }
    }
    counts
}

/// The oracle of `graph_sets` (its test calls it): for each set of graphs, a reader sees
/// exactly the closure of the statements in it, whatever the cap.
/// - The store's default cap overflows: a statement in 17 graphs and its class's subclass
///   axiom in an 18th give the subclass inference 17 minimal sets, and the statement's
///   own 17 pass the cap from the start. A reader of the 17th graph and the axiom's sees
///   both inferences.
/// - Random ontologies whose statements are spread over three graphs, with every set
///   kept and with one: the marks propagate through products, schema alternatives,
///   bodiless facts and recursion, and the closure decides what they leave open.
pub(super) fn support_sets_against_closures() {
    let env = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    // In every form, a fixed case catches a property chain `p ∘ p ⊑ p` from a list axiom
    // that doesn't make `p` transitive, which no drawn witness catches. It counts toward no
    // coverage. The nightly checks every one of the 30 cases the witnesses come from; a
    // seeded run checks 150, for breadth.
    {
        let mut vocabulary = LocalVocabulary::default();
        let placed = placed_in(&mut vocabulary, CHAIN_SUPPORTS);
        let (rules, lists, schema) = (
            Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap(),
            ListVocabulary::new(&mut vocabulary),
            Schema::owl(&mut vocabulary),
        );
        let readers: Vec<u64> = (0..8).collect();
        check_supports(
            &vocabulary,
            &rules,
            &lists,
            &schema,
            &placed,
            &readers,
            &[usize::MAX, 1],
            "the fixed chain case",
        );
    }
    let cases = fuzz_cases(30, if nightly() { 30 } else { 150 });
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    let witnesses = [0, 2, 5, 6, 8, 10, 15, 21, 24, 28];
    let mut next = rng(env("NRESE_FUZZ_SEED").unwrap_or(0x6a5e_7c0d_2026_1003));
    let add = |counts: &mut [u64; 3], found: [u64; 3]| {
        for (count, more) in counts.iter_mut().zip(found) {
            *count += more;
        }
    };
    let rules_of = |vocabulary: &mut LocalVocabulary| {
        let rules = Ruleset::Owl2Rl.rules(vocabulary).unwrap();
        (
            rules,
            ListVocabulary::new(vocabulary),
            Schema::owl(vocabulary),
        )
    };
    let mut counts = [0u64; 3];
    {
        let mut vocabulary = LocalVocabulary::default();
        let pool = load(
            &mut vocabulary,
            "ex:x rdf:type ex:C\nex:C rdfs:subClassOf ex:D",
        );
        let (rules, lists, schema) = rules_of(&mut vocabulary);
        let mut placed: Vec<(Triple, u32)> = (0..17).map(|g| (pool[0], g)).collect();
        placed.push((pool[1], 17));
        let readers = [(1 << 16) | (1 << 17), 1 | (1 << 17), 1 << 16, (1 << 18) - 1];
        let found = check_supports(
            &vocabulary,
            &rules,
            &lists,
            &schema,
            &placed,
            &readers,
            &[DEFAULT_SUPPORT_SETS],
            "17 graphs",
        );
        assert!(found[1] >= 2 && found[2] >= 1, "17 graphs: {found:?}");
        add(&mut counts, found);
    }
    let covered = |counts: &[u64; 3]| counts.iter().all(|&n| n > 0);
    for case in 0.. {
        if !draws_on(case, cases, covered(&counts)) {
            break;
        }
        let lines = families.input(&mut next, pinned && witnesses.contains(&case));
        let mut vocabulary = LocalVocabulary::default();
        let pool = load(&mut vocabulary, &lines.join("\n"));
        let (rules, lists, schema) = rules_of(&mut vocabulary);
        // Each statement in one graph, a few in two.
        let mut placed: Vec<(Triple, u32)> = Vec::new();
        for &fact in &pool {
            placed.push((fact, next(3) as u32));
            if next(6) == 0 {
                placed.push((fact, next(3) as u32));
            }
        }
        if pinned && !witnesses.contains(&case) {
            continue;
        }
        let readers: Vec<u64> = (0..8).collect();
        let found = check_supports(
            &vocabulary,
            &rules,
            &lists,
            &schema,
            &placed,
            &readers,
            &[usize::MAX, 1],
            &format!("case {case}"),
        );
        add(&mut counts, found);
    }
    assert!(covered(&counts), "{counts:?}");
    if pinned {
        families.assert_complete();
    }
}

/// The oracle of `graph_sets::update_support_sets` (its test calls it): random
/// ontologies over three graphs, then random changes of where instance statements
/// are (added to a graph, removed from one, moved). With every set kept, the update's
/// sets equal those computed afresh for every fact of the closure after the change. With
/// one kept, a fact the update leaves unmarked has all the fresh sets, and every reader
/// is decided to see the fresh closure of what it reads: marks set, cleared and set again
/// by the change included.
pub(super) fn support_set_updates_against_recomputation() {
    use super::delta::{MemoryBase, Rules, program};
    use super::graph_sets::{
        Annotation, Change, InGraphs, Limits, Previous, Sets, closure_within, initial_sets,
        support_sets, update_support_sets,
    };
    let env = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    // In every form, a fixed case ([`CHAIN_UPDATE`]) comes first: it catches a property
    // chain `p ∘ p ⊑ p` from a list axiom that doesn't make `p` transitive, which no drawn
    // witness catches, and counts toward no coverage. The full draw adds breadth: 80 cases in
    // the nightly, 150 in a seeded run.
    let cases = fuzz_cases(30, if nightly() { 80 } else { 150 });
    let pinned = pinned_cases();
    let witnesses = [
        0, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 15, 16, 17, 19, 20, 21, 22, 24, 26, 28, 29,
    ];
    let mut kinds = HashSet::new();
    let mut families = OntologyFamilies::default();
    let mut next = rng(env("NRESE_FUZZ_SEED").unwrap_or(0x5e75_d1ff_2026_1003));
    let (mut updated, mut refused, mut remarked, mut decided) = (0, 0, 0, 0);
    let covered = |updated: u64, remarked: u64, decided: u64| {
        let planned = if pinned {
            witnesses.len() as u64
        } else {
            cases
        };
        updated > planned / 4 && remarked > 0 && decided > 0
    };
    // The fixed case (`None`), then the drawn ones.
    for draw in std::iter::once(None).chain((0..).map(Some)) {
        if let Some(case) = draw
            && ((pinned && case == cases)
                || (!pinned && !draws_on(case, cases, covered(updated, remarked, decided))))
        {
            break;
        }
        let fixed = draw.is_none();
        let witnessed = draw.is_some_and(|case| witnesses.contains(&case));
        let case = draw.map_or_else(|| "fixed".to_owned(), |case| case.to_string());
        let mut case_families = OntologyFamilies::default();
        let mut vocabulary = LocalVocabulary::default();
        let fixed_before = fixed.then(|| placed_in(&mut vocabulary, CHAIN_UPDATE));
        let pool: Vec<Triple> = match &fixed_before {
            Some(placed) => placed.iter().map(|&(f, _)| f).collect(),
            None => {
                let lines = case_families.input(&mut next, pinned && witnessed);
                load(&mut vocabulary, &lines.join("\n"))
            }
        };
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let compiled = Rules {
            rules: &rules,
            lists: Some(&lists),
            schema: &schema,
            equality: crate::representatives::same_as(&rules, schema.same_as()),
        };
        let closure = |facts: &[Triple]| {
            let mut all = batch::materialise(facts, &rules, Some(&lists), &schema).derived;
            all.extend_from_slice(facts);
            all.sort_unstable();
            all.dedup();
            all
        };
        // The state for statements placed in graphs: closure, program, sets.
        let state = |placed: &[(Triple, u32)]| {
            let mut asserted: Vec<Triple> = placed.iter().map(|&(f, _)| f).collect();
            asserted.sort_unstable();
            asserted.dedup();
            let full = closure(&asserted);
            let inferred: Vec<Triple> = full
                .iter()
                .copied()
                .filter(|f| asserted.binary_search(f).is_err())
                .collect();
            let ground = program(&MemoryBase::new(&asserted, &inferred), compiled);
            (full, ground)
        };
        let graphs_in = |placed: &[(Triple, u32)], fact: Triple| -> Vec<u32> {
            let mut graphs: Vec<u32> = placed
                .iter()
                .filter(|&&(f, _)| f == fact)
                .map(|&(_, g)| g)
                .collect();
            graphs.sort_unstable();
            graphs.dedup();
            graphs
        };
        let mut placed: Vec<(Triple, u32)> = match fixed_before {
            Some(placed) => placed,
            None => pool.iter().map(|&f| (f, next(3) as u32)).collect(),
        };
        let (before, ground_before) = state(&placed);
        // Change placements of statements no grounding rests on.
        let premises = ground_before.schema_premises();
        let old_placed = placed.clone();
        let mut edits = HashSet::new();
        if fixed {
            // Two statements to the next graph, and a list fact into a second one.
            let &[first, rest, complement] = &load(
                &mut vocabulary,
                "_:l1a rdf:first ex:p2\n_:l1a rdf:rest _:l1b\nex:C4 owl:complementOf ex:C4",
            )[..] else {
                unreachable!("three statements")
            };
            for (fact, graph) in &mut placed {
                if *fact == first || *fact == complement {
                    *graph = (*graph + 1) % 3;
                }
            }
            placed.push((rest, 1));
        } else {
            let movable: Vec<usize> = (0..placed.len())
                .filter(|&i| !premises.contains(&placed[i].0))
                .collect();
            if movable.is_empty() {
                continue;
            }
            for _ in 0..=next(3) {
                let i = movable[next(movable.len())];
                if placed[i].1 == u32::MAX {
                    continue;
                }
                const EDITS: usize = 3;
                let kind = next(EDITS);
                edits.insert(kind);
                match kind {
                    0 => placed[i].1 = (placed[i].1 + 1) % 3,
                    1 => placed.push((placed[i].0, next(3) as u32)),
                    _ => placed[i].1 = u32::MAX,
                }
            }
            placed.retain(|&(_, g)| g != u32::MAX);
            if pinned && !witnessed {
                continue;
            }
        }
        let (after, ground_after) = state(&placed);
        if ground_after.schema_premises() != premises {
            assert!(!fixed, "the fixed case's change keeps the schema premises");
            continue;
        }
        // Touched: a fact whose graphs changed, or that entered or left the closure.
        let mut touched: Vec<Triple> = old_placed
            .iter()
            .chain(&placed)
            .map(|&(f, _)| f)
            .filter(|&f| graphs_in(&old_placed, f) != graphs_in(&placed, f))
            .collect();
        touched.extend(before.iter().filter(|f| after.binary_search(f).is_err()));
        touched.extend(after.iter().filter(|f| before.binary_search(f).is_err()));
        touched.sort_unstable();
        touched.dedup();
        let removed: Vec<Triple> = before
            .iter()
            .copied()
            .filter(|f| after.binary_search(f).is_err())
            .collect();
        let mut reachable = after.clone();
        reachable.extend_from_slice(&removed);
        let source = super::batch::Store::new(reachable);
        let text = |t: &Triple| {
            let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
            format!("{s} {p} {o}")
        };
        let shown = || -> String {
            placed
                .iter()
                .map(|(f, g)| format!("{} @{g}", text(f)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Each placement as the evaluations read it: sorted, each pair once.
        let asserted_in = |placed: &[(Triple, u32)]| {
            let mut pairs = placed.to_vec();
            pairs.sort_unstable();
            pairs.dedup();
            pairs
        };
        let (placed_in, old_placed_in) = (asserted_in(&placed), asserted_in(&old_placed));
        let expected = support_sets(
            &after,
            &ground_after,
            &[],
            &InGraphs(&placed_in),
            usize::MAX,
            Limits::unlimited(&scratch()),
        )
        .unwrap();
        let mut served = true;
        for cap in [usize::MAX, 1] {
            let sets_before = support_sets(
                &before,
                &ground_before,
                &[],
                &InGraphs(&old_placed_in),
                cap,
                Limits::unlimited(&scratch()),
            )
            .unwrap();
            let previous = |f: Triple| sets_before.get(&f).cloned().unwrap_or_default();
            // Every fact's sets lent; then as a store keeps them (`nrese-store`
            // `SupportSets::retain`): a fact whose sets are those it starts with keeps none,
            // and the update makes them (`Previous::Own`). Both updates are the same.
            let mut updates = Vec::with_capacity(2);
            for own_made in [false, true] {
                let previous = |f: Triple, _: &crate::eval::Poller<'_>| {
                    Ok(match sets_before.get(&f) {
                        Some(sets)
                            if own_made
                                && *sets == initial_sets(graphs_in(&old_placed, f), false, cap) =>
                        {
                            Previous::Own
                        }
                        Some(sets) => Previous::Sets(Sets::of(sets)),
                        None => Previous::Sets(Sets::NONE),
                    })
                };
                let change = Change {
                    source: &source,
                    in_closure: &|f, _| Ok(after.binary_search(&f).is_ok()),
                    touched: &touched,
                    previous: &previous,
                    limit: usize::MAX,
                };
                updates.push(
                    update_support_sets(
                        &change,
                        &ground_after,
                        &[],
                        &InGraphs(&placed_in),
                        cap,
                        Limits::unlimited(&scratch()),
                    )
                    .unwrap(),
                );
            }
            let own_made = updates.pop().expect("two updates");
            let Some(update) = updates.pop().expect("two updates") else {
                served = false;
                break;
            };
            assert_eq!(
                own_made.as_ref(),
                Some(&update),
                "case {case}, cap {cap}: own sets made, not lent, change the update\nplaced:\n{}",
                shown()
            );
            let now = |f: Triple| update.get(&f).cloned().unwrap_or_else(|| previous(f));
            for &fact in &after {
                let (got, want) = (now(fact), expected.get(&fact).cloned().unwrap_or_default());
                let wrong = match cap {
                    usize::MAX => got != want,
                    _ => !got.truncated && got.sets != want.sets,
                };
                if wrong {
                    panic!(
                        "case {case}, cap {cap}: {} has {got:?}, recomputed {want:?}; before {:?}; touched {:?}\nplaced:\n{}",
                        text(&fact),
                        previous(fact),
                        touched.iter().map(text).collect::<Vec<_>>(),
                        shown()
                    );
                }
                remarked += u64::from(previous(fact).truncated != got.truncated);
            }
            if cap == usize::MAX {
                continue;
            }
            for readable in 0u64..8 {
                let reads = |graph: u32| readable & (1 << graph) != 0;
                let fits = |kept: &Annotation| kept.sets.iter().any(|set| set.graphs().all(reads));
                let mut data: Vec<Triple> = placed
                    .iter()
                    .filter(|&&(_, g)| reads(g))
                    .map(|&(f, _)| f)
                    .collect();
                data.sort_unstable();
                data.dedup();
                let fresh = closure(&data);
                let read = |fact: Triple, _: &crate::eval::Poller<'_>| {
                    Ok(data.binary_search(&fact).is_ok())
                };
                // The closure within what it reads only where a fact's kept sets leave it
                // undecided, as in `check_supports`.
                let undecided = after.iter().any(|&f| {
                    let kept = now(f);
                    kept.truncated && !fits(&kept)
                });
                let within = undecided.then(|| {
                    closure_within(
                        &after,
                        &ground_after,
                        &[],
                        &read,
                        Limits::unlimited(&scratch()),
                    )
                    .unwrap()
                });
                let seen: Vec<Triple> = after
                    .iter()
                    .copied()
                    .filter(|&f| {
                        let kept = now(f);
                        match fits(&kept) {
                            true => true,
                            false if kept.truncated => {
                                decided += 1;
                                within.as_ref().expect("undecided").contains_key(&f)
                            }
                            false => false,
                        }
                    })
                    .collect();
                assert_eq!(
                    seen.iter().map(text).collect::<Vec<_>>(),
                    fresh.iter().map(text).collect::<Vec<_>>(),
                    "case {case}, graphs {readable:03b}; touched {:?}\nplaced:\n{}",
                    touched.iter().map(text).collect::<Vec<_>>(),
                    shown()
                );
            }
        }
        match (fixed, served) {
            (true, _) => {
                // It counts toward no coverage.
                (remarked, decided) = (0, 0);
            }
            (false, true) => {
                updated += 1;
                kinds.extend(edits);
                families.extend(case_families);
            }
            (false, false) => refused += 1,
        }
    }
    assert!(
        covered(updated, remarked, decided),
        "updated {updated}, refused {refused}, remarked {remarked}, decided {decided}"
    );
    if pinned {
        families.assert_complete();
        assert_eq!(
            kinds,
            HashSet::from([0, 1, 2]),
            "missing a graph edit witness"
        );
    }
}

/// Random ontologies under random insert/delete sequences: after every change, the
/// inferred facts the delta executor maintains equal a rematerialisation, and the
/// violations it reports are exactly the new ones.
/// By default, this test replays the failing case and witnesses for each profile, policy and cache choice. With `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, it draws 300.
#[test]
fn delta_equals_rematerialisation_under_random_changes() {
    use super::delta::policy::{Plan, Policy};
    use super::delta::{MemoryBase, Rules, update_with};

    // NRESE_FUZZ_CASES and NRESE_FUZZ_SEED widen the sweep locally.
    let env = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    const SEED: u64 = 0x2545_F491_4F6C_DD1D;
    // Case 0 exposed stale memberships; it alone is the full form's case 0. The others
    // are re-seeded (`SEED ^ case`) to cover each profile, policy and cache recipe.
    let witnesses = [0, 1, 2, 3, 4, 5, 6, 9, 12, 13, 15, 18, 21, 24, 27];
    let pinned = pinned_cases();
    let mut families = OntologyFamilies::default();
    let cases = fuzz_cases(witnesses.len() as u64, 300);
    let mut next = rng(env("NRESE_FUZZ_SEED").unwrap_or(SEED));
    let mut witnessed = HashSet::new();
    let recipe = |case: u64| {
        // A third of the cases run the other rulesets in turn.
        let ruleset = if case.is_multiple_of(3) {
            super::rulesets::ALL[(case as usize / 3) % (super::rulesets::ALL.len() - 1)]
        } else {
            Ruleset::Owl2Rl
        };
        (ruleset, (case / 3) % 2 == 1, case % 2 == 1)
    };
    let (mut changes, mut inserted, mut removed) = (0, 0, 0);
    // The line's floor for any drawn count; the pinned cases scale it.
    let floor = if pinned { cases * 10 / 3 } else { 1000 };
    let covered = |inserted: u64, removed: u64| inserted > floor && removed > floor;
    for draw in 0.. {
        if (pinned && draw == cases)
            || (!pinned && !draws_on(draw, cases, covered(inserted, removed)))
        {
            break;
        }
        let case = if pinned {
            witnesses[draw as usize]
        } else {
            draw
        };
        if pinned {
            next = rng(SEED ^ case);
        }
        let lines = families.input(&mut next, pinned);
        let mut vocabulary = LocalVocabulary::default();
        let pool = load(&mut vocabulary, &lines.join("\n"));
        let (ruleset, recompute, cached) = recipe(case);
        let rules = ruleset.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let lists = ruleset.has_list_rules().then_some(&lists);
        let schema = Schema::owl(&mut vocabulary);
        let closure = |asserted: &[Triple]| batch::materialise(asserted, &rules, lists, &schema);
        let mut asserted: Vec<Triple> = pool.iter().copied().filter(|_| next(10) < 7).collect();
        asserted.sort_unstable();
        asserted.dedup();
        let mut before = closure(&asserted);
        let mut inferred = before.derived.clone();
        // Odd cases carry the ground program from change to change, even ones rebuild it.
        let mut cache: Option<super::eval::GroundProgram> = None;
        let compiled = Rules {
            rules: &rules,
            lists,
            schema: &schema,
            equality: crate::representatives::same_as(&rules, schema.same_as()),
        };
        for step in 0..4 {
            // Insert some facts of the pool, delete some asserted ones.
            let insert: Vec<Triple> = pool
                .iter()
                .copied()
                .filter(|f| asserted.binary_search(f).is_err() && next(4) == 0)
                .collect();
            let delete: Vec<Triple> = asserted.iter().copied().filter(|_| next(6) == 0).collect();
            let mut after: Vec<Triple> = asserted
                .iter()
                .copied()
                .filter(|f| !delete.contains(f))
                .chain(insert.iter().copied())
                .collect();
            after.sort_unstable();
            after.dedup();
            // Facts new to the state: neither asserted nor inferred before.
            let insert: Vec<Triple> = insert
                .into_iter()
                .filter(|f| !delete.contains(f) && inferred.binary_search(f).is_err())
                .collect();
            // The engine drops inferred statements that become asserted.
            let stack: Vec<Triple> = inferred
                .iter()
                .copied()
                .filter(|f| after.binary_search(f).is_err())
                .collect();
            let base = MemoryBase::new(&after, &stack);
            // Every other run of rulesets recomputes each class a deletion touches.
            let policy = if recompute {
                Policy::forcing(Plan::Recompute)
            } else {
                Policy::default()
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                update_with(
                    &base,
                    &insert,
                    &delete,
                    compiled,
                    cache.as_ref(),
                    crate::eval::NEVER,
                    policy,
                )
                .expect("never stopped")
            }));
            let context = || {
                let text = |t: &Triple| {
                    let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
                    format!("{s} {p} {o}")
                };
                format!(
                    "case {case} ({}) step {step}\ninsert {:#?}\ndelete {:#?}\nasserted before {:#?}",
                    ruleset.name(),
                    insert.iter().map(text).collect::<Vec<_>>(),
                    delete.iter().map(text).collect::<Vec<_>>(),
                    asserted.iter().map(text).collect::<Vec<_>>()
                )
            };
            let Ok(result) = result else {
                panic!("{}", context());
            };
            changes += 1;
            let expected = closure(&after);
            if cached {
                if let Some(program) = &result.program {
                    cache = Some(program.clone());
                }
            } else {
                cache = None;
            }
            {
                let removal: HashSet<Triple> = result.remove.iter().copied().collect();
                let mut maintained: Vec<Triple> = stack
                    .iter()
                    .copied()
                    .filter(|f| !removal.contains(f))
                    .chain(result.insert.iter().copied())
                    .collect();
                maintained.sort_unstable();
                maintained.dedup();
                if maintained != expected.derived {
                    let text = |t: &Triple| {
                        let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
                        format!("{s} {p} {o}")
                    };
                    let missing: Vec<String> = expected
                        .derived
                        .iter()
                        .filter(|f| maintained.binary_search(f).is_err())
                        .map(text)
                        .collect();
                    let extra: Vec<String> = maintained
                        .iter()
                        .filter(|f| expected.derived.binary_search(f).is_err())
                        .map(text)
                        .collect();
                    panic!("{}\nmissing {missing:#?}\nextra {extra:#?}", context());
                }
                inserted += result.insert.len() as u64;
                removed += result.remove.len() as u64;
                // Reported violations: all of them are violations of the new state,
                // and every violation the old state didn't have is reported.
                let new_state: HashSet<(&str, &[u64])> = expected.violations.iter().collect();
                let old_state: HashSet<(&str, &[u64])> = before.violations.iter().collect();
                let reported: HashSet<(&str, &[u64])> = result.violations.iter().collect();
                assert!(
                    reported.is_subset(&new_state),
                    "{}\n{reported:?}",
                    context()
                );
                for violation in new_state.difference(&old_state) {
                    let (rule, bindings) = *violation;
                    let terms: Vec<&str> = bindings.iter().map(|&id| vocabulary.text(id)).collect();
                    assert!(
                        reported.contains(violation),
                        "{}\nunreported {rule} {terms:?}",
                        context(),
                    );
                }
                inferred = maintained;
            }
            asserted = after;
            before = expected;
        }
        witnessed.insert((ruleset.name(), recompute, cached));
    }
    // Four changes a case, for every case drawn (at least the planned ones).
    assert!(
        changes % 4 == 0 && changes >= cases * 4,
        "{changes} changes"
    );
    assert!(
        covered(inserted, removed),
        "{inserted} inserted, {removed} removed"
    );
    if pinned {
        for case in 0..6 * (super::rulesets::ALL.len() as u64 - 1) {
            let (ruleset, recompute, cached) = recipe(case);
            assert!(witnessed.contains(&(ruleset.name(), recompute, cached)));
        }
    }
    if pinned {
        families.assert_complete();
    }
}

/// The batch store's in-place drivers ([`Source::scan_range`]) visit exactly what a scan
/// of the same pattern and segment visits, in the same order, however the positions are
/// split into morsels: every shape of bound positions, every segment, an open predicate.
#[test]
fn in_place_drivers_visit_what_a_scan_visits() {
    use super::eval::{Seg, Source};
    let mut next = rng(0x5eed_d21e);
    for _ in 0..40 {
        let facts = |next: &mut dyn FnMut(usize) -> usize, n: usize| -> Vec<Triple> {
            (0..n)
                .map(|_| [next(12) as u64, 100 + next(3) as u64, next(12) as u64])
                .collect()
        };
        let mut store = batch::Store::new(facts(&mut next, 60));
        store.advance(facts(&mut next, 40));
        store.advance(facts(&mut next, 30));
        let term = |next: &mut dyn FnMut(usize) -> usize, base: u64, n: usize| {
            (next(2) == 0).then(|| base + next(n) as u64)
        };
        for _ in 0..30 {
            let pattern = [
                term(&mut next, 0, 12),
                term(&mut next, 100, 3),
                term(&mut next, 0, 12),
            ];
            for seg in [Seg::Delta, Seg::Old, Seg::All] {
                let poll = crate::eval::Poller::never();
                let mut scanned = Vec::new();
                store
                    .scan(pattern, seg, &poll, &mut |t| scanned.push(t))
                    .expect("never stopped");
                let len = store
                    .matches_len(pattern, seg, &poll)
                    .expect("never stopped")
                    .expect("the store indexes its matches");
                assert!(len >= scanned.len());
                let morsel = 1 + next(7);
                let mut ranged = Vec::new();
                for start in (0..len).step_by(morsel) {
                    let range = start..(start + morsel).min(len);
                    store
                        .scan_range(pattern, seg, range, &poll, &mut |t| ranged.push(t))
                        .expect("never stopped");
                }
                assert_eq!(ranged, scanned, "{pattern:?} {seg:?} morsel {morsel}");
            }
        }
    }
}

/// The B3a sweep's `NRESE_FUZZ_SEED=7` (case 211, step 1), kept as it was found: a
/// change deletes an equality of one class and inserts one that links it to another (with
/// its own members, unrelated to the deletion). The region a recompute takes must cover
/// both classes whole, followed through `owl:sameAs` in the state; one hop from the deleted
/// equality's ends missed the other class's members, and their reflexive `sameAs` stayed.
#[test]
fn a_recomputed_region_takes_in_the_classes_a_change_links() {
    use super::delta::policy::{Plan, Policy};
    use super::delta::{MemoryBase, Rules, update_with};
    let mut vocabulary = LocalVocabulary::default();
    let before = load(
        &mut vocabulary,
        r#"ex:C3 owl:equivalentClass ex:C2
ex:C0 owl:onProperty ex:p1
ex:C0 owl:someValuesFrom ex:C1
ex:p0 owl:propertyDisjointWith ex:p0
ex:p0 rdf:type owl:TransitiveProperty
ex:p0 rdf:type owl:AsymmetricProperty
ex:p0 owl:propertyChainAxiom _:l5a
ex:i0 owl:sameAs ex:i0
ex:i0 rdf:type ex:C3
ex:i0 ex:p3 ex:i4
ex:i2 ex:p1 ex:i4
ex:p1 rdf:type owl:FunctionalProperty
ex:p1 owl:propertyChainAxiom _:l7a
ex:p1 rdfs:domain ex:C3
ex:i4 rdf:type ex:C3
ex:i4 ex:p3 ex:i2
ex:i4 owl:differentFrom ex:i5
ex:p3 rdf:type owl:SymmetricProperty
ex:p2 rdfs:range ex:C3
ex:p2 owl:inverseOf ex:p2
ex:p2 owl:equivalentProperty ex:p1
_:l7a rdf:first ex:p3
_:l7a rdf:rest _:l7b
_:l7b rdf:rest rdf:nil
ex:C1 owl:intersectionOf _:l18a
ex:C1 owl:intersectionOf _:l33a
ex:C4 rdfs:subClassOf ex:C0
ex:C4 owl:complementOf ex:C1
_:l18a rdf:first ex:C3
_:l18a rdf:rest _:l18b
ex:i5 ex:p2 ex:i4
ex:i3 ex:p3 ex:i5
_:l33a rdf:rest _:l33b
_:l33b rdf:first ex:C4
_:l33b rdf:rest rdf:nil
ex:i1 ex:p1 ex:i2"#,
    );
    let insert = load(
        &mut vocabulary,
        r#"_:l7b rdf:first ex:p1
ex:C0 owl:allValuesFrom ex:C2
ex:p3 rdfs:subPropertyOf ex:p0
_:l18b rdf:rest rdf:nil
ex:C1 owl:onProperty ex:p3
ex:C1 owl:equivalentClass ex:C2
ex:i1 owl:sameAs ex:i2"#,
    );
    let delete = load(
        &mut vocabulary,
        r#"ex:p0 owl:propertyDisjointWith ex:p0
ex:p0 owl:propertyChainAxiom _:l5a
ex:i0 owl:sameAs ex:i0
ex:i2 ex:p1 ex:i4
ex:p1 owl:propertyChainAxiom _:l7a
ex:p2 rdfs:range ex:C3
_:l7a rdf:rest _:l7b
_:l7b rdf:rest rdf:nil
ex:C4 owl:complementOf ex:C1
ex:i3 ex:p3 ex:i5
_:l33a rdf:rest _:l33b"#,
    );
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let lists = ListVocabulary::new(&mut vocabulary);
    let schema = Schema::owl(&mut vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: Some(&lists),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let closure = |a: &[Triple]| batch::materialise(a, &rules, Some(&lists), &schema).derived;
    let mut asserted = before.clone();
    asserted.sort_unstable();
    asserted.dedup();
    let inferred = closure(&asserted);
    let mut after: Vec<Triple> = asserted
        .iter()
        .copied()
        .filter(|f| !delete.contains(f))
        .chain(insert.iter().copied())
        .collect();
    after.sort_unstable();
    after.dedup();
    let insert: Vec<Triple> = insert
        .into_iter()
        .filter(|f| !delete.contains(f) && inferred.binary_search(f).is_err())
        .collect();
    let stack: Vec<Triple> = inferred
        .iter()
        .copied()
        .filter(|f| after.binary_search(f).is_err())
        .collect();
    let base = MemoryBase::new(&after, &stack);
    for policy in [
        Policy::default(),
        Policy::forcing(Plan::Dred),
        Policy::forcing(Plan::Recompute),
    ] {
        let result = update_with(
            &base,
            &insert,
            &delete,
            compiled,
            None,
            crate::eval::NEVER,
            policy,
        )
        .unwrap();
        let removal: HashSet<Triple> = result.remove.iter().copied().collect();
        let mut maintained: Vec<Triple> = stack
            .iter()
            .copied()
            .filter(|f| !removal.contains(f))
            .chain(result.insert.iter().copied())
            .collect();
        maintained.sort_unstable();
        maintained.dedup();
        let expected = closure(&after);
        let text = |t: &Triple| {
            let [s, p, o] = t.map(|id| vocabulary.text(id).to_owned());
            format!("{s} {p} {o}")
        };
        let extra: Vec<String> = maintained
            .iter()
            .filter(|f| expected.binary_search(f).is_err())
            .map(text)
            .collect();
        let missing: Vec<String> = expected
            .iter()
            .filter(|f| maintained.binary_search(f).is_err())
            .map(text)
            .collect();
        assert!(
            extra.is_empty() && missing.is_empty(),
            "{policy:?}: extra {extra:?}, missing {missing:?}"
        );
    }
}

/// A thread's equality copies keep no room for copies a fact could have made but didn't
/// (#91, `abba-pr91-cost-r2`: replication's memory 1.035 times the uncharged copies' at
/// 20,000 classes of 10, the threads' chunks at 1.81 times their copies beside the joined
/// list). Here 1,000 facts that could each make 10,000 copies (a fact over a 100-identity
/// class twice, as eq-giant-split's) make one each, the others already stored: the chunk
/// holds its 1,000 copies within twice that, as a list grown by doubling does. Room for
/// every fact's whole bound held it at 20,000.
#[test]
fn equality_copies_keep_no_room_for_copies_not_made() {
    let budget = nrese_exec::Budget::unlimited();
    let (mut copies, mut scratch) = (
        nrese_exec::ChargedVec::new(&budget),
        nrese_exec::ChargedVec::new(&budget),
    );
    for fact in 0..1_000u64 {
        batch::append_copies(&mut copies, &mut scratch, 10_000, |out| {
            out.push([fact, 1, 2]);
        })
        .expect("unlimited");
    }
    assert_eq!(copies.len(), 1_000);
    assert!(
        copies.capacity() <= 2 * copies.len(),
        "{} copies in room for {}",
        copies.len(),
        copies.capacity()
    );
}

/// [`super::lists::Facts`] over a slice of facts, in their order.
struct SliceFacts<'a>(&'a [Triple]);

impl super::lists::Facts for SliceFacts<'_> {
    fn objects(&self, subject: u64, predicate: u64) -> Vec<u64> {
        let at = |t: &&Triple| t[0] == subject && t[1] == predicate;
        self.0.iter().filter(at).map(|t| t[2]).collect()
    }
    fn pairs(&self, predicate: u64) -> Vec<(u64, u64)> {
        let at = |t: &&Triple| t[1] == predicate;
        self.0.iter().filter(at).map(|t| (t[0], t[2])).collect()
    }
}

/// The closure of `text` under OWL 2 RL (replicated: every identity), with the input first.
fn replicated_closure(vocabulary: &mut LocalVocabulary, text: &str) -> (Vec<Triple>, Vec<Triple>) {
    let input = load(vocabulary, text);
    let rules = Ruleset::Owl2Rl.rules(vocabulary).unwrap();
    let lists = ListVocabulary::new(vocabulary);
    let schema = Schema::owl(vocabulary);
    let derived = batch::materialise(&input, &rules, Some(&lists), &schema).derived;
    let every = input.iter().chain(&derived).copied().collect();
    (input, every)
}

/// Table 4 eq-diff2 checks pairs from Table 3 walks, including the aliases
/// supplied by eq-rep-o. The former 64-walk threshold leaves no diagnostic.
#[test]
fn a_list_reads_member_pairs_across_aliased_walks() {
    let mut text = String::from(
        "_:d rdf:type owl:AllDifferent
         _:d owl:members _:l1
         _:l1 rdf:first ex:m1
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:m2
         _:l2 rdf:rest _:l3
         _:l3 rdf:first ex:m3
         _:l3 rdf:rest rdf:nil",
    );
    for m in 1..=3 {
        for i in 1..=4 {
            text.push_str(&format!("\nex:m{m} owl:sameAs ex:m{m}-alias{i}"));
        }
    }
    let mut vocabulary = LocalVocabulary::default();
    let input = load(&mut vocabulary, &text);
    let lists = ListVocabulary::new(&mut vocabulary);
    let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
    let schema = Schema::owl(&mut vocabulary);
    let close = |input: &[Triple]| batch::materialise(input, &rules, Some(&lists), &schema);
    let before = close(&input);
    assert!(before.violations.consistent());
    assert!(before.diagnostics.is_empty(), "{:?}", before.diagnostics);
    let mut input = input;
    input.extend(load(
        &mut vocabulary,
        "ex:m1-alias1 owl:sameAs ex:m3-alias4",
    ));
    assert!(
        !close(&input).violations.consistent(),
        "the aliased members clash"
    );
}

/// A list within the cap over its closure is read as the closure gives it, the written
/// facts aside. Spec: OWL 2 Profiles §4.3, `prp-spo1` and `eq-diff2`: with
/// `ex:altFirst rdfs:subPropertyOf rdf:first`, the `owl:AllDifferent` list `(ex:a ex:b)`
/// whose second cell is `ex:altFirst ex:c` is `(ex:a ex:c)` as well, so the list has two
/// member sequences and two `eq-diff2` checks (`ex:a`, `ex:b`) and (`ex:a`, `ex:c`); the
/// facts as written hold one sequence.
#[test]
fn a_list_within_the_cap_is_read_as_its_closure_gives_it() {
    let text = "ex:altFirst rdfs:subPropertyOf rdf:first
         _:d rdf:type owl:AllDifferent
         _:d owl:members _:l1
         _:l1 rdf:first ex:a
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:b
         _:l2 rdf:rest rdf:nil
         _:l2 ex:altFirst ex:c";
    let mut vocabulary = LocalVocabulary::default();
    let (_, every) = replicated_closure(&mut vocabulary, text);
    let lists = ListVocabulary::new(&mut vocabulary);
    let (rules, diagnostics) = super::lists::instantiate(&lists, &SliceFacts(&every));
    let checks = rules.iter().filter(|r| r.name == "eq-diff2").count();
    assert_eq!(
        checks, 2,
        "one eq-diff2 check per member sequence: {rules:?}"
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// Table 5 prp-spo2 composes the three edges even when eq-rep-o gives
/// their predicates 125 list walks.
#[test]
fn a_chain_with_many_aliased_walks_composes_its_edges() {
    let mut text = String::from(
        "ex:p owl:propertyChainAxiom _:l1
         _:l1 rdf:first ex:p1
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:p2
         _:l2 rdf:rest _:l3
         _:l3 rdf:first ex:p3
         _:l3 rdf:rest rdf:nil",
    );
    for p in 1..=3 {
        for i in 1..=4 {
            text.push_str(&format!("\nex:p{p} owl:sameAs ex:p{p}-alias{i}"));
        }
    }
    let mut v = LocalVocabulary::default();
    let (_, mut facts) = replicated_closure(&mut v, &text);
    // Add the path after equality has copied the cells' firsts.
    facts.extend(load(
        &mut v,
        "ex:a ex:p1 ex:b\nex:b ex:p2 ex:c\nex:c ex:p3 ex:d",
    ));
    let (derived, _) = both(&mut v, &facts);
    assert!(has(&mut v, &derived, "ex:a ex:p ex:d"));
}

/// Table 4 eq-diff2 forbids equating members of the same walk, including
/// a walk that uses an alternative first at either end.
#[test]
fn all_different_checks_a_walk_of_alternative_members() {
    let mut text = String::from(
        "_:d rdf:type owl:AllDifferent\n_:d owl:members _:l1\nex:m1b owl:sameAs ex:m7b",
    );
    for k in 1..=7 {
        let rest = match k {
            7 => "rdf:nil".to_owned(),
            _ => format!("_:l{}", k + 1),
        };
        text.push_str(&format!(
            "\n_:l{k} rdf:first ex:m{k}a\n_:l{k} rdf:first ex:m{k}b\n_:l{k} rdf:rest {rest}"
        ));
    }
    let (_, _, violations) = closure(&text);
    assert!(violations.iter().any(|v| v == "eq-diff2"), "{violations:?}");
}

/// A list past the cap is checked alike by the batch executor and the naive reference, from
/// its cells as written. Spec: OWL 2 Profiles §4.3, `eq-diff2`: `owl:AllDifferent` over
/// `(ex:m1 ex:m2 ex:m3)` and `ex:m1 owl:sameAs ex:m2` is inconsistent, however many aliases
/// the members have (four each: 125 member sequences over the replicated closure). Both
/// report it, and the same violations ([`closure`] compares them).
#[test]
fn a_list_past_the_cap_is_checked_alike_by_batch_and_naive() {
    let mut text = String::from(
        "_:d rdf:type owl:AllDifferent
         _:d owl:members _:l1
         _:l1 rdf:first ex:m1
         _:l1 rdf:rest _:l2
         _:l2 rdf:first ex:m2
         _:l2 rdf:rest _:l3
         _:l3 rdf:first ex:m3
         _:l3 rdf:rest rdf:nil
         ex:m1 owl:sameAs ex:m2",
    );
    for m in 1..=3 {
        for i in 1..=4 {
            text.push_str(&format!("\nex:m{m} owl:sameAs ex:m{m}-alias{i}"));
        }
    }
    let (_, _, violations) = closure(&text);
    assert!(violations.iter().any(|v| v == "eq-diff2"), "{violations:?}");
}

/// Over representatives, a list past the cap is checked from its cells as written, named by
/// the final classes. Spec: OWL 2 Profiles §4.3, `prp-spo1` and `eq-diff2`: with
/// `ex:alt rdfs:subPropertyOf rdf:first`, each of seven cells of an `owl:AllDifferent` list has
/// a second member (2^7 member sequences, past the cap); `ex:m1 owl:sameAs ex:m2` makes two
/// of its members, as written, the same: inconsistent. The members' aliases are named first,
/// so they are the classes' representatives, not the names as written; and the same with the
/// list's first cell, or its third, an alias's (`eq-rep-s`), whose cells as written are then a
/// member's.
#[test]
fn a_list_past_the_cap_over_representatives_is_checked_by_its_classes() {
    for head in ["", "ex:h owl:sameAs _:l1", "ex:h owl:sameAs _:l3"] {
        let mut text = format!(
            "{head}
         ex:a1 owl:sameAs ex:m1
         ex:a2 owl:sameAs ex:m2
         ex:alt rdfs:subPropertyOf rdf:first
         _:d rdf:type owl:AllDifferent
         _:d owl:members _:l1
         ex:m1 owl:sameAs ex:m2",
        );
        for k in 1..=7 {
            let rest = match k {
                7 => "rdf:nil".to_owned(),
                _ => format!("_:l{}", k + 1),
            };
            text.push_str(&format!(
                "\n_:l{k} rdf:first ex:m{k}\n_:l{k} rdf:rest {rest}\n_:l{k} ex:alt ex:o{k}"
            ));
        }
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, &text);
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let closure = super::representatives::materialise(&input, &rules, Some(&lists), &schema);
        assert!(
            closure.diagnostics.is_empty(),
            "{head}: {:?}",
            closure.diagnostics
        );
        let rules: Vec<&str> = closure.violations.iter().map(|(rule, _)| rule).collect();
        assert!(rules.contains(&"eq-diff2"), "{head}{rules:?}");
    }
}

/// A long list past the cap is checked as written by the long lists' index, and a class it names
/// twice as a short list's rules check it. Spec: OWL 2 Profiles §4.3, `cax-adc` (with
/// `prp-spo1` and `eq-rep-o`): an `owl:AllDisjointClasses` list of 101 classes (past the 100
/// checked pair by pair), seven of its cells with a second member through
/// `ex:alt rdfs:subPropertyOf rdf:first` (2^7 member sequences, past the cap); `ex:x` in its
/// 1st and 50th classes is inconsistent, and so is `ex:x` in `ex:A` where
/// `ex:A owl:sameAs ex:B` makes its 1st and 50th classes one; by replication and by
/// representatives.
#[test]
fn a_long_list_past_the_cap_is_checked_as_written_by_its_index() {
    let cases = [
        (
            "ex:C1",
            "ex:C50",
            "ex:x rdf:type ex:C1\nex:x rdf:type ex:C50",
        ),
        ("ex:A", "ex:B", "ex:x rdf:type ex:A\nex:A owl:sameAs ex:B"),
    ];
    for (first, fiftieth, data) in cases {
        let mut text = format!(
            "ex:alt rdfs:subPropertyOf rdf:first
             _:d rdf:type owl:AllDisjointClasses
             _:d owl:members _:l1
             {data}"
        );
        for k in 1..=101 {
            let member = match k {
                1 => first.to_owned(),
                50 => fiftieth.to_owned(),
                _ => format!("ex:C{k}"),
            };
            let rest = match k {
                101 => "rdf:nil".to_owned(),
                _ => format!("_:l{}", k + 1),
            };
            text.push_str(&format!(
                "\n_:l{k} rdf:first {member}\n_:l{k} rdf:rest {rest}"
            ));
            if k > 94 {
                text.push_str(&format!("\n_:l{k} ex:alt ex:Z{k}"));
            }
        }
        let (_, _, violations) = closure(&text);
        assert!(
            violations.iter().any(|v| v == "cax-adc"),
            "{first}: {violations:?}"
        );
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, &text);
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let reps = super::representatives::materialise(&input, &rules, Some(&lists), &schema);
        assert!(
            reps.diagnostics.is_empty(),
            "{first}: {:?}",
            reps.diagnostics
        );
        let rules: Vec<&str> = reps.violations.iter().map(|(rule, _)| rule).collect();
        assert!(rules.contains(&"cax-adc"), "{first}: {rules:?}");
    }
}

/// Table 5 prp-key merges the two instances with the same value for
/// each of their 128 properties, including when key predicates have aliases.
#[test]
fn a_long_aliased_key_matches_shared_values() {
    let mut text = String::from("ex:C owl:hasKey _:l1\nex:x rdf:type ex:C\nex:y rdf:type ex:C");
    for k in 1..=128 {
        let rest = match k {
            128 => "rdf:nil".to_owned(),
            _ => format!("_:l{}", k + 1),
        };
        text.push_str(&format!(
            "\n_:l{k} rdf:first ex:k{k}\n_:l{k} rdf:rest {rest}\nex:x ex:k{k} ex:v{k}\nex:y ex:k{k} ex:v{k}"
        ));
    }
    for k in 1..=7 {
        text.push_str(&format!("\nex:k{k} owl:sameAs ex:k{k}-alias"));
    }
    let (mut v, derived, _) = closure(&text);
    assert!(has(&mut v, &derived, "ex:x owl:sameAs ex:y"));
}

/// Over representatives, a list whose cells as written are past the cap once equality merges
/// two of them is checked from its cells as asserted, each node its own, its members named by
/// the final classes. Spec: OWL 2 Profiles §4.3, `cax-adc`: an `owl:AllDisjointClasses` list
/// written `(ex:A ex:B)` and `ex:x` in both is inconsistent, whatever else the graph holds.
/// Its second cell is the same as `ex:n`, which holds 64 more `rdf:first` values, so the
/// merged cell is past the cap as written too. The members' aliases are named first, so they
/// are the classes' representatives, not the names as written, and `ex:x` is typed by the
/// aliases; and the same with the axiom written with an alias of the list's first cell, which
/// has no cells of its own (the walk starts at a name equal to that head).
#[test]
fn a_list_whose_merged_cells_are_past_the_cap_is_checked_as_asserted() {
    for (alias, head) in [("", "_:l1"), ("ex:h owl:sameAs _:l1", "ex:h")] {
        let mut text = format!(
            "{alias}
             ex:a1 owl:sameAs ex:A
             ex:b1 owl:sameAs ex:B
             _:d rdf:type owl:AllDisjointClasses
             _:d owl:members {head}
             _:l1 rdf:first ex:A
             _:l1 rdf:rest _:l2
             _:l2 rdf:first ex:B
             _:l2 rdf:rest rdf:nil
             _:l2 owl:sameAs ex:n
             ex:n rdf:rest rdf:nil
             ex:x rdf:type ex:a1
             ex:x rdf:type ex:b1",
        );
        for k in 1..=64 {
            text.push_str(&format!("\nex:n rdf:first ex:N{k}"));
        }
        let mut vocabulary = LocalVocabulary::default();
        let input = load(&mut vocabulary, &text);
        let rules = Ruleset::Owl2Rl.rules(&mut vocabulary).unwrap();
        let lists = ListVocabulary::new(&mut vocabulary);
        let schema = Schema::owl(&mut vocabulary);
        let reps = super::representatives::materialise(&input, &rules, Some(&lists), &schema);
        let rules: Vec<&str> = reps.violations.iter().map(|(rule, _)| rule).collect();
        assert!(rules.contains(&"cax-adc"), "{head}: {rules:?}");
        assert!(
            reps.diagnostics.is_empty(),
            "{head}: {:?}",
            reps.diagnostics
        );
    }
}

/// Spec (cost, the `owl2-ql` row of reasoning-semantics.md: no rule reads an annotation,
/// at no cost where none is read): over a sub-property chain with no annotation property,
/// `owl2-ql`'s rules, guarded against annotation readings, derive the same closure with the
/// same work as the same rules without the guard: the same `prp-spo1` bindings (its instances
/// a closed family, reading none of their own output) and the same pairs read by the
/// transitive module (`scm-spo` handed to it).
#[test]
fn owl2_qls_annotation_guard_keeps_the_hierarchy_fast_paths() {
    use super::ir::Guard;
    let mut vocabulary = LocalVocabulary::default();
    let mut text = String::new();
    for i in 1..8 {
        text.push_str(&format!("ex:p{i} rdfs:subPropertyOf ex:p{}\n", i + 1));
        text.push_str(&format!("ex:p{i} rdf:type owl:ObjectProperty\n"));
    }
    for i in 0..20 {
        text.push_str(&format!("ex:x{i} ex:p1 ex:y{i}\n"));
        text.push_str(&format!("ex:u{i} ex:p4 ex:v{i}\n"));
    }
    let input = load(&mut vocabulary, &text);
    let guarded = Ruleset::Owl2Ql.rules_for(&mut vocabulary, &input).unwrap();
    let mut unguarded = guarded.clone();
    for rule in &mut unguarded {
        rule.guards
            .retain(|g| !matches!(g, Guard::NotAnnotation(..)));
    }
    assert_ne!(
        guarded, unguarded,
        "owl2-ql's rules carry the annotation guard"
    );
    let schema = Schema::owl(&mut vocabulary);
    let run = |rules: &[super::ir::Rule]| batch::materialise(&input, rules, None, &schema);
    let (with, without) = (run(&guarded), run(&unguarded));
    let work = |r: &batch::Materialisation| {
        (
            r.counters.bindings_by_rule.get("prp-spo1").copied(),
            r.counters.closure_pairs.iter().sum::<u64>(),
            r.transitive,
        )
    };
    assert_eq!(with.derived, without.derived, "the same closure");
    let what = "(prp-spo1 bindings, transitive pairs read, predicates closed transitively)";
    assert_eq!(work(&with), work(&without), "{what}");
}

const QL_ANNOTATION_HIERARCHY: &str = "
    ex:a rdf:type owl:AnnotationProperty
    ex:p rdfs:subPropertyOf ex:a
    ex:a rdfs:subPropertyOf ex:q
    ex:p rdfs:subPropertyOf ex:b
    ex:b rdfs:subPropertyOf ex:c
    ex:q rdfs:subPropertyOf ex:r
    ex:x ex:p ex:y";

/// The hierarchy shortcut closes the logical chain and ignores annotation edges,
/// whether the annotation would be the middle or an endpoint of a derivation.
#[test]
fn owl2_ql_hierarchy_fast_path_skips_annotation_edges() {
    let mut v = LocalVocabulary::default();
    let input = load(&mut v, QL_ANNOTATION_HIERARCHY);
    let rules = Ruleset::Owl2Ql.rules_for(&mut v, &input).unwrap();
    let schema = Schema::owl(&mut v);
    let result = batch::materialise(&input, &rules, None, &schema);
    assert_eq!(
        result.transitive, 2,
        "both hierarchies use the transitive module"
    );
    let derived = result.derived.into_iter().collect();
    assert!(has(&mut v, &derived, "ex:p rdfs:subPropertyOf ex:c"));
    assert!(has(&mut v, &derived, "ex:x ex:c ex:y"));
    for forbidden in [
        "ex:p rdfs:subPropertyOf ex:q",
        "ex:a rdfs:subPropertyOf ex:r",
        "ex:x ex:r ex:y",
    ] {
        assert!(!has(&mut v, &derived, forbidden), "{forbidden}");
    }
}

/// A commit's new and already present hierarchy pairs obey the same annotation guard.
#[test]
fn owl2_ql_hierarchy_update_skips_annotation_edges() {
    use super::delta::{self, MemoryBase};
    let mut v = LocalVocabulary::default();
    let input = load(&mut v, QL_ANNOTATION_HIERARCHY);
    let inserted = load(
        &mut v,
        "ex:s rdfs:subPropertyOf ex:p\nex:r rdfs:subPropertyOf ex:t\nex:c rdfs:subPropertyOf ex:a",
    );
    let rules = Ruleset::Owl2Ql.rules_for(&mut v, &input).unwrap();
    let schema = Schema::owl(&mut v);
    let closure = batch::materialise(&input, &rules, None, &schema);
    let update = delta::update(
        &MemoryBase::new(&input, &closure.derived),
        &inserted,
        &[],
        delta::Rules {
            rules: &rules,
            lists: None,
            schema: &schema,
            equality: None,
        },
        None,
    );
    let derived = update.insert.into_iter().collect();
    assert!(has(&mut v, &derived, "ex:s rdfs:subPropertyOf ex:c"));
    for forbidden in [
        "ex:s rdfs:subPropertyOf ex:a",
        "ex:a rdfs:subPropertyOf ex:t",
        "ex:b rdfs:subPropertyOf ex:a",
    ] {
        assert!(!has(&mut v, &derived, forbidden), "{forbidden}");
    }
}

/// Proof search must skip the annotation path, even when its endpoints also have an
/// asserted edge between them.
#[test]
fn owl2_ql_hierarchy_proofs_skip_annotation_edges() {
    use super::eval::{GroundProgram, Poller};
    let mut v = LocalVocabulary::default();
    let mut input = load(&mut v, QL_ANNOTATION_HIERARCHY);
    let blocked = load(&mut v, "ex:p rdfs:subPropertyOf ex:q")[0];
    let control = load(&mut v, "ex:p rdfs:subPropertyOf ex:c")[0];
    input.push(blocked);
    let rules = Ruleset::Owl2Ql.rules_for(&mut v, &input).unwrap();
    let schema = Schema::owl(&mut v);
    let source = batch::Store::new(input);
    let mut program = GroundProgram::default();
    program.ground(&source, &schema, &rules);
    let bodies = |fact| {
        program
            .derivation_bodies(&source, fact, usize::MAX, &Poller::never())
            .unwrap()
    };
    assert!(
        bodies(blocked).is_empty(),
        "annotation path supplied a proof"
    );
    assert!(!bodies(control).is_empty());
}

/// Over equality classes the guard can use a non-annotation member, even when
/// the representative is an annotation. An all-annotation class still blocks a path.
#[test]
fn owl2_ql_hierarchy_fast_path_reads_equality_classes() {
    let mut v = LocalVocabulary::default();
    let input = load(
        &mut v,
        "
        ex:a rdf:type owl:AnnotationProperty
        ex:d rdf:type owl:AnnotationProperty
        ex:e rdf:type owl:AnnotationProperty
        ex:a owl:sameAs ex:b
        ex:d owl:sameAs ex:e
        ex:p rdfs:subPropertyOf ex:a
        ex:b rdfs:subPropertyOf ex:q
        ex:p rdfs:subPropertyOf ex:d
        ex:e rdfs:subPropertyOf ex:r",
    );
    let rules = owl2_ql_with_equality(&mut v, &input);
    let schema = Schema::owl(&mut v);
    let closure = super::representatives::materialise(&input, &rules, None, &schema);
    let derived = closure.facts.into_iter().collect();
    assert!(has(&mut v, &derived, "ex:p rdfs:subPropertyOf ex:q"));
    assert!(!has(&mut v, &derived, "ex:p rdfs:subPropertyOf ex:r"));
}

fn owl2_ql_with_equality(v: &mut LocalVocabulary, input: &[Triple]) -> Vec<super::ir::Rule> {
    let mut rules = Ruleset::Owl2Ql.rules_for(v, input).unwrap();
    rules.extend(
        Ruleset::Owl2Rl
            .rules(v)
            .unwrap()
            .into_iter()
            .filter(|rule| rule.name.starts_with("eq-")),
    );
    rules
}

/// Guarded hierarchy closure over representatives, expanded back to every copy, agrees
/// with evaluating the original rules directly. In every seed a mixed class whose
/// representative is an annotation must link the chain. An all-annotation class may not.
#[test]
fn owl2_ql_hierarchy_over_representatives_matches_every_copy() {
    use std::fmt::Write as _;

    let mut next = rng(0x79cc_5162_a91d_74fe);
    let roles = 3 + next(4);
    let widths: Vec<_> = (0..roles).map(|_| 2 + next(2)).collect();
    let property = |role, member| format!("ex:p{role}-{member}");
    // Intern the annotation first so its non-annotation aliases cannot represent it.
    let mut text = String::from(
        "ex:p1-0 rdf:type owl:AnnotationProperty\n\
         ex:blocked rdf:type owl:AnnotationProperty\n\
         ex:blockedAlias rdf:type owl:AnnotationProperty\n\
         ex:blocked owl:sameAs ex:blockedAlias\n",
    );
    for (role, &width) in widths.iter().enumerate() {
        if role != 1 && next(3) != 0 {
            let annotation = property(role, next(width));
            writeln!(text, "{annotation} rdf:type owl:AnnotationProperty").unwrap();
        }
        for member in 1..width {
            let parent = next(member);
            let mut aliases = [property(role, parent), property(role, member)];
            if next(2) == 0 {
                aliases.swap(0, 1);
            }
            let [left, right] = aliases;
            writeln!(text, "{left} owl:sameAs {right}").unwrap();
        }
    }
    for role in 0..roles - 1 {
        let s = property(role, next(widths[role]));
        let o = property(role + 1, next(widths[role + 1]));
        writeln!(text, "{s} rdfs:subPropertyOf {o}").unwrap();
    }
    let first = property(0, next(widths[0]));
    let last = property(roles - 1, next(widths[roles - 1]));
    writeln!(text, "{first} rdfs:subPropertyOf ex:blocked").unwrap();
    writeln!(text, "ex:blockedAlias rdfs:subPropertyOf {last}").unwrap();
    writeln!(text, "ex:x {first} ex:y").unwrap();

    let mut v = LocalVocabulary::default();
    let input = load(&mut v, &text);
    let rules = owl2_ql_with_equality(&mut v, &input);
    let mut expected: HashSet<_> = input.iter().copied().collect();
    expected.extend(materialise(&input, &rules, None).derived);
    let schema = Schema::owl(&mut v);
    let closure = super::representatives::materialise(&input, &rules, None, &schema);
    let expanded: HashSet<_> = closure
        .facts
        .iter()
        .flat_map(|&fact| closure.classes.expand(fact))
        .collect();
    assert!(
        expanded == expected,
        "guarded hierarchy differs from the every-copy closure\n\
         missing {:?}\nextra {:?}\n{text}",
        expected.difference(&expanded).take(8).collect::<Vec<_>>(),
        expanded.difference(&expected).take(8).collect::<Vec<_>>()
    );
}
