//! The mutation pipeline: the one place that decides whether and how a write is committed.
//!
//! Transport layers build a [`MutationCommand`], create a [`MutationTicket`] (to be able to
//! cancel), call [`MutationPipeline::apply`] and map [`MutationError`] to their protocol.
//! A front-end other than SPARQL and the RDF protocols writes through
//! [`MutationCommand::Delta`] with a [`DeltaPlanner`] of its own. Every public write goes
//! through the pipeline; the store's own writes outside it are crate-private (its system
//! graphs, scratch stores) or explicit bulk and replica operations. See
//! `docs/ARCHITECTURE.md` section 2.2.

mod attribution;
pub(crate) mod command;
pub(crate) mod disposition;
#[cfg(test)]
mod dl_gate_memory_tests;
mod early;
mod error;
pub(crate) mod evidence;
mod pipeline;
mod prepare;
mod record;
mod ticket;
#[cfg(any(test, feature = "fault-points"))]
#[path = "prepare_hooks.rs"]
pub mod write_program_hooks;

pub use attribution::{RejectAttribution, RejectAttributionCandidate};
pub use command::{
    DeltaPlanner, MutationCommand, MutationCommitReport, MutationKind, UpdateContext,
};
pub use disposition::UndecidedPolicy;
pub use error::{MutationError, MutationReject, RejectKind, UndecidedCause};
#[cfg(any(test, feature = "fault-points"))]
pub use pipeline::DeltaReasoningHold;
pub use pipeline::MutationPipeline;
pub use record::ReasoningRunRecord;
pub use ticket::{MutationState, MutationTicket};
