use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::Serialize;

use super::{ReadBasis, StoreService};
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
    ShapesChange,
    Import,
    Rebuild,
    Ungated,
}

impl ShaclCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoShapes => "no-shapes",
            Self::ShapesChange => "shapes-change",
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

/// Which part of the writer's operation installed a publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationPhase {
    Commit,
    Preflight,
    Load,
    Settle,
    Rollback,
}

/// An operation's publications, in install order, held independently of the worker.
/// Reserve each entry before entering the engine's note. The note can run with the WAL
/// locked: it may only record, without allocating, locking, doing I/O or calling the engine.
#[derive(Debug, Default)]
pub struct Publications(parking_lot::Mutex<Vec<PublicationNote>>);

#[derive(Debug)]
struct PublicationNote {
    phase: PublicationPhase,
    receipt: Receipt,
    install: Arc<Install>,
}

#[derive(Debug, Default)]
struct Install {
    revision: AtomicU64,
    ready: AtomicBool,
}

impl Publications {
    fn read(
        notes: &[PublicationNote],
        phase: PublicationPhase,
    ) -> impl DoubleEndedIterator<Item = WriteEffect> {
        notes
            .iter()
            .filter(move |note| note.phase == phase && note.install.ready.load(Ordering::Acquire))
            .map(|note| WriteEffect::Published {
                revision: note.install.revision.load(Ordering::Relaxed),
                receipt: note.receipt,
            })
    }

    pub fn effect(&self, phase: PublicationPhase) -> WriteEffect {
        Self::read(&self.0.lock(), phase)
            .next_back()
            .unwrap_or_default()
    }

    pub fn effects(&self, phase: PublicationPhase) -> Vec<WriteEffect> {
        Self::read(&self.0.lock(), phase).collect()
    }

    pub(crate) fn prepare(
        &self,
        phase: PublicationPhase,
        receipt: Receipt,
    ) -> impl FnOnce(u64) + Send + Sync + use<> {
        let install = Arc::new(Install::default());
        self.0.lock().push(PublicationNote {
            phase,
            receipt,
            install: Arc::clone(&install),
        });
        move |revision| {
            install.revision.store(revision, Ordering::Relaxed);
            install.ready.store(true, Ordering::Release);
        }
    }

    pub fn during(&self, phase: PublicationPhase) -> PublicationTarget<'_> {
        Some((self, phase))
    }

    pub(crate) fn note(
        target: PublicationTarget<'_>,
        receipt: Receipt,
    ) -> Option<nrese_engine::CommitPublication<'static>> {
        target.map(|(record, phase)| Box::new(record.prepare(phase, receipt)) as _)
    }
}

/// The destination for one install, if the caller is answering a writer.
pub type PublicationTarget<'a> = Option<(&'a Publications, PublicationPhase)>;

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

    pub(super) fn ungated_receipt(&self) -> Receipt {
        self.make_receipt(ReceiptKind::Marked(ShaclCause::Ungated))
    }

    pub fn published_receipt(&self) -> Receipt {
        let snapshot = self.engine.snapshot();
        ReadBasis::of(&snapshot)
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
        stopped: impl FnOnce(StoreError) -> MutationError,
        view: &evidence::EvidenceView<'_, '_>,
        restricted: impl FnOnce(
            &evidence::EvidenceView<'_, '_>,
            &nrese_engine::Snapshot,
        ) -> evidence::Draft,
    ) -> Result<crate::Receipt, MutationError> {
        use crate::ReceiptKind;
        use crate::shacl::Introduced;
        if tx.pending() == (0, 0) && tx.inferred_pending() == (0, 0) {
            // The engine will acknowledge this without installing another basis.
            return Ok(self.make_receipt(ReceiptKind::NotAWrite));
        }
        let gate = self.config().shacl_gate;
        if gate == ShaclGate::Off {
            return Ok(self.make_receipt(ReceiptKind::Off));
        }
        let shapes_graph = &self.config().shapes_graph;
        let report = match crate::shacl::introduced(tx, shapes_graph, resources, ticket) {
            Ok(report) => report,
            Err(error @ StoreError::SparqlEvaluation(_)) => return Err(stopped(error)),
            Err(error) => {
                ticket.claim_error()?;
                return Err(self.shacl_compile_error(view, error, |error| match error {
                    StoreError::ShaclShapes(problems) => {
                        MutationError::ShaclShapesUnusable(problems)
                    }
                    error => MutationError::Gate(error.to_string()),
                }));
            }
        };
        let (kind, difference) = match report {
            Introduced::Checked(report, pending) => (ReceiptKind::Checked, Some((report, pending))),
            Introduced::Unchecked(cause, difference) => {
                let disposition = if difference.is_some() {
                    crate::ShaclCause::ShapesChange
                } else {
                    cause
                };
                if let Some(kind) = self.dispose(Route::Shacl(disposition)).refusal() {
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
        let receipt = Receipt(kind);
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

    pub(crate) fn shacl_compile_error(
        &self,
        view: &evidence::EvidenceView<'_, '_>,
        error: StoreError,
        visible: impl FnOnce(StoreError) -> MutationError,
    ) -> MutationError {
        if self.config().shacl_gate != ShaclGate::Off
            && matches!(error, StoreError::ShaclShapes(_))
            && !view.reads_graph(&self.config().shapes_graph)
        {
            view.hidden_shacl()
        } else {
            visible(view.shapes_error(&self.config().shapes_graph, error))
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
