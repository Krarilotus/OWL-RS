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
            (Shacl(cause @ (ShaclCause::NoShapes | ShaclCause::Import)), Refuse)
                if matches!(self.config().shacl_gate, ShaclGate::Enforce(_)) =>
            {
                Disposition::Refused(UndecidedCause::Shacl(cause))
            }
            (Shacl(_), _) => Disposition::Marked,
            (Published, Refuse) => Disposition::Quarantined,
        }
    }
}
