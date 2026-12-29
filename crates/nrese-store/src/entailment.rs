//! Whether the store's data entails an RDF graph under its reasoning rules
//! ([`StoreService::entails`]): the OWL 2 entailment check of the W3C test cases, and of
//! anyone asking "does it follow?".
//!
//! - **Positive statements** are looked up in the closure: an ASK over the materialised
//!   data, blank nodes read as variables, the ontology header left out. For OWL 2 RL this
//!   is complete for ground atomic conclusions from RL premises (theorem PR1 of OWL 2
//!   Profiles §4.3).
//! - **Negative statements** the rules never derive are decided by refutation: their
//!   opposite is added in a speculative transaction. Under OWL 2 QL the consistency
//!   decider assesses that alternate ontology. Other rule routes look for a rule violation.
//!   The forms recognised:
//!   - `a owl:differentFrom b`, by adding `a owl:sameAs b`;
//!   - `owl:AllDifferent` with `owl:members` or `owl:distinctMembers`, each pair so;
//!   - `a rdf:type [owl:complementOf C]`, by adding `a rdf:type C`;
//!   - an `owl:NegativePropertyAssertion`, by adding the assertion.
//! - **An inconsistent premise** entails everything.
//!
//! A failed positive lookup only decides entailment where the rules are complete for the
//! premise and conclusion. Under `owl2-dl` the closure does not prove entailment under
//! the Direct Semantics (an annotation property's domain puts its
//! subjects in the closure, for one): the DL engines decide the whole conclusion
//! ([`StoreService::entails_dl`]), an [`StoreError::Undecided`] error where they can't,
//! within one `dl.timeout` from the call. Under OWL 2 QL a refutation certificate can
//! prove entailment even when the published consistency verdict is undecided.
//! Refutation uses the store's process-memory watch; interruption is an error, never
//! a negative entailment answer or an assumed-unreachable panic.

use std::collections::HashSet;
use std::sync::Arc;

use nrese_dl::limits::Deadline;
use nrese_engine::Snapshot;
use nrese_rdf::vocab::{owl, rdf};
use nrese_rdf::{GraphName, NamedOrBlankNode, Quad, Term, Triple};
use nrese_reasoner::{RuleProgram, rulesets::Ruleset};
use nrese_sparql::{QueryOptions, QueryResults};
use nrese_sparql_syntax::SparqlParser;

use crate::config::QlAssessmentMode;
use crate::error::{StoreError, StoreResult};
use crate::ql_consistency::{Decision as QlDecision, Refutation};
use crate::service::{Certificate, Evidence, Premise, RulesEntailment, StoreService};

/// Why a conclusion is entailed, or that it isn't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entailment {
    /// The data is inconsistent under the rules: it entails everything.
    InconsistentPremise,
    /// Every statement is in the closure, and every negative one was refuted.
    Entailed,
    /// The route has evidence against entailment.
    NotEntailed,
}

impl Entailment {
    pub fn holds(self) -> bool {
        self != Self::NotEntailed
    }
}

/// A conclusion split into what the closure answers and what refutation does.
#[derive(Debug, Default)]
struct Split {
    positive: Vec<Triple>,
    refutations: Vec<Opposite>,
}

/// The assertion whose addition must make the data inconsistent.
#[derive(Debug)]
enum Opposite {
    Class(Triple),
    Property(Triple),
    Equality(Triple),
}

impl Opposite {
    fn triple(&self) -> &Triple {
        match self {
            Self::Class(t) | Self::Property(t) | Self::Equality(t) => t,
        }
    }
}

impl StoreService {
    /// Whether the data entails `conclusion` under `program`: see the module docs. The
    /// inferred statements must be `program`'s closure ([`Self::reasoning_is_current`]);
    /// otherwise the answer would be the closure's of other rules, and the call fails. On a
    /// read replica a conclusion that needs refutation is refused
    /// ([`StoreError::Configuration`]: refutation is available on the primary); one the
    /// closure answers is answered.
    pub fn entails(
        &self,
        program: impl Into<RuleProgram>,
        conclusion: &[Triple],
    ) -> StoreResult<Entailment> {
        // Under owl2-dl, one dl.timeout from the call, the caller's conversion of its program
        // included.
        let from_the_call = Deadline::after(self.config().dl.timeout);
        let program = self.program(program.into());
        // One version for the whole answer: its record says whether its closure is
        // `program`'s, its consistency and its mode, and every read is of it.
        let at = self.engine().snapshot();
        let record = Certificate::record(&at).filter(|c| c.exact);
        let premise = Certificate::assessment(&at, self.config().replica).premise();
        if premise == Premise::Unassessed
            || !record.is_some_and(|c| self.program_is_current_at(&c.state, &program, &at))
        {
            return Err(StoreError::Configuration(format!(
                "the inferred statements aren't {}'s closure: rematerialise first",
                program.name()
            )));
        }
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_CERTIFIED);
        // Under owl2-dl, the DL route with the call's deadline.
        let dl = record.is_some_and(|c| c.dl).then_some(from_the_call);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_MODE_READ);
        let answer = self.entails_at(&at, &program, conclusion, dl, premise)?;
        drop(at);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_ENTAILMENT_READS);
        Ok(answer)
    }

    /// [`Self::entails`] of the version `at`, whose record certifies `program`'s closure.
    /// Under owl2-dl, `dl` is the deadline that stops the DL engines' unfinished work.
    fn entails_at(
        &self,
        at: &Snapshot,
        program: &RuleProgram,
        conclusion: &[Triple],
        dl: Option<Deadline>,
        premise: Premise,
    ) -> StoreResult<Entailment> {
        let consistency = Certificate::assessment(at, self.config().replica).rules;
        // Under owl2-dl the closure is no proof, its inconsistency included: the DL engines
        // decide, the premise's consistency too.
        let decided = crate::dl::query::Revision::Committed(at);
        let rules = if program.base() == Some(Ruleset::Owl2Ql) && dl.is_none() {
            let split = split(conclusion);
            let assessment = self.config().ql_assessment_mode(Ruleset::Owl2Ql.name());
            if self.config().replica
                && (assessment == QlAssessmentMode::PrimaryOnly || !split.refutations.is_empty())
            {
                return Err(StoreError::Configuration(
                    "OWL 2 QL entailment is available on the primary".to_owned(),
                ));
            }
            if assessment != QlAssessmentMode::On {
                let rules = if premise == Premise::HeldInconsistent
                    || matches!(consistency, crate::ConsistencyStatus::Inconsistent { .. })
                {
                    RulesEntailment::InconsistentPremise
                } else {
                    match self.shown_by_rules(at, program, &split, None)? {
                        RulesEntailment::Closure(false) | RulesEntailment::Undecided(_) => {
                            RulesEntailment::Undecided("consistency not assessed".to_owned())
                        }
                        evidence => evidence,
                    }
                };
                return self
                    .assess(decided, Evidence::RulesEntailment(rules))
                    .entailment();
            }
            let ql = crate::service::PublicationBasis::ql_at(at).map(AsRef::as_ref);
            match ql {
                Some(ql) if !matches!(ql.decision, QlDecision::Inconsistent(_)) => {
                    self.shown_by_rules(at, program, &split, Some(ql))?
                }
                _ => RulesEntailment::Undecided("no certified OWL 2 QL premise".to_owned()),
            }
        } else if let crate::ConsistencyStatus::Undecided { violations, why } = consistency {
            RulesEntailment::Undecided(why.text(violations))
        } else if let Some(deadline) = dl {
            let evidence = self.entails_dl_at(at, conclusion, deadline)?;
            return self
                .assess(
                    decided,
                    Evidence::DlEntailment {
                        premise: evidence.premise,
                        answer: &evidence.answer,
                    },
                )
                .entailment();
        } else if premise == Premise::HeldInconsistent
            || matches!(consistency, crate::ConsistencyStatus::Inconsistent { .. })
        {
            RulesEntailment::InconsistentPremise
        } else {
            self.shown_by_rules(at, program, &split(conclusion), None)?
        };
        self.assess(decided, Evidence::RulesEntailment(rules))
            .entailment()
    }

    /// Whether the closure at `at` holds every positive statement and the rules refute every
    /// opposite over it.
    fn shown_by_rules(
        &self,
        at: &Snapshot,
        program: &RuleProgram,
        split: &Split,
        ql: Option<&crate::ql_consistency::QlAssessment>,
    ) -> StoreResult<RulesEntailment> {
        let outside_exact = ql.is_some_and(|ql| !matches!(ql.decision, QlDecision::Exact(_)));
        let watched = std::cell::OnceCell::new();
        let memory = || watched.get_or_init(|| self.memory_stop());
        let stop = || memory().exceeded();
        let reading_error = |error| match error {
            StoreError::MaterialisationCancelled => memory()
                .error(nrese_reasoner::delta::Interrupted::default())
                .unwrap_or(error),
            error => error,
        };
        let remaining;
        let positives = if let Some(ql) = ql {
            let mut unclassified = Vec::new();
            for triple in &split.positive {
                match ql.named_class(at, triple, &stop).map_err(reading_error)? {
                    Some(true) => {}
                    Some(false) if outside_exact => return Ok(RulesEntailment::Closure(false)),
                    Some(false) => return Ok(RulesEntailment::QlCountermodel),
                    None => unclassified.push(triple.clone()),
                }
            }
            remaining = unclassified;
            &remaining
        } else {
            &split.positive
        };
        // Outside exact admission each conjunct needs a completion-safe proof.
        let asked = positives.is_empty() || (!outside_exact && self.ask(at, positives)?);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::BETWEEN_ENTAILMENT_HALVES);
        if !asked {
            return Ok(RulesEntailment::Closure(false));
        }
        let mut certificates = Vec::new();
        for opposite in &split.refutations {
            if outside_exact && matches!(opposite, Opposite::Equality(_)) {
                return Ok(RulesEntailment::Closure(false));
            }
            let evidence = match ql {
                Some(ql) if !matches!(opposite, Opposite::Equality(_)) => {
                    let candidate = ql
                        .refute(at, opposite.triple(), &stop)
                        .map_err(reading_error)?;
                    match candidate {
                        Refutation::Clash(proof) => RulesEntailment::QlRefuted(vec![proof]),
                        Refutation::NoClash if outside_exact => RulesEntailment::Closure(false),
                        Refutation::NoClash => RulesEntailment::QlCountermodel,
                        Refutation::Outside => RulesEntailment::Undecided(
                            "the opposite needs a different OWL 2 QL schema or admission"
                                .to_owned(),
                        ),
                    }
                }
                _ => self.refutes(at, program, opposite)?,
            };
            match evidence {
                RulesEntailment::Closure(true) => {}
                RulesEntailment::QlRefuted(proofs) => certificates.extend(proofs),
                evidence => return Ok(evidence),
            }
        }
        if certificates.is_empty() {
            Ok(if outside_exact {
                RulesEntailment::QlProved
            } else {
                RulesEntailment::Closure(true)
            })
        } else {
            Ok(RulesEntailment::QlRefuted(certificates))
        }
    }

    /// Whether the materialised data at `at` matches `pattern`, blank nodes read as variables.
    fn ask(&self, at: &Snapshot, pattern: &[Triple]) -> StoreResult<bool> {
        let patterns: Vec<String> = pattern
            .iter()
            .map(|t| format!("{} .", triple_pattern(t)))
            .collect();
        let text = format!("ASK {{ {} }}", patterns.join(" "));
        #[allow(clippy::disallowed_methods)] // its own text, of the triples it asks about
        let query = SparqlParser::new()
            .parse_query(&text)
            .map_err(|error| StoreError::Configuration(format!("{error}: {text}")))?;
        match nrese_sparql::evaluate_query(at, &query, &QueryOptions::default())? {
            QueryResults::Boolean(found) => Ok(found),
            _ => unreachable!("an ASK answers with a boolean"),
        }
    }

    /// Evidence from adding the opposite to a private or speculative transaction at `at`.
    /// Refused on a read replica ([`Self::entails`]).
    fn refutes(
        &self,
        at: &Snapshot,
        program: &RuleProgram,
        opposite: &Opposite,
    ) -> StoreResult<RulesEntailment> {
        if self.config().replica {
            return Err(StoreError::Configuration(
                "refuting the opposite of a conclusion is available on the primary".to_owned(),
            ));
        }
        let memory = self.memory_stop();
        let (stop, room) = (|| memory.exceeded(), || memory.room());
        let operation = nrese_reasoner::eval::OperationStop::new(&stop).within(&room);
        let config = self.config();
        // Until V1b (the reasoner's maintenance over either transaction kind): the old shared
        // form, so the rule constants this compiles still enter the dictionary.
        #[allow(clippy::disallowed_methods)]
        let mut tx = self.engine().speculative_shared();
        // The pinned program and verdict belong to `at`; the speculative read needs
        // the same data and equality reading, which a metadata-only reinstall keeps.
        if tx.base().identity() != at.identity() {
            return Err(StoreError::Undecided(CHANGED.to_owned()));
        }
        let triple = opposite.triple();
        let quad = Quad::new(
            triple.subject.clone(),
            triple.predicate.clone(),
            triple.object.clone(),
            GraphName::DefaultGraph,
        );
        // The opposite comes from the caller's conclusion: refused if it nests too deep.
        tx.try_insert(quad.as_ref())?;
        let compiled = crate::reasoning::Program::compile(program, &|term| tx.intern(term))
            .hiding_unnamed_classes(config.hide_unnamed_classes)
            .map_err(|interrupted| self.interruption_refusal(interrupted))?
            .by_representatives(config.equality_by_representatives)
            .storing_representatives(config.equality_compact);
        let report = self.operation_memory();
        // Judged as a commit is: by the rebuild's own report where maintenance rebuilt over a
        // state assessed consistent.
        let base_consistent = matches!(
            Certificate::assessment(at, config.replica).rules,
            crate::ConsistencyStatus::Consistent
        );
        let (violations, ..) = crate::reasoning::apply_delta(
            &compiled,
            None,
            &mut tx,
            &operation,
            &report,
            base_consistent,
        )
        .map_err(|interrupted| {
            memory
                .error(interrupted)
                .unwrap_or(StoreError::ProcessMemoryLimit {
                    limit: nrese_exec::memory::process_limit().unwrap_or(0),
                })
        })?;
        if violations.consistent() {
            Ok(RulesEntailment::Undecided(
                "the rules did not refute the opposite of the conclusion".to_owned(),
            ))
        } else {
            Ok(RulesEntailment::Closure(true))
        }
    }
}

/// Why an entailment check that saw a commit after its start gives no answer.
const CHANGED: &str = "the data changed during the entailment check: ask again";

/// `triple` as a SPARQL triple pattern: see [`term_pattern`].
fn triple_pattern(triple: &Triple) -> String {
    let subject: Term = triple.subject.clone().into();
    format!(
        "{} {} {}",
        term_pattern(&subject),
        triple.predicate,
        term_pattern(&triple.object)
    )
}

/// `term` in a SPARQL pattern. A blank node is a variable named by its label at any depth:
/// inside a triple term it is the same node as outside it (RDF 1.2 Semantics; W3C test
/// `constrained-bnodes-in-triple-term-fail`).
fn term_pattern(term: &Term) -> String {
    match term {
        Term::BlankNode(b) => format!("?b{}", hex(b.as_str())),
        Term::Triple(t) => format!("<<( {} )>>", triple_pattern(t)),
        other => other.to_string(),
    }
}

/// A blank node label as a variable name.
fn hex(label: &str) -> String {
    label
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => char::from(b).to_string(),
            _ => format!("_{b:02x}"),
        })
        .collect()
}

/// `conclusion` without its ontology header, its negative forms turned into refutations.
fn split(conclusion: &[Triple]) -> Split {
    // The statements about `node`, by index.
    let about = |node: &NamedOrBlankNode| -> Vec<usize> {
        (0..conclusion.len())
            .filter(|&i| &conclusion[i].subject == node)
            .collect()
    };
    let object_of = |node: &NamedOrBlankNode, predicate: nrese_rdf::NamedNodeRef<'_>| {
        conclusion
            .iter()
            .find(|t| &t.subject == node && t.predicate.as_ref() == predicate)
            .map(|t| &t.object)
    };
    let is_type = |t: &Triple, class: nrese_rdf::NamedNodeRef<'_>| {
        t.predicate.as_ref() == rdf::TYPE
            && matches!(&t.object, Term::NamedNode(n) if n.as_ref() == class)
    };
    // The statements a negative form or the header consumed, by index.
    let mut used: HashSet<usize> = HashSet::new();
    let mut split = Split::default();
    let same_as = |a: &Term, b: &Term| -> Option<Triple> {
        let subject = match a {
            Term::NamedNode(n) => NamedOrBlankNode::NamedNode(n.clone()),
            Term::BlankNode(b) => NamedOrBlankNode::BlankNode(b.clone()),
            _ => return None,
        };
        Some(Triple::new(subject, owl::SAME_AS.into_owned(), b.clone()))
    };
    for (i, t) in conclusion.iter().enumerate() {
        // The ontology header: everything said about the owl:Ontology node.
        if is_type(t, nrese_rdf::NamedNodeRef::new_unchecked(OWL_ONTOLOGY)) {
            used.extend(about(&t.subject));
        }
        // a owl:differentFrom b, both named.
        if t.predicate.as_ref() == owl::DIFFERENT_FROM
            && matches!(t.subject, NamedOrBlankNode::NamedNode(_))
            && matches!(t.object, Term::NamedNode(_))
            && let Some(opposite) = same_as(&t.subject.clone().into(), &t.object)
        {
            split.refutations.push(Opposite::Equality(opposite));
            used.insert(i);
        }
        // [] a owl:AllDifferent; owl:members (a b ...).
        if is_type(t, owl::ALL_DIFFERENT) {
            let list = object_of(&t.subject, owl::MEMBERS)
                .or_else(|| object_of(&t.subject, owl::DISTINCT_MEMBERS));
            if let Some((members, nodes)) = list.and_then(|head| list_items(conclusion, head)) {
                for (i, a) in members.iter().enumerate() {
                    for b in &members[i + 1..] {
                        if let Some(opposite) = same_as(a, b) {
                            split.refutations.push(Opposite::Equality(opposite));
                        }
                    }
                }
                used.extend(about(&t.subject));
                for node in &nodes {
                    used.extend(about(node));
                }
            }
        }
        // a rdf:type _:c . _:c owl:complementOf C
        if t.predicate.as_ref() == rdf::TYPE
            && let Term::BlankNode(c) = &t.object
        {
            let class = NamedOrBlankNode::BlankNode(c.clone());
            if let Some(Term::NamedNode(complemented)) = object_of(&class, owl::COMPLEMENT_OF) {
                split.refutations.push(Opposite::Class(Triple::new(
                    t.subject.clone(),
                    rdf::TYPE.into_owned(),
                    complemented.clone(),
                )));
                used.insert(i);
                used.extend(about(&class));
            }
        }
        // [] a owl:NegativePropertyAssertion; source, property, target (or value).
        if is_type(t, owl::NEGATIVE_PROPERTY_ASSERTION) {
            let node = &t.subject;
            let source = object_of(node, owl::SOURCE_INDIVIDUAL);
            let property = object_of(node, owl::ASSERTION_PROPERTY);
            let target = object_of(node, owl::TARGET_INDIVIDUAL)
                .or_else(|| object_of(node, owl::TARGET_VALUE));
            if let (Some(Term::NamedNode(a)), Some(Term::NamedNode(p)), Some(b)) =
                (source, property, target)
            {
                split.refutations.push(Opposite::Property(Triple::new(
                    a.clone(),
                    p.clone(),
                    b.clone(),
                )));
                used.extend(about(node));
            }
        }
    }
    split.positive = conclusion
        .iter()
        .enumerate()
        .filter(|(i, _)| !used.contains(i))
        .map(|(_, t)| t.clone())
        .collect();
    split
}

const OWL_ONTOLOGY: &str = "http://www.w3.org/2002/07/owl#Ontology";

/// The items of the RDF list at `head` in `triples`, and its nodes; `None` if malformed.
fn list_items(triples: &[Triple], head: &Term) -> Option<(Vec<Term>, Vec<NamedOrBlankNode>)> {
    let mut items = Vec::new();
    let mut nodes = Vec::new();
    let mut node = head.clone();
    while node != Term::NamedNode(rdf::NIL.into_owned()) {
        let subject = match &node {
            Term::BlankNode(b) => NamedOrBlankNode::BlankNode(b.clone()),
            Term::NamedNode(n) => NamedOrBlankNode::NamedNode(n.clone()),
            _ => return None,
        };
        let get = |p: nrese_rdf::NamedNodeRef<'_>| {
            triples
                .iter()
                .find(|t| t.subject == subject && t.predicate.as_ref() == p)
                .map(|t| t.object.clone())
        };
        items.push(get(rdf::FIRST)?);
        let rest = get(rdf::REST)?;
        if nodes.contains(&subject) {
            return None;
        }
        nodes.push(subject);
        node = rest;
    }
    Some((items, nodes))
}

/// Whether the store's asserted ontology entails a document under OWL 2 DL
/// ([`StoreService::entails_dl`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlEntailment {
    /// `Yes` or `No` only once the conclusion is admitted; over an inconsistent premise, `Yes`.
    pub answer: crate::dl::entailment::Entailed,
    /// The premise's consistency, as evidence: it decides nothing about an unread conclusion.
    pub premise: crate::dl::Verdict,
    pub claim: crate::Claim,
}

struct DlEvidence {
    answer: crate::dl::entailment::Entailed,
    premise: crate::dl::Verdict,
}

impl DlEntailment {
    /// Whether the entailment is established: `answer` is `Yes`.
    pub fn holds(&self) -> bool {
        self.answer == crate::dl::entailment::Entailed::Yes
    }
}

impl StoreService {
    /// Whether the asserted statements (every graph) entail `conclusion` under the OWL 2
    /// Direct Semantics: each logical axiom of the conclusion read as an OWL 2 ontology
    /// (declarations and annotations hold no logical content), decided by the DL engines
    /// ([`crate::dl::entailment`]) within one `dl.timeout` from the call: the premise's
    /// check and the conclusion's tests share it. A conclusion that isn't well-formed OWL 2 DL,
    /// or one left undecided at the deadline, is `unknown`. Reads only; never commits.
    pub fn entails_dl(&self, conclusion: &[Triple]) -> StoreResult<DlEntailment> {
        let deadline = Deadline::after(self.config().dl.timeout);
        let snapshot = self.engine().snapshot();
        let DlEvidence { answer, premise } = self.entails_dl_at(&snapshot, conclusion, deadline)?;
        let claim = self.assess(
            crate::dl::query::Revision::Committed(&snapshot),
            Evidence::DlEntailment {
                premise,
                answer: &answer,
            },
        );
        Ok(DlEntailment {
            answer: claim.dl_answer().expect("DL entailment assessment").clone(),
            premise: claim.dl_verdict().expect("DL premise assessment").clone(),
            claim,
        })
    }

    /// [`Self::entails_dl`] over the asserted statements at `snapshot`: `deadline` stops the
    /// check's unfinished work, and a verdict found stands.
    fn entails_dl_at(
        &self,
        snapshot: &Snapshot,
        conclusion: &[Triple],
        deadline: Deadline,
    ) -> StoreResult<DlEvidence> {
        // The process's memory watch stops the check as a cancellation would, and ends it
        // as the store's memory refusal, not as an answer.
        let watch = self.memory_stop();
        let task = self.dl_stop(Some(deadline));
        let decided = crate::dl::gate::cancellable(&|| watch.exceeded(), |cancel| {
            let decided = self.entails_dl_read(snapshot, conclusion, &task, cancel);
            #[cfg(test)]
            crate::service::hooks::run(&crate::service::hooks::AFTER_DL_WORK);
            decided
        });
        if watch.exceeded()
            && let Some(error) = watch.error(nrese_reasoner::delta::Interrupted::default())
        {
            return Err(error);
        }
        // The task's own watch may have seen what that one doesn't any more: whatever step it
        // stopped, an answer left open is the refusal too.
        if let Ok(DlEvidence { answer, .. }) = &decided
            && matches!(answer, crate::dl::entailment::Entailed::Unknown(_))
            && let Some(error) = task.memory.error(Default::default())
        {
            return Err(error);
        }
        decided
    }

    /// [`Self::entails_dl_at`] under its memory watch's `cancel` and the stop of its `task`.
    fn entails_dl_read(
        &self,
        snapshot: &Snapshot,
        conclusion: &[Triple],
        task: &crate::service::DlStop,
        cancel: nrese_dl::tableau::Cancel,
    ) -> StoreResult<DlEvidence> {
        use crate::dl::entailment::{Entailed, admit_and_prepare, entails_prepared_within};
        use crate::dl::{Verdict, consistency, gate, query, source};
        use nrese_exec::{Stop, memory::MemoryStopCause};
        use nrese_rdf::{NamedNodeRef, NamedOrBlankNode};
        if self.dl().replica() {
            // Reading a conclusion interns its terms, which a replica must not.
            return Err(StoreError::Configuration(
                "entailment checks run on the primary, not on a read replica".to_owned(),
            ));
        }
        let memory = self.envelope(None);
        let treatments = &self.config().dl.treatments;
        let deadline = task.deadline;
        let stop = || cancel.is_cancelled() || task.reached();
        let unread = || {
            let why = source::stopped("the premise", task);
            Ok(DlEvidence {
                answer: Entailed::Unknown(format!("the premise: {why}")),
                premise: Verdict::Unknown(why),
            })
        };
        // As the memory watch's own stop: the store's refusal, not an answer.
        let out_of_room = |refused: nrese_exec::BudgetExceeded| {
            let memory = Some(match refused.unread {
                true => MemoryStopCause::Unread,
                false => MemoryStopCause::OverLimit,
            });
            let error = task
                .memory
                .error(nrese_reasoner::delta::Interrupted { memory });
            error.expect("a refusal's cause is its error")
        };
        let Ok((mut premise, read_statements)) =
            source::read_premise(snapshot, treatments, true, &stop)
        else {
            return unread();
        };
        let room = task.memory.watch();
        let in_an_axiom = match query::axiom_holds_ill_typed(&premise, snapshot, &stop, room) {
            Ok(found) => found,
            Err(Stop::Memory(refused)) => return Err(out_of_room(refused)),
            Err(_) => return unread(),
        };
        let budget = gate::budget(self, Some(cancel), &memory);
        // The engines run without what `doubt` names: a model of theirs then settles nothing.
        let findings = premise.diagnostics.clone();
        let doubt = consistency::set_aside(&mut premise, snapshot);
        let mut checked = consistency::check_before(&premise, &budget, deadline);
        premise.diagnostics = findings;
        if let Verdict::Unknown(why) = &checked.verdict {
            let answer = Entailed::Unknown(format!("the premise: {why}"));
            return Ok(DlEvidence {
                answer,
                premise: checked.verdict,
            });
        }
        let inconsistent = checked.verdict == Verdict::Inconsistent;
        if let (false, Some(why)) = (inconsistent, doubt) {
            checked.verdict = Verdict::Unknown(why);
        }
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::BEFORE_DL_JUDGED);
        let judged = self.judged(snapshot, checked.verdict, in_an_axiom, &|| task.reached());
        checked.verdict = judged;
        // A model settles nothing beside what leaves the premise's consistency open.
        let doubt = checked.verdict.reason().map(str::to_owned);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_DL_PREMISE);
        // Over an inconsistent premise too, the answer waits for the conclusion's admission,
        // never begun past the deadline: the read has none and scans the premise for SHACL.
        if inconsistent && deadline.passed() {
            let late = nrese_dl::limits::Limit::Time.reached("the deadline passed");
            return Ok(DlEvidence {
                answer: Entailed::Unknown(late),
                premise: checked.verdict,
            });
        }
        let reply = |premise, answer| Ok(DlEvidence { answer, premise });
        if conclusion
            .iter()
            .any(|t| matches!(t.object, Term::Triple(_)))
        {
            return reply(
                checked.verdict,
                Entailed::Unknown(
                    "the conclusion holds a triple term, which OWL 2 doesn't define".to_owned(),
                ),
            );
        }
        // The OWL vocabulary and the fresh names are system vocabulary, shared (dictionary
        // lifecycle V1); the conclusion's terms are the request's own, in a private
        // vocabulary charged to its envelope, past the premise's ids.
        source::intern_system_vocabulary(self.engine())?;
        let tx = source::private_over(self.engine(), snapshot, Arc::new(memory.part()));
        let blank_positions = conclusion.iter().fold(0usize, |n, t| {
            n + usize::from(matches!(t.subject, NamedOrBlankNode::BlankNode(_)))
                + usize::from(matches!(t.object, Term::BlankNode(_)))
        });
        let mut blank_scratch = nrese_dl::memory::Scratch::new(Some(&memory));
        let Ok(mut blanks) = new_blank_map(blank_positions, &mut blank_scratch) else {
            return reply(
                checked.verdict,
                Entailed::Unknown(format!(
                    "the conclusion: {}",
                    source::refused("the conclusion")
                )),
            );
        };
        let (mut probes, mut late) = (0u64, false);
        let mut id = |t: Term| -> nrese_engine::EngineResult<u64> {
            if late {
                return Ok(0);
            }
            let t = match t {
                Term::BlankNode(b) => {
                    let Some(mapped) = fresh_blank(
                        &tx,
                        &mut blanks,
                        &mut blank_scratch,
                        &mut probes,
                        deadline,
                        &b,
                    )?
                    else {
                        late = true;
                        return Ok(0);
                    };
                    Term::BlankNode(mapped)
                }
                other => other,
            };
            let raw = tx.try_intern(t.as_ref())?.raw();
            if let Term::BlankNode(b) = t {
                let len = b.as_str().len();
                drop(b);
                blank_scratch.release(len);
            }
            Ok(raw)
        };
        let statements: nrese_engine::EngineResult<Vec<nrese_owl::Statement>> = conclusion
            .iter()
            .map(|t| {
                let subject: Term = match &t.subject {
                    NamedOrBlankNode::NamedNode(n) => Term::NamedNode(n.clone()),
                    NamedOrBlankNode::BlankNode(b) => Term::BlankNode(b.clone()),
                };
                Ok(nrese_owl::Statement {
                    triple: [
                        id(subject)?,
                        id(Term::NamedNode(t.predicate.clone()))?,
                        id(t.object.clone())?,
                    ],
                    graph: nrese_engine::TermId::DEFAULT_GRAPH.raw(),
                })
            })
            .collect();
        drop(blanks);
        drop(blank_scratch);
        if late {
            return reply(
                checked.verdict,
                Entailed::Unknown(nrese_dl::limits::Limit::Time.reached("the deadline passed")),
            );
        }
        // Undecided where the envelope can't take the conclusion's terms, as the premise's.
        let Ok(statements) = statements else {
            return Ok(DlEvidence {
                answer: Entailed::Unknown(format!(
                    "the conclusion: {}",
                    source::refused("the conclusion")
                )),
                premise: checked.verdict,
            });
        };
        let decode = |term| tx.decode(term);
        let lookup = |iri: &str| tx.lookup(NamedNodeRef::new_unchecked(iri).into());
        let terms = source::StoreTerms {
            decode: &decode,
            lookup: &lookup,
        };
        // The conclusion reads SHACL content as one source of it and the premise would
        // (`nrese_owl::read_beside`); the premise keeps its own reading.
        let read = nrese_owl::read_beside(&statements, &read_statements, &terms);
        // The premise's statements are read: their charge goes back to the envelope before
        // the check draws on it.
        drop(read_statements);
        let name = |t| {
            let written = decode(nrese_engine::TermId::from_raw(t));
            written
                .and_then(consistency::as_written)
                .unwrap_or_else(|| "_".into())
        };
        // A structure no axiom uses says nothing under the Direct Semantics (OWL 1
        // conclusions state expressions so); anything else unread leaves it undecided.
        // Named by the conclusion's IRIs and literals, as the requester wrote them; its blank
        // nodes, relabelled here, by none.
        if let Some(diagnostic) = read.diagnostics.iter().find(|d| d.is_fatal()) {
            return Ok(DlEvidence {
                answer: Entailed::Unknown(format!(
                    "the conclusion isn't well-formed OWL 2 DL: {}",
                    diagnostic.describe(&name)
                )),
                premise: checked.verdict,
            });
        }
        let objects = statements
            .iter()
            .map(|s| nrese_engine::TermId::from_raw(s.triple[2]));
        let late = || task.reached();
        let poll = query::polled(&late).within(task.memory.watch());
        match query::first_ill_typed(objects, &decode, &poll) {
            Ok(None) => {}
            Ok(Some(bad)) => {
                let why = format!(
                    "the conclusion isn't well-formed OWL 2 DL: ill-typed literal: {}",
                    name(bad.raw())
                );
                return reply(checked.verdict, Entailed::Unknown(why));
            }
            Err(Stop::Memory(refused)) => return Err(out_of_room(refused)),
            Err(_) => {
                let why = source::stopped("the conclusion", task);
                return reply(checked.verdict, Entailed::Unknown(why));
            }
        }
        let prepared = match admit_and_prepare(&premise, &read, &terms, &name, &budget, deadline) {
            Ok(prepared) => prepared,
            Err(answer) => return reply(checked.verdict, answer),
        };
        // Admitted: an inconsistent premise has no model, so it entails the conclusion.
        if inconsistent {
            return Ok(DlEvidence {
                answer: Entailed::Yes,
                premise: checked.verdict,
            });
        }
        // Shared names (above): the private vocabulary finds them below its start.
        let fresh: nrese_engine::EngineResult<Vec<u64>> = (0..source::FRESH)
            .map(|i| {
                let iri = source::fresh_iri(i);
                Ok(tx
                    .try_intern(NamedNodeRef::new_unchecked(&iri).into())?
                    .raw())
            })
            .collect();
        let fresh = fresh?;
        let blank = !read.anonymous.is_empty();
        let answer = match entails_prepared_within(prepared, blank, &fresh, &budget, deadline) {
            Entailed::No => doubt.map_or(Entailed::No, Entailed::Unknown),
            told => told,
        };
        reply(checked.verdict, answer)
    }
}

fn new_blank_map(
    cap: usize,
    scratch: &mut nrese_dl::memory::Scratch,
) -> nrese_engine::EngineResult<std::collections::HashMap<String, nrese_rdf::BlankNode>> {
    if cap > 0 {
        let raw = cap.saturating_mul(8).div_ceil(7).max(4);
        let buckets = raw.checked_next_power_of_two().unwrap_or(usize::MAX);
        let slot = std::mem::size_of::<(String, nrese_rdf::BlankNode)>() + 1;
        scratch.charge(|| buckets.saturating_mul(slot).saturating_add(32))?;
    }
    Ok(std::collections::HashMap::with_capacity(cap))
}

fn fresh_blank(
    tx: &nrese_engine::PrivateTransaction<'_>,
    blanks: &mut std::collections::HashMap<String, nrese_rdf::BlankNode>,
    scratch: &mut nrese_dl::memory::Scratch,
    probes: &mut u64,
    deadline: Deadline,
    blank: &nrese_rdf::BlankNode,
) -> nrese_engine::EngineResult<Option<nrese_rdf::BlankNode>> {
    if let Some(existing) = blanks.get(blank.as_str()) {
        scratch.charge(|| existing.as_str().len())?;
        return Ok(Some(existing.clone()));
    }
    scratch.charge(|| blank.as_str().len().saturating_mul(3).saturating_add(64))?;
    for k in 0u64.. {
        *probes = probes.saturating_add(1);
        if *probes >= 4_096 {
            *probes = 0;
            if deadline.passed() {
                return Ok(None);
            }
        }
        let cand = nrese_rdf::BlankNode::new_unchecked(format!("nresec{k}x{}", blank.as_str()));
        if tx
            .lookup(nrese_rdf::TermRef::BlankNode(cand.as_ref()))
            .is_none()
        {
            #[cfg(test)]
            let old_cap = blanks.capacity();
            blanks.insert(blank.as_str().to_owned(), cand.clone());
            #[cfg(test)]
            {
                let entry_slot = std::mem::size_of::<(String, nrese_rdf::BlankNode)>() + 1;
                let new_cap = blanks.capacity();
                let resized = old_cap > 0 && new_cap > old_cap;
                let held: usize = new_cap * entry_slot
                    + blanks
                        .iter()
                        .map(|(k, v)| k.capacity() + v.as_str().len())
                        .sum::<usize>()
                    + cand.as_str().len();
                let peak_with_overlap = held + if resized { old_cap * entry_slot } else { 0 };
                blank_test_hooks::record(held, scratch.bytes(), resized, peak_with_overlap);
            }
            return Ok(Some(cand));
        }
    }
    unreachable!()
}

#[cfg(test)]
mod blank_test_hooks {
    use std::cell::Cell;

    thread_local! {
        static MAX_UNCHARGED: Cell<usize> = const { Cell::new(0) };
        static MAX_HELD: Cell<usize> = const { Cell::new(0) };
        static MAX_CHARGED: Cell<usize> = const { Cell::new(0) };
        static RESIZES: Cell<usize> = const { Cell::new(0) };
        static MAX_RESIZE_UNCHARGED: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn reset() {
        MAX_UNCHARGED.with(|c| c.set(0));
        MAX_HELD.with(|c| c.set(0));
        MAX_CHARGED.with(|c| c.set(0));
        RESIZES.with(|c| c.set(0));
        MAX_RESIZE_UNCHARGED.with(|c| c.set(0));
    }

    pub(crate) fn record(held: usize, charged: usize, resized: bool, peak_with_overlap: usize) {
        let uncharged = held.saturating_sub(charged);
        MAX_UNCHARGED.with(|c| c.set(c.get().max(uncharged)));
        MAX_HELD.with(|c| c.set(c.get().max(held)));
        MAX_CHARGED.with(|c| c.set(c.get().max(charged)));
        if resized {
            RESIZES.with(|c| c.set(c.get() + 1));
        }
        let resize_uncharged = peak_with_overlap.saturating_sub(charged);
        MAX_RESIZE_UNCHARGED.with(|c| c.set(c.get().max(resize_uncharged)));
    }

    pub(crate) fn snapshot() -> (usize, usize, usize) {
        (
            MAX_HELD.with(Cell::get),
            MAX_CHARGED.with(Cell::get),
            MAX_UNCHARGED.with(Cell::get),
        )
    }

    pub(crate) fn resize_snapshot() -> (usize, usize) {
        (
            RESIZES.with(Cell::get),
            MAX_RESIZE_UNCHARGED.with(Cell::get),
        )
    }
}

#[cfg(test)]
#[path = "entailment_memory_tests.rs"]
mod memory_tests;

#[cfg(test)]
#[path = "entailment_dl_tests.rs"]
mod dl_tests;

#[cfg(test)]
#[path = "entailment_depth_tests.rs"]
mod depth_tests;
