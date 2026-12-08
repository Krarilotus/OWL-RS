//! With the QL assessment on, the reader allocates a k-ary list's pair expansion
//! only after admitting it against the scratch budget and, from a grain up, against the
//! process room read then. What it can't admit is refused before it is allocated.

use std::fmt::Write as _;

use nrese_exec::memory::{MemoryWatch, Reading, Unread};

use super::kernel::{CLASH_BUILT, ClashKey, Clause, Support};
use super::tests::{dataset, raw_quads};
use super::*;
use crate::{StoreConfig, StoreService};

/// Members of one IRI are 192 bytes long, so a 128-member list's name clones pass 2 MiB.
const K: usize = 128;
const TWO_MIB: usize = 2 << 20;
const LIMIT: u64 = 1 << 30;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Members {
    Classes,
    ObjectProperties,
    DataProperties,
}

fn long_iri(kind: char, i: usize) -> String {
    format!("http://example.com/{kind}{i:0172}")
}

/// `k` declared members of one n-ary disjointness, and `extra` as one more member: Turtle
/// statements that also serve as a SPARQL `INSERT DATA` body (with the `owl:` prefix).
pub(crate) fn disjoint_list(members: Members, k: usize, extra: &str) -> String {
    let (kind, declared, axiom) = match members {
        Members::Classes => ('c', "owl:Class", "owl:AllDisjointClasses"),
        Members::ObjectProperties => ('o', "owl:ObjectProperty", "owl:AllDisjointProperties"),
        Members::DataProperties => ('d', "owl:DatatypeProperty", "owl:AllDisjointProperties"),
    };
    let mut body = String::new();
    let mut list = String::new();
    for i in 0..k {
        let iri = long_iri(kind, i);
        write!(body, "<{iri}> a {declared} . ").unwrap();
        write!(list, "<{iri}> ").unwrap();
    }
    write!(body, "[] a {axiom} ; owl:members ( {list}{extra} ) .").unwrap();
    body
}

/// The class list with one more member, an existential restriction with a named filler:
/// the reader reads it as a witness (pairs, then its bridges).
fn witness_list() -> String {
    format!(
        "<http://example.com/p> a owl:ObjectProperty . <http://example.com/F> a owl:Class . {}",
        disjoint_list(
            Members::Classes,
            K,
            "[ a owl:Restriction ; owl:onProperty <http://example.com/p> ; \
             owl:someValuesFrom <http://example.com/F> ]",
        )
    )
}

/// The reader at `prepare` over `seed`, admitting against `scratch` and the process `room`.
fn prepared(
    seed: &str,
    scratch: &Budget,
    room: Option<&MemoryWatch>,
) -> StoreResult<admission::Prepared> {
    let snapshot = dataset([seed]);
    let ontology = source::read_snapshot(&snapshot, &Treatments::default(), &|| false).unwrap();
    let name = |term| match snapshot.decode(TermId::from_raw(term)).unwrap() {
        RdfTerm::NamedNode(iri) => iri.into_string(),
        term => term.to_string(),
    };
    let admit = admission::Admit { scratch, room };
    admission::prepare(&ontology, &name, &|| false, admit)
}

fn refused(result: StoreResult<admission::Prepared>, row: &str) -> nrese_exec::BudgetExceeded {
    let Err(error) = result else {
        panic!("{row}: prepared, not refused");
    };
    *error
        .memory_refusal()
        .unwrap_or_else(|| panic!("{row}: not a memory refusal: {error:?}"))
}

/// Contract D, proof 1: a schema write whose k-ary list's expansion the 2 MiB scratch
/// can't admit answers undecided for assessment memory, where the line decided it consistent.
fn list_past_the_scratch(members: Members) {
    let store = StoreService::new(StoreConfig {
        process_memory_bytes: crate::ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory().with_ql_consistency(crate::QlConsistency::On)
    })
    .unwrap();
    let mut initial = store.engine().transaction();
    for quad in raw_quads(":Item a owl:Class .") {
        initial.insert(quad.as_ref());
    }
    initial.commit().unwrap();
    let ruleset = nrese_reasoner::rulesets::Ruleset::Owl2Ql;
    store.rematerialise(ruleset).unwrap();
    let mut tx = store.engine().transaction();
    for quad in raw_quads(&disjoint_list(members, K, "")) {
        tx.insert(quad.as_ref());
    }
    let budget = Arc::new(Budget::new(TWO_MIB));
    let assessment = store
        .ql_candidate(Some(ruleset), &tx, &budget, || {
            AssessmentStop::new(&|| false, &|| false, None)
        })
        .unwrap()
        .expect("a QL candidate");
    assert_eq!(assessment.verdict(), Verdict::Undecided, "{members:?}");
    assert_eq!(
        assessment.report().causes,
        ["assessment-memory"],
        "{members:?}"
    );
}

#[test]
fn a_class_list_past_the_scratch_answers_assessment_memory() {
    list_past_the_scratch(Members::Classes);
}

#[test]
fn an_object_property_list_past_the_scratch_answers_assessment_memory() {
    list_past_the_scratch(Members::ObjectProperties);
}

#[test]
fn a_data_property_list_past_the_scratch_answers_assessment_memory() {
    list_past_the_scratch(Members::DataProperties);
}

/// Contract D, proof 1 (class witness, the lead's ruling of 14:05): a witness list's
/// clauses are allocated once, as admitted: its pairs and its bridges, and no capacity past
/// them, where the line's pushes doubled the buffer.
#[test]
fn a_witness_list_is_allocated_once_as_admitted() {
    // The restriction is one more member; its named filler gives three bridge clauses.
    let members = K + 1;
    let admitted = members * (members - 1) / 2 + 3;
    let prepared = prepared(&witness_list(), &Budget::unlimited(), None).unwrap();
    let clauses = &prepared
        .reading
        .premises
        .iter()
        .max_by_key(|premise| premise.clauses.len())
        .expect("the witness list's premise")
        .clauses;
    assert!(
        clauses.capacity() <= admitted,
        "{} clauses allocated, {admitted} admitted",
        clauses.capacity()
    );
    assert_eq!(
        clauses.len(),
        admitted,
        "the pairs and the bridges are kept"
    );
}

/// Contract D, proof 2: an `AllDifferent` whose expansion the scratch can't admit is
/// refused at the reader with the whole expansion's figure; the line prepared it. A blank
/// member has no row: the mapper's membership check diagnoses a blank in
/// `DifferentIndividuals` and the reader excludes the axiom, so no input reaches its
/// witness route.
#[test]
fn a_named_all_different_past_the_scratch_is_refused_at_prepare() {
    let members = (0..K)
        .map(|i| format!("<{}>", long_iri('i', i)))
        .collect::<Vec<_>>();
    let seed = format!(
        "[] a owl:AllDifferent ; owl:distinctMembers ( {} ) .",
        members.join(" ")
    );
    let refusal = refused(prepared(&seed, &Budget::new(TWO_MIB), None), "AllDifferent");
    let pairs = K * (K - 1) / 2;
    let clones = (K - 1) * K * 192;
    assert!(
        refusal.requested >= pairs * size_of::<Clause>() + clones,
        "{} requested",
        refusal.requested
    );
}

fn one_mib_of_room() -> Reading {
    Ok(LIMIT - (1 << 20))
}

fn unread() -> Reading {
    Err(Unread::Failed)
}

/// Contract D, proof 3: with a clear stop and no scratch limit, an expansion past the
/// process room read when it is admitted is refused by the watch's limit and room
/// (`room`, none where the reading failed at that call).
fn past_the_process_room(
    list: &str,
    read: fn() -> Reading,
    room: Option<usize>,
) -> nrese_exec::BudgetExceeded {
    let watch = MemoryWatch::with_reader(LIMIT, read);
    let refusal = refused(prepared(list, &Budget::unlimited(), Some(&watch)), "list");
    let limit = usize::try_from(LIMIT).unwrap();
    assert_eq!(
        (refusal.limit, refusal.shared, refusal.unread),
        (limit, true, room.is_none())
    );
    assert_eq!(refusal.used, limit - room.unwrap_or(0));
    assert!(
        refusal.requested > 1 << 20,
        "{} requested",
        refusal.requested
    );
    refusal
}

#[test]
fn a_class_list_past_the_process_room_is_refused_at_prepare() {
    let list = disjoint_list(Members::Classes, K, "");
    past_the_process_room(&list, one_mib_of_room, Some(1 << 20));
}

#[test]
fn a_class_list_whose_room_is_unread_is_refused_at_prepare() {
    let list = disjoint_list(Members::Classes, K, "");
    past_the_process_room(&list, unread, None);
}

#[test]
fn a_witness_list_past_the_process_room_is_refused_at_prepare() {
    past_the_process_room(&witness_list(), one_mib_of_room, Some(1 << 20));
}

#[test]
fn a_witness_list_whose_room_is_unread_is_refused_at_prepare() {
    past_the_process_room(&witness_list(), unread, None);
}

thread_local! {
    static ROOM_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The readings that find room before it drops.
    static ROOMY: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
}

/// Room for the expansion at the first [`ROOMY`] readings, then 512 KiB.
fn room_then_less() -> Reading {
    let reads = ROOM_READS.get();
    ROOM_READS.set(reads + 1);
    let room = if reads < ROOMY.get() {
        256 << 20
    } else {
        512 << 10
    };
    Ok(LIMIT - room)
}

/// The whole-store assessment of `at` with no scratch limit, admitting by `room`.
fn assessed(at: &Snapshot, room: Option<&MemoryWatch>) -> QlAssessment {
    let binding = Binding {
        budget: &Budget::unlimited(),
        unresolved: &BTreeSet::new(),
        custom_rules: false,
    };
    let hub_degree = crate::config::DEFAULT_QL_HUB_DEGREE;
    decide_kept(
        at,
        binding,
        &|| false,
        None,
        Arc::new(Budget::unlimited()),
        hub_degree,
        room,
    )
    .unwrap()
}

/// Contract D, proof 3, the reference collect (attack-d #4): a list whose expansion the
/// room admits, and whose clauses' reference buffer (past the grain at 513 members) the
/// next reading has no room for, is refused at that collect.
#[test]
fn a_class_list_whose_reference_collect_the_room_refuses_is_refused_at_prepare() {
    const MEMBERS: usize = 513;
    ROOM_READS.set(0);
    ROOMY.set(1);
    let list = disjoint_list(Members::Classes, MEMBERS, "");
    let refusal = past_the_process_room(&list, room_then_less, Some(512 << 10));
    let pairs = MEMBERS * (MEMBERS - 1) / 2;
    assert_eq!(refusal.requested, pairs * size_of::<&Clause>());
    assert_eq!(
        ROOM_READS.get(),
        2,
        "the expansion's reading, then the collect's"
    );
}

/// The compile's reference collect (review r1, non-blocking 6): the same list, whose
/// expansion and first collect the room admits and whose compile's collect the next reading
/// has no room for, answers undecided for assessment memory through the whole-store
/// assessment. A plain collect there decides it consistent.
#[test]
fn a_class_list_whose_compile_collect_the_room_refuses_answers_assessment_memory() {
    ROOM_READS.set(0);
    ROOMY.set(2);
    let at = dataset([disjoint_list(Members::Classes, 513, "")]);
    let watch = MemoryWatch::with_reader(LIMIT, room_then_less);
    let assessment = assessed(&at, Some(&watch));
    assert_eq!(assessment.verdict(), Verdict::Undecided);
    assert_eq!(assessment.report().causes, ["assessment-memory"]);
    assert_eq!(
        ROOM_READS.get(),
        3,
        "the expansion's reading, the first collect's, then the compile's"
    );
}

/// Outside a k-ary list's expansion the reader admits nothing (review r1, finding 3): a
/// subclass's existential whose filler is many long conjuncts, under a room its new clause
/// buffer fits in and its bridges' strings, already built, don't, is decided as with no
/// watch, as the line decides it.
#[test]
fn a_wide_existential_filler_is_decided_as_with_no_watch() {
    const CONJUNCTS: usize = 4096;
    assert!(
        CONJUNCTS * size_of::<Clause>() < 1 << 20,
        "the new buffer fits the room"
    );
    let mut seed =
        String::from(":A a owl:Class . :p a owl:ObjectProperty . :a a owl:NamedIndividual , :A . ");
    let mut filler = String::new();
    for i in 0..CONJUNCTS {
        let iri = format!("http://example.com/f{i:0380}");
        write!(seed, "<{iri}> a owl:Class . ").unwrap();
        write!(filler, "<{iri}> ").unwrap();
    }
    write!(
        seed,
        ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
         owl:someValuesFrom [ a owl:Class ; owl:intersectionOf ( {filler}) ] ] ."
    )
    .unwrap();
    let at = dataset([seed]);
    let unwatched = assessed(&at, None);
    let watch = MemoryWatch::with_reader(LIMIT, one_mib_of_room);
    let watched = assessed(&at, Some(&watch));
    assert_eq!(
        watched.verdict(),
        unwatched.verdict(),
        "{:?}",
        watched.report().causes
    );
    assert_eq!(watched.report().causes, unwatched.report().causes);
}

/// Contract D, proof 5: a list below the edge, under the same 2 MiB scratch, still
/// reports the clash of an individual typed in two of its members.
#[test]
fn a_list_below_the_edge_keeps_its_clash() {
    let at = dataset([":a a owl:Class . :b a owl:Class . :c a owl:Class . \
         [] a owl:AllDisjointClasses ; owl:members ( :a :b :c ) . :x a :a , :b ."]);
    let assessment = decide_kept(
        &at,
        Binding {
            budget: &Budget::new(TWO_MIB),
            unresolved: &BTreeSet::new(),
            custom_rules: false,
        },
        &|| false,
        None,
        Arc::new(Budget::unlimited()),
        crate::config::DEFAULT_QL_HUB_DEGREE,
        None,
    )
    .unwrap();
    assert_eq!(assessment.verdict(), Verdict::Inconsistent);
    let denials = assessment
        .clash()
        .expect("a clash")
        .keys
        .iter()
        .map(|key| key.denial.as_str())
        .collect::<Vec<_>>();
    assert!(
        denials.contains(&"disjoint classes <http://example.com/a> and <http://example.com/b>"),
        "{denials:?}"
    );
}

/// Contract C, proof 2: one individual typed in every member of a disjoint class list holds
/// one clash denial per pair, each bound into a key. Building them spends every denial and
/// every key on the assessment's countdown, which reads the stop each `POLL_UNITS` units, so
/// a stop that turns true inside that build ends the assessment there: no verdict, no
/// certificate, and no more than one interval built after it. A stop that never turns true
/// gives every pair's key, in order.
#[test]
fn a_stopped_clash_build_gives_no_verdict() {
    // Enough pairs that the build spans several intervals: each denial and key is one unit.
    const MEMBERS: usize = 128;
    let pairs = MEMBERS * (MEMBERS - 1) / 2;
    let interval = nrese_exec::POLL_UNITS as usize;
    assert!(
        pairs / 4 + interval < pairs,
        "a read falls inside each stopped row"
    );
    let classes = (0..MEMBERS)
        .map(|i| format!("<{}>", long_iri('c', i)))
        .collect::<Vec<_>>();
    let at = dataset([format!(
        "{} :x a {} .",
        disjoint_list(Members::Classes, MEMBERS, ""),
        classes.join(" , ")
    )]);
    let assess = |stop: &dyn Fn() -> bool| {
        CLASH_BUILT.set(0);
        let binding = Binding {
            budget: &Budget::unlimited(),
            unresolved: &BTreeSet::new(),
            custom_rules: false,
        };
        decide(&at, binding, stop)
    };

    // The members' names are padded to one length, so pair order is name order.
    let mut expected = KeySupports::new();
    for (i, left) in classes.iter().enumerate() {
        for right in &classes[i + 1..] {
            let key = ClashKey {
                denial: format!("disjoint classes {left} and {right}"),
                individuals: vec!["{<http://example.com/x>}".to_owned()],
            };
            expected.insert(key, [Support::Local].into());
        }
    }
    let decided = assess(&|| false).unwrap();
    assert_eq!(decided.verdict(), Verdict::Inconsistent);
    let proof = decided.clash().expect("a clash certificate");
    assert!(
        proof.keys.iter().eq(expected.keys()),
        "{} keys",
        proof.keys.len()
    );
    assert!(proof.supports == expected, "the supports differ");
    let built = 2 * pairs;
    assert_eq!(CLASH_BUILT.get(), built, "each pair's denial, then its key");

    // True only while the build runs, after `n` of its denials and keys: read nowhere else.
    for (row, n) in [("the denials", pairs / 4), ("the keys", pairs + pairs / 4)] {
        let result = assess(&move || (n..built).contains(&CLASH_BUILT.get()));
        assert!(
            matches!(result, Err(StoreError::MaterialisationCancelled)),
            "{row}: {:?}",
            result.map(|assessment| assessment.verdict())
        );
        let after = CLASH_BUILT.get() - n;
        assert!(after <= interval, "{row}: {after} built after the stop");
    }
}
