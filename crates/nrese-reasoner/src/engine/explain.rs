//! Explanations over the engine: violations for reject reports, why a statement holds,
//! its justifications ([`super::explain_fact`], [`super::justify_fact`]).

use std::{borrow::Cow, cell::OnceCell};

use nrese_engine::{GraphSelector, ReadModel, Snapshot, TermId, Transaction};

use super::{Program, decoded, pattern, triple};
use crate::delta::{Base, VisitsBase};
use crate::eval::{GroundProgram, NEVER, Poller, Probe, Stop, Stopped, Visit};
use crate::explain::{DERIVATIONS, Exhausted};
use crate::ir::{Triple, Violation};

/// What an OWL 2 RL consistency rule's violation means, for reject reports.
fn describe(rule: &str) -> &'static str {
    match rule {
        "cax-dw" => "an instance of two disjoint classes",
        "cax-adc" => "an instance of two classes of an owl:AllDisjointClasses axiom",
        "cls-com" => "an instance of a class and of its complement",
        "cls-nothing2" => "an instance of owl:Nothing",
        "cls-thing-empty" => "owl:Thing is a subclass of owl:Nothing, so nothing can exist",
        "cls-maxc1" | "cls-maxqc1" | "cls-maxqc2" => "a maximum cardinality of 0 is exceeded",
        "prp-irp" => "an irreflexive property relates a resource to itself",
        "prp-asyp" => "an asymmetric property holds in both directions",
        "prp-pdw" => "two disjoint properties relate the same pair",
        "prp-adp" => "two properties of an owl:AllDisjointProperties axiom relate the same pair",
        "prp-pdw-value" => {
            "two disjoint data properties give one subject the same data value, written two ways"
        }
        "prp-adp-value" => {
            "two data properties of an owl:AllDisjointProperties axiom give one subject the same \
             data value, written two ways"
        }
        "prp-npa1" | "prp-npa2" => "a negative property assertion is contradicted",
        "eq-diff1" | "eq-diff2" | "eq-diff3" => "resources declared different are the same",
        "dt-not-type" => "a literal is typed with a datatype whose value space doesn't contain it",
        "dt-diff" => "two different data values would be the same",
        _ => "a consistency rule is violated",
    }
}

/// A violation decoded for a reject report: the violated rule's premises under its
/// bindings (the facts that clash), each marked asserted or inferred.
///
/// `readable`, where the committer may not read every graph, tells whether an asserted
/// statement is in a graph it may read: only those premises are shown. An inferred one is
/// withheld too (it may follow from graphs the committer can't read, and a rejected
/// commit's state has no support sets to tell). The withheld ones are counted, and no
/// term of theirs reaches the report.
pub fn explain_violation(
    program: &Program,
    violation: &Violation,
    tx: &Transaction<'_>,
    readable: Option<&dyn Fn(Triple) -> bool>,
) -> crate::RejectExplanation {
    explain_violation_until(program, violation, tx, readable, None, NEVER)
}

/// The state a violation is explained in ([`explain_violation_until`]): a refused write's
/// pending state, or a published snapshot. Not re-exported: only this module implements it.
pub trait ViolationState {
    /// The term `id` names.
    fn decode(&self, id: TermId) -> Option<nrese_rdf::Term>;
    /// Whether a statement matching `bound` holds in `model`, in any graph.
    fn holds_any(&self, model: ReadModel, bound: [Option<u64>; 3]) -> bool;
    /// The state as a snapshot, made only for a list premise's derivation.
    fn as_snapshot(&self) -> Snapshot;
}

impl ViolationState for Transaction<'_> {
    fn decode(&self, id: TermId) -> Option<nrese_rdf::Term> {
        Transaction::decode(self, id)
    }

    fn holds_any(&self, model: ReadModel, bound: [Option<u64>; 3]) -> bool {
        let bound = pattern(bound, GraphSelector::Any);
        self.quads_for_pattern_in(model, &bound).next().is_some()
    }

    fn as_snapshot(&self) -> Snapshot {
        self.pending_snapshot()
    }
}

impl ViolationState for Snapshot {
    fn decode(&self, id: TermId) -> Option<nrese_rdf::Term> {
        Snapshot::decode(self, id)
    }

    fn holds_any(&self, model: ReadModel, bound: [Option<u64>; 3]) -> bool {
        let bound = pattern(bound, GraphSelector::Any);
        self.quads_for_pattern_in(model, &bound).next().is_some()
    }

    fn as_snapshot(&self) -> Snapshot {
        self.clone()
    }
}

/// The refusal under the operation's stop, with its prospective ground program
/// where already available. If enrichment is stopped, the clash still stands.
pub fn explain_violation_until(
    program: &Program,
    violation: &Violation,
    tx: &impl ViolationState,
    readable: Option<&dyn Fn(Triple) -> bool>,
    ground: Option<&GroundProgram>,
    stop: Stop<'_>,
) -> crate::RejectExplanation {
    use crate::ir::Term;
    let decode = |id: u64| decoded(tx.decode(TermId::from_raw(id)), id);
    let value = |term: Term| match term {
        Term::Const(c) => Some(c),
        Term::Var(v) => violation.bindings.get(usize::from(v)).copied(),
    };
    let mut withheld = 0usize;
    let mut evidence: Vec<crate::RejectEvidence> = Vec::new();
    let mut list_evidence = Vec::new();
    let mut via = Vec::new();
    let proof = OnceCell::new();
    let holds =
        |[s, p, o]: Triple| tx.holds_any(ReadModel::Materialised, [Some(s), Some(p), Some(o)]);
    // The rule that fired: a name can be several rules' (`eq-diff1` has two forms, a user's
    // rule may be named like a built-in one), and says what is wrong only of a built-in one.
    let place = violation.source.map(|place| place as usize);
    let rule = place.and_then(|place| program.rules.get(place));
    let meaning = match place.is_some_and(|place| place >= program.built_in) {
        true => describe(""),
        false => describe(&violation.rule),
    };
    // Two disjoint properties' facts that give one subject one value have no rule of their
    // own: their bindings are the two facts ([`super::datatypes::disjoint_values_within`]).
    let mut value_clash = Vec::new();
    // prp-pdw's declaration too, in the direction the state holds it: before the two facts,
    // as a rule lists its schema premise first, so the instance stays the focus.
    if let (None, "prp-pdw-value", &[_, p, _, q, _], Some(pdw)) = (
        place,
        violation.rule.as_str(),
        violation.bindings.as_slice(),
        program.property_disjoint_with,
    ) {
        value_clash.extend(
            [[p, pdw, q], [q, pdw, p]]
                .into_iter()
                .find(|&fact| holds(fact)),
        );
    }
    if let (None, "prp-pdw-value" | "prp-adp-value", &[x, p, y, q, z]) = (
        place,
        violation.rule.as_str(),
        violation.bindings.as_slice(),
    ) {
        value_clash.extend([[x, p, y], [x, q, z]]);
    }
    if rule.is_some() || !value_clash.is_empty() {
        let body = (rule.into_iter().flat_map(|rule| &rule.body)).map(|atom| atom.0.map(value));
        for fact in body.chain(value_clash.into_iter().map(|fact| fact.map(Some))) {
            let [Some(s), Some(p), Some(o)] = fact else {
                continue;
            };
            let asserted = tx.holds_any(ReadModel::Asserted, [Some(s), Some(p), Some(o)]);
            if readable.is_some_and(|readable| !asserted || !readable([s, p, o])) {
                withheld += 1;
                continue;
            }
            evidence.push(crate::RejectEvidence {
                role: "premise",
                subject: decode(s),
                predicate: decode(p),
                object: decode(o),
                origin: if asserted { "asserted" } else { "inferred" }.to_owned(),
            });
            if !asserted
                && readable.is_none()
                && let Some(vocabulary) = &program.lists
                && !stop()
                && vocabulary.may_derive([s, p, o], |bound| {
                    tx.holds_any(ReadModel::Materialised, bound)
                })
                && let Some((snapshot, ground)) = proof.get_or_init(|| {
                    let snapshot = tx.as_snapshot();
                    let ground = match ground {
                        Some(ground) => Cow::Borrowed(ground),
                        None => Cow::Owned(program.ground_program_until(&snapshot, stop).ok()?),
                    };
                    Some((snapshot, ground))
                })
                && let Some(poll) = Poller::new(stop)
                && let Some(Ok(explanation)) = crate::explain::explain_with_until(
                    &SnapshotBase {
                        snapshot,
                        axioms: &program.axioms,
                    },
                    ground,
                    [s, p, o],
                    EXPLANATION_BUDGET,
                    &poll,
                )
                && let Some(name @ ("prp-spo2" | "prp-key" | "cls-int1")) =
                    explanation.steps[0].rule.as_deref()
            {
                via.push(name.to_owned());
                for step in explanation
                    .steps
                    .iter()
                    .skip(1)
                    .filter(|step| step.rule.is_none())
                {
                    let [subject, predicate, object] = step.fact.map(decode);
                    list_evidence.push(crate::RejectEvidence {
                        role: "premise",
                        subject,
                        predicate,
                        object,
                        origin: "asserted".to_owned(),
                    });
                }
            }
        }
    }
    // The instance the violation is about: the subject of the last premise shown (OWL 2
    // RL rules list schema premises first), else the first binding, unless premises were
    // withheld (a binding may be a term of theirs).
    let focus = evidence
        .last()
        .map(|e| e.subject.clone())
        .or_else(|| {
            (withheld == 0)
                .then(|| violation.bindings.first().map(|&id| decode(id)))
                .flatten()
        })
        .unwrap_or_default();
    evidence.extend(list_evidence);
    let premises: Vec<String> = evidence
        .iter()
        .map(|e| format!("{} {} {} ({})", e.subject, e.predicate, e.object, e.origin))
        .collect();
    let hidden = match withheld {
        0 => String::new(),
        n => format!(" ({n} premise(s) not shown: inferred, or asserted in graphs you can't read)"),
    };
    via.sort_unstable();
    via.dedup();
    let via = if via.is_empty() {
        String::new()
    } else {
        format!(" via {}", via.join(", "))
    };
    let summary = if premises.is_empty() && withheld == 0 {
        let bindings: Vec<String> = violation.bindings.iter().map(|&id| decode(id)).collect();
        format!("{} ({}): {}", violation.rule, meaning, bindings.join(", "))
    } else {
        format!(
            "{} ({}): {}{via}{hidden}",
            violation.rule,
            meaning,
            premises.join("; ")
        )
    };
    crate::RejectExplanation {
        summary,
        violated_constraint: violation.rule.clone(),
        focus_resource: focus,
        evidence,
    }
}

/// One step of an inference's explanation ([`explain_fact`]), decoded: the fact, whether it
/// is asserted or inferred, the rule that derives it and its premises (indexes of steps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceStep {
    /// The statement's terms (N-Triples); empty for a `hidden` step.
    pub subject: String,
    pub predicate: String,
    pub object: String,
    /// `asserted`, `inferred`, or `hidden`: asserted in no graph the requester may read
    /// (the step stays, so the proof's shape does, without the statement).
    pub origin: &'static str,
    /// The rule (`cax-sco`, `prp-trp`, ...); `None` for an asserted fact.
    pub rule: Option<String>,
    pub premises: Vec<usize>,
}

/// Facts an explanation examines at most.
const EXPLANATION_BUDGET: usize = 4096;

/// Why the fact `[s, p, o]` holds in `snapshot` under `program`: a derivation of it from
/// asserted facts ([`crate::explain`]), the fact first. `None` if it doesn't hold;
/// [`Exhausted`] if it holds and no derivation is found within the budget.
///
/// `readable`, where the requester may not read every graph, tells whether an asserted
/// statement is in a graph it may read: steps on others are `hidden`.
pub fn explain_fact(
    program: &Program,
    snapshot: &Snapshot,
    fact: Triple,
    readable: Option<&dyn Fn(Triple) -> bool>,
) -> Option<Result<Vec<InferenceStep>, Exhausted>> {
    explain_fact_until(program, snapshot, fact, readable, NEVER)
}

/// [`explain_fact`] under the caller's stop.
pub fn explain_fact_until(
    program: &Program,
    snapshot: &Snapshot,
    fact: Triple,
    readable: Option<&dyn Fn(Triple) -> bool>,
    stop: Stop<'_>,
) -> Option<Result<Vec<InferenceStep>, Exhausted>> {
    let base = SnapshotBase {
        snapshot,
        axioms: &program.axioms,
    };
    let rules = program.rules();
    let explanation =
        match crate::explain::explain_until(&base, rules, fact, EXPLANATION_BUDGET, stop)? {
            Ok(explanation) => explanation,
            Err(exhausted) => return Some(Err(exhausted)),
        };
    let decode = |id: u64| decoded(snapshot.decode(TermId::from_raw(id)), id);
    Some(Ok(explanation
        .steps
        .into_iter()
        .map(|step| {
            let [s, p, o] = step.fact;
            if step.rule.is_none() && readable.is_some_and(|readable| !readable(step.fact)) {
                return InferenceStep {
                    subject: String::new(),
                    predicate: String::new(),
                    object: String::new(),
                    origin: "hidden",
                    rule: None,
                    premises: step.premises,
                };
            }
            InferenceStep {
                subject: decode(s),
                predicate: decode(p),
                object: decode(o),
                origin: if step.rule.is_some() {
                    "inferred"
                } else {
                    "asserted"
                },
                rule: step.rule,
                premises: step.premises,
            }
        })
        .collect()))
}

/// Which justifications of an inferred statement to compute ([`justify_fact`]), in order
/// of cost (docs/design/owl2-dl.md §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JustificationMode {
    /// One minimal set of asserted statements the statement follows from.
    One,
    /// The statements every justification has.
    Core,
    /// The statements some justification has (the relevant ones).
    Union,
    /// The `k` smallest justifications.
    Top(usize),
    /// Every justification, smallest first (up to [`JUSTIFICATIONS_AT_MOST`]).
    All,
}

/// Justifications listed at most (`all`, `top-k`): past it the answer says it isn't
/// complete.
pub const JUSTIFICATIONS_AT_MOST: usize = 1000;

/// Resolution steps a justification enumeration takes at most.
const JUSTIFICATION_BUDGET: usize = 500_000;

/// A statement of a justification, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JustifiedStatement {
    /// The statement's terms (N-Triples); empty when `hidden`.
    pub subject: String,
    pub predicate: String,
    pub object: String,
    /// `asserted`, or `hidden`: asserted in no graph the requester may read.
    pub origin: &'static str,
}

/// The justifications of an inferred statement ([`justify_fact`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JustificationAnswer {
    pub mode: JustificationMode,
    /// `one`, `top-k`, `all`: the justifications, smallest first; `core`, `union`: one set.
    pub sets: Vec<Vec<JustifiedStatement>>,
    /// Whether the answer is exact: every derivation was collected, and the enumeration
    /// (`top-k`, `all`, `union`) ended within its limits.
    pub complete: bool,
    /// For `one`, `top-k` and `all`: whether a proof of the statement from each listed
    /// justification was checked step by step against the rules (the proof checker:
    /// always, so a `false` is an engine error to report). `None` for `core` and `union`.
    pub verified: Option<bool>,
    /// Whether each justification that names an expression holds its whole definition, as
    /// [`justify_fact_until`]'s `defined` has it: false too where they are too many to look at.
    pub whole: bool,
}

/// The justifications of the fact `[s, p, o]` in `snapshot` under `program`: minimal sets
/// of asserted statements it follows from, computed on its proof graph
/// (`explain::proof_graph`, the proof IR of `nrese-owl`). `None` if it
/// doesn't hold; [`Exhausted`] if it holds and the graph has no justification of it. So an
/// empty `core` says that no statement is in every one. `readable` as for [`explain_fact`].
pub fn justify_fact(
    program: &Program,
    snapshot: &Snapshot,
    fact: Triple,
    mode: JustificationMode,
    readable: Option<&dyn Fn(Triple) -> bool>,
) -> Option<Result<JustificationAnswer, Exhausted>> {
    justify_fact_until(program, snapshot, fact, mode, readable, None, NEVER)
}

/// Resolution steps the look at every justification for its expressions takes at most.
const WHOLE_BUDGET: usize = 10_000;

/// Whether `set`, sorted, holds the whole definition of each node it names, of `defined`.
fn names_whole(set: &[Triple], defined: &[(u64, Vec<Triple>)]) -> bool {
    let named = |node: u64| set.iter().any(|&[s, _, o]| s == node || o == node);
    let holds = |triple: &Triple| set.binary_search(triple).is_ok();
    (defined.iter()).all(|(node, definition)| !named(*node) || definition.iter().all(holds))
}

/// [`justify_fact`] under the caller's stop. `defined`: the statements that define the
/// expression a node stands for (none: it stands for none), asked for
/// [`JustificationAnswer::whole`]. The rules can do with a part of an expression that OWL 2
/// reads only whole, and a `core` or a `union` doesn't show it.
pub fn justify_fact_until(
    program: &Program,
    snapshot: &Snapshot,
    fact: Triple,
    mode: JustificationMode,
    readable: Option<&dyn Fn(Triple) -> bool>,
    defined: Option<&dyn Fn(u64) -> Vec<Triple>>,
    stop: Stop<'_>,
) -> Option<Result<JustificationAnswer, Exhausted>> {
    let base = SnapshotBase {
        snapshot,
        axioms: &program.axioms,
    };
    let poll = Poller::new(stop)?;
    if !base.contains(fact, &poll).ok()? {
        return None;
    }
    let ground = program.ground_program_until(snapshot, stop).ok()?;
    let graph = crate::explain::proof_graph(&base, &ground, fact, EXPLANATION_BUDGET, &poll)?;
    if !graph.derivable(&|_| true) {
        return Some(Err(Exhausted {
            budget: EXPLANATION_BUDGET,
            counted: "distinct statements",
            branches: DERIVATIONS,
        }));
    }
    let (sets, complete) = match mode {
        JustificationMode::One => (graph.one().into_iter().collect(), graph.complete),
        JustificationMode::Core => (vec![graph.core()], graph.complete),
        JustificationMode::Union => {
            let (union, complete) = graph.union(JUSTIFICATION_BUDGET);
            (vec![union], complete)
        }
        JustificationMode::Top(_) | JustificationMode::All => {
            let limit = match mode {
                JustificationMode::Top(k) => k.min(JUSTIFICATIONS_AT_MOST),
                _ => JUSTIFICATIONS_AT_MOST,
            };
            let found = graph.justifications(limit, JUSTIFICATION_BUDGET);
            // Top-k asks for the k smallest: having them is the whole answer.
            let complete = found.complete
                || matches!(mode, JustificationMode::Top(k) if found.found.len() == k && found.ranked);
            (found.found, complete)
        }
    };
    let whole = defined.is_none_or(|defined| {
        let nodes: std::collections::BTreeSet<u64> = (graph.axioms().iter())
            .flat_map(|&[s, _, o]| [s, o])
            .collect();
        let defined: Vec<(u64, Vec<Triple>)> = (nodes.into_iter())
            .map(|node| (node, defined(node)))
            .filter(|(_, definition)| !definition.is_empty())
            .collect();
        let whole = |sets: &[Vec<Triple>]| sets.iter().all(|set| names_whole(set, &defined));
        if defined.is_empty() || mode == JustificationMode::All {
            return whole(&sets);
        }
        let every = graph.justifications(JUSTIFICATIONS_AT_MOST, WHOLE_BUDGET);
        every.complete && whole(&every.found)
    });
    let verified = match mode {
        JustificationMode::Core | JustificationMode::Union => None,
        _ => Some(sets.iter().all(|set| {
            graph
                .proof_from(&|a| set.binary_search(a).is_ok())
                .is_some_and(|proof| {
                    proof
                        .check(&|step| crate::explain::valid_step(&base, &ground, step, &poll))
                        .is_ok()
                })
        })),
    };
    if poll.stopped() || stop() {
        return None;
    }
    let decode = |id: u64| decoded(snapshot.decode(TermId::from_raw(id)), id);
    let statement = |fact: Triple| {
        if readable.is_some_and(|readable| !readable(fact)) {
            return JustifiedStatement {
                subject: String::new(),
                predicate: String::new(),
                object: String::new(),
                origin: "hidden",
            };
        }
        let [s, p, o] = fact;
        JustifiedStatement {
            subject: decode(s),
            predicate: decode(p),
            object: decode(o),
            origin: "asserted",
        }
    };
    Some(Ok(JustificationAnswer {
        mode,
        sets: sets
            .into_iter()
            .map(|set| set.into_iter().map(statement).collect())
            .collect(),
        complete,
        verified,
        whole,
    }))
}

/// A committed state as the reasoner reads it: asserted and inferred statements of every
/// graph, the ruleset's axioms counting as asserted.
pub(crate) struct SnapshotBase<'a> {
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) axioms: &'a [Triple],
}

/// Reads count as [`Base`] says: each quad a scan visits is a delivered position; it
/// filters nothing.
impl VisitsBase for SnapshotBase<'_> {
    fn visit(&self, bound: [Option<u64>; 3], visit: &mut Visit<'_, '_>) {
        for quad in self
            .snapshot
            .quads_for_pattern_in(ReadModel::Materialised, &pattern(bound, GraphSelector::Any))
        {
            if !visit.fact(triple(quad)) {
                return;
            }
        }
    }

    fn size(&self, bound: [Option<u64>; 3], _: Probe<'_, '_>) -> Result<usize, Stopped> {
        let count = self
            .snapshot
            .estimate_in(ReadModel::Materialised, &pattern(bound, GraphSelector::Any));
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    fn holds(&self, fact: Triple, _: Probe<'_, '_>) -> Result<bool, Stopped> {
        Ok(self.snapshot.exists_in(
            ReadModel::Materialised,
            &pattern(fact.map(Some), GraphSelector::Any),
        ))
    }

    fn asserts(&self, fact: Triple, _: Probe<'_, '_>) -> Result<bool, Stopped> {
        Ok(self.axioms.binary_search(&fact).is_ok()
            || self.snapshot.exists_in(
                ReadModel::Asserted,
                &pattern(fact.map(Some), GraphSelector::Any),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A set that names an expression holds it whole with every statement of its definition and
    /// not without any one of them; a set that names it nowhere needs none.
    #[test]
    fn an_expression_is_named_whole_or_not() {
        let (membership, link, class) = ([1, 2, 10], [10, 3, 11], [20, 4, 21]);
        let defined = [(10, vec![link]), (11, vec![[11, 5, 7], [11, 6, 8]])];
        let whole = vec![membership, link, [11, 5, 7], [11, 6, 8], class];
        let mut sorted = whole.clone();
        sorted.sort_unstable();
        assert!(names_whole(&sorted, &defined));
        for left_out in [link, [11, 5, 7], [11, 6, 8]] {
            let mut part = sorted.clone();
            part.retain(|triple| *triple != left_out);
            assert!(!names_whole(&part, &defined), "without {left_out:?}");
        }
        assert!(names_whole(&[class], &defined));
    }
}
