use nrese_reasoner::RejectExplanation;
use thiserror::Error;

use super::attribution::RejectAttribution;
use super::command::MutationKind;
use crate::error::{StoreError, shacl_shapes_message};

/// Why a mutation was not committed, or, with [`StoreError::Installed`] as its source, what
/// failed after it was. Transport layers map these to protocol responses; they never need to
/// inspect error strings.
#[derive(Debug, Error)]
pub enum MutationError {
    /// The request itself is invalid or could not be applied (parse errors, bad graph IRIs,
    /// storage failures). `kind` tells the transport which entry point failed.
    #[error("{source}")]
    Store {
        kind: MutationKind,
        #[source]
        source: StoreError,
    },
    /// A validation gate rejected the resulting dataset state.
    #[error("{}", .0.detail)]
    Rejected(Box<MutationReject>),
    /// The SHACL gate couldn't compile the stored shapes, so it refused the write. The
    /// messages are projected for the committer's read access.
    #[error("{}", shacl_shapes_message(.0))]
    ShaclShapesUnusable(Vec<String>),
    /// The caller cancelled (for example on timeout) before the commit started.
    #[error("mutation was cancelled before commit")]
    Cancelled,
    /// A gate failed internally (not a validation outcome).
    #[error("validation gate failure: {0}")]
    Gate(String),
    #[error("the write slot is poisoned by an earlier panic")]
    Poisoned,
    /// The repository was reconfigured (other rules) while the write waited: it may be
    /// sent again.
    #[error("the repository was reconfigured while the write waited; send it again")]
    Retired,
    /// The requester's rights changed while the write waited: nothing was published.
    #[error("the requester's rights changed while the write waited; send it again")]
    RightsChanged,
}

// Every write's result carries this error. Clippy's `result_large_err` stops the gate at 128
// bytes, and a path is 8 bytes wider on Windows than on Linux: 96 holds on both, with room.
const _: () = assert!(std::mem::size_of::<MutationError>() <= 96);

/// Details of a gate rejection, shared by HTTP problem responses and operator diagnostics.
/// A committer that may read only some graphs is told only what its own view shows
/// (`super::evidence`, the one place that makes a rejection).
#[derive(Debug, Clone)]
pub struct MutationReject {
    /// What kind of reason the committer is shown: a restricted committer is shown its own
    /// view's first reason, whichever gate rejected (`super::evidence`).
    pub kind: RejectKind,
    pub detail: String,
    pub explanation: Option<RejectExplanation>,
    pub attribution: Option<RejectAttribution>,
    /// A user rule's explanation alongside the primary OWL rejection.
    pub rule_reject: Option<(RejectExplanation, Option<RejectAttribution>)>,
    /// The OWL 2 QL verdict of the refused candidate, for a whole-store reader.
    pub consistency: Option<crate::service::ConsistencyReport>,
    /// Results and validation failures when a SHACL reason is shown.
    pub shacl: Option<std::sync::Arc<crate::ShaclRefusal>>,
    pub(super) _projected: super::evidence::Projected,
}

/// The kind of reason a rejected committer is shown, for a transport to label it. It is the
/// kind of the reason shown, not of the gate that rejected: a restricted committer's own
/// graphs can be inconsistent where the SHACL gate rejected the whole data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectKind {
    /// The data shown is inconsistent (an OWL 2 RL consistency rule, or OWL 2 DL): the
    /// whole data for a reader of every graph, else the committer's own graphs.
    Inconsistent,
    /// A user rule's false head forbids the change.
    RulePolicy,
    /// No consistency decision is available under the active profile.
    Undecided(UndecidedCause),
    /// The data shown has SHACL results the gate rejects for, as above.
    ShapesViolated,
    /// The committer's graphs show no reason by themselves: the same for every gate.
    NotShown,
}

/// The cause of an undecided refusal that may be shown to the committer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndecidedCause {
    /// The OWL 2 RL rules found a clash whose interpretation under OWL 2 DL is unsettled.
    ReadsDifferently,
    /// The enforcing SHACL gate could not check this write.
    Shacl(crate::ShaclCause),
    /// The OWL 2 QL assessment could establish neither consistency nor a clash.
    OutsideQl,
    /// The certification of a surviving QL repair key changed.
    IndeterminateRepair,
}
