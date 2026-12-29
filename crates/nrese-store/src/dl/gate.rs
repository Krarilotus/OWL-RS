//! The DL consistency gate on commit (docs/design/owl2-dl.md §8, package 4.3): after the
//! RL gate passed, the ontology the commit leaves is checked under OWL 2 DL, and a commit
//! that makes consistent data inconsistent is rejected as the RL gate rejects.
//!
//! - **Quarantine.** Data that was inconsistent before the commit (loaded or restored
//!   past the gate) doesn't block commits: one that leaves it inconsistent is accepted, so
//!   repairs can take several commits, and the status stays `inconsistent` until one
//!   makes it consistent (as RL's quarantine).
//! - **Undecided.** A check that runs out of its budget (or meets what the engines lack)
//!   accepts the commit and records the status `unknown` with the reason: answers are
//!   then never reported complete. Rejecting would make hard ontologies unwritable.
//!
//! - **Incremental** (docs/design/owl2-dl.md §9). Where the revision before was
//!   consistent and the commit changes assertions only (no statement that may change the
//!   schema: `bounds::changes_schema`), a commit that only removes them leaves it
//!   consistent, unchecked (a subset of a consistent ontology is consistent; engine
//!   `monotone`), and one that adds some is decided on the ABox islands with an individual
//!   it mentions (`touched-islands`); the whole ontology where the ABox doesn't split.
//!
//! The pending-state check, prior-state check and rejection evidence share one deadline
//! and cancellation token. Evidence cannot restart a spent gate's reasoning budget.

use nrese_dl::limits::Deadline;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nrese_dl::tableau::Cancel;
use nrese_engine::Transaction;

use super::consistency::{self, Budget, Checked, Verdict};
use super::{DlConsistency, DlStatus, source};
use crate::mutation::evidence::{Draft, EvidenceView};
use crate::{RejectKind, StoreService};

/// What the gate decided: the commit's status, and why it is rejected if it is, for the
/// committer ([`rejection`]).
pub(crate) struct Gate {
    pub checked: Checked,
    pub reject: Option<crate::MutationReject>,
    pub record_verdict: bool,
    /// The certificate's witness if the gate searched, including an unfinished search.
    pub ill_typed: Option<crate::service::IllTyped>,
    /// Set when the consistency check itself (not an engine budget, deadline, `dl.consistency
    /// = off`, or the ill-typed search) was cut short by the process-memory watch, leaving
    /// the commit unjudged.
    pub memory_stop: Option<crate::StoreError>,
}

/// Runs `check` with a [`Cancel`] that fires when `cancelled` does (a cancelled commit): a
/// thread beside it looks every 10 ms, until the check has ended and wakes it.
pub(crate) fn cancellable<T>(
    cancelled: &(dyn Fn() -> bool + Sync),
    check: impl FnOnce(Cancel) -> T,
) -> T {
    let cancel = Cancel::default();
    // A request already cancelled must not race the watcher's first poll.
    if cancelled() {
        cancel.cancel();
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = {
            let cancel = cancel.clone();
            let done = &done;
            scope.spawn(move || {
                while !done.load(Ordering::Acquire) {
                    if cancelled() {
                        cancel.cancel();
                        return;
                    }
                    std::thread::park_timeout(Duration::from_millis(10));
                }
            })
        };
        // Also release the watcher if the operation unwinds.
        struct Done<'a>(&'a AtomicBool, std::thread::Thread);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
                self.1.unpark();
            }
        }
        let finished = Done(&done, watcher.thread().clone());
        let checked = check(cancel);
        drop(finished);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::BEFORE_WATCHER_JOIN);
        let _ = watcher.join();
        checked
    })
}

/// The budget of a check under `store`'s settings, drawing from the request's envelope
/// `memory`.
pub(crate) fn budget(
    store: &StoreService,
    cancel: Option<Cancel>,
    memory: &nrese_exec::Envelope,
) -> Budget {
    budget_of(&store.config().dl, cancel, memory)
}

/// [`budget`] under the settings `dl`.
fn budget_of(
    dl: &crate::DlConfig,
    cancel: Option<Cancel>,
    memory: &nrese_exec::Envelope,
) -> Budget {
    Budget {
        timeout: dl.timeout,
        memory_bytes: dl.memory_per_worker(1),
        memory: Some(memory.clone()),
        workers: nrese_exec::workers::Workers::current().limited(dl.threads),
        cancel,
        max_nodes: dl.max_nodes,
        max_branch_points: dl.max_branch_points,
        max_merges: dl.max_merges,
        max_join: dl.max_join,
        explanation_tests: dl.explanation_tests,
    }
}

/// Why a proof with no clash still leaves consistency unknown when an ill-typed literal is held.
pub(crate) const ILL_TYPED: &str =
    "no clash is found, but the data hold an ill-typed literal, which OWL 2 doesn't admit";

/// What a proof with no clash says of data whose ill-typed literal is `found`: consistent only
/// where they hold none.
pub(crate) fn consistent_beside(found: crate::service::IllTyped) -> Verdict {
    match found {
        Some(None) => Verdict::Consistent,
        Some(Some(_)) => Verdict::Unknown(ILL_TYPED.to_owned()),
        None => Verdict::Unknown(super::query::UNCHECKED.to_owned()),
    }
}

/// Checks the state `tx` would commit. Where U1 after the commit proves it consistent
/// ([`super::bounds::Preparation`]), the cost is U1's change and the ill-typed witness search.
/// Otherwise O(asserted statements) for reading the stored ontology, plus the engine's work.
#[cfg(test)]
pub(crate) fn check_commit(
    store: &StoreService,
    tx: &Transaction<'_>,
    cancelled: &(dyn Fn() -> bool + Sync),
    preparation: &mut super::bounds::Preparation,
    view: &crate::mutation::evidence::EvidenceView<'_, '_>,
    then: &Then<'_>,
    memory: &nrese_exec::Envelope,
) -> Gate {
    let commit_memory = store.memory_stop();
    check_commit_with_memory(
        store,
        tx,
        cancelled,
        &commit_memory,
        preparation,
        view,
        then,
        memory,
    )
}

/// Checks the state `tx` would commit while sharing the commit's existing process-memory
/// watch (`commit_memory`).
#[allow(
    clippy::too_many_arguments,
    reason = "shares the commit's memory watch across the gate's checks"
)]
pub(crate) fn check_commit_with_memory(
    store: &StoreService,
    tx: &Transaction<'_>,
    cancelled: &(dyn Fn() -> bool + Sync),
    commit_memory: &crate::service::MemoryStop,
    preparation: &mut super::bounds::Preparation,
    view: &crate::mutation::evidence::EvidenceView<'_, '_>,
    then: &Then<'_>,
    memory: &nrese_exec::Envelope,
) -> Gate {
    let deadline = Deadline::after(store.config().dl.timeout);
    let stop = || cancelled() || deadline.passed();
    let gate_stop = || stop() || commit_memory.exceeded();
    let rules = matches!(preparation.prepared, super::bounds::Prepared::Rules(_));
    if store.config().dl.consistency == DlConsistency::Off {
        return Gate {
            checked: Checked {
                verdict: Verdict::Unknown("not checked (dl.consistency = off)".to_owned()),
                engine: "none",
                elapsed: Duration::ZERO,
            },
            reject: None,
            record_verdict: !rules || preparation.proves_consistency,
            ill_typed: None,
            memory_stop: None,
        };
    }
    // On the RL route in quarantine, or on a base nobody vouched for, the rules prove nothing,
    // and their gate has admitted the commit on its own facts, as off the route: no DL check.
    let mut gate = if preparation.proves_consistency || rules {
        let verdict = match preparation.proves_consistency {
            true => Verdict::Consistent,
            false => Verdict::Unknown("the rules assessed no clean closure at the base".to_owned()),
        };
        Gate {
            checked: Checked {
                verdict,
                engine: preparation.decided_by,
                elapsed: Duration::ZERO,
            },
            reject: None,
            record_verdict: preparation.proves_consistency,
            ill_typed: None,
            memory_stop: None,
        }
    } else {
        let mut gate = cancellable(&gate_stop, |cancel| {
            let budget = budget(store, Some(cancel), memory);
            check_with_budget(
                store,
                tx,
                commit_memory,
                preparation,
                view,
                then,
                &budget,
                deadline,
            )
        });
        if matches!(gate.checked.verdict, Verdict::Unknown(_)) {
            gate.memory_stop = commit_memory.error(Default::default());
        }
        gate
    };
    if gate.checked.verdict == Verdict::Consistent {
        let found = super::bounds::find_ill_typed_after(tx, &stop, commit_memory);
        gate.ill_typed = Some(found);
        gate.checked.verdict = consistent_beside(found);
        // An unfinished search leaves the verdict for the next read.
        gate.record_verdict = found.is_some();
    }
    gate
}

/// What the commit changes, where the revision before was consistent and it changes
/// assertions only: the individuals its added statements mention (empty: it only
/// removes). `None` otherwise.
fn assertion_change(tx: &Transaction<'_>) -> Option<HashSet<u64>> {
    match crate::service::PublicationBasis::dl_status(tx.base()) {
        Some(DlStatus { consistency, .. }) if consistency.verdict == Verdict::Consistent => {}
        _ => return None,
    }
    let mut touched = HashSet::new();
    for quad in tx.deleted() {
        if super::bounds::changes_schema(tx, super::bounds::quad_triple(quad)) {
            return None;
        }
    }
    for quad in tx.inserted() {
        let triple = super::bounds::quad_triple(quad);
        if super::bounds::changes_schema(tx, triple) {
            return None;
        }
        let [s, _, o] = triple;
        touched.insert(s);
        if nrese_engine::TermId::from_raw(o).kind() == nrese_engine::TermKind::Iri {
            touched.insert(o);
        }
    }
    Some(touched)
}

#[allow(
    clippy::too_many_arguments,
    reason = "shares the commit's memory watch across the gate's checks"
)]
fn check_with_budget(
    store: &StoreService,
    tx: &Transaction<'_>,
    commit_memory: &crate::service::MemoryStop,
    preparation: &mut super::bounds::Preparation,
    view: &crate::mutation::evidence::EvidenceView<'_, '_>,
    then: &Then<'_>,
    operation: &Budget,
    deadline: Deadline,
) -> Gate {
    let started = Instant::now();
    // Only where U1's delta found every property's kind kept is the schema the reading gives
    // as it was, which both of `assertion_change`'s uses assume.
    let delta = matches!(preparation.prepared, super::bounds::Prepared::Delta(_));
    let change = delta.then(|| assertion_change(tx)).flatten();
    if change.as_ref().is_some_and(HashSet::is_empty) {
        return Gate {
            checked: Checked {
                verdict: Verdict::Consistent,
                engine: "monotone",
                elapsed: started.elapsed(),
            },
            reject: None,
            record_verdict: true,
            ill_typed: None,
            memory_stop: None,
        };
    }
    let stop = || {
        deadline.passed()
            || commit_memory.exceeded()
            || operation
                .cancel
                .as_ref()
                .is_some_and(nrese_dl::Cancel::is_cancelled)
    };
    source::intern_vocabulary(tx);
    let read =
        source::read_pending(tx, &store.config().dl.treatments, &stop).and_then(|ontology| {
            let mut poll = nrese_owl::Poll::new(&stop)?;
            let left_out = super::query::left_out_within(
                &ontology,
                &|t| consistency::named(tx, t),
                &mut poll,
            )?;
            Ok((ontology, left_out))
        });
    let Ok((ontology, left_out)) = read else {
        return Gate {
            checked: Checked {
                verdict: Verdict::Unknown(source::stopped_on(
                    "the commit",
                    deadline,
                    commit_memory,
                )),
                engine: "none",
                elapsed: started.elapsed(),
            },
            reject: None,
            // A cancelled or memory-stopped reading can be retried on this revision.
            record_verdict: deadline.passed(),
            ill_typed: None,
            memory_stop: None,
        };
    };
    preparation.record_gate_read(&ontology, left_out);
    let ontology = &ontology;
    let budget = operation.remaining(deadline);
    let checked = change
        .and_then(|touched| consistency::check_after_assertions(ontology, &touched, &budget))
        .unwrap_or_else(|| {
            consistency::check_naming(ontology, &budget, &|t| consistency::named(tx, t))
        });
    #[cfg(test)]
    let checked = if TABLEAU_FINDS_MODEL.replace(false) {
        assert_eq!(checked.engine, "hypertableau", "{checked:?}");
        Checked {
            verdict: Verdict::Consistent,
            ..checked
        }
    } else {
        checked
    };
    if checked.verdict != Verdict::Inconsistent {
        return Gate {
            checked,
            reject: None,
            record_verdict: true,
            ill_typed: None,
            memory_stop: None,
        };
    }
    // Inconsistent after the commit: rejected unless it was so before (quarantine).
    let treatments = &store.config().dl.treatments;
    let was_inconsistent = match crate::service::PublicationBasis::dl_status(tx.base()) {
        Some(DlStatus { consistency, .. }) => consistency.verdict == Verdict::Inconsistent,
        // Unread, as undecided: not known to have been inconsistent, so rejected.
        _ => source::read_snapshot(tx.base(), treatments, &stop).is_ok_and(|ontology| {
            let checked = consistency::check(&ontology, &operation.remaining(deadline));
            checked.verdict == Verdict::Inconsistent
        }),
    };
    if was_inconsistent {
        return Gate {
            checked,
            reject: None,
            record_verdict: true,
            ill_typed: None,
            memory_stop: None,
        };
    }
    rejection(
        ontology, view, then, checked, operation, deadline, treatments,
    )
}

#[cfg(test)]
thread_local! {
    pub(crate) static TABLEAU_FINDS_MODEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a restricted committer is told of a rejection ([`crate::mutation::evidence`]),
/// given the view's OWL 2 DL reason found on the gate's own budget.
pub(crate) type Then<'a> =
    dyn Fn(&EvidenceView<'_, '_>, &dyn Fn(&EvidenceView<'_, '_>) -> Option<Draft>) -> Draft + 'a;

/// The rejection, for the committer. One that may read every graph is told a minimal set of
/// axioms with no model, each by its source triples, and which engine found the data
/// inconsistent in what time. One that may read only some graphs is told what `then` tells
/// of its view, given its view's own OWL 2 DL reason ([`view_reason`]): a set of the axioms
/// of its own graphs that have no model by themselves. The set found over every graph, its
/// size, the engine and the time all
/// depend on statements it may not read.
fn rejection(
    ontology: &nrese_owl::Ontology,
    view: &EvidenceView<'_, '_>,
    then: &Then<'_>,
    checked: Checked,
    operation: &Budget,
    deadline: Deadline,
    treatments: &nrese_owl::Treatments,
) -> Gate {
    let full = || {
        // Why: a minimal set of axioms that has no model, each by its source triples. One
        // not decided within the budget leaves the rejection without axioms.
        let justification = super::explain::justify(
            ontology,
            &super::explain::Goal::Inconsistent,
            &[],
            &operation.remaining(deadline),
            deadline,
        )
        .ok()
        .flatten();
        let explanation = match &justification {
            Some(justification) => {
                format!(
                    "{} axiom(s) have no model together",
                    justification.axioms.len()
                )
            }
            None => "rejection evidence was not obtained within the operation's budget".to_owned(),
        };
        let detail = format!(
            "the mutation makes the data inconsistent under OWL 2 DL (found by the {} in {} ms); \
             {explanation}",
            checked.engine,
            checked.elapsed.as_millis()
        );
        let evidence = justification
            .map(|justification| axiom_evidence(view.tx(), ontology, &justification))
            .unwrap_or_default();
        Draft {
            kind: RejectKind::Inconsistent,
            explanation: Some(nrese_reasoner::RejectExplanation {
                summary: detail.clone(),
                violated_constraint: CONSTRAINT.to_owned(),
                focus_resource: String::new(),
                evidence,
            }),
            detail,
            attribution: None,
            shacl: None,
        }
    };
    let reject = view.reject(full, |view| {
        then(view, &|view| {
            view_reason(view, operation, deadline, treatments)
        })
    });
    Gate {
        checked,
        reject: Some(reject),
        record_verdict: true,
        ill_typed: None,
        memory_stop: None,
    }
}

const CONSTRAINT: &str = "owl2-dl-consistency";

/// A justification's axioms, each by its source triples, each triple once.
fn axiom_evidence(
    tx: &Transaction<'_>,
    ontology: &nrese_owl::Ontology,
    justification: &super::explain::Justification,
) -> Vec<nrese_reasoner::RejectEvidence> {
    let decode = |t: u64| {
        tx.decode(nrese_engine::TermId::from_raw(t))
            .map_or_else(|| format!("#{t}"), |term| term.to_string())
    };
    let mut seen = std::collections::HashSet::new();
    justification
        .axioms
        .iter()
        .flat_map(|&i| &ontology.sources[i])
        .flat_map(|source| source.triples.iter().copied())
        .filter(|&t| seen.insert(t))
        .map(|t| t.map(decode))
        .map(|[s, p, o]| nrese_reasoner::RejectEvidence {
            role: "axiom",
            subject: s,
            predicate: p,
            object: o,
            origin: "asserted".to_owned(),
        })
        .collect()
}

/// The axioms of `ontology` but its declarations, in the order of what they say: each by
/// its source triples' decoded terms, then (between axioms of the same statements) by its
/// functional-syntax form. Never the ontology's own
/// order, which follows term ids, so what was interned first in any graph:
/// the justification [`super::explain::justify_among`] finds in this order depends
/// on the view's statements alone. The keys are charged to `memory`; `None` past it or the
/// deadline.
fn canonical_candidates(
    tx: &Transaction<'_>,
    ontology: &nrese_owl::Ontology,
    memory: nrese_exec::Envelope,
    deadline: Deadline,
) -> Option<Vec<usize>> {
    let mut grant = nrese_exec::Grant::new(memory);
    let mut keyed: Vec<(Vec<DecodedTriple>, String, usize)> = Vec::new();
    for (i, axiom) in ontology.axioms.iter().enumerate() {
        if matches!(axiom, nrese_owl::Axiom::Declaration(..)) {
            continue;
        }
        if deadline.passed() {
            return None;
        }
        let mut triples = Vec::new();
        for source in &ontology.sources[i] {
            for &triple in &source.triples {
                let decoded = decoded_triple(tx, triple)?;
                grant.take(decoded_bytes(&decoded)).ok()?;
                triples.push(decoded);
            }
        }
        triples.sort_unstable();
        // Axioms of the same statements only: nrese-owl's functional form of the axiom,
        // printed from its decoded terms (never edited), tells them apart.
        let rendering = ontology.functional(axiom, &|t| {
            tx.decode(nrese_engine::TermId::from_raw(t))
                .map_or_else(|| format!("#{t}"), |term| term.to_string())
        });
        grant
            .take(rendering.capacity() + std::mem::size_of::<(Vec<DecodedTriple>, String, usize)>())
            .ok()?;
        keyed.push((triples, rendering, i));
    }
    // Ordered by decoded terms (`nrese_rdf::Term`'s order: the kind, then the value; a
    // blank node by its label, the store's name for it in the committer's view). Equal keys
    // are the same axiom from the same statements: either shows the same.
    keyed.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Some(keyed.into_iter().map(|(_, _, i)| i).collect())
}

/// A source triple's terms, decoded.
type DecodedTriple = [nrese_rdf::Term; 3];

/// `triple` of `tx`, decoded; `None` for an id the dictionary doesn't know.
fn decoded_triple(tx: &Transaction<'_>, triple: [u64; 3]) -> Option<DecodedTriple> {
    let [s, p, o] = triple.map(|t| tx.decode(nrese_engine::TermId::from_raw(t)));
    Some([s?, p?, o?])
}

/// About what `triple` holds on the heap: its terms' text.
fn decoded_bytes(triple: &DecodedTriple) -> usize {
    std::mem::size_of::<DecodedTriple>()
        + triple
            .iter()
            .map(|term| match term {
                nrese_rdf::Term::NamedNode(node) => node.as_str().len(),
                nrese_rdf::Term::BlankNode(node) => node.as_str().len(),
                nrese_rdf::Term::Literal(literal) => {
                    literal.value().len() + literal.datatype().as_str().len()
                }
                nrese_rdf::Term::Triple(_) => std::mem::size_of::<nrese_rdf::Triple>(),
            })
            .sum::<usize>()
}

/// The OWL 2 DL reason a restricted committer's view shows: the ontology of the statements
/// asserted in graphs it may read has no model by itself; a minimal set of its axioms, each
/// by its source triples (every one of them from those graphs, whatever graph an axiom's
/// `Source` names). `None` if it has a model, or that isn't known within `operation`.
/// The read polls the deadline and the operation's cancellation, including its memory watch.
fn view_reason(
    view: &EvidenceView<'_, '_>,
    operation: &Budget,
    deadline: Deadline,
    treatments: &nrese_owl::Treatments,
) -> Option<Draft> {
    let memory = operation.memory.clone().unwrap_or_default();
    let readable = |graph| view.graph(graph);
    let stop = || {
        deadline.passed()
            || operation
                .cancel
                .as_ref()
                .is_some_and(nrese_dl::Cancel::is_cancelled)
    };
    let ontology = source::read_pending_where(view.tx(), readable, treatments, &stop).ok()?;
    let candidates = canonical_candidates(view.tx(), &ontology, memory, deadline)?;
    let justification = super::explain::justify_among(
        &ontology,
        &super::explain::Goal::Inconsistent,
        &[],
        &operation.remaining(deadline),
        deadline,
        candidates,
    )
    .ok()??;
    let reason = format!(
        "the data is inconsistent under OWL 2 DL: these {} axiom(s) have no model together",
        justification.axioms.len()
    );
    // Its source triples, each once, in the order of their decoded terms.
    let mut triples: Vec<DecodedTriple> = Vec::new();
    for &i in &justification.axioms {
        for source in &ontology.sources[i] {
            for &triple in &source.triples {
                triples.push(decoded_triple(view.tx(), triple)?);
            }
        }
    }
    triples.sort_unstable();
    triples.dedup();
    let evidence = triples
        .into_iter()
        .map(|[s, p, o]| nrese_reasoner::RejectEvidence {
            role: "axiom",
            subject: s.to_string(),
            predicate: p.to_string(),
            object: o.to_string(),
            origin: "asserted".to_owned(),
        })
        .collect();
    Some(crate::mutation::evidence::shown(
        RejectKind::Inconsistent,
        reason,
        CONSTRAINT,
        String::new(),
        evidence,
    ))
}

/// [`view_reason`] where the DL gate didn't run (an earlier gate rejected): on a budget of
/// its own, the gate's (a commit that passes the earlier gates spends as much). `None`
/// without the DL gate (`active`, the store's DL mode, and `dl`, its settings).
///
/// It reads and can't write: it is given no store, and the view's transaction only by
/// shared reference ([`EvidenceView::tx`]), which can't commit it (`Transaction::commit`
/// takes it by value). Its one lasting effect is the fixed vocabulary every gate run
/// interns.
pub(crate) fn view_reason_on_its_budget(
    active: bool,
    dl: &crate::DlConfig,
    view: &EvidenceView<'_, '_>,
    cancelled: &(dyn Fn() -> bool + Sync),
    memory: &nrese_exec::Envelope,
) -> Option<Draft> {
    if !active || dl.consistency == DlConsistency::Off {
        return None;
    }
    // The fixed vocabulary every gate run interns (`source::intern_vocabulary`).
    source::intern_vocabulary(view.tx());
    let deadline = Deadline::after(dl.timeout);
    cancellable(&|| cancelled() || deadline.passed(), |cancel| {
        let budget = budget_of(dl, Some(cancel), memory);
        view_reason(view, &budget, deadline, &dl.treatments)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_checks_share_remaining_time_and_cancellation() {
        let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let cancel = Cancel::default();
        let mut base = budget(
            &store,
            Some(cancel.clone()),
            &nrese_exec::Envelope::unlimited(),
        );
        base.timeout = Some(Duration::from_secs(30));
        let now = Instant::now();
        let deadline = Deadline::at(now + Duration::from_secs(10));
        let pending = base.remaining(deadline);
        let prior = pending.remaining(deadline);
        let evidence = prior.remaining(deadline);
        assert!(pending.timeout <= Some(Duration::from_secs(10)));
        assert!(prior.timeout <= pending.timeout && evidence.timeout <= prior.timeout);
        cancel.cancel();
        for phase in [&pending, &prior, &evidence] {
            assert!(phase.cancel.as_ref().unwrap().is_cancelled());
        }
        assert_eq!(
            base.remaining(Deadline::at(now - Duration::from_secs(1)))
                .timeout,
            Some(Duration::ZERO)
        );
        // No time limit and no deadline: none.
        base.timeout = None;
        assert_eq!(base.remaining(Deadline::NONE).timeout, None);
    }

    /// Spec: reasoning-semantics.md § budgets. A commit whose exact read is stopped by its
    /// deadline has an unknown consistency verdict. With time, the same island is consistent.
    #[test]
    fn a_gate_whose_ontology_read_reaches_its_deadline_is_unknown() {
        use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
        use std::sync::Arc;
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        );
        let mut data = String::from(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> INSERT DATA { \
             :Person owl:equivalentClass [ owl:unionOf ( :Man :Woman ) ] . \
             :Man owl:disjointWith :Woman .",
        );
        for i in 0..20_000 {
            data.push_str(&format!(" :f{i} :q :g{i} ."));
        }
        data.push('}');
        // Committed through the pipeline: U1 is at the base, so the next commit's change is the
        // delta's, which reads no ontology, and the gate reads it.
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(data)),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .unwrap();
        // A writer, never committed: prepare and the gate are a writer's checks.
        let mut tx = store.engine().transaction();
        tx.insert(
            nrese_rdf::Quad::new(
                nrese_rdf::NamedNode::new_unchecked("urn:test:ann"),
                nrese_rdf::vocab::rdf::TYPE,
                nrese_rdf::NamedNode::new_unchecked("urn:test:Person"),
                nrese_rdf::GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        let check = |deadline| {
            let mut prepared =
                super::super::bounds::prepare(&store, &tx, nrese_reasoner::eval::NEVER, false);
            assert!(!prepared.proves_consistency, "U1 clashes: the gate decides");
            assert!(prepared.left_out.is_none(), "the gate reads the ontology");
            let reader = crate::ReadScope::All;
            let view = EvidenceView::new(&reader, &tx);
            let then: &Then<'_> = &|_, _| crate::mutation::evidence::nothing_shown();
            let operation = budget(&store, None, &nrese_exec::Envelope::unlimited());
            let commit_memory = store.memory_stop();
            check_with_budget(
                &store,
                &tx,
                &commit_memory,
                &mut prepared,
                &view,
                then,
                &operation,
                deadline,
            )
            .checked
        };
        // Guard: with room, the commit is consistent (Ann is a man or a woman).
        let roomy = check(Deadline::NONE);
        assert_eq!(roomy.verdict, Verdict::Consistent, "{roomy:?}");
        let expired = check(Deadline::at(Instant::now()));
        assert!(
            matches!(&expired.verdict, Verdict::Unknown(why) if why.contains("dl.timeout")),
            "{expired:?}"
        );
    }

    #[test]
    fn bridge_observes_an_already_cancelled_request_before_starting_work() {
        cancellable(&|| true, |cancel| assert!(cancel.is_cancelled()));
    }

    /// Spec ([`cancellable`]): it answers when its check has ended, not when its watcher
    /// looks for the caller's stop again. The check here ends once the watcher has looked and
    /// rests, 10 ms if nothing wakes it; the quickest of 20 shows it on a busy machine too.
    #[test]
    fn a_finished_check_does_not_wait_for_its_watcher_to_look_again() {
        use std::sync::atomic::AtomicUsize;
        let took = |_| {
            let looks = AtomicUsize::new(0);
            let look = || {
                looks.fetch_add(1, Ordering::AcqRel);
                false
            };
            let started = Instant::now();
            // The first look is the caller's own, the second its watcher's.
            cancellable(&look, |_| {
                while looks.load(Ordering::Acquire) < 2 {
                    std::thread::yield_now();
                }
            });
            started.elapsed()
        };
        let quickest = (0..20).map(took).min().expect("twenty");
        assert!(quickest < Duration::from_millis(5), "{quickest:?}");
    }

    #[test]
    fn rejection_evidence_cannot_restart_an_expired_or_cancelled_gate() {
        let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let revision = store.current_revision();
        // A writer, dropped: the rejection is a writer's.
        let mut tx = store.engine().transaction();
        let quad = nrese_rdf::Quad::new(
            nrese_rdf::NamedNode::new_unchecked("urn:test:x"),
            nrese_rdf::vocab::rdf::TYPE,
            nrese_rdf::NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#Nothing"),
            nrese_rdf::GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
        let ontology = source::read_pending(&tx, &Default::default(), &|| false).unwrap();
        for stop in ["deadline", "cancelled", "running"] {
            let cancel = Cancel::default();
            if stop == "cancelled" {
                cancel.cancel();
            }
            let operation = budget(&store, Some(cancel), &nrese_exec::Envelope::unlimited());
            let deadline = if stop == "deadline" {
                Deadline::at(Instant::now() - Duration::from_secs(1))
            } else {
                Deadline::after(operation.timeout)
            };
            let reader = crate::ReadScope::All;
            let gate = rejection(
                &ontology,
                &EvidenceView::new(&reader, &tx),
                &|_, _| crate::mutation::evidence::nothing_shown(),
                Checked {
                    verdict: Verdict::Inconsistent,
                    engine: "context-core",
                    elapsed: Duration::ZERO,
                },
                &operation,
                deadline,
                &Default::default(),
            );
            assert_eq!(gate.checked.verdict, Verdict::Inconsistent);
            let reject = gate.reject.expect("rejected");
            let evidence = reject.explanation.expect("explained").evidence;
            if stop == "running" {
                assert!(
                    !evidence.is_empty(),
                    "the fixture has an explanation with budget"
                );
                assert!(reject.detail.contains("have no model together"));
            } else {
                assert!(evidence.is_empty());
                assert!(reject.detail.contains("not obtained"));
            }
        }
        drop(tx);
        assert_eq!(
            store.current_revision(),
            revision,
            "the rejected transaction published nothing"
        );
    }
}
