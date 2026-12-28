//! A commit pays for what it changes. The recursion analysis over the ground program, whose
//! size follows the schema (one `owl:sameAs` partner read for each class and property it
//! links), is read only to keep an overdelete candidate that a non-recursive rule still
//! derives: a commit that deletes nothing reads none of it, and a delete that has a
//! candidate gets the same answer as a rematerialisation.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ontology_generator::rng;
use super::{load, test_cases};
use crate::batch::{self, Schema};
use crate::delta::policy::{Plan, Policy};
use crate::delta::{MemoryBase, Rules, VisitsBase, update_with};
use crate::eval::{Probe, Stopped, Visit};
use crate::ir::Triple;
use crate::lists::ListVocabulary;
use crate::rulesets::Ruleset;
use crate::vocabulary::LocalVocabulary;
use crate::witness::{Site, get};

/// The `owl:sameAs` facts of a [`chain`].
#[derive(Clone, Copy, Debug)]
enum Equal {
    /// None.
    Nothing,
    /// Two individuals, one of them a member of the chain's first class.
    Individuals,
    /// `ex:D` and `ex:E`, the class under the chain's second in `ex:D`'s place.
    Classes,
}

/// A subclass chain of `classes` classes under OWL 2 RL, with `ex:a` typed by the first
/// class and by `ex:D`, under the chain's second class (by its own superclass, or with
/// [`Equal::Classes`] through its equality with `ex:E` and `ex:E`'s): deleting `ex:a`'s
/// first type leaves its type of the second class derived without the first.
fn chain(vocabulary: &mut LocalVocabulary, classes: usize, equal: Equal) -> Vec<Triple> {
    let mut text: Vec<String> = (0..classes)
        .map(|i| format!("ex:C{i} rdfs:subClassOf ex:C{}", i + 1))
        .collect();
    text.push("ex:a rdf:type ex:C0".to_owned());
    text.push("ex:a rdf:type ex:D".to_owned());
    let place: &[&str] = match equal {
        Equal::Nothing => &["ex:D rdfs:subClassOf ex:C1"],
        Equal::Individuals => &[
            "ex:D rdfs:subClassOf ex:C1",
            "ex:b owl:sameAs ex:c",
            "ex:b rdf:type ex:C0",
        ],
        Equal::Classes => &["ex:D owl:sameAs ex:E", "ex:E rdfs:subClassOf ex:C1"],
    };
    text.extend(place.iter().map(|line| (*line).to_owned()));
    let mut asserted = load(vocabulary, &text.join("\n"));
    asserted.sort_unstable();
    asserted
}

/// One commit of `inserted` and `deleted` over `asserted` and its closure, under DRed, by
/// OWL 2 RL or by `custom` rules (in the rule syntax, without lists): the maintained inferred
/// stack against a rematerialisation's, and the partner reads it took on this thread.
fn commit(
    vocabulary: &mut LocalVocabulary,
    custom: Option<&str>,
    asserted: &[Triple],
    inserted: &[Triple],
    deleted: &[Triple],
) -> (Vec<Triple>, Vec<Triple>, u64) {
    let rules = match custom {
        None => Ruleset::Owl2Rl.rules(vocabulary).unwrap(),
        Some(text) => crate::ir::parse_rules(text, vocabulary).unwrap(),
    };
    let lists = custom.is_none().then(|| ListVocabulary::new(vocabulary));
    let schema = Schema::owl(vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: lists.as_ref(),
        schema: &schema,
        equality: crate::representatives::same_as(&rules, schema.same_as()),
    };
    let closure =
        |asserted: &[Triple]| batch::materialise(asserted, &rules, lists.as_ref(), &schema).derived;
    let before = closure(asserted);
    let mut after: Vec<Triple> = asserted
        .iter()
        .copied()
        .filter(|t| !deleted.contains(t))
        .chain(inserted.iter().copied())
        .collect();
    after.sort_unstable();
    after.dedup();
    let stack: Vec<Triple> = before
        .iter()
        .copied()
        .filter(|t| after.binary_search(t).is_err())
        .collect();
    // What the update is told is new to the state: neither asserted nor inferred before.
    let inserted: Vec<Triple> = (inserted.iter().copied())
        .filter(|t| before.binary_search(t).is_err())
        .collect();
    let base = MemoryBase::new(&after, &stack);
    let policy = Policy {
        force: Some(Plan::Dred),
        ..Policy::default()
    };
    let reads = get(Site::PartnerRead);
    let result = update_with(
        &base,
        &inserted,
        deleted,
        compiled,
        None,
        crate::eval::NEVER,
        policy,
    )
    .expect("never stopped");
    let reads = get(Site::PartnerRead) - reads;
    assert_eq!(result.policy.plan, Plan::Dred, "the plan forced");
    let removal: HashSet<Triple> = result.remove.iter().copied().collect();
    let mut maintained: Vec<Triple> = stack
        .into_iter()
        .filter(|t| !removal.contains(t))
        .chain(result.insert)
        .collect();
    maintained.sort_unstable();
    maintained.dedup();
    (maintained, closure(&after), reads)
}

/// An insert-only commit reads no `owl:sameAs` partners, whatever the schema's size: the
/// recursion analysis is not built where no candidate asks for a proof.
/// Chains of 10 and 100 classes in every tier. The analysis reads a partner for each class
/// and property it links, so built for any commit it reads some at 10 classes already (as
/// `a_delete_with_a_candidate_keeps_what_remains_derived` shows on the same chain): the
/// zero count, not the chain's length, is what a commit that pays for the schema fails.
#[test]
fn an_insert_reads_nothing_that_grows_with_the_schema() {
    for classes in [10, 100] {
        let mut vocabulary = LocalVocabulary::default();
        let asserted = chain(&mut vocabulary, classes, Equal::Nothing);
        let inserted = load(&mut vocabulary, "ex:w ex:value ex:v");
        let (maintained, expected, reads) =
            commit(&mut vocabulary, None, &asserted, &inserted, &[]);
        assert_eq!(maintained, expected, "{classes} classes: rematerialised");
        assert_eq!(reads, 0, "{classes} classes: partner reads of an insert");
    }
}

/// A delete that leaves no overdelete candidate (a fact no rule derives anything from)
/// reads no `owl:sameAs` partners either, whatever the schema's size.
/// Chains of 10 and 100 classes in every tier: the delete takes the overdeletion pass where
/// a candidate would build the analysis, and the zero count fails wherever it is built
/// without one (it reads partners at 10 classes already).
#[test]
fn a_delete_without_candidates_reads_nothing_that_grows_with_the_schema() {
    for classes in [10, 100] {
        let mut vocabulary = LocalVocabulary::default();
        let mut asserted = chain(&mut vocabulary, classes, Equal::Nothing);
        let deleted = load(&mut vocabulary, "ex:w ex:value ex:v");
        asserted.extend(deleted.iter().copied());
        asserted.sort_unstable();
        let (maintained, expected, reads) = commit(&mut vocabulary, None, &asserted, &[], &deleted);
        assert_eq!(maintained, expected, "{classes} classes: rematerialised");
        assert_eq!(
            reads, 0,
            "{classes} classes: partner reads of a delete without candidates"
        );
    }
}

/// A delete with a candidate that a non-recursive rule still derives keeps it, with or
/// without `owl:sameAs` facts in the store, between individuals or between classes (where
/// the kept derivation runs through the equality): the answer is a rematerialisation's, and
/// the recursion analysis was built for it.
#[test]
fn a_delete_with_a_candidate_keeps_what_remains_derived() {
    for equal in [Equal::Nothing, Equal::Individuals, Equal::Classes] {
        let mut vocabulary = LocalVocabulary::default();
        let asserted = chain(&mut vocabulary, 10, equal);
        let deleted = load(&mut vocabulary, "ex:a rdf:type ex:C0");
        let kept = load(&mut vocabulary, "ex:a rdf:type ex:C1")[0];
        let (maintained, expected, reads) = commit(&mut vocabulary, None, &asserted, &[], &deleted);
        assert!(expected.binary_search(&kept).is_ok(), "rematerialised");
        assert_eq!(maintained, expected, "{equal:?}");
        assert!(reads > 0, "{equal:?}: the analysis a candidate asks for");
    }
}

/// A candidate whose one remaining derivation runs back through an equality of classes is not
/// kept. Under the fixed rules `type(D) -> type(E)` and `type(C0) -> type(E)`, with the
/// equality rules over `D owl:sameAs E` (they copy `type(E)` to `type(D)`), deleting `ex:a`'s
/// only asserted type `C0` leaves it no type, as a rematerialisation does. Its types `E` and `D`
/// then derive each other only through that equality, which the recursion analysis reads as an
/// edge between the two classes: without it, `type(D) -> type(E)` counts as non-recursive and
/// keeps both.
#[test]
fn a_class_equality_is_an_edge_of_the_recursion_analysis() {
    let rules = "sym: (?a owl:sameAs ?b) -> (?b owl:sameAs ?a)
trans: (?b owl:sameAs ?c), (?a owl:sameAs ?b) -> (?a owl:sameAs ?c)
subject: (?x ?y ?z), (?x owl:sameAs ?w) -> (?w ?y ?z)
predicate: (?x ?y ?z), (?y owl:sameAs ?w) -> (?x ?w ?z)
object: (?x ?y ?z), (?z owl:sameAs ?w) -> (?x ?y ?w)
viaD: (?x rdf:type rdfs:D) -> (?x rdf:type rdfs:E)
viaC0: (?x rdf:type rdfs:C0) -> (?x rdf:type rdfs:E)";
    let mut vocabulary = LocalVocabulary::default();
    let mut asserted = load(
        &mut vocabulary,
        "rdfs:D owl:sameAs rdfs:E\nex:a rdf:type rdfs:C0",
    );
    asserted.sort_unstable();
    let deleted = load(&mut vocabulary, "ex:a rdf:type rdfs:C0");
    let typed = load(
        &mut vocabulary,
        "ex:a rdf:type rdfs:E\nex:a rdf:type rdfs:D",
    );
    let (maintained, expected, reads) =
        commit(&mut vocabulary, Some(rules), &asserted, &[], &deleted);
    assert!(
        reads > 0,
        "the analysis the candidate `ex:a rdf:type rdfs:E` asks for"
    );
    let kept: Vec<bool> = typed
        .iter()
        .map(|t| maintained.binary_search(t).is_ok())
        .collect();
    assert_eq!(kept, [false, false], "ex:a's types E and D kept");
    assert_eq!(maintained, expected, "rematerialised");
}

/// A base that counts the facts its scans deliver.
struct Delivered {
    base: MemoryBase,
    facts: AtomicUsize,
}

impl VisitsBase for Delivered {
    fn visit(&self, pattern: [Option<u64>; 3], visit: &mut Visit<'_, '_>) {
        let count = |_| {
            self.facts.fetch_add(1, Ordering::Relaxed);
            Ok(true)
        };
        visit.filtered(&count, |inner| self.base.visit(pattern, inner));
    }

    fn size(&self, pattern: [Option<u64>; 3], probe: Probe<'_, '_>) -> Result<usize, Stopped> {
        self.base.size(pattern, probe)
    }

    fn holds(&self, fact: Triple, probe: Probe<'_, '_>) -> Result<bool, Stopped> {
        self.base.holds(fact, probe)
    }

    fn asserts(&self, fact: Triple, probe: Probe<'_, '_>) -> Result<bool, Stopped> {
        self.base.asserts(fact, probe)
    }
}

/// `rdfs:p` transitive, `rdfs:q` below it, and `rdfs:s` below it and symmetric.
const TRANSITIVE: &str = "trans: (?x rdfs:p ?y), (?y rdfs:p ?z) -> (?x rdfs:p ?z)
below: (?x rdfs:q ?y) -> (?x rdfs:p ?y)
symmetric: (?x rdfs:s ?y) -> (?y rdfs:s ?x)
under: (?x rdfs:s ?y) -> (?x rdfs:p ?y)";

/// Deletes `deleted`, one `rdfs:q` edge, from the closure of `chains` separate chains of
/// `edges` such edges: the facts the update reads, and the pairs it removes.
fn delete_from_chains(chains: usize, edges: usize, deleted: &str) -> (usize, usize) {
    let mut vocabulary = LocalVocabulary::default();
    let rules = crate::ir::parse_rules(TRANSITIVE, &mut vocabulary).unwrap();
    let schema = Schema::owl(&mut vocabulary);
    let compiled = Rules {
        rules: &rules,
        lists: None,
        schema: &schema,
        equality: None,
    };
    let text: Vec<String> = (0..chains)
        .flat_map(|c| (0..edges).map(move |i| format!("ex:c{c}n{i} rdfs:q ex:c{c}n{}", i + 1)))
        .collect();
    let mut asserted = load(&mut vocabulary, &text.join("\n"));
    let deleted = load(&mut vocabulary, deleted);
    asserted.sort_unstable();
    let before = batch::materialise(&asserted, &rules, None, &schema).derived;
    asserted.retain(|t| !deleted.contains(t));
    let stack: Vec<Triple> = (before.iter().copied())
        .filter(|t| asserted.binary_search(t).is_err() && !deleted.contains(t))
        .collect();
    let base = Delivered {
        base: MemoryBase::new(&asserted, &stack),
        facts: AtomicUsize::new(0),
    };
    let policy = Policy {
        force: Some(Plan::Dred),
        ..Policy::default()
    };
    let never = crate::eval::NEVER;
    let result =
        update_with(&base, &[], &deleted, compiled, None, never, policy).expect("never stopped");
    assert_eq!(result.insert.len(), 0);
    (base.facts.into_inner(), result.remove.len())
}

/// Deleting an edge of a transitive property reads as much beside a thousand separate chains
/// of that property as beside ten: the pairs that can change are those of its own chain.
#[test]
fn a_delete_reads_only_its_own_part_of_a_transitive_property() {
    // The pairs from the two nodes before the edge to the three after it.
    let [few, many] = [10, 1000].map(|n| delete_from_chains(n, 4, "ex:c3n1 rdfs:q ex:c3n2"));
    assert_eq!((few.1, many.1), (6, 6));
    assert_eq!(few.0, many.0, "facts read beside 10 and 1000 chains");
}

/// Deleting the middle edge of one chain takes a quarter of the chain's squared length in
/// pairs, and reads in proportion: a round asks each node once for the pairs it has, not once
/// for each pair it loses. Twice the chain is four times the pairs, and so of the facts read.
#[test]
fn a_delete_from_the_middle_of_a_chain_reads_in_proportion_to_the_pairs_it_takes() {
    let [short, long] = [20, 40].map(|edges| {
        let middle = edges / 2;
        let deleted = format!("ex:c0n{} rdfs:q ex:c0n{middle}", middle - 1);
        delete_from_chains(1, edges, &deleted)
    });
    // From the middle edge's 10 (20) nodes before it to the 11 (21) after it.
    assert_eq!((short.1, long.1), (110, 420));
    assert!(
        long.0 < 5 * short.0,
        "facts read: {} for 110 pairs, {} for 420",
        short.0,
        long.0
    );
}

/// Commits that delete and insert edges of a transitive property at once, asserted for itself
/// or through a property below it, on cyclic graphs of eight nodes: the maintained pairs are
/// a rematerialisation's.
#[test]
fn seeded_edges_deleted_and_inserted_at_once_keep_a_transitive_property_closed() {
    let mut next = rng(0x5ec1_05ed);
    let mut both = 0;
    for case in 0..test_cases(300, 5000) {
        let mut vocabulary = LocalVocabulary::default();
        let edge = |next: &mut dyn FnMut(usize) -> usize| {
            let property = ["p", "q", "q", "s"][next(4)];
            format!("ex:n{} rdfs:{property} ex:n{}", next(8), next(8))
        };
        let mut edges: Vec<String> = (0..6 + next(8)).map(|_| edge(&mut next)).collect();
        edges.sort();
        edges.dedup();
        let deleted: Vec<String> = (0..1 + next(3))
            .map(|_| edges[next(edges.len())].clone())
            .collect();
        let mut inserted: Vec<String> = (0..next(3)).map(|_| edge(&mut next)).collect();
        inserted.retain(|e| !edges.contains(e));
        let mut facts = |lines: &[String]| {
            let mut facts = load(&mut vocabulary, &lines.join("\n"));
            facts.sort_unstable();
            facts.dedup();
            facts
        };
        let (asserted, added, removed) = (facts(&edges), facts(&inserted), facts(&deleted));
        let (_, before, _) = commit(&mut vocabulary, Some(TRANSITIVE), &asserted, &[], &[]);
        let (maintained, expected, _) = commit(
            &mut vocabulary,
            Some(TRANSITIVE),
            &asserted,
            &added,
            &removed,
        );
        let lost = |t: &Triple| expected.binary_search(t).is_err() && !added.contains(t);
        let gained = added.iter().any(|t| before.binary_search(t).is_err());
        let p = load(&mut vocabulary, "ex:x rdfs:p ex:x")[0][1];
        both += usize::from(gained && before.iter().any(|t| t[1] == p && lost(t)));
        assert_eq!(
            maintained, expected,
            "case {case}: {edges:?} without {deleted:?}, with {inserted:?}"
        );
    }
    assert!(both > 50, "cases that lose pairs and gain an edge: {both}");
}

/// The same under OWL 2 RL where the commit changes the property's declaration too: `ex:p` is
/// declared transitive itself, through a class below `owl:TransitiveProperty`, both ways or
/// not at all, before the commit and after it, each drawn. So a commit takes the declaration
/// away, gives it, takes it away while the class gives it back, or leaves it, always beside a
/// deleted and an inserted edge; many deleted edges are inserted again as the other property's.
///
/// A quarter of the cases are led to the third: the declaration comes back in the first round,
/// and the edge that closes a new pair, from a node that lost none, only in the second.
#[test]
fn seeded_a_declaration_lost_or_given_beside_changed_edges_keeps_a_transitive_property_closed() {
    const WAYS: [&str; 2] = ["ex:p rdf:type owl:TransitiveProperty", "ex:p rdf:type ex:S"];
    let mut next = rng(0x7a5_1e55);
    let (mut lost, mut given, mut regained) = (0, 0, 0);
    for case in 0..test_cases(200, 1500) {
        let edge = |next: &mut dyn FnMut(usize) -> usize| {
            let property = ["p", "q"][next(2)];
            format!("ex:n{} ex:{property} ex:n{}", next(6), next(6))
        };
        let mut edges: Vec<String> = (0..4 + next(6)).map(|_| edge(&mut next)).collect();
        edges.sort();
        edges.dedup();
        let mut deleted: Vec<String> = (0..1 + next(2))
            .map(|_| edges[next(edges.len())].clone())
            .collect();
        deleted.sort();
        deleted.dedup();
        let regains = next(4) == 0;
        let mut inserted = vec![edge(&mut next)];
        while edges.contains(&inserted[0]) {
            inserted[0] = edge(&mut next);
        }
        if regains {
            // From a node with no other edge to the start of a deleted one.
            let start = deleted[0].split(' ').next().unwrap();
            inserted[0] = format!("ex:n6 ex:p {start}");
        }
        for gone in &deleted {
            let other = match gone.contains(" ex:p ") {
                true => gone.replace(" ex:p ", " ex:q "),
                false => gone.replace(" ex:q ", " ex:p "),
            };
            let again = regains || next(2) == 0;
            if again && !edges.contains(&other) && !inserted.contains(&other) {
                inserted.push(other);
            }
        }
        // Which ways declare it, by bit.
        let (before, after) = match regains {
            true => (3, 2),
            false => (next(4), next(4)),
        };
        for (bit, way) in WAYS.into_iter().enumerate() {
            let [was, is] = [before, after].map(|ways| ways & (1 << bit) != 0);
            if was {
                edges.push(way.to_owned());
            }
            match (was, is) {
                (true, false) => deleted.push(way.to_owned()),
                (false, true) => inserted.push(way.to_owned()),
                _ => {}
            }
        }
        lost += usize::from(before != 0 && after == 0);
        given += usize::from(before == 0 && after != 0);
        regained += usize::from(before & 1 != 0 && after == 2);
        edges.push("ex:S rdfs:subClassOf owl:TransitiveProperty".to_owned());
        edges.push("ex:q rdfs:subPropertyOf ex:p".to_owned());
        let mut vocabulary = LocalVocabulary::default();
        let mut facts = |lines: &[String]| {
            let mut facts = load(&mut vocabulary, &lines.join("\n"));
            facts.sort_unstable();
            facts
        };
        let (asserted, added, removed) = (facts(&edges), facts(&inserted), facts(&deleted));
        let (maintained, expected, _) = commit(&mut vocabulary, None, &asserted, &added, &removed);
        assert_eq!(
            maintained, expected,
            "case {case}: {edges:?} without {deleted:?}, with {inserted:?}"
        );
    }
    assert!(
        lost > 15 && given > 15 && regained > 15,
        "declarations lost {lost}, given {given}, regained {regained}"
    );
}

/// Two changes a random draw may miss, under OWL 2 RL. An edge inserted beside a deleted one,
/// behind a node that lost nothing. And a deleted declaration that a class below
/// `owl:TransitiveProperty` still gives, where the edge that closes the new pair is derived
/// only once the property is transitive again.
#[test]
fn an_edge_beside_a_deleted_one_closes_a_transitive_property() {
    for (asserted, deleted, inserted, expected) in [
        (
            "ex:p rdf:type owl:TransitiveProperty\nex:u ex:p ex:a\nex:c ex:p ex:d\nex:d ex:p ex:e",
            "ex:c ex:p ex:d",
            "ex:a ex:p ex:b",
            "ex:u ex:p ex:b",
        ),
        (
            "ex:p rdf:type owl:TransitiveProperty\nex:p rdf:type ex:S
             ex:S rdfs:subClassOf owl:TransitiveProperty\nex:q rdfs:subPropertyOf ex:p
             ex:a ex:p ex:b",
            "ex:p rdf:type owl:TransitiveProperty\nex:a ex:p ex:b",
            "ex:x ex:p ex:a\nex:a ex:q ex:b",
            "ex:x ex:p ex:b",
        ),
    ] {
        let mut vocabulary = LocalVocabulary::default();
        let mut asserted = load(&mut vocabulary, asserted);
        asserted.sort_unstable();
        let deleted = load(&mut vocabulary, deleted);
        let inserted = load(&mut vocabulary, inserted);
        let pair = load(&mut vocabulary, expected)[0];
        let (maintained, rebuilt, _) =
            commit(&mut vocabulary, None, &asserted, &inserted, &deleted);
        assert!(rebuilt.binary_search(&pair).is_ok(), "rebuilt: {expected}");
        assert_eq!(maintained, rebuilt, "{expected}");
    }
}
