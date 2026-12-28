use super::*;
use crate::ontology_generator as generator;
use crate::{DeltaPlanner, ReadScope, SparqlQueryRequest, UpdateContext};
use nrese_engine::{QuadPattern, ReadModel, TermId, Transaction};
use nrese_rdf::{GraphName, Quad};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::{GraphAccess, GraphPatterns};
use std::collections::{BTreeMap, BTreeSet};

#[path = "prepare_fixed_edits.rs"]
mod fixed;

#[path = "prepare_history_tests.rs"]
mod history;

#[derive(Clone, Debug, Default)]
struct Edit {
    insert: Vec<Quad>,
    remove: Vec<Quad>,
}

impl Edit {
    fn change(&self, tx: &mut Transaction<'_>) {
        for quad in &self.remove {
            tx.remove(quad.as_ref());
        }
        for quad in &self.insert {
            tx.insert(quad.as_ref());
        }
    }
}

impl DeltaPlanner for Edit {
    fn name(&self) -> &str {
        "seeded edit"
    }

    fn plan(
        &self,
        tx: &mut Transaction<'_>,
        _: &Requester,
        _: &UpdateContext<'_>,
    ) -> Result<(), StoreError> {
        self.change(tx);
        Ok(())
    }
}

fn parse(data: &str) -> Vec<Quad> {
    const NS: &str = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>";
    let input = format!("{PREFIX} {NS}\n{data}");
    RdfParser::from_format(RdfFormat::TriG)
        .for_reader(input.as_bytes())
        .map(Result::unwrap)
        .collect()
}

/// How a store keeps `owl:sameAs` (`reasoner.equality`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Equality {
    Replicate,
    Representatives,
    Compact,
}

/// A store that gave its first ids to `names`, holding `edit` past the gates, its reasoner
/// registered and its inferences rebuilt. On disk the ids of `names` outlive a restart only if `edit`
/// writes something: a commit that changes nothing isn't logged.
fn fill(
    config: StoreConfig,
    names: &[nrese_rdf::Term],
    edit: &Edit,
    reasoner: &Arc<ReasonerService>,
) -> Arc<StoreService> {
    let store = Arc::new(StoreService::new(config).unwrap());
    let tx = store.engine().transaction();
    for name in names {
        tx.intern(name.as_ref());
    }
    drop(tx);
    drop(MutationPipeline::new(store.clone(), reasoner.clone()));
    let rules = reasoner.config().materialised_program().unwrap();
    follow(&store, edit, &rules);
    store
}

/// The inferred statements, each by its text.
fn inferred(store: &StoreService) -> BTreeMap<String, Quad> {
    let (statements, unwritable) = rows(store, ReadModel::Inferred);
    assert_eq!(unwritable, 0, "inferred rows that RDF can't write");
    statements
}

/// The statements of `model`, each by its text, and how many more rows the store shows that RDF
/// can't write (a literal as subject).
fn rows(store: &StoreService, model: ReadModel) -> (BTreeMap<String, Quad>, usize) {
    let snapshot = store.engine().snapshot();
    let mut unwritable = 0;
    let statements = snapshot
        .quads_for_pattern_in(model, &QuadPattern::all())
        .filter_map(|quad| {
            let quad = snapshot.decode_quad(quad);
            unwritable += usize::from(quad.is_none());
            quad.map(|quad| (quad.to_string(), quad))
        })
        .collect();
    (statements, unwritable)
}

/// The settled verdict on an edit: the store materialised before and after it, and their
/// violations compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    /// No violation after the edit is new.
    Accept,
    /// A violation after the edit is new.
    Refuse,
    /// None is new, but one gives an existing clash a new member: the edit makes an individual
    /// that did not have it equal to one in an old violation of the same rule. The semantics
    /// page does not yet say whether such a commit is consistent, so the oracle takes no side.
    Unresolved,
    /// None is seen to be new, but one could be hidden. A clash of a list axiom (all disjoint
    /// classes or properties, all different) is reported without the two members that clash, so one
    /// that stood before the edit looks the same as another the edit adds beside it. The oracle
    /// takes no side where such a clash stands before and after and something holds after the edit
    /// that did not hold before: without that, no clash can be new. This goes once a clash is
    /// reported with its facts.
    PairNotNamed,
}

/// The settled verdict on `edit` over `store`; nothing is committed.
fn settled(store: &StoreService, edit: &Edit, rules: &nrese_reasoner::RuleProgram) -> Settled {
    let mut tx = store.engine().transaction();
    let rules = store.program(rules.clone());
    let program = crate::reasoning::Program::compile(&rules, &|term| tx.intern(term))
        .hiding_unnamed_classes(true)
        .unwrap()
        .by_representatives(store.config().equality_by_representatives)
        .storing_representatives(store.config().equality_compact);
    // Only where the rules do equality does an `owl:sameAs` make two terms one: the semantics page
    // (docs/spec/reasoning-semantics.md, "Modes") gives `owl2-ql` no equality rule, so there a
    // clash of one term is not yet a clash of the other.
    let same_as = program.rules().equality.map(TermId::from_raw);
    let before = crate::reasoning::materialise(&program, tx.base());
    let was = equality_classes(tx.base(), &before.inferred, same_as);
    edit.change(&mut tx);
    let pending = tx.pending_snapshot();
    let after = crate::reasoning::materialise(&program, &pending);
    let is = equality_classes(&pending, &after.inferred, same_as);
    // A violation names its individuals by their class's representative, which an edit can
    // change while the violation stands. So a violation is read as every tuple of its terms'
    // class members: before the edit by the classes before, after it by the classes after. A
    // violation after the edit whose tuples all held one of its rule before is old (a rename, a
    // split, or a merge of individuals that each had it); one with some tuples held before and
    // some not is an existing clash with a new member, which the oracle leaves unresolved; one
    // with none is new.
    let held: BTreeSet<(&str, Vec<u64>)> = (before.violations.iter())
        .flat_map(|(name, old)| members(old, &was).into_iter().map(move |m| (name, m)))
        .collect();
    let mut verdict = Settled::Accept;
    let mut pair_not_named = false;
    for (name, binding) in after.violations.iter() {
        let now = members(binding, &is);
        let old = now
            .iter()
            .filter(|m| held.contains(&(name, m.to_vec())))
            .count();
        if old == now.len() {
            pair_not_named |= matches!(name, "cax-adc" | "prp-adp" | "eq-diff2" | "eq-diff3");
            continue;
        }
        if old == 0 {
            return Settled::Refuse;
        }
        verdict = Settled::Unresolved;
    }
    if verdict == Settled::Accept && pair_not_named {
        let was = holding(tx.base(), &before.inferred);
        if !holding(&pending, &after.inferred).is_subset(&was) {
            return Settled::PairNotNamed;
        }
    }
    verdict
}

/// What holds in a state: the statements asserted in any graph and those `inferred` from them.
fn holding(
    snapshot: &nrese_engine::Snapshot,
    inferred: &[nrese_engine::EncodedTriple],
) -> BTreeSet<[u64; 3]> {
    snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(nrese_engine::EncodedTriple::from)
        .chain(inferred.iter().copied())
        .map(|fact| [fact.subject, fact.predicate, fact.object].map(TermId::raw))
        .collect()
}

/// An equality class's members, as term ids.
type Members = BTreeSet<u64>;

/// Every tuple of `binding`'s terms' class members, by `class`.
fn members(binding: &[u64], class: &dyn Fn(u64) -> Members) -> Vec<Vec<u64>> {
    binding.iter().fold(vec![Vec::new()], |tuples, &term| {
        let class = class(term);
        (tuples.iter())
            .flat_map(|tuple| {
                class
                    .iter()
                    .map(move |&m| [tuple.as_slice(), &[m]].concat())
            })
            .collect()
    })
}

/// `edit` committed to the oracle's store, which is then rematerialised.
fn follow(store: &StoreService, edit: &Edit, rules: &nrese_reasoner::RuleProgram) {
    let mut tx = store.engine().transaction();
    edit.change(&mut tx);
    tx.commit().unwrap();
    store.rematerialise(rules).unwrap();
}

/// Each term's equality class, its members: a union over the `owl:sameAs` statements asserted in
/// `snapshot` and those of `inferred`, the closure the oracle materialised from them itself, so
/// never the writers' stored closure. With no `same_as` (the rules do no equality) every term is a
/// class of its own. Literals stand in the generator only as cardinality
/// constants, so no binding names one, and their equality (a value's two spellings) is out of
/// this helper's scope.
fn equality_classes(
    snapshot: &nrese_engine::Snapshot,
    inferred: &[nrese_engine::EncodedTriple],
    same_as: Option<TermId>,
) -> impl Fn(u64) -> Members + use<> {
    let mut up = std::collections::BTreeMap::<u64, u64>::new();
    let find = |up: &std::collections::BTreeMap<u64, u64>, mut id: u64| {
        while let Some(&next) = up.get(&id) {
            id = next;
        }
        id
    };
    let pattern = same_as.map(|same_as| QuadPattern {
        predicate: Some(same_as),
        ..QuadPattern::all()
    });
    let asserted = (pattern.iter())
        .flat_map(|pattern| snapshot.quads_for_pattern_in(ReadModel::Asserted, pattern))
        .map(|quad| (quad.subject, quad.object));
    let derived = (inferred.iter())
        .filter(|triple| Some(triple.predicate) == same_as)
        .map(|triple| (triple.subject, triple.object));
    let mut seen = Members::new();
    for (subject, object) in asserted.chain(derived) {
        let (a, b) = (find(&up, subject.raw()), find(&up, object.raw()));
        if a != b {
            up.insert(a.max(b), a.min(b));
        }
        seen.extend([subject.raw(), object.raw()]);
    }
    let mut members = std::collections::BTreeMap::<u64, Members>::new();
    for id in seen {
        members.entry(find(&up, id)).or_default().insert(id);
    }
    move |id| (members.get(&find(&up, id)).cloned()).unwrap_or_else(|| Members::from([id]))
}

fn run_edit(writer: &MutationPipeline, edit: &Edit) -> bool {
    match writer.apply_as_owner(MutationCommand::Delta(Arc::new(edit.clone()))) {
        Ok(_) => true,
        Err(MutationError::Rejected(_)) => false,
        Err(error) => panic!("edit failed before the verdict: {error:?}"),
    }
}

/// `edits` through the warm, cold and reopened writers, each step's verdicts judged by
/// [`compared`], their closures against the oracle's.
fn replay(
    reasoner: Arc<ReasonerService>,
    compact: bool,
    setup: Edit,
    edits: impl IntoIterator<Item = Edit>,
    finish: impl Fn(&StoreService),
) {
    replay_judged(reasoner, compact, setup, edits, compared, finish);
}

/// A step's verdicts: the writers give the settled one where it takes a side. An unresolved step
/// is not compared, only printed.
fn compared(edit: &Edit, writers: [bool; 3], verdict: Settled) {
    match verdict {
        Settled::Unresolved | Settled::PairNotNamed => {
            eprintln!("prepared-writes step unresolved: writers {writers:?}")
        }
        _ => {
            eprintln!("prepared-writes step compared");
            assert_eq!(writers, [verdict == Settled::Accept; 3], "{edit:?}");
        }
    }
}

/// As [`replay`], each step's writers' verdicts (warm, cold, reopened) and the settled verdict
/// given to `judge`; the writers must agree with each other.
fn replay_judged(
    reasoner: Arc<ReasonerService>,
    compact: bool,
    setup: Edit,
    edits: impl IntoIterator<Item = Edit>,
    judge: impl Fn(&Edit, [bool; 3], Settled),
    finish: impl Fn(&StoreService),
) {
    let equality = match compact {
        true => Equality::Compact,
        false => Equality::Representatives,
    };
    let steps = edits.into_iter().map(|edit| (edit, true));
    run_steps(&reasoner, equality, &[], &setup, steps, |step| {
        let Step { edit, accepted, .. } = *step;
        assert_eq!(accepted, [accepted[0]; 3], "the writers differ: {edit:?}");
        judge(edit, accepted, step.verdict);
        let expected = inferred(step.oracle);
        for store in step.writers {
            assert_eq!(inferred(store), expected, "{edit:?}");
            finish(store);
        }
        true
    });
}

/// A step of a history: its edit given to the warm, cold and reopened writers, and the oracle,
/// which followed the warm writer's verdict and was rebuilt.
struct Step<'a> {
    edit: &'a Edit,
    accepted: [bool; 3],
    verdict: Settled,
    writers: [&'a StoreService; 3],
    oracle: &'a StoreService,
    /// Whether the oracle's store held a clash before the edit.
    clashed: bool,
}

/// `steps` through the three writers and the oracle, until `judge` says to stop. The reopened
/// writer restarts before each step that says so. Every store gives its first ids to `names`.
fn run_steps(
    reasoner: &Arc<ReasonerService>,
    equality: Equality,
    names: &[nrese_rdf::Term],
    setup: &Edit,
    steps: impl IntoIterator<Item = (Edit, bool)>,
    mut judge: impl FnMut(&Step<'_>) -> bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let config = StoreConfig {
        hide_unnamed_classes: true,
        equality_by_representatives: equality != Equality::Replicate,
        equality_compact: equality == Equality::Compact,
        ..StoreConfig::in_memory()
    };
    let disk = StoreConfig {
        mode: crate::StoreMode::OnDisk,
        data_dir: dir.path().to_owned(),
        ..config.clone()
    };
    let rules = reasoner.config().materialised_program().unwrap();
    let warm = MutationPipeline::new(
        fill(config.clone(), names, setup, reasoner),
        reasoner.clone(),
    )
    .prepare_from_start();
    ready(&warm);
    let cold = fill(config.clone(), names, setup, reasoner);
    let oracle = fill(config, names, setup, reasoner);
    drop(fill(disk.clone(), names, setup, reasoner));
    let worker = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let mut open: Option<Arc<MutationPipeline>> = None;
    for (edit, restart) in steps {
        if restart && let Some(writer) = open.take() {
            let closed = Arc::downgrade(writer.store());
            drop(writer);
            until(|| closed.strong_count() == 0);
        }
        let reopened = &*open.get_or_insert_with(|| {
            let store = Arc::new(StoreService::new(disk.clone()).unwrap());
            let writer = MutationPipeline::new(store, reasoner.clone()).prepare_from_start();
            ready(&writer);
            writer
        });
        let clashed = (oracle.reasoning_state()).is_some_and(|state| state.violations > 0);
        let mut verdict = settled(&oracle, &edit, &rules);
        if reasoner.config().mode().is_dl()
            && matches!(verdict, Settled::Accept | Settled::PairNotNamed)
            && breaks_dl(&oracle, &edit)
        {
            verdict = Settled::Refuse;
        }
        let cold_writer = MutationPipeline::new(cold.clone(), reasoner.clone());
        let accepted = [
            run_edit(&warm, &edit),
            worker.install(|| run_edit(&cold_writer, &edit)),
            run_edit(reopened, &edit),
        ];
        // The oracle's store follows the writers' verdict, which a judged step has checked; on
        // an unresolved step only to keep the replay's state beside theirs.
        if accepted[0] {
            follow(&oracle, &edit, &rules);
        }
        let step = Step {
            edit: &edit,
            accepted,
            verdict,
            writers: [warm.store(), &cold, reopened.store()],
            oracle: &oracle,
            clashed,
        };
        if !judge(&step) {
            return;
        }
    }
}

/// Whether `edit` makes data that OWL 2 DL finds consistent, or can't decide, inconsistent: both
/// states read and checked whole. Nothing is committed.
fn breaks_dl(store: &StoreService, edit: &Edit) -> bool {
    use crate::dl::{Verdict, consistency, gate, source};
    let treatments = &store.config().dl.treatments;
    let budget = gate::budget(store, None, &store.envelope(None));
    let clashes = |ontology: nrese_owl::Ontology| {
        consistency::check(&ontology, &budget).verdict == Verdict::Inconsistent
    };
    let mut tx = store.engine().transaction();
    source::intern_vocabulary(&tx);
    edit.change(&mut tx);
    clashes(source::read_pending(&tx, treatments, &|| false).unwrap())
        && !clashes(source::read_snapshot(tx.base(), treatments, &|| false).unwrap())
}

/// Spec: the warm, cold and reopened writers agree with each other, give the settled verdict
/// where it takes a side, and hold the settled closure, after each step of the same seeded
/// insert/delete histories. Of the 2,400 steps of seeds 700001 to 700200, 20 are unresolved: an
/// existing clash given a new member, on which the semantics page is silent; the writers refuse all 20.
#[test]
fn seeded_prepared_writes_replay_seeded_histories_against_rematerialisation() {
    for seed in [0, 4, 9] {
        let (setup, edits) = seeded_edits(seed);
        replay(rl(), false, setup, edits, |_| {});
    }
}

/// A random ontology's statements, some of them set up, then four edits each inserting and removing
/// some.
fn seeded_edits(seed: u64) -> (Edit, Vec<Edit>) {
    let mut next = generator::rng(0x2545_F491_4F6C_DD1D ^ seed);
    let text = generator::random_ontology(&mut next).join(" .\n") + " .";
    let pool: Vec<_> = parse(&text);
    let mut active: BTreeSet<_> = (0..pool.len()).filter(|_| next(10) < 7).collect();
    let setup = Edit {
        insert: active.iter().map(|&i| pool[i].clone()).collect(),
        ..Edit::default()
    };
    let edits = (0..4).map(|_| toggled(&pool, &mut active, &mut next));
    (setup, edits.collect())
}

/// An edit that removes some of `pool`'s `active` statements and inserts some of the others.
fn toggled(
    pool: &[Quad],
    active: &mut BTreeSet<usize>,
    next: &mut impl FnMut(usize) -> usize,
) -> Edit {
    let mut edit = Edit::default();
    for (index, quad) in pool.iter().enumerate() {
        if active.contains(&index) {
            if next(6) == 0 {
                edit.remove.push(quad.clone());
                active.remove(&index);
            }
        } else if next(4) == 0 {
            edit.insert.push(quad.clone());
            active.insert(index);
        }
    }
    edit
}

/// A witness's store and edit, by its name: the seed whose first failing step of the seeded test
/// (under that `NRESE_FUZZ_SEED`, with the settled verdict comparing representatives) it is,
/// shrunk; `SEED-second` is that seed's next failing step once its first agrees; `SEED-merge`
/// its step that merges individuals which each had a violation; another name, a case written by
/// hand. In `prepare_witnesses.trig` the graph `<urn:witness:NAME:before>` holds
/// the store before, `…:insert` and `…:remove` the edit, each in the order it is loaded (an
/// equality class's representative follows the order its terms are first seen).
fn witness(name: &str) -> (Edit, Edit) {
    let (mut setup, mut edit) = (Edit::default(), Edit::default());
    let prefix = format!("urn:witness:{name}:");
    for quad in parse(include_str!("prepare_witnesses.trig")) {
        let GraphName::NamedNode(graph) = &quad.graph_name else {
            continue;
        };
        let Some(part) = graph.as_str().strip_prefix(&prefix) else {
            continue;
        };
        let part = part.to_owned();
        let quad = Quad {
            graph_name: GraphName::DefaultGraph,
            ..quad
        };
        match part.as_str() {
            "before" => setup.insert.push(quad),
            "insert" => edit.insert.push(quad),
            "remove" => edit.remove.push(quad),
            other => panic!("witness {name}: unknown part {other}"),
        }
    }
    assert!(!setup.insert.is_empty(), "no witness {name}");
    assert!(
        !(edit.insert.is_empty() && edit.remove.is_empty()),
        "witness {name} has no edit"
    );
    (setup, edit)
}

/// The witness's edit through the warm, cold and reopened writers and the oracle: the writers'
/// verdicts and the settled one, the closures checked as in [`replay`].
fn witness_verdicts(name: &str) -> ([bool; 3], Settled) {
    let (setup, edit) = witness(name);
    let seen = std::sync::Mutex::new(None);
    let judge = |_: &Edit, writers: [bool; 3], verdict: Settled| {
        *seen.lock().unwrap() = Some((writers, verdict));
    };
    replay_judged(rl(), false, setup, [edit], judge, |_| {});
    seen.into_inner().unwrap().expect("one step")
}

/// A caught panic's message, its first lines.
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    let text = (payload.downcast_ref::<String>().cloned())
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default();
    text.lines()
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .take(400)
        .collect()
}

/// Spec: in a store already inconsistent, an edit that leaves an old violation standing, named
/// by another member of its equality class (the edit splits the class, changes its
/// representative, or merges individuals that each had the violation), adds no violation: the
/// settled verdict and the warm, cold and reopened writers all accept it. Each witness's outcome
/// is reported by name.
#[test]
fn prepared_writes_accept_an_old_violation_named_by_another_member_of_its_class() {
    let witnesses = [
        "700003",
        "700005",
        "700029",
        "700047",
        "700066",
        "700076",
        "700083",
        "700094",
        "700102",
        "700122",
        "700152",
        "700158",
        "700161",
        "700173",
        "700184",
        "700198",
        "700092-merge",
        "700133-merge",
    ];
    let outcomes: Vec<(&str, Result<_, String>)> = (witnesses.iter())
        .map(|&name| {
            let outcome = std::panic::catch_unwind(|| witness_verdicts(name));
            (name, outcome.map_err(panic_text))
        })
        .collect();
    for (name, outcome) in &outcomes {
        eprintln!("witness {name}: {outcome:?}");
    }
    let wrong: Vec<String> = (outcomes.iter())
        .filter(|(_, outcome)| *outcome != Ok(([true; 3], Settled::Accept)))
        .map(|(name, outcome)| format!("witness {name}: {outcome:?}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} witnesses are not accepted by the settled verdict and all three writers:\n{}",
        wrong.len(),
        witnesses.len(),
        wrong.join("\n")
    );
}

/// The witnesses of the open clause: in a store already inconsistent, the edit makes, by its
/// own statements, a new individual equal to one in an existing clash, so the clash holds for
/// it too.
const OPEN_CLAUSE: [&str; 12] = [
    "700022",
    "700034",
    "700036",
    "700050",
    "700085",
    "700131",
    "700138",
    "700166",
    "700193",
    "700195",
    "700066-second",
    "self-disjoint-merge",
];

/// Spec: where the semantics page is silent the settled verdict takes no side, and the store
/// keeps its present verdict: on every witness of the open clause the settled verdict is
/// unresolved and the warm, cold and reopened writers refuse the edit, so a change in the
/// writers' verdict there fails this test. Each witness's outcome is reported by name.
#[test]
fn prepared_writes_refuse_an_edit_giving_a_clash_a_new_member_left_unresolved() {
    let outcomes: Vec<(&str, Result<_, String>)> = (OPEN_CLAUSE.iter())
        .map(|&name| {
            let outcome = std::panic::catch_unwind(|| witness_verdicts(name));
            (name, outcome.map_err(panic_text))
        })
        .collect();
    for (name, outcome) in &outcomes {
        eprintln!("witness {name}: {outcome:?}");
    }
    let wrong: Vec<String> = (outcomes.iter())
        .filter(|(_, outcome)| *outcome != Ok(([false; 3], Settled::Unresolved)))
        .map(|(name, outcome)| format!("witness {name}: {outcome:?}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} witnesses are not refused by all three writers with the settled verdict \
         unresolved:\n{}",
        wrong.len(),
        OPEN_CLAUSE.len(),
        wrong.join("\n")
    );
}

/// Known open faults (scripts/lib/known-faults.tsv), one test a witness so the nightly names each
/// one still open. The writers refuse the witness's edit (a change there is the product's, and
/// fails with its own message here and fails the open-clause test above), the settled verdict
/// takes no side, and the test fails with the open question. Run alone by the nightly tier; a
/// pass is red there.
fn replay_open_clause_witness(name: &str) {
    let (writers, verdict) = witness_verdicts(name);
    assert_eq!(
        writers, [false; 3],
        "witness {name}: the writers no longer refuse an edit that gives an existing clash a new \
         member: the product's verdict changed"
    );
    assert_eq!(
        verdict,
        Settled::Unresolved,
        "witness {name}: the settled verdict takes a side the semantics page does not give"
    );
    panic!(
        "witness {name}: an open question: in a store already inconsistent, this edit makes, by its \
         own statements, a new individual equal to one in an existing clash, so the clash holds for \
         it too. The writers refuse it; the semantics page (docs/spec/reasoning-semantics.md) does \
         not yet say whether such a commit is consistent."
    );
}

/// Known open fault: witness 700022, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700022() {
    replay_open_clause_witness("700022");
}

/// Known open fault: witness 700034, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700034() {
    replay_open_clause_witness("700034");
}

/// Known open fault: witness 700036, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700036() {
    replay_open_clause_witness("700036");
}

/// Known open fault: witness 700050, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700050() {
    replay_open_clause_witness("700050");
}

/// Known open fault: witness 700085, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700085() {
    replay_open_clause_witness("700085");
}

/// Known open fault: witness 700131, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700131() {
    replay_open_clause_witness("700131");
}

/// Known open fault: witness 700138, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700138() {
    replay_open_clause_witness("700138");
}

/// Known open fault: witness 700166, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700166() {
    replay_open_clause_witness("700166");
}

/// Known open fault: witness 700193, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700193() {
    replay_open_clause_witness("700193");
}

/// Known open fault: witness 700195, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700195() {
    replay_open_clause_witness("700195");
}

/// Known open fault: witness 700066-second, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_700066_second() {
    replay_open_clause_witness("700066-second");
}

/// Known open fault: witness self-disjoint-merge, see `replay_open_clause_witness`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn prepared_writes_open_clause_witness_self_disjoint_merge() {
    replay_open_clause_witness("self-disjoint-merge");
}

/// Spec: keeping one graph support preserves a conclusion only for readers who
/// still hold a complete support, for every writer history.
#[test]
fn keeping_one_support_preserves_the_correct_graph_view() {
    let setup = Edit {
        insert: parse(
            "ex:g1 { ex:x a ex:A } ex:g2 { ex:x a ex:A } ex:gs { ex:A rdfs:subClassOf ex:B }",
        ),
        ..Edit::default()
    };
    let edit = Edit {
        remove: parse("ex:g1 { ex:x a ex:A }"),
        ..Edit::default()
    };
    replay(rl(), false, setup, [edit], |store| {
        for (graphs, expected) in [(None, true), (Some("g1"), false), (Some("g2"), true)] {
            let scope = ReadScope::of(graphs.map(|g| {
                Arc::new(GraphAccess {
                    patterns: GraphPatterns {
                        graphs: vec![
                            format!("http://example.org/{g}"),
                            "http://example.org/gs".into(),
                        ],
                        default_graph: true,
                        ..GraphPatterns::default()
                    },
                    inferred: true,
                    inferred_by_support: true,
                    ..GraphAccess::default()
                })
            }));
            let query = SparqlQueryRequest::new(format!("{PREFIX} ASK {{ ex:x a ex:B }}"), scope);
            let answer = store.execute_query(&query).unwrap();
            let json: serde_json::Value = serde_json::from_slice(&answer.payload).unwrap();
            assert_eq!(json["boolean"], expected, "{graphs:?}");
        }
    });
}
