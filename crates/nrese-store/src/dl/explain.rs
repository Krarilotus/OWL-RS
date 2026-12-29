//! Explanations of what OWL 2 DL entails (docs/design/owl2-dl.md §10, version 1 of the
//! black box for the hypertableau): a **justification**, a minimal set of the ontology's
//! axioms that entails the conclusion, each with the triples and graph it was read from.
//!
//! 1. The conclusion is checked to hold at all (an entailment test, or the consistency
//!    check for an inconsistency).
//! 2. The axioms are minimised by divide and conquer (QuickXplain, Junker 2004): with the
//!    DL engines as the oracle it takes O(k log(n/k)) tests for a justification of `k`
//!    of `n` axioms, not one per axiom. Declarations are kept as the background (they
//!    carry no logical content).
//! 3. The result is checked with a fresh test (`verified`), and given in the proof IR's
//!    terms ([`nrese_owl::ProofGraph`]): one inference by the engine from the axioms to
//!    the conclusion, so glass-box steps (the context core's, the RL rules') can join it.
//!
//! All tests, including final verification, share one deadline and cancellation token.
//! Past `dl.explanation_tests` or `dl.timeout`, return a known-entailing set marked not `minimal`
//! or `verified`; no fresh verification timeout is granted. A first test that isn't decided
//! leaves the explanation undecided, never "doesn't hold".

use nrese_dl::limits::{Deadline, Limit};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use nrese_engine::{QuadPattern, ReadModel, Snapshot, TermId};
use nrese_owl::{Axiom, Ontology, ProofGraph};

use super::consistency::{self, Budget, Verdict};
use super::entailment::{self, Entailed};
use crate::reasoning::JustificationMode;

/// What is explained: an axiom the ontology entails, or its inconsistency.
#[derive(Debug, Clone)]
pub(crate) enum Goal {
    Entails(Axiom),
    Inconsistent,
}

/// A justification: the axioms (indexes into the ontology's), and what it took.
#[derive(Debug, Clone)]
pub struct Justification {
    pub axioms: Vec<usize>,
    /// No axiom can be left out (false: a budget ran out before minimisation ended).
    pub minimal: bool,
    /// A fresh test confirmed that the axioms entail the conclusion.
    pub verified: bool,
    /// Entailment tests run.
    pub tests: usize,
    /// The proof IR: one inference by the DL engines from the axioms to the conclusion
    /// (the conclusion `0`).
    pub proof: ProofGraph<u8, usize>,
}

struct Search<'a> {
    ontology: &'a Ontology,
    goal: &'a Goal,
    fresh: &'a [u64],
    budget: &'a Budget,
    background: Vec<usize>,
    tests: usize,
    deadline: Deadline,
    /// Why the search stopped short: the first budget it reached, or the first test the
    /// engines didn't decide.
    stopped: Option<String>,
}

impl Search<'_> {
    /// Whether the axioms `subset` (with the background) give the goal; a test past the
    /// budget, or one the engines don't decide, counts as "no" (so the axioms stay in), and
    /// stops the search.
    fn holds(&mut self, subset: &[usize]) -> bool {
        let cancel = self.budget.cancel.as_ref();
        let stop = match self.budget.explanation_tests {
            Some(most) if self.tests >= most => {
                Some(Limit::ExplanationTests.reached(format!("{most} tests")))
            }
            _ if self.deadline.passed() => Some(Limit::Time.reached("no time left")),
            _ if cancel.is_some_and(|c| c.is_cancelled()) => Some("cancelled".to_owned()),
            _ => None,
        };
        if let Some(why) = stop {
            self.stopped.get_or_insert(why);
            return false;
        }
        self.tests += 1;
        let mut o = Ontology {
            axioms: Vec::new(),
            sources: Vec::new(),
            ..self.ontology.clone()
        };
        for &i in self.background.iter().chain(subset) {
            o.axioms.push(self.ontology.axioms[i].clone());
            o.sources.push(Vec::new());
        }
        let budget = self.budget.remaining(self.deadline);
        match self.goal {
            Goal::Inconsistent => match consistency::check(&o, &budget).verdict {
                Verdict::Inconsistent => true,
                Verdict::Consistent => false,
                Verdict::Unknown(why) => {
                    self.stopped.get_or_insert(why);
                    false
                }
            },
            Goal::Entails(axiom) => match entailment::entails(&o, axiom, self.fresh, &budget) {
                Entailed::Yes => true,
                Entailed::No => false,
                Entailed::Unknown(why) => {
                    self.stopped.get_or_insert(why);
                    false
                }
            },
        }
    }

    /// QuickXplain: a minimal part of `candidates` that, with `base`, gives the goal
    /// (given that `base` ∪ `candidates` does). `tested`: whether `base` was just grown.
    fn qx(&mut self, base: &[usize], tested: bool, candidates: &[usize]) -> Vec<usize> {
        if tested && self.holds(base) {
            return Vec::new();
        }
        if self.stopped.is_some() {
            return candidates.to_vec();
        }
        if candidates.len() == 1 {
            return candidates.to_vec();
        }
        let (c1, c2) = candidates.split_at(candidates.len() / 2);
        let with_c1: Vec<usize> = base.iter().chain(c1).copied().collect();
        let x2 = self.qx(&with_c1, true, c2);
        let with_x2: Vec<usize> = base.iter().chain(&x2).copied().collect();
        let x1 = self.qx(&with_x2, !x2.is_empty(), c1);
        let mut out = x1;
        out.extend(x2);
        out
    }

    /// Verify with the time and test count still left, or return the full set whose
    /// entailment was established before minimisation. Never restart a spent search.
    fn finish(&mut self, candidates: Vec<usize>, mut axioms: Vec<usize>) -> Justification {
        let mut minimal = self.stopped.is_none();
        let verified = self.holds(&axioms);
        if !verified {
            axioms = candidates;
            minimal = false;
        }
        axioms.sort_unstable();
        let mut proof = ProofGraph::new(0u8);
        proof.add("owl2-dl", &[], &axioms, 0u8);
        Justification {
            axioms,
            minimal,
            verified,
            tests: self.tests,
            proof,
        }
    }
}

/// A justification of `goal` in `ontology`, `None` where it doesn't hold, or why that
/// wasn't decided: the first test, with every axiom, stopped at a budget or the engines
/// didn't decide it. All nested checks and verification use the caller's absolute deadline.
pub(crate) fn justify(
    ontology: &Ontology,
    goal: &Goal,
    fresh: &[u64],
    budget: &Budget,
    deadline: Deadline,
) -> Result<Option<Justification>, String> {
    let candidates = (0..ontology.axioms.len())
        .filter(|&i| !matches!(ontology.axioms[i], Axiom::Declaration(..)))
        .collect();
    justify_among(ontology, goal, fresh, budget, deadline, candidates)
}

/// [`justify`] trying `candidates` (each axiom but the declarations, once) in their order:
/// which minimal set it finds depends on that order and on nothing else (QuickXplain over
/// tests whose answers are the ontology's), so a caller that orders them by a key of its own
/// decides which one, whatever the ontology's order.
pub(crate) fn justify_among(
    ontology: &Ontology,
    goal: &Goal,
    fresh: &[u64],
    budget: &Budget,
    deadline: Deadline,
    candidates: Vec<usize>,
) -> Result<Option<Justification>, String> {
    let background: Vec<usize> = (0..ontology.axioms.len())
        .filter(|&i| matches!(ontology.axioms[i], Axiom::Declaration(..)))
        .collect();
    let mut search = Search {
        ontology,
        goal,
        fresh,
        budget,
        background,
        tests: 0,
        deadline,
        stopped: None,
    };
    if !search.holds(&candidates) {
        return search.stopped.map_or(Ok(None), Err);
    }
    let axioms = match candidates.is_empty() {
        true => Vec::new(),
        false => search.qx(&[], false, &candidates),
    };
    Ok(Some(search.finish(candidates, axioms)))
}

/// An axiom of a justification, as the store holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainedAxiom {
    /// The axiom in the functional-style syntax.
    pub axiom: String,
    /// Where it was read from: per graph (`None`: the default graph, first; then by IRI),
    /// the triples of its RDF form that graph asserts (N-Triples terms).
    pub sources: Vec<(Option<String>, Vec<[String; 3]>)>,
}

/// Why a statement holds under OWL 2 DL ([`crate::StoreService::explain_dl`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlExplanation {
    pub axioms: Vec<ExplainedAxiom>,
    pub minimal: bool,
    pub verified: bool,
    pub tests: usize,
    pub micros: u64,
    pub claim: crate::Claim,
}

/// Why a statement holds ([`crate::StoreService::explain_held`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldBecause {
    /// The rules' derivation from asserted statements, the statement first.
    Rules(Vec<crate::reasoning::InferenceStep>),
    /// The rules' justifications, where they were asked for.
    Justified(Box<crate::service::StatementJustification>),
    /// Under `owl2-dl`, for a statement without a derivation from the rules: a set of the
    /// ontology's axioms OWL 2 DL entails it from, minimal unless its `minimal` says the
    /// minimisation stopped first.
    Dl(Box<DlExplanation>),
}

/// Why the rules' justifications of `statement` may not be all that OWL 2 DL has; `None` where
/// they are. So it is for a membership in a class of the data's own, of a consistent ontology on
/// the rules' route, read whole and without user rules: each part of it is on the route and
/// consistent too, so the rules derive the membership from exactly the parts that entail it
/// (theorem PR1, OWL 2 Profiles §4.3), but for parts that don't stand alone ([`PART`]). The
/// route and whether a literal is ill-typed are taken as a commit or a query left them with the
/// version ([`NOT_YET`] where neither has), never looked for here: after a load or a start that
/// would read the whole store. `user_rules`: the program asked with has some; the version may
/// be of another.
pub(crate) fn why_not_every_reason(
    snapshot: &Snapshot,
    user_rules: bool,
    [_, predicate, class]: [nrese_rdf::TermRef<'_>; 3],
) -> Option<String> {
    use crate::service::{Certificate, PublicationBasis};
    use nrese_rdf::{TermRef::NamedNode, vocab::rdf};
    let membership = matches!(predicate, NamedNode(p) if p == rdf::TYPE)
        && matches!(class, NamedNode(c) if !nrese_owl::diagnostics::reserved_vocabulary(c.as_str()));
    let on_the_route = PublicationBasis::upper(snapshot)
        .filter(|upper| !upper.refused())
        .map(|upper| upper.on_the_route());
    let certificate = Certificate::of(snapshot);
    let ill_typed = certificate.and_then(Certificate::known_ill_typed);
    let possible = membership
        && !user_rules
        && certificate.is_some_and(|version| !version.user_rules)
        && on_the_route != Some(false)
        && !matches!(ill_typed, Some(Some(_)))
        && super::bounds::rules_prove(snapshot)
        && super::query::unread_import(snapshot, None).is_none()
        && unknown_consistency(snapshot).is_none();
    match (on_the_route, ill_typed) {
        _ if !possible => Some(BEYOND.to_owned()),
        (Some(true), Some(None)) => None,
        _ => Some(NOT_YET.to_owned()),
    }
}

/// Why the data's consistency isn't known, where `snapshot`'s version records that.
pub(crate) fn unknown_consistency(snapshot: &Snapshot) -> Option<String> {
    let checked = crate::service::PublicationBasis::dl_status(snapshot)?;
    super::query::consistency_reason(&checked.consistency.verdict)
}

/// Whether `set` says by itself, beside the declarations of its terms, what the rules take it
/// for: the reader finds it on their route. Of a part of an ontology that needn't be so: the
/// rules can do without a statement that a class expression is defined by, or that says which
/// kind a property has, and OWL 2 DL reads the rest otherwise or not at all. `false` where
/// `stop` ends the reading: the search it belongs to ends then too.
pub(crate) fn stands_alone(
    snapshot: &Snapshot,
    set: &[[u64; 3]],
    stop: nrese_reasoner::eval::Stop<'_>,
) -> bool {
    use nrese_rdf::{NamedNodeRef, vocab::rdf};
    const DECLARED: [&str; 7] = [
        "http://www.w3.org/2002/07/owl#Class",
        "http://www.w3.org/2002/07/owl#Restriction",
        "http://www.w3.org/2002/07/owl#ObjectProperty",
        "http://www.w3.org/2002/07/owl#DatatypeProperty",
        "http://www.w3.org/2002/07/owl#AnnotationProperty",
        "http://www.w3.org/2002/07/owl#NamedIndividual",
        "http://www.w3.org/2000/01/rdf-schema#Datatype",
    ];
    let lookup = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let rdf_type = lookup(rdf::TYPE.as_str());
    let kinds: Vec<TermId> = DECLARED.iter().filter_map(|kind| lookup(kind)).collect();
    let mut triples: BTreeSet<[u64; 3]> = set.iter().copied().collect();
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    for term in set.iter().flatten().map(|&term| TermId::from_raw(term)) {
        let declared = QuadPattern {
            subject: Some(term),
            predicate: rdf_type,
            ..super::source::ANY
        };
        for quad in (snapshot.counted()).quads(ReadModel::Asserted, &declared, &visit) {
            let Ok(quad) = quad else {
                return false;
            };
            if kinds.contains(&quad.object) {
                triples.insert(super::bounds::quad_triple(quad));
            }
        }
    }
    let statement = |triple| nrese_owl::Statement { triple, graph: 0 };
    let statements: Vec<_> = triples.into_iter().map(statement).collect();
    let terms = super::source::StoreTerms {
        decode: &|id| snapshot.decode(id),
        lookup: &lookup,
    };
    let canonical = nrese_owl::DisjointReading::Canonical;
    let read = nrese_owl::read_within(&statements, &[], &terms, true, canonical, stop);
    let outside = read.and_then(|ontology| {
        let mut poll = nrese_owl::Poll::new(stop)?;
        nrese_owl::profile::outside_rl_within(&ontology, &mut poll)
    });
    matches!(outside, Ok(None))
}

/// Why justifications may be missing under `owl2-dl`: the rules know their own only, and the
/// engines look for one.
const BEYOND: &str = "OWL 2 DL may have justifications beyond those given";
/// Or nobody has looked yet whether the rules know them all.
pub(crate) const NOT_YET: &str = "it isn't known yet whether these are all justifications: \
                                  this request found no finished check of the data";
/// Or the rules did without a statement that OWL 2 DL needs ([`stands_alone`]).
pub(crate) const PART: &str = "a justification leaves out a statement that OWL 2 DL needs to \
                               read the rest of it";

/// What an answer to `mode` can claim, noted in `status`, whoever gave it. Justifications may be
/// missing where the rules' search was `cut`, and under `owl2-dl` for the reason `beyond`
/// ([`why_not_every_reason`]), but for `One`, which asks for no more. Each set given still entails
/// the statement, but a missing one may do with less of it: a core or a union may then name a
/// statement too many.
pub(crate) fn limit_claim(
    status: &mut nrese_sparql::Completeness,
    mode: JustificationMode,
    cut: bool,
    beyond: Option<String>,
) {
    let mut missing = Vec::new();
    if cut {
        missing.push((
            "rules",
            "the search could not finish enumerating justifications".to_owned(),
        ));
    }
    if let Some(why) = beyond.filter(|_| mode != JustificationMode::One) {
        status.regime = Some(nrese_sparql::Regime::Owl2Dl);
        missing.push(("dl", why));
    }
    for (source, why) in missing {
        others_missing(status, mode, source, why);
    }
}

/// That justifications may be missing from an answer to `mode`, and `why` ([`limit_claim`]).
pub(crate) fn others_missing(
    status: &mut nrese_sparql::Completeness,
    mode: JustificationMode,
    source: &'static str,
    why: String,
) {
    match mode {
        JustificationMode::Core | JustificationMode::Union => status.unsound(source, why),
        _ => status.incomplete(source, why),
    }
}

/// The justification's axioms with their sources, decoded: each triple of an axiom's RDF
/// form under every graph of `snapshot` (its ontology's) that asserts it.
pub(crate) fn explained(
    ontology: &Ontology,
    justification: &Justification,
    decode: &dyn Fn(u64) -> String,
    snapshot: &Snapshot,
) -> Vec<ExplainedAxiom> {
    let explain = |i: usize| {
        let mut sources = BTreeMap::<_, Vec<_>>::new();
        for &triple in ontology.sources[i].iter().flat_map(|s| &s.triples) {
            let (mut held, decoded) = (QuadPattern::all(), triple.map(decode));
            [held.subject, held.predicate, held.object] = triple.map(|t| Some(TermId::from_raw(t)));
            for quad in snapshot.quads_for_pattern_in(ReadModel::Asserted, &held) {
                let graph = (!quad.graph.is_default_graph()).then(|| decode(quad.graph.raw()));
                let triples = sources.entry(graph).or_default();
                if !triples.contains(&decoded) {
                    triples.push(decoded.clone());
                }
            }
        }
        let axiom = ontology.functional(&ontology.axioms[i], decode);
        let sources = sources.into_iter().collect();
        ExplainedAxiom { axiom, sources }
    };
    justification.axioms.iter().map(|&i| explain(i)).collect()
}

impl crate::StoreService {
    /// Why the statement holds under `program`: the rules' derivation
    /// ([`Self::explain_statement`]), or their justifications as `justify` asks
    /// ([`Self::justify_statement`]); under `owl2-dl`, for a statement the rules don't derive
    /// or whose derivation their search didn't reach, OWL 2 DL's justification
    /// ([`Self::explain_dl`]). Both are asked of one version of the store. `None` if it
    /// doesn't hold. A statement the rules hold stays
    /// [`crate::StoreError::Incomplete`] when their search didn't reach its derivation and
    /// OWL 2 DL gives none: the rules hold more than OWL 2 DL reads (user rules), so OWL 2
    /// DL's "doesn't hold" or "undecided" doesn't decide it. "Doesn't hold" is told where nothing
    /// known may give the statement: no import that isn't loaded, where the regime reads imports;
    /// else it is [`crate::StoreError::Incomplete`] too.
    pub fn explain_held(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        scope: &crate::ReadScope,
        statement: [nrese_rdf::TermRef<'_>; 3],
        justify: Option<JustificationMode>,
    ) -> crate::StoreResult<Option<HeldBecause>> {
        use crate::StoreError::Incomplete;
        scope.require_explanation_access()?;
        let program = program.into();
        let dl @ (under_dl, user_rules) = self.dl().mode_of(&program);
        let regime = match under_dl {
            true => nrese_sparql::Regime::Owl2Dl,
            false => nrese_sparql::Regime::of_ruleset(&program.name()),
        };
        let snapshot = self.explanation_snapshot();
        let undecided = || match self.not_held(&snapshot, regime)? {
            None if user_rules => {
                Err(self.unexplained(&snapshot, regime, "dl", super::query::USER_RULES))
            }
            told => Ok(told),
        };
        let by_rules = match justify {
            Some(mode) => self
                .justify_statement_at(&snapshot, dl, program, statement, mode)
                .map(|found| found.map(|sets| HeldBecause::Justified(Box::new(sets)))),
            None => self
                .explain_statement_at(&snapshot, program, statement)
                .map(|found| found.map(HeldBecause::Rules)),
        };
        let held = match by_rules {
            Ok(None) if under_dl => None,
            Err(Incomplete(held)) if under_dl => Some(held),
            Ok(None) => return undecided(),
            decided => return decided,
        };
        let mode = justify.unwrap_or(JustificationMode::One);
        match (self.explain_dl_at(&snapshot, statement, mode), held) {
            (Ok(Some(dl)), _) => Ok(Some(HeldBecause::Dl(Box::new(dl)))),
            (Ok(None) | Err(Incomplete(_)), Some(held)) => Err(Incomplete(held)),
            (Ok(None), None) => undecided(),
            (Err(error), _) => Err(error),
        }
    }

    /// Why the statement `subject predicate object` holds under OWL 2 DL: a minimal set
    /// of the asserted ontology's axioms entailing it, with where each was read from
    /// (the module docs); `None` if it doesn't hold. [`crate::StoreError::Incomplete`]
    /// where that isn't decided: the first entailment test stopped at a budget or the
    /// engines didn't decide it, an import that isn't loaded may give it, the statement isn't an
    /// OWL 2 DL axiom over the store's terms, or a replica hasn't received the tests' terms yet.
    /// Refused to a reader who doesn't see every graph (DL answers are only theirs).
    pub fn explain_dl(
        &self,
        scope: &crate::ReadScope,
        statement: [nrese_rdf::TermRef<'_>; 3],
    ) -> crate::StoreResult<Option<DlExplanation>> {
        // Before any term is looked up: the refusal is the same whatever the statement, so
        // the reader can't tell a term of a hidden graph from one the store doesn't hold.
        scope.require_explanation_access()?;
        let snapshot = self.explanation_snapshot();
        match self.explain_dl_at(&snapshot, statement, JustificationMode::One)? {
            None => self.not_held(&snapshot, nrese_sparql::Regime::Owl2Dl),
            held => Ok(held),
        }
    }

    /// The answer for a statement nothing at `snapshot` gives: that it doesn't hold, but where an
    /// import that isn't loaded may give it, which `regime` reads.
    fn not_held<T>(
        &self,
        snapshot: &Snapshot,
        regime: nrese_sparql::Regime,
    ) -> crate::StoreResult<Option<T>> {
        match super::query::import_beside(snapshot, Some(regime)) {
            Some((source, why)) => Err(self.unexplained(snapshot, regime, source, why)),
            None => Ok(None),
        }
    }

    /// [`Self::explain_dl`] at `snapshot`, for a reader of every graph who asked for `mode`: one
    /// justification is found whatever it is, and the claim says what that is worth.
    fn explain_dl_at(
        &self,
        snapshot: &Snapshot,
        statement: [nrese_rdf::TermRef<'_>; 3],
        mode: JustificationMode,
    ) -> crate::StoreResult<Option<DlExplanation>> {
        use nrese_rdf::NamedNodeRef;
        let started = Instant::now();
        let undecided =
            |why: String| self.unexplained(snapshot, nrese_sparql::Regime::Owl2Dl, "dl", why);
        let [s, p, o] = statement.map(|t| snapshot.lookup(t).map(TermId::raw));
        // A term the store doesn't hold can still be in an entailed statement (every
        // individual is an owl:Thing); the tests have no id to ask with.
        let (Some(s), Some(p), Some(o)) = (s, p, o) else {
            return Err(undecided(
                "the statement names a term the store doesn't hold".to_owned(),
            ));
        };
        let task = self.dl_stop(None);
        let deadline = task.deadline;
        let stop = || task.reached();
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(crate::service::ExplanationStage::OntologyLookup);
        let base =
            super::query::ontology_at(self, snapshot, &stop).map_err(|failure| match failure {
                nrese_exec::Stop::Memory(error) => error.into(),
                _ => undecided(super::source::stopped("the revision", &task)),
            })?;
        // The request's envelope: its copy of the premise, and the tests' engines.
        let memory = self.explanation_envelope();
        let mut scratch = nrese_dl::memory::Scratch::new(Some(&memory));
        scratch.charge(|| nrese_dl::memory::ontology_bytes(base.value()))?;
        let mut ontology = (**base.value()).clone();
        let doubt = super::consistency::set_aside(&mut ontology, snapshot);
        let ids = super::query::Ids::of(snapshot);
        let axiom = super::query::ground_axiom(&mut ontology, snapshot, [s, p, o], ids)
            .map_err(undecided)?;
        // The tests' own names, in a private vocabulary charged to the request's envelope
        // (dictionary lifecycle V1): ids past the snapshot's, which no premise term has. A
        // refusal is the request's memory limit.
        let tx = super::source::private_over(
            self.engine(),
            snapshot,
            std::sync::Arc::new(memory.part()),
        );
        let replica = self.dl().replica();
        let fresh: Vec<u64> = (0..super::source::FRESH)
            .map(|i| {
                let iri = super::source::fresh_iri(i);
                let term = NamedNodeRef::new_unchecked(&iri).into();
                super::source::resolve(replica, &tx, term).map(|id| id.map(TermId::raw))
            })
            .collect::<crate::StoreResult<Vec<_>>>()?
            .into_iter()
            .collect::<Option<_>>()
            .ok_or_else(|| {
                undecided("the replica hasn't received the entailment tests' terms yet".to_owned())
            })?;
        // An entailment oracle can contain several consistency checks. The shared
        // token also stops those inner tests at this operation's deadline.
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(crate::service::ExplanationStage::Proof);
        let justification = super::gate::cancellable(&|| deadline.passed(), |cancel| {
            justify(
                &ontology,
                &Goal::Entails(axiom),
                &fresh,
                &super::gate::budget(self, Some(cancel), &memory),
                deadline,
            )
        })
        .map_err(undecided)?;
        let Some(justification) = justification else {
            // A model of what the engines read doesn't show that the source doesn't entail it.
            return doubt.map_or(Ok(None), |why| Err(undecided(why)));
        };
        let decode = |t: u64| {
            snapshot
                .decode(TermId::from_raw(t))
                .map_or_else(|| format!("#{t}"), |term| term.to_string())
        };
        let mut open = Vec::new();
        if !justification.minimal || !justification.verified {
            open.push(
                "the proof search stopped before proving minimality and verification".to_owned(),
            );
        }
        // An axiom the engines don't read may do alone what the set is found to need.
        let minimal = justification.minimal && doubt.is_none();
        open.extend(doubt);
        let claim = self.assess(
            super::query::Revision::Committed(snapshot),
            crate::service::Evidence::Justified {
                regime: nrese_sparql::Regime::Owl2Dl,
                mode,
                cut: false,
                beyond: Some(BEYOND.to_owned()),
                open,
            },
        );
        Ok(Some(DlExplanation {
            axioms: explained(&ontology, &justification, &decode, snapshot),
            minimal,
            verified: justification.verified,
            tests: justification.tests,
            micros: started.elapsed().as_micros() as u64,
            claim,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nrese_dl::tableau::Cancel;
    use std::time::Duration;

    #[test]
    fn cancellation_and_expiry_do_not_restart_minimisation_or_verification() {
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let mut ontology = Ontology::default();
        let nothing = nrese_owl::ExprId(ontology.classes.intern(nrese_owl::ClassExpr::Nothing));
        ontology.axioms.push(Axiom::ClassAssertion(nothing, 1));
        ontology.sources.push(Vec::new());
        for stop in ["cancelled", "deadline", "tests"] {
            let cancel = Cancel::default();
            let mut budget = super::super::gate::budget(
                &store,
                Some(cancel.clone()),
                &nrese_exec::Envelope::unlimited(),
            );
            // The test budget as configured: none by default.
            budget.explanation_tests = Some(256);
            let mut search = Search {
                ontology: &ontology,
                goal: &Goal::Inconsistent,
                fresh: &[],
                budget: &budget,
                background: Vec::new(),
                tests: 0,
                deadline: Deadline::after(budget.timeout),
                stopped: None,
            };
            assert!(
                search.holds(&[0]),
                "establish the full set before exhausting a budget"
            );
            match stop {
                "cancelled" => cancel.cancel(),
                "deadline" => {
                    search.deadline = Deadline::at(Instant::now() - Duration::from_secs(1))
                }
                "tests" => search.tests = 256,
                _ => unreachable!(),
            }
            let tests = search.tests;
            let deadline = search.deadline;
            let candidate = search.qx(&[], true, &[0]);
            let result = search.finish(vec![0], candidate);
            assert_eq!(result.axioms, [0]);
            assert!(!result.minimal && !result.verified, "{stop}: {result:?}");
            assert_eq!(result.tests, tests, "{stop}: no new oracle call");
            assert_eq!(
                search.deadline, deadline,
                "verification cannot extend the deadline"
            );
        }
    }
}
