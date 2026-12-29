use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use nrese_engine::{Outcome, OutcomeCell};
use serde::Serialize;

use super::{PublicationBasis, StoreService};
use crate::ShaclGate;
use crate::StoreError;
use crate::config::GateSeverity;
use crate::mutation::disposition::Route;
use crate::mutation::{MutationError, MutationTicket, evidence};

/// Why a publication did not get a SHACL check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShaclCause {
    NoShapes,
    Import,
    Rebuild,
    Ungated,
}

impl ShaclCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoShapes => "no-shapes",
            Self::Import => "import",
            Self::Rebuild => "rebuild",
            Self::Ungated => "ungated",
        }
    }
}

/// The gate's decision for one publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "cause", rename_all = "snake_case")]
pub enum ReceiptKind {
    /// The gate's check of this write ran to completion: what it introduced was compared
    /// with the shapes before where they compiled; where they didn't, they contribute no
    /// earlier result, and the check covers the whole later validation.
    Checked,
    Marked(ShaclCause),
    NotAWrite,
    Replica,
    Unknown,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Receipt(ReceiptKind);

impl Receipt {
    pub const fn kind(self) -> ReceiptKind {
        self.0
    }
}

/// The change a write actually installed. Acknowledging an unchanged commit is a no-op.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WriteEffect {
    #[default]
    NothingPublished,
    Published {
        revision: u64,
        receipt: Receipt,
    },
}

impl WriteEffect {
    pub fn revision(self) -> Option<u64> {
        match self {
            Self::NothingPublished => None,
            Self::Published { revision, .. } => Some(revision),
        }
    }
}

/// The answer's own publication, held independently of its worker.
#[derive(Debug, Clone)]
pub struct Publication(Arc<Install>);

/// The worker's end of a publication record. A request consumes this end once.
#[derive(Default)]
pub struct RecordPublication(Arc<Install>);

impl std::ops::Deref for RecordPublication {
    type Target = Install;

    fn deref(&self) -> &Install {
        &self.0
    }
}

/// The record of one step that writes; a write's ticket holds its own.
#[derive(Debug, Default)]
pub struct Install {
    receipt: OnceLock<Receipt>,
    /// What the engine says of the step.
    cell: Arc<OutcomeCell>,
    /// A later step put the state before it back in ([`Self::rolled_back`]).
    rolled_back: AtomicBool,
    /// The route told its result by it ([`Self::told`]).
    told: AtomicBool,
}

impl Install {
    /// The step's effect, before its route's end ([`Self::read`]).
    pub(crate) fn effect(&self) -> WriteEffect {
        match self.cell.read() {
            Outcome::Installed { revision } if !self.rolled_back.load(Ordering::Acquire) => {
                WriteEffect::Published {
                    revision,
                    receipt: *self
                        .receipt
                        .get()
                        .expect("the step's cell came with a receipt"),
                }
            }
            _ => WriteEffect::NothingPublished,
        }
    }

    /// The cell for the one step this records, which publishes under `receipt`.
    pub(crate) fn cell(&self, receipt: Receipt) -> Arc<OutcomeCell> {
        (self.receipt.set(receipt)).expect("one step per record");
        Arc::clone(&self.cell)
    }

    /// `result` as its route tells it, called once at the route's end, whether or not anybody
    /// waits for the answer: an error after the install says so.
    pub(crate) fn told<T>(&self, result: crate::StoreResult<T>) -> crate::StoreResult<T> {
        let installed = self.read().revision();
        result.map_err(|error| match installed {
            Some(revision) => StoreError::installed(revision, error),
            None => error,
        })
    }

    /// The step's effect, as its route reads it at its end.
    pub(crate) fn read(&self) -> WriteEffect {
        self.told.store(true, Ordering::Relaxed);
        self.effect()
    }

    /// Whether the install happened, for a step before the route's end ([`Self::told`]).
    pub(crate) fn installed(&self) -> bool {
        self.effect().revision().is_some()
    }

    /// What the engine says of the step, taken back or not.
    pub(crate) fn outcome(&self) -> Outcome {
        self.cell.read()
    }

    /// The state before the step is in again: the request's answer tells no effect.
    pub(crate) fn rolled_back(&self) {
        self.rolled_back.store(true, Ordering::Release);
    }
}

/// A route that never reads its record tells a failure after its install as if nothing had
/// changed. So any test that runs one fails, whether or not the route failed there.
impl Drop for Install {
    fn drop(&mut self) {
        debug_assert!(
            self.effect() == WriteEffect::NothingPublished
                || self.told.load(Ordering::Relaxed)
                || std::thread::panicking(),
            "a write route installed a publication and never read its record"
        );
    }
}

impl Publication {
    pub fn record() -> (Self, RecordPublication) {
        let writer = RecordPublication::default();
        (Self(writer.0.clone()), writer)
    }

    pub fn effect(&self) -> WriteEffect {
        self.0.effect()
    }

    pub(crate) fn outcome(&self) -> Outcome {
        self.0.outcome()
    }
}

// An arbitrary snapshot can carry its base's certificate. Its receipt is readable
// only through `published_receipt`, which takes the engine's installed version.
pub(super) struct PublicationReceipt(Receipt);

impl PublicationReceipt {
    pub(super) const fn new(receipt: Receipt) -> Self {
        Self(receipt)
    }
}

impl StoreService {
    pub(super) const OPEN_RECEIPT: Receipt = Receipt(ReceiptKind::Unknown);
    pub(super) const REPLICA_RECEIPT: Receipt = Receipt(ReceiptKind::Replica);

    pub(super) fn import_receipt(&self) -> Receipt {
        self.make_receipt(ReceiptKind::Marked(ShaclCause::Import))
    }

    pub(super) fn rebuild_receipt(&self) -> Receipt {
        self.make_receipt(ReceiptKind::Marked(ShaclCause::Rebuild))
    }

    pub(crate) fn ungated_receipt(&self) -> Receipt {
        self.make_receipt(ReceiptKind::Marked(ShaclCause::Ungated))
    }

    pub fn published_receipt(&self) -> Receipt {
        let snapshot = self.engine.snapshot();
        PublicationBasis::of(&snapshot)
            .expect("a store installs its basis before serving")
            .shacl_receipt
            .0
    }

    fn make_receipt(&self, kind: ReceiptKind) -> Receipt {
        Receipt(if self.config.shacl_gate == ShaclGate::Off {
            ReceiptKind::Off
        } else {
            kind
        })
    }

    pub(super) fn republication_receipt(
        &self,
        before: Option<nrese_engine::TermId>,
        after: Option<nrese_engine::TermId>,
    ) -> Receipt {
        self.make_receipt(if before == after {
            ReceiptKind::NotAWrite
        } else {
            ReceiptKind::Marked(ShaclCause::Rebuild)
        })
    }
}

impl StoreService {
    /// The SHACL commit gate (C2): validates what the transaction's changes can affect,
    /// after reasoning, and rejects the commit if the policy says so. It runs on the write's
    /// `resources` (its cancellation and envelope). A validation they stop fails the write
    /// as `stopped` maps it, under every policy: it is no verdict on the data, so neither a
    /// rejection nor a warning to commit past.
    ///
    /// A restricted committer is told what `restricted` tells of its view ([`evidence`]).
    pub(crate) fn shacl_gate(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        ticket: &MutationTicket,
        resources: &nrese_sparql::Resources,
        store_error: impl Fn(StoreError) -> MutationError,
        view: &evidence::EvidenceView<'_, '_>,
        restricted: impl FnOnce(
            &evidence::EvidenceView<'_, '_>,
            &nrese_engine::Snapshot,
        ) -> evidence::Draft,
    ) -> Result<(Receipt, Option<crate::shacl::ShapesCounted>), MutationError> {
        use crate::ReceiptKind;
        use crate::shacl::Introduced;
        let gate = self.config().shacl_gate;
        if tx.pending() == (0, 0) && tx.inferred_pending() == (0, 0) {
            // The engine will acknowledge this without installing another basis.
            return Ok((self.make_receipt(ReceiptKind::NotAWrite), None));
        }
        let shapes_graph = &self.config().shapes_graph;
        let compile_error = |error: StoreError, managed: bool| {
            // Stored shapes that don't compile refuse every write until an operator repairs
            // them: the log names them, also where the committer may not be told.
            if !managed && let StoreError::ShaclShapes(problems) = &error {
                let problems = crate::error::shacl_shapes_logged(problems);
                tracing::error!("{problems} (SHACL gate: write refused)");
            }
            if gate != ShaclGate::Off
                && matches!(error, StoreError::ShaclShapes(_))
                && !view.reads_graph(shapes_graph)
            {
                return view.hidden_shacl();
            }
            let error = view.shapes_error(shapes_graph, error);
            if managed {
                return store_error(error);
            }
            match error {
                StoreError::ShaclShapes(problems) => MutationError::ShaclShapesUnusable(problems),
                error => MutationError::Gate(error.to_string()),
            }
        };
        let candidate =
            crate::shacl::managed_shapes(tx, shapes_graph, resources, ticket).map_err(|error| {
                match error {
                    error @ StoreError::SparqlEvaluation(_) => store_error(error),
                    error => compile_error(error, true),
                }
            })?;
        let count = candidate.as_ref().map(crate::shacl::ShapesCounted::of);
        if gate == ShaclGate::Off {
            return Ok((self.make_receipt(ReceiptKind::Off), count));
        }
        let report = match crate::shacl::introduced(tx, shapes_graph, resources, ticket, candidate)
        {
            Ok(report) => report,
            Err(error @ StoreError::SparqlEvaluation(_)) => return Err(store_error(error)),
            Err(error) => {
                ticket.claim_error()?;
                return Err(compile_error(error, false));
            }
        };
        let (kind, difference) = match report {
            Introduced::Checked(report, pending) => (ReceiptKind::Checked, Some((report, pending))),
            Introduced::Unchecked(cause, difference) => {
                // With a report, nothing was checked before either: the write disarms nothing.
                if difference.is_none()
                    && let Some(kind) = self.dispose(Route::Shacl(cause)).refusal()
                {
                    ticket.claim_error()?;
                    if !view.reads_graph(shapes_graph) {
                        return Err(view.hidden_shacl());
                    }
                    let draft = || evidence::Draft {
                        kind,
                        detail: format!(
                            "the write is refused: the SHACL gate could not check it ({}). Set gates.undecided to mark to accept it marked.",
                            cause.as_str()
                        ),
                        explanation: None,
                        attribution: None,
                        shacl: None,
                    };
                    return Err(MutationError::Rejected(Box::new(
                        view.reject(draft, |_| draft()),
                    )));
                }
                (ReceiptKind::Marked(cause), difference)
            }
        };
        let receipt = (Receipt(kind), count);
        let Some((report, pending)) = difference else {
            return Ok(receipt);
        };
        if report.results.is_empty() && report.failures.is_empty() {
            return Ok(receipt);
        }
        let rejects = |result: &nrese_shacl::ValidationResult| matches!(gate, ShaclGate::Enforce(least) if severity(result.severity.as_str()) >= least);
        if matches!(gate, ShaclGate::Enforce(_))
            && (!report.failures.is_empty() || report.results.iter().any(rejects))
        {
            ticket.claim_error()?;
            if !view.reads_graph(shapes_graph) {
                return Err(view.hidden_shacl());
            }
            let full = || {
                crate::shacl::refusal(
                    report,
                    rejects,
                    self.config().shacl_reject_results,
                    &resources.memory,
                    false,
                    || true,
                )
                .expect("the gate rejected a result or a validation failure")
            };
            let reject = view.reject(full, |view| restricted(view, &pending));
            Err(MutationError::Rejected(Box::new(reject)))
        } else {
            tracing::warn!(
                "{} (SHACL gate: not rejected)",
                crate::shacl::reported(report)
            );
            Ok(receipt)
        }
    }
}

/// A SHACL result's severity, as the gate's policy ranks it (a shape's own severity IRI
/// ranks as a violation).
pub(crate) fn severity(iri: &str) -> GateSeverity {
    match iri {
        "http://www.w3.org/ns/shacl#Info" => GateSeverity::Info,
        "http://www.w3.org/ns/shacl#Warning" => GateSeverity::Warning,
        _ => GateSeverity::Violation,
    }
}
