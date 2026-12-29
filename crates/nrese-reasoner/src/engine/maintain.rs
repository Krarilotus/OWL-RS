//! Maintenance of a transaction's inferred stack on a commit ([`super::maintain`]).

use std::collections::{BTreeSet, HashSet};
use std::ops::ControlFlow;
use std::sync::Arc;

use nrese_engine::{
    CountedSnapshot, EncodedQuad, EncodedTriple, GraphSelector, QuadPattern, ReadModel, Snapshot,
    TermId, TermKind, Transaction,
};
use nrese_exec::Budget;

use rayon::prelude::*;

use super::{Program, encode, pattern, storable, triple};
use crate::delta::{self, Base, MemoryBase, VisitsBase};
use crate::eval::{GroundProgram, OperationStop, Poller, Probe, Stopped, Visit};
use crate::ir::{Triple, Violations};
use crate::lists::ListDiagnostic;

/// A transaction's state as the delta executor reads it: the committed indexes (asserted
/// and inferred, any graph) without the pending deletes, plus the pending inserts, indexed
/// in memory. Scanning the transaction itself would filter every pending insert on each
/// lookup.
///
/// The committed state is read only counted ([`CountedSnapshot`]): every read's work in
/// the engine (its runs, merge steps, deleted copies, equality copies and class build)
/// counts on the reading task's poller, so a stop is seen within its interval whatever the
/// engine passes over (REAS-3, sweeps SW016–SW019).
pub struct EngineBase<'a> {
    snapshot: CountedSnapshot,
    inserts: MemoryBase,
    deletes: HashSet<EncodedQuad>,
    /// The ruleset's axioms (sorted): they count as asserted, so no deletion retracts them.
    axioms: &'a [Triple],
    axiom_predicates: HashSet<u64>,
}

impl<'a> EngineBase<'a> {
    pub fn new(tx: &'a Transaction<'_>, axioms: &'a [Triple]) -> Self {
        let inserts: Vec<Triple> = tx.inserted().map(triple).collect();
        let mut axiom_predicates = HashSet::new();
        for &[_, predicate, _] in axioms {
            axiom_predicates.insert(predicate);
        }
        Self {
            snapshot: tx.base().counted(),
            inserts: MemoryBase::new(&inserts, &[]),
            deletes: tx.deleted().collect(),
            axioms,
            axiom_predicates,
        }
    }

    /// Whether `fact` was in `model` before the transaction (any graph): one
    /// lookup, counted on `poll` before it is made; [`Stopped`] once `poll`
    /// has stopped, never a "not known" that would keep the fact.
    fn known_before(
        &self,
        model: ReadModel,
        fact: Triple,
        poll: &Poller<'_>,
    ) -> Result<bool, Stopped> {
        #[cfg(test)]
        crate::witness::add(crate::witness::Site::KnownBefore, 1);
        if poll.tick() {
            return Err(Stopped);
        }
        // Its work in the engine counted too (REAS-3, SW016), a deleted copy found as any.
        let found = self
            .snapshot
            .point_graphs(model, ids(fact), &|n| poll.visit(n), |_| {
                Ok(ControlFlow::Break(()))
            })?;
        Ok(found.is_break())
    }

    /// Whether `fact` is committed in `model` and not deleted by the change: each graph's
    /// copy it visits counted on `probe`, the deleted ones included;
    /// [`Stopped`] once that has stopped before a copy was found.
    fn committed(
        &self,
        model: ReadModel,
        fact: Triple,
        probe: Probe<'_, '_>,
    ) -> Result<bool, Stopped> {
        // The engine's work below each copy counted too (REAS-3, SW017).
        let [s, p, o] = ids(fact);
        let visit = |n| probe.visited(n);
        let found = self
            .snapshot
            .point_graphs(model, [s, p, o], &visit, |graph| {
                if !probe.units(1) {
                    return Err(Stopped);
                }
                Ok(
                    match self.deletes.contains(&EncodedQuad::new(s, p, o, graph)) {
                        true => ControlFlow::Continue(()),
                        false => ControlFlow::Break(()),
                    },
                )
            })?;
        Ok(found.is_break())
    }
}

/// `fact`'s terms.
fn ids(fact: Triple) -> [TermId; 3] {
    fact.map(TermId::from_raw)
}

/// Reads count as [`Base`] says: each quad a scan visits is a position, the deleted ones it
/// passes over skipped, and so is each axiom it checks; the inserts' on their store's. The
/// engine's own work below each quad counts on the same poller ([`CountedSnapshot`]); a scan
/// it stopped ends, which the scan's caller reads as stopped ([`Poller::ended`]).
impl VisitsBase for EngineBase<'_> {
    fn visit(&self, bound: [Option<u64>; 3], visit: &mut Visit<'_, '_>) {
        let poll = visit.poller();
        let reads = |n| poll.visit(n);
        for quad in self.snapshot.quads(
            ReadModel::Materialised,
            &pattern(bound, GraphSelector::Any),
            &reads,
        ) {
            let Ok(quad) = quad else {
                return;
            };
            let going = match self.deletes.contains(&quad) {
                true => visit.skip(),
                false => visit.fact(triple(quad)),
            };
            if !going {
                return;
            }
        }
        self.inserts.visit(bound, visit);
    }

    /// The engine's upper bound, its work counted on `probe` as it goes (under equality it
    /// weighs the stored matches, no copy made); [`Stopped`] where it stopped.
    fn size(&self, bound: [Option<u64>; 3], probe: Probe<'_, '_>) -> Result<usize, Stopped> {
        self.size_up_to(bound, usize::MAX, probe)
    }

    /// The committed upper bound asked up to `limit` (`CountedSnapshot::upper_bound`), plus
    /// the pending inserts (exact, in memory). An estimate, never a count: the planner's
    /// order follows it, never its results.
    fn size_up_to(
        &self,
        bound: [Option<u64>; 3],
        limit: usize,
        probe: Probe<'_, '_>,
    ) -> Result<usize, Stopped> {
        let committed = self.snapshot.upper_bound(
            ReadModel::Materialised,
            &pattern(bound, GraphSelector::Any),
            u64::try_from(limit).unwrap_or(u64::MAX),
            &|n| probe.visited(n),
        )?;
        // A bound past `u64` reads as its maximum: the sum saturates too, never wrapping to
        // a smaller estimate.
        Ok(usize::try_from(committed)
            .unwrap_or(usize::MAX)
            .saturating_add(self.inserts.size(bound, probe)?))
    }

    fn holds(&self, fact: Triple, probe: Probe<'_, '_>) -> Result<bool, Stopped> {
        Ok(self.inserts.holds(fact, probe)?
            || self.committed(ReadModel::Materialised, fact, probe)?)
    }

    fn asserts(&self, fact: Triple, probe: Probe<'_, '_>) -> Result<bool, Stopped> {
        Ok(self.inserts.holds(fact, probe)?
            || self.axioms.binary_search(&fact).is_ok()
            || self.committed(ReadModel::Asserted, fact, probe)?)
    }

    fn visit_asserted(&self, bound: [Option<u64>; 3], visit: &mut Visit<'_, '_>) {
        let poll = visit.poller();
        let reads = |n| poll.visit(n);
        for quad in self.snapshot.quads(
            ReadModel::Asserted,
            &pattern(bound, GraphSelector::Any),
            &reads,
        ) {
            let Ok(quad) = quad else {
                return;
            };
            let going = match self.deletes.contains(&quad) {
                true => visit.skip(),
                false => visit.fact(triple(quad)),
            };
            if !going {
                return;
            }
        }
        self.inserts.visit(bound, visit);
        if bound[1].is_some_and(|predicate| !self.axiom_predicates.contains(&predicate)) {
            return;
        }
        let matches = |fact: &Triple| {
            bound
                .iter()
                .zip(fact)
                .all(|(want, have)| want.is_none_or(|want| want == *have))
        };
        for axiom in self.axioms.iter() {
            #[cfg(test)]
            crate::witness::add(crate::witness::Site::AssertedAxiom, 1);
            let going = match matches(axiom) {
                true => visit.fact(*axiom),
                false => visit.skip(),
            };
            if !going {
                return;
            }
        }
    }
}

/// What [`maintain`] did to a transaction's inferred stack.
#[derive(Debug, Default)]
pub struct Maintenance {
    /// The consistency violations the change introduced, charged to its budget. A first load
    /// whose caller uses the rebuild's report has its verdict in
    /// [`Self::rebuilt_violations`] alone, and this is empty.
    pub violations: Violations,
    pub inserted: u64,
    pub removed: u64,
    pub rounds: usize,
    /// List axioms the change introduced that weren't instantiated.
    pub diagnostics: Vec<ListDiagnostic>,
    /// The ground program after the change, to reuse for the next commit.
    pub program: Option<GroundProgram>,
    /// What the maintenance policy weighed and did ([`delta::policy`]).
    pub work: delta::policy::Counts,
    /// Where the change installed a rebuilt closure and the caller uses its report
    /// ([`maintain_with`]'s `uses_rebuilt_report`): the rebuild's own violations, charged to
    /// the same budget. Over a state that had none, they are the change's new ones.
    pub rebuilt_violations: Option<Violations>,
    /// The change derived, or its rebuild holds, a fact equating a literal with another term
    /// (an `owl:sameAs` with a literal subject): dropped as no store holds it, so a later
    /// commit's statements miss its copies. Its absence says nothing of the state before.
    pub literal_equality: bool,
    /// The change derived a fact no store holds (a literal typed by a range), or was rebuilt, which
    /// doesn't tell: what goes on from the state it leaves can miss a clash through such a fact.
    pub unstored: bool,
}

/// Whether `base` holds an inverse property expression (`_:x owl:inverseOf :p`), OWL 2's
/// one property that is no IRI: the rules conclude facts with it as their predicate, which
/// no store holds ([`storable`]), whichever rule concludes them. That is a shown
/// `owl:inverseOf` statement with a blank endpoint. Its stored statements are read as
/// stored, each once, and no copy of one is made: a named graph's is read under its own
/// predicate, so it holds one where it is an `owl:inverseOf` statement with a blank
/// endpoint; one of the default graph over representatives stands for its copies, so it
/// holds one where an endpoint's class has a blank identity (each class looked through
/// once); any other one's copy over representatives stands for it. A copy hidden by an
/// assertion in a named graph has that assertion's terms, so the answer is the shown
/// statements'. Its reads, and each identity of a class it looks through, count on `poll`
/// (REAS-3), as [`EngineBase`]'s do; [`Stopped`] once that has stopped.
fn has_inverse_expression(base: &Snapshot, poll: &Poller<'_>) -> Result<bool, Stopped> {
    let iri = nrese_rdf::NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#inverseOf");
    let Some(inverse_of) = base.lookup(iri.into()) else {
        return Ok(false);
    };
    let reads = |n| poll.visit(n);
    let classes = base.equality_classes_visiting(&reads)?;
    let classes = classes.as_deref();
    let blank = |t: TermId| t.kind() == TermKind::BlankNode;
    // Whether each class looked through has a blank identity, by its representative.
    let mut blanks: std::collections::HashMap<TermId, bool> = Default::default();
    let mut stands_for_blank = |term: TermId| -> Result<bool, Stopped> {
        let Some(class) = classes.and_then(|c| c.class_of(term)) else {
            return Ok(blank(term));
        };
        let representative = TermId::from_raw(class[0]);
        if let Some(&found) = blanks.get(&representative) {
            return Ok(found);
        }
        let mut found = false;
        for part in class.chunks(nrese_exec::POLL_UNITS as usize) {
            if !poll.visit(part.len() as u64) {
                return Err(Stopped);
            }
            #[cfg(test)]
            crate::witness::add(crate::witness::Site::ClassIdentity, part.len() as u64);
            found = part.iter().any(|&m| blank(TermId::from_raw(m)));
            if found {
                break;
            }
        }
        blanks.insert(representative, found);
        Ok(found)
    };
    let representative = |t: TermId| classes.map_or(t, |c| c.representative(t));
    let stored = base.stored().counted();
    let mut predicates = vec![inverse_of];
    if representative(inverse_of) != inverse_of {
        predicates.push(representative(inverse_of));
    }
    for predicate in predicates {
        let mut pattern = QuadPattern::all();
        pattern.predicate = Some(predicate);
        for quad in stored.quads(ReadModel::Materialised, &pattern, &reads) {
            let quad = quad?;
            let canonical = [quad.subject, quad.predicate, quad.object]
                .into_iter()
                .all(|t| representative(t) == t);
            let holds = match quad.graph.is_default_graph() {
                false => {
                    quad.predicate == inverse_of && (blank(quad.subject) || blank(quad.object))
                }
                true => {
                    canonical && (stands_for_blank(quad.subject)? || stands_for_blank(quad.object)?)
                }
            };
            if holds {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Keeps the transaction's inferred stack equal to the closure of its asserted state,
/// given that it was before the transaction's changes: runs the delta executor and applies
/// its result.
///
/// `ground`, where given, is `program`'s ground program of the state before the transaction's
/// changes, from [`Program::ground_program`] or the commit before ([`Maintenance::program`]):
/// what an earlier commit found in that state isn't asked for again.
///
/// `stop` is polled throughout the reasoning; when it fires, [`delta::Interrupted`] is
/// returned and `tx`'s inferred stack may be partly updated: the caller drops `tx`.
pub fn maintain(
    program: &Program,
    ground: Option<&GroundProgram>,
    tx: &mut Transaction<'_>,
    stop: crate::eval::Stop<'_>,
) -> Result<Maintenance, delta::Interrupted> {
    maintain_within(program, ground, tx, stop, &crate::violations::unlimited())
}

/// [`maintain`], the consistency violations (the rules' and the datatype checks', and a
/// rebuild's) charged to `memory`: the operation's own part, whose refusal ends their list
/// and keeps the change inconsistent ([`Violations`]).
pub fn maintain_within(
    program: &Program,
    ground: Option<&GroundProgram>,
    tx: &mut Transaction<'_>,
    stop: crate::eval::Stop<'_>,
    memory: &Arc<Budget>,
) -> Result<Maintenance, delta::Interrupted> {
    maintain_with(
        program,
        ground,
        tx,
        &OperationStop::new(stop),
        memory,
        false,
    )
}

/// [`maintain_within`] as one operation under `operation`, whose memory limit and room its
/// caller chose ([`OperationStop::within`]): the equality copies are admitted by its room,
/// and once it fires, every part of the maintenance stops.
///
/// `uses_rebuilt_report`: the caller judges a rebuilt change by the rebuild's own report
/// ([`Maintenance::rebuilt_violations`]), so a first load makes no other.
pub fn maintain_with(
    program: &Program,
    ground: Option<&GroundProgram>,
    tx: &mut Transaction<'_>,
    operation: &OperationStop<'_>,
    memory: &Arc<Budget>,
    uses_rebuilt_report: bool,
) -> Result<Maintenance, delta::Interrupted> {
    // Axioms that need an inferred copy published by this commit.
    let mut missing_axioms: Vec<Triple> = Vec::new();
    // Unnamed classes left out: as the commit leaves them; one it makes consumable
    // needs a rematerialisation for the memberships left out so far.
    let (schema, revived) = if program.hide_unnamed_classes {
        let before = program.hidden_classes(tx.base());
        let after = program.hidden_classes(&tx.pending_snapshot());
        let revived = before.keys().any(|class| !after.contains_key(class));
        (program.schema.clone().hiding(after), revived)
    } else {
        (program.schema.clone(), false)
    };
    // A first load (no asserted fact before, nothing deleted): its closure is the whole
    // closure, so it is materialised once, by the batch executor, and its violations are
    // checked as the delta executor checks them, through the new facts only
    // ([`delta::introduced_violations`]): an axiom's violation from before stays tolerated.
    // The delta executor built one job per ground rule and copied each job's matches
    // before the round ran: a 250-class subclass chain with 400 individuals held 757 MiB in
    // a round that derived nothing, where a materialisation holds about 140 (a downstream
    // application's A/B, 21 Oct 2026). Not over a compact stack: its closure lists
    // equalities over representatives, which the datatype checks don't read as the delta's
    // expanded ones. A fact no store holds (a literal subject) is new to the
    // state where the axioms' own closure concludes none, as the state before held only
    // that closure: such facts of the load's closure are reported with its others. Where
    // the axioms conclude one, whether the change derives it anew can't be told from a
    // state that can't hold it, so the delta executor, which follows the derivations,
    // takes the change; either is decided before any run.
    let first_load = !revived
        && !program.stores_representatives()
        && program
            .plan
            .is_none_or(|plan| plan == delta::policy::Plan::Rebuild)
        && tx.base().len_in(ReadModel::Asserted) == 0
        && tx.deleted().next().is_none()
        && tx.inserted().next().is_some()
        && program.axioms_conclude_only_storable(tx.base(), operation, memory)?;
    // Revived memberships participate in the delta executor's introduced-only checks.
    // Keep the full result for installation below, so it is computed once.
    let mut unstorable = Vec::new();
    let mut rebuilt = if first_load {
        Some(super::materialise::materialise_with_unstorable(
            program,
            &tx.pending_snapshot(),
            operation,
            memory,
            &mut unstorable,
        )?)
    } else if revived {
        Some(super::materialise_with(
            program,
            &tx.pending_snapshot(),
            operation,
            memory,
        )?)
    } else {
        None
    };
    let rules = delta::Rules {
        schema: &schema,
        ..program.rules()
    };
    let unkept: bool;
    let delta_ran: bool;
    let deletes: bool;
    let update = {
        let mut base = EngineBase::new(tx, &program.axioms);
        // The change's own probes of the base (a deleted fact still asserted elsewhere, a
        // derived one known before) count on the commit's stop, as the update's do.
        let stop: crate::eval::Stop<'_> = &|| operation.fired();
        let prep = Poller::new(stop).ok_or_else(|| operation.interrupted())?;
        // Each lookup in the old state counts on `prep`; a stop ends maintenance.
        let interrupted = |_: Stopped| operation.interrupted();
        let mut inserted: Vec<Triple> = Vec::new();
        for fact in tx.inserted().map(triple) {
            // An assertion changes a written list even if the fact was already inferred.
            let model = if rules
                .lists
                .is_some_and(|lists| lists.uses_written_disjoints() && lists.is_list_fact(fact))
            {
                ReadModel::Asserted
            } else {
                ReadModel::Materialised
            };
            if !base.known_before(model, fact, &prep).map_err(interrupted)? {
                inserted.push(fact);
            }
        }
        // Asked until a commit finds them all in the state `ground` describes: maintenance
        // keeps them from then on.
        if !(inserted.is_empty() && tx.deleted().next().is_none())
            && !ground.is_some_and(GroundProgram::holds_axioms)
        {
            let mut held = true;
            for &axiom in &program.axioms {
                if base
                    .known_before(ReadModel::Materialised, axiom, &prep)
                    .map_err(interrupted)?
                {
                    continue;
                }
                held = false;
                if !base.inserts.contains(axiom, &prep).map_err(interrupted)? {
                    missing_axioms.push(axiom);
                }
            }
            if held && let Some(ground) = ground {
                ground.found_axioms();
            }
            inserted.extend(missing_axioms.iter().copied());
        }
        if let Some(closure) = rebuilt.as_ref().filter(|_| !first_load) {
            for fact in closure
                .inferred
                .iter()
                .map(|t| triple(t.in_default_graph()))
            {
                if !base
                    .known_before(ReadModel::Materialised, fact, &prep)
                    .map_err(interrupted)?
                {
                    inserted.push(fact);
                }
            }
        }
        inserted.sort_unstable();
        inserted.dedup();
        // A triple deleted from one graph but still asserted in another stays a fact.
        // Loss of the last assertion changes a written list even if the fact is rederived.
        let mut deleted: Vec<Triple> = Vec::new();
        let mut republished = BTreeSet::new();
        for fact in tx.deleted().map(triple) {
            let asserted = base.is_asserted(fact, &prep);
            if !asserted.map_err(interrupted)? {
                deleted.push(fact);
            } else if program.axioms.binary_search(&fact).is_ok()
                && !base.contains(fact, &prep).map_err(interrupted)?
            {
                republished.insert(fact);
            }
        }
        deleted.sort_unstable();
        deleted.dedup();
        if !republished.is_empty() {
            // The asserted copy went away, but the axiom is a premise in both states.
            // Make it readable during the delta and publish it as inferred.
            missing_axioms.extend(republished.iter().copied());
            base.inserts.add_inferred(republished.into_iter().collect());
        }
        // Facts with an inverse expression as their predicate: the stored closure lacks the
        // base's, so a delta can't read them. Such a change runs its delta, whose consistency
        // check stands, and is then rebuilt: the closure after it is the one a rebuild gives.
        delta_ran = !(first_load || inserted.is_empty() && deleted.is_empty());
        deletes = !deleted.is_empty();
        unkept = delta_ran && has_inverse_expression(tx.base(), &prep).map_err(interrupted)?;
        // A rebuild reads the asserted facts and writes the closure, both about the size
        // of the stored state; the policy offers it to a change that inserts nothing
        // ([`delta::policy::Plan::Rebuild`]).
        let policy = delta::policy::Policy {
            force: program.plan,
            rebuild: inserted
                .is_empty()
                .then(|| tx.base().len_in(ReadModel::Materialised)),
            split_rebuilds: program.stores_representatives(),
        };
        let mut update = if inserted.is_empty() && deleted.is_empty() {
            delta::Update::default()
        } else if let Some(closure) = rebuilt.as_mut().filter(|_| first_load) {
            // One report is held: the batch's, where the caller uses it (the rebuild below
            // gives it); else the introduced-only one, the batch's let go first (it holds an
            // axiom's old violations too): it fits where the delta executor's single one would.
            if !uses_rebuilt_report {
                drop(std::mem::take(&mut closure.violations));
            }
            // The new inferred facts, as the delta executor reports them (its `insert`): the
            // state tells which storable ones it held before, and none it can't hold (above).
            let inserted_set: HashSet<Triple> = inserted.iter().copied().collect();
            let mut derived: Vec<Triple> = Vec::new();
            for f in closure
                .inferred
                .iter()
                .map(|t| triple(t.in_default_graph()))
            {
                if base.is_asserted(f, &prep).map_err(interrupted)? {
                    continue;
                }
                if !(base.contains(f, &prep).map_err(interrupted)? && !inserted_set.contains(&f)) {
                    derived.push(f);
                }
            }
            derived.append(&mut unstorable);
            delta::Update {
                violations: match uses_rebuilt_report {
                    true => Violations::default(),
                    false => delta::introduced_violations(
                        &base, &inserted, &derived, rules, ground, operation, memory,
                    )?,
                },
                insert: derived,
                policy: delta::policy::Counts {
                    plan: delta::policy::Plan::Rebuild,
                    ..Default::default()
                },
                ..Default::default()
            }
        } else {
            delta::update_in(
                &base, &inserted, &deleted, rules, ground, operation, policy, memory,
            )?
        };
        // As the datatype checks below: not where the rebuild's report judges the change.
        if update.violations.complete() && !(first_load && uses_rebuilt_report) {
            // The member lists of the state after the change: a first load's closure read
            // them, else the delta's program, else the one before, which the change left.
            let lists = match (rebuilt.as_ref().filter(|_| first_load), &update.program) {
                (Some(closure), _) => closure.disjoint_lists.clone(),
                (None, Some(after)) => after.disjoint_lists.clone(),
                (None, None) => ground.map(|g| g.disjoint_lists.clone()).unwrap_or_default(),
            };
            // The disjointness the change declares: its `owl:propertyDisjointWith` facts, and
            // the member lists that weren't read before it (with no program before, all of
            // them where the change writes a list fact, else none).
            let declared_pairs = (inserted.iter().chain(&update.insert))
                .filter(|&&[_, p, _]| Some(p) == program.property_disjoint_with)
                .map(|&[p, _, q]| (p, q));
            let list_fact = |&fact: &Triple| rules.lists.is_some_and(|l| l.is_list_fact(fact));
            let new_lists: Vec<Vec<u64>> = match ground {
                Some(before) => (lists.iter())
                    .filter(|&list| !before.disjoint_lists.contains(list))
                    .cloned()
                    .collect(),
                None if inserted.iter().any(list_fact) => lists.clone(),
                None => Vec::new(),
            };
            use super::datatypes::DisjointProperties;
            let declared = DisjointProperties::new(declared_pairs, new_lists);
            let pairs = disjoint_pairs(&base, program.property_disjoint_with, &update, &prep)
                .map_err(interrupted)?;
            let disjoint = DisjointProperties::new(pairs, lists);
            if !disjoint.is_empty() {
                let found =
                    added_disjoint_values(&base, &inserted, &update, &disjoint, &declared, &prep)
                        .map_err(interrupted)?;
                let clashes = super::datatypes::disjoint_values_within(
                    found,
                    &disjoint,
                    &|p, q| declared.clash(p, q).is_some(),
                    &|s| s,
                    &|id| tx.decode(TermId::from_raw(id)),
                    memory,
                    &prep,
                );
                update.violations.append(clashes.map_err(interrupted)?);
            }
        }
        update
    };
    let mut update = update;
    // A first load's facts no store holds are among them (above).
    let mut literal_equality =
        (update.insert.iter()).any(|&fact| super::equates_literal(fact, program.same_as));
    let mut unstored = (update.insert.iter())
        .any(|&fact| !storable(fact) && !fact.into_iter().any(crate::lists::internal));
    // A change after which an axiom's list is read otherwise (left out where it was read, or
    // read where it was left out): the delta can't follow the rules it gave or gives, so the
    // change is rebuilt and judged by the rebuild's report. A list left out before and after,
    // whatever the reasons, gives no rules either way and leaves the change to its delta.
    let relisted = delta_ran
        && update.policy.plan != delta::policy::Plan::Rebuild
        && update.lists_read_otherwise;
    // A list that already stopped at its budget makes the change inconsistent: the
    // datatype checks would add nothing to that. A first load judged by its rebuild has
    // them in the batch's report already.
    if update.violations.complete() && !(first_load && uses_rebuilt_report) {
        let datatypes = super::datatypes::violations(
            &update.insert,
            program.rdf_type,
            program.same_as,
            None,
            &|id| tx.decode(TermId::from_raw(id)),
            memory,
            program.lexical_invalidity_clashes(),
        );
        update.violations.append(datatypes);
    }
    let (mut inserted, mut removed) = (0, 0);
    // Over representatives, a change that may split a class is rebuilt (B3a: the
    // translation can't follow it; the representative view for the delta executor is B3b).
    let mut rebuild =
        revived || unkept || relisted || update.policy.plan == delta::policy::Plan::Rebuild;
    if !rebuild && program.stores_representatives() {
        // Its copy of the classes, where it needs one, counts on the commit's stop.
        let stop: crate::eval::Stop<'_> = &|| operation.fired();
        let publish = Poller::new(stop).ok_or_else(|| operation.interrupted())?;
        let stored = store_over_representatives(program, &update, &missing_axioms, tx, &publish)
            .map_err(|_: Stopped| operation.interrupted())?;
        // Its writes are not counted: a stop meanwhile is told before the stage returns.
        if operation.fired() {
            return Err(operation.interrupted());
        }
        match stored {
            Some((added, dropped)) => (inserted, removed) = (added, dropped),
            None => rebuild = true,
        }
    } else if !rebuild {
        // A statement asserted in any graph is explicit, never also inferred (the engine
        // enforces that for the default graph only).
        let asserted_now: Vec<EncodedTriple> = tx.inserted().map(EncodedTriple::from).collect();
        for fact in update.remove.iter().map(|&t| encode(t)).chain(asserted_now) {
            if tx.remove_inferred(fact) {
                removed += 1;
            }
        }
        for &fact in update
            .insert
            .iter()
            .chain(&missing_axioms)
            .filter(|&&t| storable(t))
        {
            if tx.insert_inferred(encode(fact)) {
                inserted += 1;
            }
        }
    }
    let mut rebuilt_violations = None;
    if rebuild {
        unstored = true;
        let mut closure = match rebuilt.take() {
            Some(closure) => closure,
            None => super::materialise_with(program, &tx.pending_snapshot(), operation, memory)?,
        };
        // An interruption drops the transaction, these changes with it.
        if operation.fired() {
            return Err(operation.interrupted());
        }
        literal_equality |= closure.literal_equality;
        rebuilt_violations = uses_rebuilt_report.then(|| {
            let found = std::mem::take(&mut closure.violations);
            // A change rebuilt for a list read otherwise that
            // only inserts takes no list path away, so what the delta found is still
            // entailed even where the list is now left out. Without a clash of its own, the
            // rebuild's report gives way to the delta's. One that deletes is judged by the
            // rebuild's alone: the delta can't follow what the list's rules derived, and a
            // fact the change took the support of can still clash there.
            match relisted && !deletes && found.consistent() {
                true => std::mem::take(&mut update.violations),
                false => found,
            }
        });
        let (added, dropped) = {
            let pending = tx.pending_snapshot();
            install_closure(&pending, &mut closure.inferred, |fact, add| match add {
                true => tx.insert_inferred(fact),
                false => tx.remove_inferred(fact),
            })
        };
        (inserted, removed) = (inserted + added, removed + dropped);
        drop(closure.inferred);
        update.rounds += closure.rounds;
        // The delta cache may still contain heads rewritten for a formerly hidden
        // class. Ground the final prospective state, and publish this cache only if
        // the caller commits. Existing unrelated violations remain tolerated.
        let ground_at = |snapshot| {
            operation.count_grounding();
            program
                .ground_program_until(snapshot, &|| operation.fired())
                .map_err(|_| operation.interrupted())
        };
        let pending = tx.pending_snapshot();
        let after = ground_at(&pending)?;
        if update.policy.plan == delta::policy::Plan::Rebuild {
            // No delta ran: the list axioms the change left unusable, as it reports them.
            let before = match ground {
                Some(ground) => std::borrow::Cow::Borrowed(ground),
                None => std::borrow::Cow::Owned(ground_at(tx.base())?),
            };
            update.diagnostics = after
                .list_diagnostics
                .iter()
                .filter(|d| !before.list_diagnostics.contains(d))
                .copied()
                .collect();
        }
        update.program = Some(after);
        if operation.fired() {
            return Err(operation.interrupted());
        }
    }
    // Also where a delta ran (its violations and diagnostics stand), the closure is a rebuild's.
    if rebuild {
        update.policy.plan = delta::policy::Plan::Rebuild;
    }
    Ok(Maintenance {
        violations: update.violations,
        inserted,
        removed,
        rounds: update.rounds,
        diagnostics: update.diagnostics,
        program: update.program,
        work: update.policy,
        rebuilt_violations,
        literal_equality,
        unstored,
    })
}

/// The `owl:propertyDisjointWith` pairs of the state after a commit, read as its facts are
/// ([`added_disjoint_values`]): by predicate from `base` (the state before with the change's
/// assertions), less what the change takes from the inferred stack, and what it infers. One
/// index read, counted on `prep`, where the store holds none; none where the rules hold no
/// prp-pdw (`pdw`).
fn disjoint_pairs(
    base: &EngineBase<'_>,
    pdw: Option<u64>,
    update: &delta::Update,
    prep: &Poller<'_>,
) -> Result<Vec<(u64, u64)>, Stopped> {
    let Some(pdw) = pdw else {
        return Ok(Vec::new());
    };
    let of_pdw = |&&[_, p, _]: &&Triple| p == pdw;
    let removed: HashSet<Triple> = update.remove.iter().filter(of_pdw).copied().collect();
    let mut facts: Vec<Triple> = update.insert.iter().filter(of_pdw).copied().collect();
    let mut found = |fact: Triple| {
        if !removed.contains(&fact) {
            facts.push(fact);
        }
    };
    base.visit([None, Some(pdw), None], &mut Visit::new(prep, &mut found));
    prep.ended()?;
    Ok(facts.into_iter().map(|[p, _, q]| (p, q)).collect())
}

/// The facts prp-pdw and prp-adp by data value read on a commit
/// ([`super::datatypes::disjoint_values_within`]), each with whether the change added it: the
/// literal facts of disjoint properties it added, asserted (`inserted`) and inferred (`update.insert`),
/// and for each, the facts of the properties disjoint with its own about the same subject
/// after the change: one read by subject and property of `base` (the state before with the
/// change's assertions), less what the change takes from the inferred stack. A property the
/// change declares disjoint (`declared`) has its literal facts read once, by predicate: its
/// old facts may clash with a partner's through the new declaration. Each read counts on
/// `prep`; [`Stopped`] where it stopped, never a list that missed what it didn't read.
fn added_disjoint_values(
    base: &EngineBase<'_>,
    inserted: &[Triple],
    update: &delta::Update,
    disjoint: &super::datatypes::DisjointProperties,
    declared: &super::datatypes::DisjointProperties,
    prep: &Poller<'_>,
) -> Result<Vec<(Triple, bool)>, Stopped> {
    let valued = |&&[_, p, o]: &&Triple| disjoint.has(p) && TermId::from_raw(o).kind().is_literal();
    let added: Vec<Triple> = (inserted.iter().chain(&update.insert))
        .filter(valued)
        .copied()
        .collect();
    let removed: HashSet<Triple> = update.remove.iter().filter(valued).copied().collect();
    let mut facts: Vec<(Triple, bool)> = added.iter().map(|&fact| (fact, true)).collect();
    let read = |bound: [Option<u64>; 3], facts: &mut Vec<(Triple, bool)>| {
        let mut found = |fact: Triple| {
            if valued(&&fact) && !removed.contains(&fact) {
                facts.push((fact, false));
            }
        };
        base.visit(bound, &mut Visit::new(prep, &mut found));
        prep.ended()
    };
    let whole = declared.properties();
    for &p in &whole {
        read([None, Some(p), None], &mut facts)?;
    }
    let mut seen = HashSet::new();
    for &[x, p, _] in &added {
        for q in disjoint.partners(p) {
            if whole.contains(&q) || !seen.insert((x, q)) {
                continue;
            }
            read([Some(x), Some(q), None], &mut facts)?;
        }
    }
    Ok(facts)
}

/// Makes the inferred stack of `pending` hold `closure` instead, applying only the
/// difference: `change(fact, add)` adds or removes one fact and says whether that changed
/// the stack. O(stored + closure) to sort and walk, and an update per fact that changed; a
/// stored snapshot shares the old runs and avoids expanding compact equality. The facts
/// added and removed.
fn install_closure(
    pending: &Snapshot,
    closure: &mut Vec<EncodedTriple>,
    mut change: impl FnMut(EncodedTriple, bool) -> bool,
) -> (u64, u64) {
    let mut before: Vec<EncodedTriple> = (pending.stored())
        .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
        .map(EncodedTriple::from)
        .collect();
    before.par_sort_unstable();
    before.dedup();
    closure.par_sort_unstable();
    closure.dedup();
    // One merge walk over both (a binary search per fact cost 130 ms of a 1.4 M-fact
    // stack's rebuild, against 70 for its materialisation).
    let (old, new) = (&before, &*closure);
    let (mut i, mut j, mut added, mut removed) = (0, 0, 0, 0);
    while i < old.len() || j < new.len() {
        if j == new.len() || (i < old.len() && old[i] < new[j]) {
            removed += u64::from(change(old[i], false));
            i += 1;
        } else if i == old.len() || new[j] < old[i] {
            added += u64::from(change(new[j], true));
            j += 1;
        } else {
            (i, j) = (i + 1, j + 1);
        }
    }
    (added, removed)
}

/// Applies `update` (over every identity, as the delta executor reads the expanded stack)
/// to an inferred stack kept over representatives (W4 stage B): each fact rewritten to
/// the representatives of the classes after the change. A change that merges classes
/// rewrites, in the same transaction, the stored facts that mention a representative
/// that lost its place, and stores each new identity as `identity sameAs representative`
/// (G5 of the investigation of 6 October 2026: before, such a commit published without
/// its inferences, and the store re-materialised in a second revision). Returns the
/// inferred statements added and removed; `None` if the change deletes an equality,
/// which may split a class (B3): maintenance rebuilds the stack in this transaction, and
/// nothing is applied. A change whose equalities leave the classes as they were reads the
/// base's classes; one that merges copies them into a partition of its own and merges it by
/// its equalities. Each fact the change inserts, as its equalities are found, and each
/// identity, before it moves in a copy or a merge, is a unit counted on `poll`:
/// [`Stopped`] once that has stopped.
fn store_over_representatives(
    program: &Program,
    update: &delta::Update,
    missing_axioms: &[Triple],
    tx: &mut Transaction<'_>,
    poll: &Poller<'_>,
) -> Result<Option<(u64, u64)>, Stopped> {
    let Some(same_as) = program.same_as else {
        return Ok(None);
    };
    let equates = |t: &Triple| t[1] == same_as && t[0] != t[2];
    if tx.deleted().map(triple).any(|t| equates(&t)) || update.remove.iter().any(equates) {
        return Ok(None);
    }
    let reads = |n| poll.visit(n);
    let before = tx.base().equality_classes_visiting(&reads)?;
    let representative = |id: u64| {
        before
            .as_ref()
            .map_or(id, |c| c.representative(TermId::from_raw(id)).raw())
    };
    // Its equalities, each fact it inserts a unit, and whether they all hold already.
    let (mut equalities, mut joined) = (Vec::new(), true);
    for t in tx
        .inserted()
        .map(triple)
        .chain(update.insert.iter().copied())
    {
        if !poll.visit(1) {
            return Err(Stopped);
        }
        if equates(&t) {
            joined &= representative(t[0]) == representative(t[2]);
            equalities.push((t[0], t[2]));
        }
    }
    // The classes after the change: those before where its equalities hold in them already;
    // else those before, merged by its new equalities.
    let merged = match joined {
        true => None,
        false => {
            let mut classes = crate::representatives::EqualityClasses::default();
            for (first, members) in before.iter().flat_map(|c| c.iter()) {
                for &member in members {
                    classes
                        .union_asking(first, member, |n| poll.visit(n))
                        .ok_or(Stopped)?;
                }
            }
            let mut lost = HashSet::new();
            for &(a, b) in &equalities {
                let union = classes.union_asking(a, b, |n| poll.visit(n));
                lost.extend(union.ok_or(Stopped)?);
            }
            Some((lost, classes))
        }
    };
    let (lost, classes) = match merged {
        Some((lost, classes)) => (lost, Some(classes)),
        None => (HashSet::new(), None),
    };
    let rewrite = |t: Triple| -> Triple {
        match &classes {
            Some(classes) => classes.rewrite(t),
            None => t.map(representative),
        }
    };
    let touches = |t: &Triple| {
        t.iter().any(|&term| match &classes {
            Some(classes) => classes.class_of(term).is_some(),
            None => before
                .as_ref()
                .is_some_and(|c| c.class_of(TermId::from_raw(term)).is_some()),
        })
    };
    let (mut inserted, mut removed) = (0, 0);
    // Stored facts that mention a former representative: the inferred ones move to the
    // new representative, the asserted ones get a copy over it; and each former
    // representative is now an identity of its class.
    let mut moved: Vec<Triple> = Vec::new();
    if let Some(classes) = classes.as_ref().filter(|_| !lost.is_empty()) {
        let stored = tx.base().stored();
        // What the commit deletes stays deleted: its asserted statements, and the inferred
        // facts the update removes (over every identity, so their stored form too).
        let deleted: HashSet<EncodedQuad> = tx.deleted().collect();
        let removal: HashSet<Triple> = update.remove.iter().copied().collect();
        let mut stale: Vec<Triple> = Vec::new();
        for &term in &lost {
            for position in 0..3 {
                let mut bound = [None; 3];
                bound[position] = Some(term);
                let pattern = pattern(bound, GraphSelector::Any);
                stale.extend(
                    stored
                        .quads_for_pattern_in(ReadModel::Inferred, &pattern)
                        .map(triple),
                );
                moved.extend(
                    stored
                        .quads_for_pattern_in(ReadModel::Asserted, &pattern)
                        .filter(|quad| !deleted.contains(quad))
                        .map(|quad| rewrite(triple(quad))),
                );
            }
        }
        // Each identity of a class a merge touched placed in it (a stored placement
        // `identity sameAs former` rewrites to `representative sameAs representative`).
        let merged: HashSet<u64> = lost.iter().map(|&t| classes.representative(t)).collect();
        for representative in merged {
            for &member in classes.members(representative).iter() {
                if member != representative {
                    moved.push([member, same_as, representative]);
                }
            }
        }
        stale.sort_unstable();
        stale.dedup();
        for fact in stale {
            if !removal.contains(&fact) {
                moved.push(rewrite(fact));
            }
            if tx.remove_inferred(encode(fact)) {
                removed += 1;
            }
        }
    }
    let asserted_somewhere = |tx: &Transaction<'_>, t: Triple| {
        tx.quads_for_pattern_in(
            ReadModel::Asserted,
            &pattern(t.map(Some), GraphSelector::Any),
        )
        .next()
        .is_some()
    };
    let mut removals: Vec<Triple> = update.remove.iter().map(|&t| rewrite(t)).collect();
    // A statement asserted now needs no inferred copy, unless its terms have identities:
    // then its form over representatives is stored, which reads expand to the other
    // identities (the delta executor never reports it, as it is asserted, here or in a
    // named graph alone).
    let mut asserted_copies: Vec<Triple> = Vec::new();
    for quad in tx.inserted().collect::<Vec<_>>() {
        let fact = rewrite(triple(quad));
        if touches(&fact) {
            asserted_copies.push(fact);
        } else {
            removals.push(fact);
        }
    }
    removals.sort_unstable();
    removals.dedup();
    for fact in removals {
        if tx.remove_inferred(encode(fact)) {
            removed += 1;
        }
    }
    let mut additions: Vec<Triple> = update
        .insert
        .iter()
        .chain(missing_axioms)
        .map(|&t| rewrite(t))
        .chain(moved)
        .chain(asserted_copies)
        .filter(|&t| storable(t))
        .collect();
    // A statement deleted from the default graph but still asserted in another stays a
    // fact (the delta executor never sees it), and its copies for other identities stay
    // inferred: their representative form must stay stored, which the deleted statement
    // may have been.
    let still_asserted: Vec<Triple> = tx
        .deleted()
        .filter(|quad| quad.graph.is_default_graph())
        .map(triple)
        .collect();
    for fact in still_asserted {
        let representative = rewrite(fact);
        if touches(&representative) && storable(representative) && asserted_somewhere(tx, fact) {
            additions.push(representative);
        }
    }
    additions.sort_unstable();
    additions.dedup();
    for fact in additions {
        if !touches(&fact) && asserted_somewhere(tx, fact) {
            continue;
        }
        if tx.insert_inferred(encode(fact)) {
            inserted += 1;
        }
    }
    Ok(Some((inserted, removed)))
}

#[cfg(test)]
#[path = "../tests/maintain_grounding.rs"]
mod grounding_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use nrese_engine::{Engine, EngineConfig};
    use nrese_rdf::{BlankNodeRef, NamedNodeRef};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn an_engine_base_scan_counts_the_deleted_quads_it_passes_over() {
        let n = 3 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let (p, o) = (iri("http://example.com/p"), iri("http://example.com/o"));
        let facts: Vec<Triple> = (0..n)
            .map(|i| [iri(&format!("http://example.com/s{i}")), p, o])
            .collect();
        for &fact in &facts {
            tx.insert_encoded(encode(fact).in_default_graph());
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for &fact in &facts {
            tx.remove_encoded(encode(fact).in_default_graph());
        }
        let base = EngineBase::new(&tx, &[]);
        let fired = std::sync::atomic::AtomicBool::new(false);
        let stop = || fired.load(Ordering::Relaxed);
        let poll = Poller::new(&stop).expect("not stopped yet");
        fired.store(true, Ordering::Relaxed);
        let mut delivered = 0;
        let scanned = base.scan([None, Some(p), None], &poll, &mut |_| delivered += 1);
        assert!(scanned.is_err(), "a scan its poller stopped says so");
        assert_eq!(delivered, 0, "every quad the scan meets is deleted");
        assert!(
            poll.stopped(),
            "{n} quads passed over without the poller polling"
        );
    }

    /// The same for a membership probe: whether a fact asserted in three
    /// poll intervals of graphs, every copy deleted by the change, is still asserted reads
    /// each copy; a poller whose stop has fired polls within that one probe.
    #[test]
    fn an_engine_base_probe_counts_the_deleted_copies_it_passes_over() {
        let n = 3 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into());
        let [s, p, o] = ["s", "p", "o"].map(|t| iri(&format!("http://example.com/{t}")));
        let graphs: Vec<_> = (0..n)
            .map(|g| iri(&format!("http://example.com/g{g}")))
            .collect();
        let copies: Vec<EncodedQuad> = graphs
            .iter()
            .map(|&graph| EncodedQuad::new(s, p, o, graph))
            .collect();
        for &copy in &copies {
            tx.insert_encoded(copy);
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for &copy in &copies {
            tx.remove_encoded(copy);
        }
        let base = EngineBase::new(&tx, &[]);
        let fired = std::sync::atomic::AtomicBool::new(false);
        let stop = || fired.load(Ordering::Relaxed);
        let poll = Poller::new(&stop).expect("not stopped yet");
        fired.store(true, Ordering::Relaxed);
        let asserted = base.is_asserted([s.raw(), p.raw(), o.raw()], &poll);
        // Stopped while it reads the deleted copies, the probe says so (once "not
        // asserted").
        assert_eq!(asserted, Err(Stopped), "every copy is deleted");
        assert!(
            poll.stopped(),
            "{n} deleted copies read without the poller polling"
        );
    }

    /// The most work a read may do in the engine between two asks of its stop: `POLL_UNITS`
    /// counted units plus one run of at most `POLL_UNITS` in progress (REAS-2's
    /// invariant).
    #[cfg(debug_assertions)]
    const LARGEST_GAP: u64 = 2 * nrese_exec::POLL_UNITS as u64;

    /// REAS-3, group E (sweep SW013). Spec (a unit is each copy an
    /// equality read makes): an engine base's scan under expanded equality makes a stored
    /// quad's copies within its poll interval. One stored quad whose subject and object each
    /// have 128 identities stands for 128 × 128 copies; between two asks of the scan's stop
    /// (and after the last one) the engine makes at most `LARGEST_GAP` of them. The engine
    /// builds a quad's whole product before it hands on the first copy, unseen by the stop.
    #[test]
    #[cfg(debug_assertions)]
    fn an_engine_base_scan_makes_equality_copies_within_its_poll_interval() {
        use crate::witness::EngineGaps;
        use nrese_engine::witness::Site;
        let k = 128;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let same_as = iri("http://www.w3.org/2002/07/owl#sameAs");
        let p = iri("http://example.com/p");
        let s: Vec<u64> = (0..k)
            .map(|i| iri(&format!("http://example.com/s{i}")))
            .collect();
        let o: Vec<u64> = (0..k)
            .map(|i| iri(&format!("http://example.com/o{i}")))
            .collect();
        tx.insert_encoded(encode([s[0], p, o[0]]).in_default_graph());
        for i in 1..k {
            tx.insert_encoded(encode([s[0], same_as, s[i]]).in_default_graph());
            tx.insert_encoded(encode([o[0], same_as, o[i]]).in_default_graph());
        }
        tx.commit().unwrap();
        engine
            .transaction()
            .install(Some(TermId::from_raw(same_as)), None);
        let tx = engine.transaction();
        let base = EngineBase::new(&tx, &[]);
        let gaps = EngineGaps::new(Site::ExpandCopies);
        let stop = || gaps.ask();
        let poll = Poller::new(&stop).expect("never stops");
        let mut delivered = 0;
        base.scan([None, Some(p), None], &poll, &mut |_| delivered += 1)
            .expect("never stopped");
        assert_eq!(
            delivered,
            k * k,
            "each identity pair is a copy (equality expanded)"
        );
        let largest = gaps.largest();
        assert!(
            largest <= LARGEST_GAP,
            "{largest} equality copies made between two asks of the stop: at most {LARGEST_GAP}"
        );
    }

    /// REAS-3, group E (sweep SW012). Spec (a unit is each `sameAs`
    /// statement an equality class build reads): an engine base's first read under expanded
    /// equality builds the version's classes within its poll interval. Three poll intervals
    /// of `sameAs` statements (classes of two), committed, then one scan: between two asks of
    /// its stop (and after the last one) the engine takes at most `LARGEST_GAP` merge steps.
    /// A cold build scans every `sameAs` statement before the read's first step, unseen by the
    /// scan's count.
    #[test]
    #[cfg(debug_assertions)]
    fn an_engine_base_scan_builds_equality_classes_within_its_poll_interval() {
        use crate::witness::EngineGaps;
        use nrese_engine::witness::Site;
        let n = 3 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let same_as = iri("http://www.w3.org/2002/07/owl#sameAs");
        let [p, o] = ["p", "o"].map(|t| iri(&format!("http://example.com/{t}")));
        let pairs: Vec<(u64, u64)> = (0..n)
            .map(|i| {
                (
                    iri(&format!("http://example.com/s{i}")),
                    iri(&format!("http://example.com/t{i}")),
                )
            })
            .collect();
        tx.insert_encoded(encode([pairs[0].0, p, o]).in_default_graph());
        for &(s, t) in &pairs {
            tx.insert_encoded(encode([s, same_as, t]).in_default_graph());
        }
        tx.commit().unwrap();
        engine
            .transaction()
            .install(Some(TermId::from_raw(same_as)), None);
        let tx = engine.transaction();
        let base = EngineBase::new(&tx, &[]);
        let gaps = EngineGaps::new(Site::ScanSteps);
        let stop = || gaps.ask();
        let poll = Poller::new(&stop).expect("never stops");
        let mut delivered = 0;
        base.scan([None, Some(p), None], &poll, &mut |_| delivered += 1)
            .expect("never stopped");
        assert_eq!(
            delivered, 2,
            "the statement and its copy for the subject's other identity"
        );
        let largest = gaps.largest();
        assert!(
            largest <= LARGEST_GAP,
            "{largest} merge steps between two asks of the scan's stop: at most {LARGEST_GAP}"
        );
    }

    /// REAS-3, group A (sweep SW017). Spec (a unit is each stored
    /// position a read passes, deleted ones too): an engine base's membership probe passes the
    /// committed deletions of a fact's graph copies within its poll interval. A fact asserted in
    /// three poll intervals of graphs plus one, all but the last copy deleted by a later
    /// commit that stays its own run (a policy that merges no window, as REAS-2's T2: without
    /// a worker a commit compacts in place): the probe finds the last copy, and between two
    /// asks of its stop (and after the last one) the scan takes at most `LARGEST_GAP` merge
    /// steps. The engine passes the deleted copies inside one `next`, unseen by the probe's
    /// count.
    #[test]
    #[cfg(debug_assertions)]
    fn an_engine_base_probe_passes_committed_deletions_within_its_poll_interval() {
        use crate::witness::EngineGaps;
        use nrese_engine::witness::Site;
        let n = 3 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            compaction: nrese_engine::CompactionPolicy {
                fanout: 0,
                ..nrese_engine::CompactionPolicy::default()
            },
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into());
        let [s, p, o] = ["s", "p", "o"].map(|t| iri(&format!("http://example.com/{t}")));
        let copies: Vec<EncodedQuad> = (0..=n)
            .map(|g| EncodedQuad::new(s, p, o, iri(&format!("http://example.com/g{g}"))))
            .collect();
        for &copy in &copies {
            tx.insert_encoded(copy);
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for &copy in &copies[..n] {
            tx.remove_encoded(copy);
        }
        tx.commit().unwrap();
        let tx = engine.transaction();
        let base = EngineBase::new(&tx, &[]);
        let gaps = EngineGaps::new(Site::ScanSteps);
        let stop = || gaps.ask();
        let poll = Poller::new(&stop).expect("never stops");
        let held = base.contains([s.raw(), p.raw(), o.raw()], &poll);
        assert_eq!(held, Ok(true), "the last copy is still committed");
        let largest = gaps.largest();
        assert!(
            largest <= LARGEST_GAP,
            "{largest} merge steps between two asks of the probe's stop: at most {LARGEST_GAP}"
        );
    }

    /// D16-543, test 1's deletion cases. Spec (`EngineBase`: the committed state without the
    /// pending deletes; `known_before`: the state before the transaction): a fact committed in
    /// two graphs, one copy deleted by the change, is still held and asserted; with both copies
    /// deleted it is neither, and was still known before. The point read's quads keep their
    /// graphs, so the change's deletes are matched per copy.
    #[test]
    fn an_engine_base_probe_holds_a_fact_while_the_change_leaves_a_copy() {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into());
        let [s, p, o, g] = ["s", "p", "o", "g"].map(|t| iri(&format!("http://example.com/{t}")));
        let copies = [TermId::DEFAULT_GRAPH, g].map(|graph| EncodedQuad::new(s, p, o, graph));
        for copy in copies {
            tx.insert_encoded(copy);
        }
        tx.commit().unwrap();
        let fact = [s.raw(), p.raw(), o.raw()];
        let stop = || false;
        let poll = Poller::new(&stop).expect("never stops");
        for deleted in [&copies[..1], &copies[..]] {
            let mut tx = engine.transaction();
            for &copy in deleted {
                tx.remove_encoded(copy);
            }
            let base = EngineBase::new(&tx, &[]);
            let left = deleted.len() < copies.len();
            assert_eq!(base.contains(fact, &poll), Ok(left), "held: {left}");
            assert_eq!(base.is_asserted(fact, &poll), Ok(left), "asserted: {left}");
            assert_eq!(
                base.known_before(ReadModel::Materialised, fact, &poll),
                Ok(true),
                "known before the change"
            );
        }
    }

    /// REAS-3, group E (sweep SW006, SW007, SW009). Spec (a unit is
    /// each run a read searches or probes): an engine base's membership probe searches a
    /// stack's runs within its poll interval. While a background merge holds the compaction
    /// claim, each commit's own compaction is deferred and appends a run (engine/mod.rs, the
    /// claim in `compact`), so the runs a read meets grow with the commits made meanwhile; a
    /// policy that merges no window stands for that here. Three poll intervals of commits,
    /// one statement each: between two asks of the probe's stop (and after the last one) the
    /// read searches at most `LARGEST_GAP` runs. A scan's construction searches every run
    /// before its first step, unseen by the probe's count.
    #[test]
    #[cfg(debug_assertions)]
    fn an_engine_base_probe_searches_the_runs_within_its_poll_interval() {
        use crate::witness::EngineGaps;
        use nrese_engine::witness::Site;
        let n = 3 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            compaction: nrese_engine::CompactionPolicy {
                fanout: 0,
                ..nrese_engine::CompactionPolicy::default()
            },
            ..EngineConfig::default()
        })
        .unwrap();
        let tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into());
        let [p, o] = ["p", "o"].map(|t| iri(&format!("http://example.com/{t}")));
        let subjects: Vec<TermId> = (0..n)
            .map(|i| iri(&format!("http://example.com/s{i}")))
            .collect();
        tx.commit().unwrap();
        for &subject in &subjects {
            let mut tx = engine.transaction();
            tx.insert_encoded(EncodedQuad::new(subject, p, o, TermId::DEFAULT_GRAPH));
            tx.commit().unwrap();
        }
        let tx = engine.transaction();
        let base = EngineBase::new(&tx, &[]);
        let gaps = EngineGaps::new(Site::RunProbes);
        let stop = || gaps.ask();
        let poll = Poller::new(&stop).expect("never stops");
        let held = base.contains([subjects[0].raw(), p.raw(), o.raw()], &poll);
        assert_eq!(held, Ok(true), "the first commit's statement is committed");
        let largest = gaps.largest();
        assert!(
            largest <= LARGEST_GAP,
            "{largest} runs searched between two asks of the probe's stop: at most {LARGEST_GAP}"
        );
    }

    /// B3a: random commits that merge and split `owl:sameAs` classes (asserted equalities,
    /// functional and inverse-functional properties) leave the inferred stack equal to a
    /// fresh closure, under each plan of the maintenance policy forced and the cheapest, in
    /// both store modes (every copy, or over representatives). Varied by `NRESE_FUZZ_SEED`.
    #[test]
    fn seeded_every_maintenance_plan_keeps_the_stack_equal_to_recomputation() {
        let (_, failures) = plans_keep_the_stack(false, false, (6, 12));
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The same over statements in named graphs, some in two, and with the terms' ids given in
    /// another order: each order equals its recomputation, and both leave the same by name.
    /// By default one history of 4 commits for each plan and store mode; with
    /// `NRESE_CHECK_TIER=nightly` or `NRESE_FUZZ_SEED` set, 6 of 12.
    #[test]
    fn pinned_every_maintenance_plan_keeps_the_stack_over_graphs_in_either_order_of_names() {
        let size = match crate::tests::test_cases(1, 6) {
            1 => (1, 4),
            histories => (histories, 12),
        };
        let (one, mut failures) = plans_keep_the_stack(true, false, size);
        let (other, drawn) = plans_keep_the_stack(true, true, size);
        failures.extend(
            drawn
                .iter()
                .map(|failure| format!("names drawn: {failure}")),
        );
        for (at, one) in &one {
            // A run ends at its first failure.
            let Some(other) = other.get(at) else { continue };
            let only: Vec<&String> = one.symmetric_difference(other).collect();
            if !only.is_empty() {
                failures.push(format!("{at}: by the order of names {only:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `histories` of `commits` random commits under each plan, in the default graph or in `graphs`,
    /// the names given their ids as they occur or in a `drawn` order. Returns what each commit left,
    /// by name, and each run's first commit that left something else than its recomputation.
    fn plans_keep_the_stack(
        graphs: bool,
        drawn: bool,
        (histories, commits): (u64, usize),
    ) -> (BTreeMap<String, BTreeSet<String>>, Vec<String>) {
        use crate::delta::policy::Plan;
        let fuzz = nrese_seed::seed().unwrap_or(0);
        let plans = [
            None,
            Some(Plan::Dred),
            Some(Plan::Recompute),
            Some(Plan::Rebuild),
        ];
        let (mut left, mut failures) = (BTreeMap::new(), Vec::new());
        for compact in [false, true] {
            for plan in plans {
                let mut taken: HashSet<Plan> = HashSet::new();
                for seed in 1..=histories {
                    let start = (seed ^ fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15)).max(1);
                    let mut state = start;
                    let mut below = move |n: usize| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        (state % n as u64) as usize
                    };
                    let engine = Engine::new(EngineConfig {
                        background_maintenance: false,
                        ..EngineConfig::default()
                    })
                    .unwrap();
                    let mut tx = engine.transaction();
                    let entities = || (0..8).map(|i| format!("e{i}"));
                    if drawn {
                        let own = ["p", "q", "f", "i", "C", "D", "g1", "g2"].map(str::to_owned);
                        let own = own.into_iter().chain(entities());
                        let own = own.map(|name| format!("http://example.com/{name}"));
                        let names = own.chain(VOCABULARY.map(str::to_owned));
                        for name in crate::tests::ontology_generator::drawn_order(names, start) {
                            tx.intern(NamedNodeRef::new_unchecked(&name).into());
                        }
                    }
                    let program =
                        Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| {
                            tx.intern(t)
                        })
                        .storing_representatives(compact)
                        .maintaining_by(plan);
                    if compact {
                        tx.read_equality_as(program.same_as.map(TermId::from_raw));
                    }
                    let iri = |s: &str| {
                        let name = format!("http://example.com/{s}");
                        tx.intern(NamedNodeRef::new_unchecked(&name).into()).raw()
                    };
                    let entities: Vec<u64> = entities().map(|name| iri(&name)).collect();
                    // Drawn for each statement: the default graph, a named one or the other.
                    let named = [TermId::DEFAULT_GRAPH.raw(), iri("g1"), iri("g2")];
                    let [p, q, f, i, c, d] = ["p", "q", "f", "i", "C", "D"].map(iri);
                    let same_as = program.same_as.unwrap();
                    let vocabulary =
                        |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
                    let [rdf_type, functional, inverse, sub_property, sub_class, _] =
                        VOCABULARY.map(vocabulary);
                    let schema = [
                        [f, rdf_type, functional],
                        [i, rdf_type, inverse],
                        [q, sub_property, p],
                        [c, sub_class, d],
                    ];
                    // Equalities half the time: classes form, merge and split.
                    let fact = |below: &mut dyn FnMut(usize) -> usize| -> Triple {
                        let predicate = [same_as, same_as, same_as, p, q, f, i, rdf_type];
                        let predicate = predicate[below(predicate.len())];
                        let object = match predicate == rdf_type {
                            true => c,
                            false => entities[below(entities.len())],
                        };
                        [entities[below(entities.len())], predicate, object]
                    };
                    let place = |below: &mut dyn FnMut(usize) -> usize, fact: Triple| {
                        let graph = named[if graphs { below(named.len()) } else { 0 }];
                        (fact, TermId::from_raw(graph))
                    };
                    let quad = |(fact, graph): (Triple, TermId)| {
                        let [s, p, o] = fact.map(TermId::from_raw);
                        EncodedQuad::new(s, p, o, graph)
                    };
                    // The schema stands in the default graph.
                    let mut asserted: Vec<(Triple, TermId)> =
                        schema.map(|fact| (fact, TermId::DEFAULT_GRAPH)).to_vec();
                    for _ in 0..14 {
                        let fact = fact(&mut below);
                        asserted.push(place(&mut below, fact));
                        if graphs && below(3) == 0 {
                            asserted.push(place(&mut below, fact));
                        }
                    }
                    for &fact in &asserted {
                        tx.insert_encoded(quad(fact));
                    }
                    tx.commit().unwrap();
                    let remat = engine.rematerialisation();
                    let closure = super::super::materialise(&program, remat.base());
                    remat.finish(closure.inferred).unwrap();
                    let mut ground = program.ground_program(&engine.snapshot());
                    for step in 0..commits {
                        // Every other commit deletes only (what a rebuild is offered for).
                        let changes: Vec<((Triple, TermId), bool)> = (0..1 + below(3))
                            .map(|_| match step % 2 == 0 && !asserted.is_empty() {
                                true => (asserted[below(asserted.len())], false),
                                false => {
                                    let fact = fact(&mut below);
                                    let fact = place(&mut below, fact);
                                    (fact, !asserted.contains(&fact))
                                }
                            })
                            .collect();
                        let mut tx = engine.transaction();
                        for &(fact, insert) in &changes {
                            if insert {
                                tx.insert_encoded(quad(fact));
                                asserted.push(fact);
                            } else {
                                tx.remove_encoded(quad(fact));
                                asserted.retain(|&a| a != fact);
                            }
                        }
                        let done =
                            maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
                        assert!(done.violations.consistent(), "no inconsistency is possible");
                        let took = done.work.plan;
                        // A region recomputed before the rebuild of a split counts too.
                        taken.insert(match done.work.region_terms {
                            0 => took,
                            _ => Plan::Recompute,
                        });
                        tx.commit().unwrap();
                        let snapshot = engine.snapshot();
                        if let Some(program) = done.program {
                            ground = program;
                        }
                        let stored: HashSet<EncodedTriple> = snapshot
                            .stored()
                            .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
                            .map(Into::into)
                            .collect();
                        let fresh: HashSet<EncodedTriple> =
                            super::super::materialise(&program, &snapshot)
                                .inferred
                                .into_iter()
                                .filter(|t| {
                                    !snapshot
                                        .contains_in(ReadModel::Asserted, &t.in_default_graph())
                                })
                                .collect();
                        let name =
                            |id| super::super::decoded(snapshot.decode(TermId::from_raw(id)), id);
                        let text = |t: &EncodedTriple| {
                            let [s, p, o] = triple(t.in_default_graph()).map(name);
                            format!("{s} {p} {o}")
                        };
                        // As reads see it: a compact stack's own form follows the ids.
                        let shown = snapshot
                            .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
                            .map(|quad| text(&quad.into()))
                            .collect();
                        let at =
                            format!("compact {compact}, plan {plan:?}, seed {seed}, step {step}");
                        left.insert(at, shown);
                        if stored != fresh {
                            let extra: Vec<String> = stored.difference(&fresh).map(text).collect();
                            let missing: Vec<String> =
                                fresh.difference(&stored).map(text).collect();
                            let changes: Vec<String> = changes
                                .iter()
                                .map(|((fact, graph), insert)| {
                                    let sign = if *insert { "+" } else { "-" };
                                    let graph = match *graph == TermId::DEFAULT_GRAPH {
                                        true => String::new(),
                                        false => format!(" in {}", name(graph.raw())),
                                    };
                                    format!("{sign}{}{graph}", text(&encode(*fact)))
                                })
                                .collect();
                            failures.push(format!(
                                "compact {compact}, plan {plan:?} (took {took:?}), seed {seed}, step {step}: \
                                 {changes:?}; extra {extra:?}; missing {missing:?}"
                            ));
                            break;
                        }
                    }
                }
                if let Some(plan) = plan {
                    assert!(
                        taken.contains(&plan),
                        "compact {compact}: {plan:?} never taken"
                    );
                }
            }
        }
        (left, failures)
    }

    /// The vocabulary of [`plans_keep_the_stack`]'s facts.
    const VOCABULARY: [&str; 6] = [
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://www.w3.org/2002/07/owl#FunctionalProperty",
        "http://www.w3.org/2002/07/owl#InverseFunctionalProperty",
        "http://www.w3.org/2000/01/rdf-schema#subPropertyOf",
        "http://www.w3.org/2000/01/rdf-schema#subClassOf",
        "http://www.w3.org/2002/07/owl#sameAs",
    ];

    /// A rebuild runs no delta, and still reports the list axioms a deletion leaves
    /// unusable, as the delta does. A deletion that leaves a list unread is rebuilt whatever
    /// plan is asked for (reasoning-semantics.md: a change after which an axiom's list is
    /// read otherwise), so both runs are rebuilt and report the same; the run asked for
    /// `Dred` reports what its delta found, the other what the rebuild's own reading found.
    #[test]
    fn a_rebuild_reports_the_list_axioms_a_deletion_breaks() {
        use crate::delta::policy::Plan;
        let mut reported = Vec::new();
        for plan in [Plan::Dred, Plan::Rebuild] {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let program =
                Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
                    .maintaining_by(Some(plan));
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let [x, c, d] = ["X", "C", "D"].map(|s| iri(&format!("http://example.com/{s}")));
            let intersection = iri("http://www.w3.org/2002/07/owl#intersectionOf");
            let first = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first");
            let rest = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest");
            let nil = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil");
            let [l, m] = ["l", "m"].map(|s| tx.intern(BlankNodeRef::new_unchecked(s).into()).raw());
            let tail = [m, rest, nil];
            for fact in [
                [x, intersection, l],
                [l, first, c],
                [l, rest, m],
                [m, first, d],
                tail,
            ] {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            tx.commit().unwrap();
            let remat = engine.rematerialisation();
            let closure = super::super::materialise(&program, remat.base());
            remat.finish(closure.inferred).unwrap();
            let ground = program.ground_program(&engine.snapshot());
            let mut tx = engine.transaction();
            tx.remove_encoded(encode(tail).in_default_graph());
            let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
            assert_eq!(done.work.plan, Plan::Rebuild, "asked for {plan:?}");
            assert!(
                !done.diagnostics.is_empty(),
                "asked for {plan:?}: the list lost its end"
            );
            reported.push(done.diagnostics);
        }
        assert_eq!(reported[0], reported[1]);
    }

    /// A list cell equated with `rdf:nil` keeps its members. Under the replacement rules,
    /// every identity as DRed maintains it, `ex:C owl:oneOf ex:l` with `ex:l` the list
    /// `(ex:a)` makes `ex:a` a C, and with C below owl:Nothing the state is inconsistent. A
    /// materialisation by representatives reads every list through the class of `rdf:nil` as
    /// empty, so it found the state consistent. It reports what the replacement rules
    /// report: maintenance equals full rematerialisation (reasoning-semantics.md,
    /// "Maintenance").
    #[test]
    fn a_list_cell_equated_with_nil_keeps_its_members() {
        for representatives in [false, true] {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let program =
                Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
                    .by_representatives(representatives);
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let rdf = |l: &str| iri(&format!("http://www.w3.org/1999/02/22-rdf-syntax-ns#{l}"));
            let (first, rest, nil) = (rdf("first"), rdf("rest"), rdf("nil"));
            let owl = |l: &str| iri(&format!("http://www.w3.org/2002/07/owl#{l}"));
            let (one_of, nothing, same_as) = (owl("oneOf"), owl("Nothing"), owl("sameAs"));
            let sub_class_of = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
            let [c, l, a] = ["C", "l", "a"].map(|n| iri(&format!("http://example.com/{n}")));
            for fact in [
                [c, one_of, l],
                [c, sub_class_of, nothing],
                [l, first, a],
                [l, rest, nil],
                [l, same_as, nil],
            ] {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            let closure = super::super::materialise(&program, &tx.pending_snapshot());
            assert!(
                closure
                    .violations
                    .iter()
                    .any(|(rule, _)| rule == "cls-nothing2"),
                "by representatives {representatives}: {:?}",
                closure.violations
            );
        }
    }

    /// A first load is materialised once, not run through the delta executor: its stack
    /// is the recomputed closure, an inconsistent one is still reported, and the next
    /// commit, onto a loaded state, takes the delta.
    #[test]
    fn an_engine_base_estimate_counts_the_engine_s_count() {
        // Maintenance's estimates (the policy's, job planning's) ask the
        // engine for a count, which under compact equality scans the stored matches and
        // weighs each by its copies. A representative with 50 identities and 8 × `POLL_UNITS`
        // statements `rep p o`: the estimate of `? p ?` asks its stop at least once every
        // `POLL_UNITS` plus one run (the longest run counted at once) of the stored matches
        // it scans. Uncounted, the whole count was one unit.
        let interval = nrese_exec::POLL_UNITS as usize;
        let n = 8 * interval;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let id =
            |tx: &mut Transaction<'_>, s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into());
        let same_as = id(&mut tx, "http://www.w3.org/2002/07/owl#sameAs");
        let (rep, p) = (
            id(&mut tx, "http://example.com/rep"),
            id(&mut tx, "http://example.com/p"),
        );
        for i in 1..50 {
            let alias = id(&mut tx, &format!("http://example.com/alias{i}"));
            tx.insert_inferred(EncodedTriple {
                subject: alias,
                predicate: same_as,
                object: rep,
            });
        }
        for i in 0..n {
            let o = id(&mut tx, &format!("http://example.com/o{i}"));
            tx.insert_encoded(encode([rep.raw(), p.raw(), o.raw()]).in_default_graph());
        }
        tx.commit().unwrap();
        engine.transaction().install(Some(same_as), None);
        let tx = engine.transaction();
        let base = EngineBase::new(&tx, &[]);
        let asks = AtomicUsize::new(0);
        let stop = || {
            asks.fetch_add(1, Ordering::Relaxed);
            false
        };
        let poll = Poller::new(&stop).expect("never stopped");
        let estimate = base
            .estimate([None, Some(p.raw()), None], &poll)
            .expect("never stopped");
        assert!(
            estimate >= n,
            "{estimate}: an upper bound on the {n} statements and their copies"
        );
        let run = interval;
        let asks = asks.load(Ordering::Relaxed);
        assert!(
            asks >= n / (interval + run),
            "{asks} asks of the stop for a count over {n} stored matches: more than {interval} \
             plus one run of {run} between two of them"
        );
    }

    #[test]
    fn known_before_probes_ask_their_stop_within_a_run() {
        // A commit's new assertions are each looked up in the state
        // before it (`EngineBase::known_before`), each lookup counted on the preparation's
        // poller. A loaded state that infers `i a C0` for 16 × `POLL_UNITS` individuals (each
        // asserted `i a C1`, `C1 ⊑ C0`), then a commit asserting every `i a C0`: all known
        // before, so the delta has nothing left to do, and the lookups ask the stop at least
        // once every `POLL_UNITS` plus one run (the longest run counted at once). Uncounted,
        // their number changed nothing.
        let interval = nrese_exec::POLL_UNITS as usize;
        let n = 16 * interval;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program = Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t));
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let rdf_type = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let subclass = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
        let (c0, c1) = (iri("http://example.com/C0"), iri("http://example.com/C1"));
        let individuals: Vec<u64> = (0..n)
            .map(|i| iri(&format!("http://example.com/i{i}")))
            .collect();
        tx.insert_encoded(encode([c1, subclass, c0]).in_default_graph());
        for &i in &individuals {
            tx.insert_encoded(encode([i, rdf_type, c1]).in_default_graph());
        }
        let loaded = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
        tx.commit().unwrap();
        let ground = loaded.program.expect("the ground program after the load");
        let mut tx = engine.transaction();
        for &i in &individuals {
            tx.insert_encoded(encode([i, rdf_type, c0]).in_default_graph());
        }
        let asks = AtomicUsize::new(0);
        let stop = || {
            asks.fetch_add(1, Ordering::Relaxed);
            false
        };
        maintain(&program, Some(&ground), &mut tx, &stop).expect("never stopped");
        let run = interval;
        let asks = asks.load(Ordering::Relaxed);
        assert!(
            asks >= n / (interval + run),
            "{asks} asks of the stop for {n} known-before lookups: more than {interval} plus one \
             run of {run} between two of them"
        );
    }

    /// REAS-2. Spec (a stop is an error the
    /// consumer has to handle, never an answer): a commit's maintenance ends at its stop. A
    /// loaded state with its ground program, then a commit asserting 16 × `POLL_UNITS`
    /// memberships new to the state, the stop firing at its first ask after the first
    /// known-before lookup: the commit is interrupted, and no more than one lookup is made
    /// after the stop fired. Read as "not known", a stopped lookup kept every fact after it,
    /// and the filter looked each one up.
    #[test]
    fn a_commit_s_known_before_lookups_end_at_its_stop() {
        use crate::witness::{self, Site};
        let n = 16 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program = Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t));
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let rdf_type = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let subclass = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
        let (c0, c1) = (iri("http://example.com/C0"), iri("http://example.com/C1"));
        let individuals: Vec<u64> = (0..n)
            .map(|i| iri(&format!("http://example.com/i{i}")))
            .collect();
        tx.insert_encoded(encode([c1, subclass, c0]).in_default_graph());
        let loaded = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
        tx.commit().unwrap();
        let ground = loaded.program.expect("the ground program after the load");
        let mut tx = engine.transaction();
        for &i in &individuals {
            tx.insert_encoded(encode([i, rdf_type, c1]).in_default_graph());
        }
        let first = witness::FirstWork::new(Site::KnownBefore);
        let stop = || first.ask();
        let maintained = maintain(&program, Some(&ground), &mut tx, &stop);
        let after = first.after();
        assert!(
            after <= 1,
            "{after} known-before lookups after the stop fired, of {n}: at most the one that \
             saw it"
        );
        assert!(
            maintained.is_err(),
            "a stopped commit's maintenance is interrupted"
        );
    }

    /// Spec (`OperationStop`: the operation keeps the cause of the moment it fired;
    /// `Interrupted::memory`: why the process's memory limit stopped it, if that is what did):
    /// maintenance the memory limit stops at one of its look-ups in the state before says so, so
    /// that its caller reports a refusal for memory and not a cancellation. A commit that deletes
    /// more assertions than one poll interval, and a first load that infers as many facts, each
    /// stopped at every ask that follows a point read on the maintaining thread.
    #[cfg(debug_assertions)]
    #[test]
    fn a_look_up_the_memory_limit_stops_says_so() {
        use nrese_engine::witness::{Site, get};
        use nrese_exec::memory::MemoryStopCause;
        use std::sync::Mutex;
        let n = nrese_exec::POLL_UNITS as usize + 1;
        // The maintenance of one change, its memory limit passed once `at` point reads are made:
        // its answer, and the reads made at each ask that followed some.
        let run = |deletes: bool, at: u64| {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let program =
                Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t));
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let rdf_type = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
            let subclass = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
            let (c0, c1) = (iri("http://example.com/C0"), iri("http://example.com/C1"));
            let members: Vec<_> = (0..n)
                .map(|i| [iri(&format!("http://example.com/i{i}")), rdf_type, c1])
                .map(|fact| encode(fact).in_default_graph())
                .collect();
            tx.insert_encoded(encode([c1, subclass, c0]).in_default_graph());
            for &member in &members {
                tx.insert_encoded(member);
            }
            let mut ground = None;
            if deletes {
                let loaded = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
                ground = loaded.program;
                tx.commit().unwrap();
                tx = engine.transaction();
                for &member in &members {
                    tx.remove_encoded(member);
                }
            }
            let (thread, before) = (std::thread::current().id(), get(Site::PointReads));
            let asks: Mutex<Vec<u64>> = Mutex::default();
            let limit = || {
                if std::thread::current().id() != thread {
                    return None;
                }
                let reads = get(Site::PointReads) - before;
                let mut asks = asks.lock().unwrap();
                if reads > asks.last().copied().unwrap_or(0) {
                    asks.push(reads);
                }
                (reads >= at).then_some(MemoryStopCause::OverLimit)
            };
            let operation = OperationStop::with_poll(crate::eval::NEVER, &limit);
            let memory = crate::violations::unlimited();
            let done = maintain_with(
                &program,
                ground.as_ref(),
                &mut tx,
                &operation,
                &memory,
                false,
            );
            (done.map(|done| done.work.plan), asks.into_inner().unwrap())
        };
        let mut wrong = Vec::new();
        for (what, deletes) in [("deletion", true), ("first load", false)] {
            let (plan, asks) = run(deletes, u64::MAX);
            let plan = plan.expect("never stopped");
            assert!(
                deletes || plan == delta::policy::Plan::Rebuild,
                "setup: a first load is materialised"
            );
            assert!(
                !asks.is_empty(),
                "setup: {what}: the look-ups ask the limit"
            );
            for &at in &asks {
                let cause = run(deletes, at).0.map_err(|stopped| stopped.memory);
                if cause != Err(Some(MemoryStopCause::OverLimit)) {
                    wrong.push(format!("{what}, stopped after {at} point reads: {cause:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn writing_a_long_list_does_not_scan_unrelated_program_axioms() {
        use crate::witness::{self, Site};
        use std::fmt::Write;

        let visits = [8, 64].map(|axioms| {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut schema = String::new();
            for i in 0..axioms {
                writeln!(
                    schema,
                    "<http://example.com/C{i}> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.com/Root> ."
                )
                .unwrap();
            }
            let rules = crate::RuleProgram::new(
                Some(crate::rulesets::Ruleset::Owl2Rl),
                Some(Arc::new(crate::UserRules::n3("schema", schema).unwrap())),
            )
            .unwrap()
            .with_named_keys(true);
            let mut tx = engine.transaction();
            let program = Program::compile(&rules, &|t| tx.intern(t));
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let sub = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
            let root = iri("http://example.com/Root");
            let members: Vec<_> = (0..10_000)
                .map(|i| iri(&format!("http://example.com/C{i}")))
                .collect();
            for &class in &members[..axioms] {
                tx.insert_encoded(encode([class, sub, root]).in_default_graph());
            }
            let loaded = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
            let ground = loaded.program.expect("schema ground program");
            tx.commit().unwrap();

            let mut tx = engine.transaction();
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let rdf = |s| iri(&format!("http://www.w3.org/1999/02/22-rdf-syntax-ns#{s}"));
            let owl = |s| iri(&format!("http://www.w3.org/2002/07/owl#{s}"));
            let blank = |s: &str| tx.intern(BlankNodeRef::new_unchecked(s).into()).raw();
            let (first, rest, nil) = (rdf("first"), rdf("rest"), rdf("nil"));
            let axiom = blank("axiom");
            let cells: Vec<_> = (0..members.len()).map(|i| blank(&format!("c{i}"))).collect();
            for fact in [
                [axiom, rdf("type"), owl("AllDisjointClasses")],
                [axiom, owl("members"), cells[0]],
            ] {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            for (i, (&cell, &member)) in cells.iter().zip(&members).enumerate() {
                let next = cells.get(i + 1).copied().unwrap_or(nil);
                tx.insert_encoded(encode([cell, first, member]).in_default_graph());
                tx.insert_encoded(encode([cell, rest, next]).in_default_graph());
            }
            let before = witness::get(Site::AssertedAxiom);
            let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
            let examined = witness::get(Site::AssertedAxiom) - before;
            assert!(done.violations.consistent());
            assert!(done.diagnostics.is_empty());
            tx.commit().unwrap();
            examined
        });
        assert_eq!(
            visits[0], visits[1],
            "unrelated axioms increased list reads"
        );
    }

    /// The inferred stack of `engine`'s head as stored, and as a materialisation gives it.
    fn stored_and_fresh(
        engine: &Engine,
        program: &Program,
    ) -> [std::collections::BTreeSet<Triple>; 2] {
        let snapshot = engine.snapshot();
        let stored = (snapshot.stored())
            .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
            .map(triple)
            .collect();
        let fresh = (super::super::materialise(program, &snapshot)
            .inferred
            .iter())
        .filter(|t| !snapshot.contains_in(ReadModel::Asserted, &t.in_default_graph()))
        .map(|t| triple(t.in_default_graph()))
        .collect();
        [stored, fresh]
    }

    /// A commit pays for what it changes: once a commit has found the ruleset's premise-free
    /// statements in the state, a later one looks up the statements it writes, and no more.
    #[test]
    fn a_commit_asks_for_the_premise_free_statements_once() {
        use crate::witness::{self, Site};
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program = Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t));
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let rdf_type = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let subclass = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
        let [c, d] = ["C", "D"].map(|s| iri(&format!("http://example.com/{s}")));
        let members: Vec<Triple> = (0..5)
            .map(|i| [iri(&format!("http://example.com/i{i}")), rdf_type, c])
            .collect();
        for fact in [[c, subclass, d], members[0]] {
            tx.insert_encoded(encode(fact).in_default_graph());
        }
        let loaded = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
        tx.commit().unwrap();
        let mut ground = loaded.program.expect("the ground program after the load");
        let mut lookups = Vec::new();
        // Three inserts, one with two statements, and a delete.
        let changes = [
            &members[1..2],
            &members[2..3],
            &members[3..5],
            &members[1..2],
        ];
        for (at, change) in changes.into_iter().enumerate() {
            let mut tx = engine.transaction();
            for &fact in change {
                let quad = encode(fact).in_default_graph();
                match at < 3 {
                    true => tx.insert_encoded(quad),
                    false => tx.remove_encoded(quad),
                };
            }
            let before = witness::get(Site::KnownBefore);
            let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
            lookups.push(witness::get(Site::KnownBefore) - before);
            tx.commit().unwrap();
            ground = done.program.unwrap_or(ground);
            let [stored, fresh] = stored_and_fresh(&engine, &program);
            assert_eq!(stored, fresh, "commit {at}");
        }
        assert_eq!(lookups[1..], [1, 2, 0], "the first asked {}", lookups[0]);
    }

    /// The premise-free statements stay in the closure where a commit may not take them for
    /// granted: over a state written without reasoning, after a change that was dropped, and
    /// where one was asserted, in the default graph or a named one, and deleted again.
    #[test]
    fn the_premise_free_statements_survive_every_commit() {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program = Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t));
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let rdf_type = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let graph = TermId::from_raw(iri("http://example.com/g"));
        let member = |tx: &Transaction<'_>, i: usize| -> Triple {
            let iri = |s: String| tx.intern(NamedNodeRef::new_unchecked(&s).into()).raw();
            let class = iri("http://example.com/C".to_owned());
            [iri(format!("http://example.com/i{i}")), rdf_type, class]
        };
        // Written without reasoning: nothing is inferred.
        let first = member(&tx, 0);
        tx.insert_encoded(encode(first).in_default_graph());
        tx.commit().unwrap();
        let mut ground = program.ground_program(&engine.snapshot());
        assert!(
            program.axioms().len() > 16,
            "setup: the rule table's statements"
        );
        // A change maintained and dropped, then the same one committed.
        for commits in [false, true] {
            let mut tx = engine.transaction();
            let next = member(&tx, 1);
            tx.insert_encoded(encode(next).in_default_graph());
            let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
            if commits {
                tx.commit().unwrap();
                ground = done.program.unwrap_or(ground);
            }
        }
        let [stored, fresh] = stored_and_fresh(&engine, &program);
        assert_eq!(stored, fresh, "over a state written without reasoning");
        for (at, &axiom) in program.axioms().iter().enumerate() {
            for (named, insert) in [(false, true), (false, false), (true, true), (true, false)] {
                let mut tx = engine.transaction();
                let mut quad = encode(axiom).in_default_graph();
                if named {
                    quad.graph = graph;
                }
                match insert {
                    true => tx.insert_encoded(quad),
                    false => tx.remove_encoded(quad),
                };
                // With another statement every other time.
                if at % 2 == 0 {
                    let other = member(&tx, 2 + at);
                    tx.insert_encoded(encode(other).in_default_graph());
                }
                let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
                tx.commit().unwrap();
                ground = done.program.unwrap_or(ground);
                let [stored, fresh] = stored_and_fresh(&engine, &program);
                assert_eq!(stored, fresh, "{axiom:?}, named {named}, inserted {insert}");
            }
        }
    }

    /// The same over a stack that keeps equality by representatives, where a merge or a split
    /// of `owl:Thing`'s class rewrites the rows its statements are read from: after each
    /// history of commits, each tried and dropped once before, reads show what a
    /// rematerialisation shows. The other name is interned before the vocabulary or after it,
    /// so either represents the class.
    #[test]
    fn an_equated_term_of_a_premise_free_statement_keeps_it_over_representatives() {
        const NAMED: bool = true;
        for first in [true, false] {
            for steps in 1..=15 {
                let engine = Engine::new(EngineConfig {
                    background_maintenance: false,
                    ..EngineConfig::default()
                })
                .unwrap();
                let mut tx = engine.transaction();
                let iri = |tx: &Transaction<'_>, s: &str| {
                    tx.intern(NamedNodeRef::new_unchecked(s).into()).raw()
                };
                if first {
                    iri(&tx, "http://example.com/T");
                }
                let program =
                    Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
                        .storing_representatives(true);
                tx.read_equality_as(program.same_as.map(TermId::from_raw));
                let [t, c, d, i, j, graph] = ["T", "C", "D", "i", "j", "g"]
                    .map(|s| iri(&tx, &format!("http://example.com/{s}")));
                let rdf_type = iri(&tx, "http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
                let below = iri(&tx, "http://www.w3.org/2000/01/rdf-schema#subClassOf");
                let [thing, class] = ["Thing", "Class"]
                    .map(|s| iri(&tx, &format!("http://www.w3.org/2002/07/owl#{s}")));
                let same = [thing, program.same_as.unwrap(), t];
                let (axiom, copy) = ([thing, rdf_type, class], [t, rdf_type, class]);
                assert!(program.axioms().contains(&axiom), "setup");
                let around = |fact| {
                    [
                        (true, fact, !NAMED),
                        (false, fact, !NAMED),
                        (true, fact, NAMED),
                        (false, fact, NAMED),
                    ]
                };
                let mut history = vec![(true, same, !NAMED)];
                history.extend(around(axiom));
                history.extend(around(copy));
                history.push((true, [c, below, d], !NAMED));
                history.extend(around(axiom));
                history.push((false, same, !NAMED));
                assert_eq!(history.len(), 15);
                // Loaded, then one commit that finds the statements.
                tx.insert_encoded(encode([i, rdf_type, c]).in_default_graph());
                let loaded = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
                tx.commit().unwrap();
                let mut ground = loaded.program.expect("the ground program after the load");
                let mut tx = engine.transaction();
                tx.insert_encoded(encode([j, rdf_type, c]).in_default_graph());
                let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
                tx.commit().unwrap();
                ground = done.program.unwrap_or(ground);
                assert!(ground.holds_axioms(), "setup: found");
                for &(insert, fact, named) in &history[..steps] {
                    for commits in [false, true] {
                        let mut tx = engine.transaction();
                        let mut quad = encode(fact).in_default_graph();
                        if named {
                            quad.graph = TermId::from_raw(graph);
                        }
                        match insert {
                            true => tx.insert_encoded(quad),
                            false => tx.remove_encoded(quad),
                        };
                        let done =
                            maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
                        if commits {
                            tx.commit().unwrap();
                            ground = done.program.unwrap_or(ground);
                        }
                    }
                }
                let shown = || -> std::collections::BTreeSet<Triple> {
                    (engine.snapshot())
                        .quads_for_pattern_in(ReadModel::Materialised, &QuadPattern::all())
                        .map(triple)
                        .collect()
                };
                let maintained = shown();
                let remat = engine.rematerialisation();
                let closure = super::super::materialise(&program, remat.base());
                remat.finish(closure.inferred).unwrap();
                assert_eq!(
                    maintained,
                    shown(),
                    "the other name first: {first}, after {steps} of the commits"
                );
            }
        }
    }

    #[test]
    fn a_first_load_is_materialised_and_the_next_commit_takes_the_delta() {
        use crate::delta::policy::Plan;
        for consistent in [true, false] {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let program =
                Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t));
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let rdf_type = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
            let subclass = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
            let disjoint = iri("http://www.w3.org/2002/07/owl#disjointWith");
            // A subclass chain of 20 with 10 individuals at the bottom (an A/B's, small).
            let class = |n: usize| iri(&format!("http://example.com/C{n}"));
            let mut facts: Vec<Triple> = (1..20)
                .map(|n| [class(n), subclass, class(n - 1)])
                .collect();
            facts.extend((0..10).map(|i| {
                [
                    iri(&format!("http://example.com/i{i}")),
                    rdf_type,
                    class(19),
                ]
            }));
            if !consistent {
                facts.push([class(0), disjoint, class(19)]);
            }
            let next = [iri("http://example.com/j"), rdf_type, class(10)];
            for &fact in &facts {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            let done = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
            assert_eq!(done.work.plan, Plan::Rebuild, "consistent {consistent}");
            assert_eq!(
                done.violations.consistent(),
                consistent,
                "{:?}",
                done.violations
            );
            if !consistent {
                continue;
            }
            tx.commit().unwrap();
            let snapshot = engine.snapshot();
            let stored: HashSet<EncodedTriple> = snapshot
                .stored()
                .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
                .map(Into::into)
                .collect();
            let fresh: HashSet<EncodedTriple> = super::super::materialise(&program, &snapshot)
                .inferred
                .into_iter()
                .filter(|t| !snapshot.contains_in(ReadModel::Asserted, &t.in_default_graph()))
                .collect();
            assert_eq!(stored, fresh);
            let ground = done.program.expect("the ground program after the load");
            let mut tx = engine.transaction();
            tx.insert_encoded(encode(next).in_default_graph());
            let done = maintain(&program, Some(&ground), &mut tx, crate::eval::NEVER).unwrap();
            assert_ne!(
                done.work.plan,
                Plan::Rebuild,
                "a loaded state takes the delta"
            );
        }
    }

    #[test]
    fn cancelling_a_split_or_revival_discards_the_prospective_closure() {
        for revive in [false, true] {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let program =
                Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
                    .hiding_unnamed_classes(true)
                    .unwrap()
                    .storing_representatives(true);
            tx.read_equality_as(program.same_as.map(TermId::from_raw));
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let [a, b, p, x, class] =
                ["a", "b", "p", "x", "Class"].map(|s| iri(&format!("http://example.com/{s}")));
            let range = iri("http://www.w3.org/2000/01/rdf-schema#range");
            let subclass = iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
            let union = iri("http://www.w3.org/2002/07/owl#unionOf");
            let first = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first");
            let rest = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest");
            let nil = iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil");
            let u = tx.intern(BlankNodeRef::new_unchecked("u").into()).raw();
            let list = tx.intern(BlankNodeRef::new_unchecked("list").into()).raw();
            let equality = [a, program.same_as.unwrap(), b];
            for fact in [
                equality,
                [a, p, x],
                [p, range, u],
                [u, union, list],
                [list, first, class],
                [list, rest, nil],
            ] {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            tx.commit().unwrap();
            let remat = engine.rematerialisation();
            let closure = super::super::materialise(&program, remat.base());
            remat.finish(closure.inferred).unwrap();
            let before = engine.snapshot();
            let ground = program.ground_program(&before);
            let change = |tx: &mut Transaction<'_>| {
                tx.remove_encoded(encode(equality).in_default_graph());
                if revive {
                    tx.insert_encoded(encode([u, subclass, class]).in_default_graph());
                }
            };
            // Count the cancellation checkpoints, including the final one after
            // grounding; no timing or race. Each run has a program that knows nothing yet of
            // its state, so all have the same checkpoints.
            let polls = AtomicUsize::new(0);
            let mut tx = engine.transaction();
            change(&mut tx);
            maintain(&program, Some(&ground.clone()), &mut tx, &|| {
                polls.fetch_add(1, Ordering::Relaxed);
                false
            })
            .unwrap();
            drop(tx);
            let total = polls.load(Ordering::Relaxed);
            assert!(total > 1);
            for at in [0, total / 2, total - 1] {
                polls.store(0, Ordering::Relaxed);
                let mut tx = engine.transaction();
                change(&mut tx);
                let result = maintain(&program, Some(&ground.clone()), &mut tx, &|| {
                    polls.fetch_add(1, Ordering::Relaxed) >= at
                });
                assert!(result.is_err(), "revive={revive}, checkpoint={at}");
                drop(tx);
                assert_eq!(engine.snapshot().revision(), before.revision());
            }
        }
    }

    /// Spec (reasoning-semantics.md, the `owl2-ql` row: as in v1.5.0, the rules read an
    /// annotation property's domain and range as any property's): over a committed state with
    /// `:note` declared an annotation property or not, a commit giving `:note` a domain and a
    /// range and using it derives `:alice a :Doc` and `:bob a :Doc`, and is maintained the same
    /// way either way: the declaration changes nothing the commit does.
    #[test]
    fn a_commit_through_an_annotation_propertys_domain_derives_its_memberships_under_owl2_ql() {
        let mut seen = Vec::new();
        for declared in [true, false] {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let ruleset = crate::rulesets::Ruleset::Owl2Ql;
            let program = Program::compile(&ruleset.into(), &|t| tx.intern(t));
            let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
            let [note, doc, person, alice, bob] = ["note", "Doc", "Person", "alice", "bob"]
                .map(|local| iri(&format!("http://example.com/{local}")));
            let [rdf_type, annotation, domain, range] = [
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
                "http://www.w3.org/2002/07/owl#AnnotationProperty",
                "http://www.w3.org/2000/01/rdf-schema#domain",
                "http://www.w3.org/2000/01/rdf-schema#range",
            ]
            .map(iri);
            let mut before = vec![[alice, rdf_type, person]];
            if declared {
                before.push([note, rdf_type, annotation]);
            }
            for fact in before {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            tx.commit().unwrap();
            let remat = engine.rematerialisation();
            let closure = super::super::materialise(&program, remat.base());
            remat.finish(closure.inferred).unwrap();
            let mut tx = engine.transaction();
            for fact in [[note, domain, doc], [note, range, doc], [alice, note, bob]] {
                tx.insert_encoded(encode(fact).in_default_graph());
            }
            let done = maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
            let inferred = |fact: Triple| {
                let pattern = pattern(fact.map(Some), GraphSelector::Any);
                tx.quads_for_pattern_in(ReadModel::Inferred, &pattern)
                    .next()
                    .is_some()
            };
            let typed = [alice, bob].map(|x| inferred([x, rdf_type, doc]));
            seen.push(format!("typed {typed:?}, {:?}", done.work.plan));
            assert_eq!(typed, [true; 2], "declared {declared}");
        }
        assert_eq!(seen[0], seen[1], "the declaration changed the commit");
    }

    /// One class of `n` identities in the default graph, `c0 owl:sameAs ci` with its
    /// diagonal `c0 owl:sameAs c0`, `c0 owl:inverseOf c0` where `inverse`, and one statement
    /// in a named graph (the quad layout, where an expanded read asks each copy whether it
    /// is shown), with equality installed: the engine and `owl:sameAs`.
    #[cfg(debug_assertions)]
    fn one_class(n: usize, inverse: bool) -> (Engine, u64) {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let same_as = iri("http://www.w3.org/2002/07/owl#sameAs");
        let inverse_of = iri("http://www.w3.org/2002/07/owl#inverseOf");
        let [p, o, g] = ["p", "o", "g"].map(|t| iri(&format!("http://example.com/{t}")));
        let class: Vec<u64> = (0..n)
            .map(|i| iri(&format!("http://example.com/c{i}")))
            .collect();
        for &c in &class {
            tx.insert_encoded(encode([class[0], same_as, c]).in_default_graph());
        }
        if inverse {
            tx.insert_encoded(encode([class[0], inverse_of, class[0]]).in_default_graph());
        }
        tx.insert_encoded(EncodedQuad::new(
            TermId::from_raw(p),
            TermId::from_raw(p),
            TermId::from_raw(o),
            TermId::from_raw(g),
        ));
        tx.commit().unwrap();
        engine
            .transaction()
            .install(Some(TermId::from_raw(same_as)), None);
        (engine, same_as)
    }

    /// The work a read did in the engine on this thread: the stored positions its scans
    /// passed, the runs it searched, and the copies of stored statements it made (a read may
    /// ask each copy whether it is shown; with none made it asks none).
    #[cfg(debug_assertions)]
    #[derive(Debug, Clone, Copy)]
    struct Work {
        positions: u64,
        searches: u64,
        copies: u64,
    }

    #[cfg(debug_assertions)]
    impl Work {
        fn now() -> Self {
            use nrese_engine::witness::{Site, get};
            Self {
                positions: get(Site::ScanSteps),
                searches: get(Site::RunProbes),
                copies: get(Site::ExpandCopies),
            }
        }

        /// What `read` does, and its answer.
        fn of<R>(read: impl FnOnce() -> R) -> (R, Self) {
            let before = Self::now();
            let answer = read();
            let after = Self::now();
            let work = Self {
                positions: after.positions - before.positions,
                searches: after.searches - before.searches,
                copies: after.copies - before.copies,
            };
            (answer, work)
        }

        /// Whether this is within `allowed`, its copies none.
        fn within(&self, allowed: &Self) -> bool {
            self.positions <= allowed.positions
                && self.searches <= allowed.searches
                && self.copies == 0
        }
    }

    /// The fixture's seeks for `pattern`: the runs one read of its stored statements
    /// searches in `base` (a range search per run of each stack).
    #[cfg(debug_assertions)]
    fn seeks(base: &Snapshot, pattern: &QuadPattern) -> u64 {
        let stored = base.stored();
        Work::of(|| {
            stored
                .quads_for_pattern_in(ReadModel::Materialised, pattern)
                .count()
        })
        .1
        .searches
    }

    /// Spec (`Base::estimate`, an upper bound for planning; the unrelated delete under a
    /// wide class): an engine base's estimate of `[?, owl:sameAs, ?]` over one class works in
    /// the stored statements it bounds. Over [`one_class`] at 100, 1,000 and 5,000 identities,
    /// its classes built first, it answers more than zero, passing at most the n stored
    /// `sameAs` statements, searching no more runs than one stored read of them, and making
    /// no copy. An exact count makes each of the diagonal's n² pairs a copy and asks whether
    /// it is shown. Every size is tried before the verdict.
    #[test]
    #[cfg(debug_assertions)]
    fn an_engine_base_estimate_over_one_class_works_in_its_stored_statements() {
        let mut wrong = Vec::new();
        for n in [100, 1_000, 5_000] {
            let (engine, same_as) = one_class(n, false);
            let tx = engine.transaction();
            let base = EngineBase::new(&tx, &[]);
            assert!(tx.base().equality_classes().is_some(), "built first");
            let read = pattern([None, Some(same_as), None], GraphSelector::Any);
            let allowed = Work {
                positions: n as u64,
                searches: seeks(tx.base(), &read),
                copies: 0,
            };
            let poll = Poller::never();
            let (estimate, work) = Work::of(|| base.estimate([None, Some(same_as), None], &poll));
            if !matches!(estimate, Ok(e) if e > 0) || !work.within(&allowed) {
                wrong.push(format!("{n}: {estimate:?}, {work:?}, at most {allowed:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `facts` committed, each `[s, p, o]` in the graph named, or the default graph, with
    /// equality installed under `owl:sameAs`: a term `_:x` is a blank node, `sameAs` and
    /// `inverseOf` OWL's, any other one `http://example.com/{term}`.
    fn store(facts: &[([&str; 3], Option<&str>)]) -> Engine {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let mut id = |term: &str| match term {
            "sameAs" | "inverseOf" => {
                let iri = format!("http://www.w3.org/2002/07/owl#{term}");
                tx.intern(NamedNodeRef::new_unchecked(&iri).into())
            }
            _ if term.starts_with("_:") => {
                tx.intern(BlankNodeRef::new_unchecked(&term[2..]).into())
            }
            _ => {
                let iri = format!("http://example.com/{term}");
                tx.intern(NamedNodeRef::new_unchecked(&iri).into())
            }
        };
        let same_as = id("sameAs");
        let quads: Vec<EncodedQuad> = facts
            .iter()
            .map(|&([s, p, o], graph)| {
                let graph = graph.map_or(TermId::DEFAULT_GRAPH, &mut id);
                EncodedQuad::new(id(s), id(p), id(o), graph)
            })
            .collect();
        for quad in quads {
            tx.insert_encoded(quad);
        }
        tx.commit().unwrap();
        engine.transaction().install(Some(same_as), None);
        engine
    }

    /// Spec (a change runs its delta unless the base holds an inverse property expression):
    /// the answer is whether a shown `owl:inverseOf` statement has a blank endpoint, as a read
    /// of every shown one tells. Cases: named rows alone, of IRIs, beside a class of blanks;
    /// a blank brought in by a default seed's class; a named row with a blank; a default copy
    /// hidden by its named assertion; a named row under another identity of `owl:inverseOf`.
    #[test]
    fn whether_a_base_holds_an_inverse_expression_is_what_its_shown_statements_say() {
        type Facts<'a> = &'a [([&'a str; 3], Option<&'a str>)];
        let cases: [(&str, Option<bool>, Facts<'_>); 5] = [
            (
                "named rows alone",
                Some(false),
                &[
                    (["a", "sameAs", "_:b1"], None),
                    (["a", "sameAs", "_:b2"], None),
                    (["a", "inverseOf", "p1"], Some("g")),
                    (["a", "inverseOf", "p2"], Some("g")),
                ],
            ),
            (
                "a blank by a default seed",
                Some(true),
                &[
                    (["a", "sameAs", "_:b"], None),
                    (["a", "inverseOf", "p"], None),
                ],
            ),
            (
                "a named blank",
                Some(true),
                &[(["_:x", "inverseOf", "p"], Some("g"))],
            ),
            (
                "a copy hidden by its named assertion",
                Some(true),
                &[
                    (["a", "sameAs", "_:b"], None),
                    (["a", "inverseOf", "p"], None),
                    (["_:b", "inverseOf", "p"], Some("g")),
                ],
            ),
            (
                "a named row under another identity",
                None,
                &[
                    (["inverseOf", "sameAs", "q"], None),
                    (["_:x", "q", "p"], Some("g")),
                ],
            ),
        ];
        let mut wrong = Vec::new();
        for (what, expected, facts) in cases {
            let engine = store(facts);
            let tx = engine.transaction();
            let base = tx.base();
            let inverse_of = base
                .lookup(
                    NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#inverseOf").into(),
                )
                .expect("interned");
            let blank = |t: TermId| t.kind() == TermKind::BlankNode;
            let shown = base
                .quads_for_pattern_in(
                    ReadModel::Materialised,
                    &pattern([None, Some(inverse_of.raw()), None], GraphSelector::Any),
                )
                .any(|q| blank(q.subject) || blank(q.object));
            let found = has_inverse_expression(base, &Poller::never());
            if found != Ok(shown) || expected.is_some_and(|e| e != shown) {
                wrong.push(format!(
                    "{what}: {found:?}, shown {shown}, expected {expected:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (as above): the question reads the stored `owl:inverseOf` statements once and
    /// looks through each class an endpoint has at most once, making no copy. Over
    /// [`one_class`] with `c0 owl:inverseOf c0` (an all-IRI class: no copy has a blank
    /// endpoint), and over `c0 owl:sameAs _:b{i}` with `c0 owl:inverseOf p{i}` in a named graph
    /// alone (its rows read as stored), at 1,000 and 5,000, its classes built first: it answers
    /// no, passing at most the stored `owl:inverseOf` statements, looking through at most n
    /// identities, searching no more runs than one stored read of those statements, and
    /// making no copy. Scanning every copy makes n² of them; probing a blank's copies for each
    /// named row searches n² times. Every case is tried before the verdict.
    #[test]
    #[cfg(debug_assertions)]
    fn whether_a_base_holds_an_inverse_expression_is_asked_in_its_stored_statements() {
        use crate::witness::{Site, get};
        let mut wrong = Vec::new();
        for n in [1_000, 5_000] {
            let blanks: Vec<([String; 3], Option<&str>)> = (0..n)
                .flat_map(|i| {
                    [
                        (["c0".into(), "sameAs".into(), format!("_:b{i}")], None),
                        (
                            ["c0".into(), "inverseOf".into(), format!("p{i}")],
                            Some("g"),
                        ),
                    ]
                })
                .collect();
            let blanks: Vec<([&str; 3], Option<&str>)> = blanks
                .iter()
                .map(|(t, g)| ([&*t[0], &*t[1], &*t[2]], *g))
                .collect();
            let cases = [
                ("one class", one_class(n, true).0, 1),
                ("named rows beside blanks", store(&blanks), n as u64),
            ];
            for (what, engine, rows) in cases {
                let tx = engine.transaction();
                let base = tx.base();
                assert!(base.equality_classes().is_some(), "built first");
                let inverse_of = base
                    .lookup(
                        NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#inverseOf")
                            .into(),
                    )
                    .expect("interned");
                let read = pattern([None, Some(inverse_of.raw()), None], GraphSelector::Any);
                let allowed = Work {
                    positions: rows,
                    searches: seeks(base, &read),
                    copies: 0,
                };
                let identities = get(Site::ClassIdentity);
                let poll = Poller::never();
                let (found, work) = Work::of(|| has_inverse_expression(base, &poll));
                let identities = get(Site::ClassIdentity) - identities;
                if found != Ok(false) || !work.within(&allowed) || identities > n as u64 {
                    wrong.push(format!(
                        "{what}, {n}: {found:?}, {work:?} and {identities} identities, at most \
                         {allowed:?} and {n}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (a stop tells the commit it stopped, and the revision before it stands): a commit
    /// that merges two classes of 2 × `POLL_UNITS` identities each, over representatives,
    /// copies the classes into a partition of its own and merges it, asking its stop as it
    /// goes. Stopped at each ask an unstopped merge makes after the first, the stage that
    /// stores the facts over representatives fails, and once its transaction is dropped the
    /// engine's revision and stacks are as before.
    #[test]
    fn a_stop_while_the_classes_merge_leaves_the_revision_before() {
        let k = 2 * nrese_exec::POLL_UNITS as usize;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program = Program::compile(&crate::rulesets::Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
            .hiding_unnamed_classes(true)
            .unwrap()
            .storing_representatives(true);
        tx.read_equality_as(program.same_as.map(TermId::from_raw));
        let same_as = program.same_as.unwrap();
        let iri = |s: &str| tx.intern(NamedNodeRef::new_unchecked(s).into()).raw();
        let [a, b] = ["a", "b"].map(|s| iri(&format!("http://example.com/{s}")));
        let members: Vec<[u64; 3]> = (1..k)
            .flat_map(|i| {
                let ai = iri(&format!("http://example.com/a{i}"));
                let bi = iri(&format!("http://example.com/b{i}"));
                [[a, same_as, ai], [b, same_as, bi]]
            })
            .collect();
        for fact in members {
            tx.insert_encoded(encode(fact).in_default_graph());
        }
        tx.commit().unwrap();
        let before = engine.snapshot();
        assert!(before.equality_classes().is_some(), "built first");
        let sizes = |s: &Snapshot| [ReadModel::Asserted, ReadModel::Inferred].map(|m| s.len_in(m));
        let merge = |stop: crate::eval::Stop<'_>| {
            let mut tx = engine.transaction();
            tx.insert_encoded(encode([a, same_as, b]).in_default_graph());
            let poll = Poller::new(stop).expect("not stopped at its first ask");
            let update = delta::Update::default();
            store_over_representatives(&program, &update, &[], &mut tx, &poll).map(|_| ())
        };
        let asks = AtomicUsize::new(0);
        let unstopped = merge(&|| {
            asks.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert_eq!(unstopped, Ok(()));
        let total = asks.load(Ordering::Relaxed);
        assert!(total > 4, "the merge asks as it goes ({total})");
        let mut wrong = Vec::new();
        for at in 1..total {
            let asked = AtomicUsize::new(0);
            let result = merge(&|| asked.fetch_add(1, Ordering::Relaxed) >= at);
            let now = engine.snapshot();
            if result != Err(Stopped)
                || now.revision() != before.revision()
                || sizes(&now) != sizes(&before)
            {
                wrong.push(format!("stopped at ask {at} of {total}: {result:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
