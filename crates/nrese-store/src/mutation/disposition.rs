use super::error::{RejectKind, UndecidedCause};
use crate::{ShaclCause, ShaclGate, StoreService, WhyUndecided};

/// What the consistency gate does when the active profile cannot decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndecidedPolicy {
    Mark,
    Refuse,
}

impl UndecidedPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mark => "mark",
            Self::Refuse => "refuse",
        }
    }
}

pub(crate) enum Route {
    Commit(WhyUndecided),
    Shacl(ShaclCause),
    /// The published OWL 2 QL verdict. For OWL 2 DL the record's hold decides quarantine.
    Published,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Disposition {
    Marked,
    Refused(UndecidedCause),
    Quarantined,
}

impl crate::StoreConfig {
    fn refuses_unchecked_shacl(&self) -> bool {
        matches!(self.shacl_gate, ShaclGate::Enforce(_))
            && self.gates_undecided == UndecidedPolicy::Refuse
    }

    /// Loads are unchecked. Check before opening inputs, including an ontology preload.
    pub fn check_bulk_load(&self) -> crate::StoreResult<()> {
        if self.refuses_unchecked_shacl() {
            Err(crate::StoreError::ShaclImportRefused)
        } else {
            Ok(())
        }
    }
}

impl Disposition {
    pub(crate) fn refusal(self) -> Option<RejectKind> {
        match self {
            Self::Refused(cause) => Some(RejectKind::Undecided(cause)),
            _ => None,
        }
    }

    pub(crate) fn published_status(self) -> &'static str {
        match self {
            Self::Marked => "marked",
            Self::Quarantined => "quarantined",
            Self::Refused(_) => unreachable!("a published verdict cannot refuse a commit"),
        }
    }
}

impl StoreService {
    pub(crate) fn dispose(&self, route: Route) -> Disposition {
        use Route::{Commit, Published, Shacl};
        use UndecidedPolicy::{Mark, Refuse};
        use WhyUndecided::NoQlDecider;

        match (route, self.config().gates_undecided) {
            (Commit(NoQlDecider) | Published, Mark) => Disposition::Marked,
            (Commit(NoQlDecider), Refuse) => Disposition::Refused(UndecidedCause::NoDecider),
            (Commit(_), _) => Disposition::Refused(UndecidedCause::ReadsDifferently),
            (Shacl(cause @ ShaclCause::NoShapes), _) if self.config().refuses_unchecked_shacl() => {
                Disposition::Refused(UndecidedCause::Shacl(cause))
            }
            (Shacl(_), _) => Disposition::Marked,
            (Published, Refuse) => Disposition::Quarantined,
        }
    }
}
