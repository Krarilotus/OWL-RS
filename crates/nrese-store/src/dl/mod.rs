//! The `owl2-dl` mode (docs/design/owl2-dl.md §8): OWL 2 DL reasoning through the store's
//! normal interfaces, every answer saying how complete it is.
//!
//! - [`config`]: the mode's settings.
//! - `source`: the ontology of the asserted statements, read for the engines.
//! - [`consistency`]: consistency by the engine the ontology allows; `gate`: the check
//!   on commit.
//! - `classification`: classification and realisation, kept per revision.
//! - [`entailment`]: axiom entailment, reduced to consistency; [`explain`]: why
//!   something holds, as a minimal set of the ontology's axioms.
//! - `lower`: L's memberships beyond the RL closure, from the TBox's taxonomy.
//! - [`upper`]: the upper bound U1 in a stack of its own; `bounds`: U1 per revision,
//!   maintained per commit, and the read view queries take.
//! - `query`: the query path: closed predicates, the bounds, the exact services, the
//!   status of every answer.
//!
//! The mode is the reasoner's (`ReasoningMode::Owl2Dl`): its OWL 2 RL closure is the
//! inferred stack, the lower bound L. What the store adds is switched on by the mutation
//! pipeline that runs the mode ([`crate::StoreService::use_dl`]).

pub(crate) mod bounds;
pub(crate) mod classification;
pub mod config;
pub mod consistency;
pub mod entailment;
pub mod explain;
pub(crate) mod gate;
pub(crate) mod lower;
pub(crate) mod query;
pub(crate) mod source;
pub mod upper;

#[cfg(test)]
mod literal_kind_tests;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::WhyUndecided;

pub use bounds::BoundsReport;
pub use config::{DlAnswers, DlConfig, DlConsistency, OutsideProfile};
pub use consistency::{Checked, Verdict};

/// What decided a DL answer's status, beside the shared status
/// ([`nrese_sparql::Completeness`]): the paths that decided (`closed-predicates`,
/// `skolem-only-gap`, `bounds-equal`, `exact-ground-entailment`,
/// `exact-internalisable-cq`; `capped-gap` where the gap had no room for the model's labels),
/// and the candidates of the gap the exact services proved and refuted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DlDetail {
    pub paths: Vec<&'static str>,
    pub proved: u64,
    pub refuted: u64,
    /// Of `refuted`, those one model of the premise refuted by its labels, with no test.
    pub refuted_by_labels: u64,
    /// The first candidates neither proved nor refuted, as `?x=<…> ?y=<…>` (`ASK` for a
    /// boolean query), at most [`UNRESOLVED_SHOWN`].
    pub unresolved: Vec<String>,
}

/// The unresolved candidates a status names; the bounds count them all.
pub const UNRESOLVED_SHOWN: usize = 20;

/// The DL status of a revision: whether its data is consistent under OWL 2 DL, by which
/// engine, and what the reader left out of it (`query::left_out`; `None`: not read). Both
/// reasons name terms where its commit wrote them, for readers of every graph only; where a
/// read did, they name none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DlStatus {
    pub revision: u64,
    pub consistency: Checked,
    pub left_out: Option<Option<String>>,
}

/// The store's DL state: whether the mode is on, and the latest revision's status.
#[derive(Debug, Default)]
pub struct Dl {
    active: AtomicBool,
    /// The reasoner runs user rules besides OWL 2 RL: their conclusions from OWL 2 DL's
    /// entailments aren't computed, so no answer is claimed complete.
    user_rules: AtomicBool,
    /// A read replica: the DL engines intern no term here ([`source::resolve`]). Set at the
    /// store's open, from [`crate::StoreConfig::replica`].
    replica: AtomicBool,
    status: Mutex<Option<DlStatus>>,
    pub(crate) classification: classification::Cache,
    pub(crate) bounds: bounds::Bounds,
    pub(crate) query_ontology: query::OntologyCache,
}

impl Dl {
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) fn set_active(&self, active: bool, user_rules: bool) {
        self.active.store(active, Ordering::Release);
        self.user_rules
            .store(active && user_rules, Ordering::Release);
    }

    /// Whether the mode is on, and whether user rules run with it.
    pub(crate) fn mode(&self) -> (bool, bool) {
        (self.active(), self.user_rules())
    }

    /// The mode `program`'s closure is read under: the one it names, else the store's now, with
    /// the user rules it brings.
    pub(crate) fn mode_of(&self, program: &nrese_reasoner::RuleProgram) -> (bool, bool) {
        let (now, rules) = self.mode();
        let dl = program.dl.unwrap_or(now);
        let rules = program.dl.is_none() && rules;
        (dl, rules || dl && program.user().is_some())
    }

    pub(crate) fn set_replica(&self) {
        self.replica.store(true, Ordering::Release);
    }

    /// Whether the store is a read replica ([`crate::StoreConfig::replica`]).
    pub fn replica(&self) -> bool {
        self.replica.load(Ordering::Acquire)
    }

    /// Whether user rules run with the mode (`Dl::set_active`).
    pub fn user_rules(&self) -> bool {
        self.user_rules.load(Ordering::Acquire)
    }

    /// The status recorded last (by a commit, or a check on request); for the current
    /// revision only if its `revision` is the store's.
    pub fn status(&self) -> Option<DlStatus> {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Records the current version's `status`. A clash, which takes a primary out of service, is
    /// told in the log, unless the status recorded last was one.
    pub(crate) fn record(&self, status: DlStatus) {
        let clash = |s: &DlStatus| s.consistency.verdict == Verdict::Inconsistent;
        let (found, revision) = (clash(&status), status.revision);
        let before = (self.status.lock().unwrap_or_else(|p| p.into_inner())).replace(status);
        if found && !before.as_ref().is_some_and(clash) {
            tracing::error!(revision, "{}", query::DL_CLASH);
        }
    }

    /// Why `owl2-dl` wouldn't decide the OWL 2 RL rules' violations in `snapshot`, where it
    /// wouldn't: one read of its asserted ontology, charged to the bounds' budget. A read
    /// refused there leaves it undecided too, and says so.
    pub(crate) fn undecided(
        &self,
        snapshot: &nrese_engine::Snapshot,
        treatments: &nrese_owl::Treatments,
        stop: &dyn Fn() -> bool,
    ) -> Option<WhyUndecided> {
        #[cfg(test)]
        crate::witness::add(crate::witness::Site::ClashRead, 1);
        why(source::fold_snapshot(snapshot, treatments, None, stop).map(|read| read.ontology))
    }

    /// [`Self::undecided`] for the data a commit `tx` leaves (`lists_left_out`: whether its
    /// closure leaves out a list axiom). Where `tx` keeps its base's RL route, no read: the
    /// kinds the route was decided on prove the rules read the data as OWL 2 DL does. The
    /// route's probes and the read ask `stop`.
    pub(crate) fn undecided_after(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        lists_left_out: bool,
        treatments: &nrese_owl::Treatments,
        stop: &dyn Fn() -> bool,
    ) -> Option<WhyUndecided> {
        if self.bounds.keeps_route(tx, lists_left_out, stop) {
            return None;
        }
        why(source::fold_pending(tx, treatments, None, stop).map(|read| read.ontology))
    }
}

/// Why the rules' clash in the data `read` is no verdict of OWL 2 DL's: they read it otherwise
/// ([`nrese_owl::profile::rules_read_differently`]), or the reader left out a part whose
/// statements they still read ([`nrese_owl::Diagnostic::leaves_out`]), from which their clash
/// may come.
fn why<E>(read: Result<nrese_owl::Folded, E>) -> Option<WhyUndecided> {
    match read {
        Ok(o) => (nrese_owl::profile::rules_read_differently(&o)
            || o.diagnostics.iter().any(nrese_owl::Diagnostic::leaves_out))
        .then_some(WhyUndecided::ReadsDifferently),
        Err(_) => Some(WhyUndecided::Unchecked),
    }
}
