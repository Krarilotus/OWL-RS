use super::error::{RejectKind, UndecidedCause};
use crate::StoreService;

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

pub(crate) enum Route<'a> {
    DlCommit,
    QlCommit {
        base: Option<&'a crate::ql_consistency::QlAssessment>,
        candidate: &'a crate::ql_consistency::QlAssessment,
        rule_violation: bool,
    },
    /// The published OWL 2 QL verdict. For OWL 2 DL the record's hold decides quarantine.
    Published,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Disposition {
    Marked,
    Refused(UndecidedCause),
    Inconsistent,
    RulePolicy,
    Quarantined,
}

impl Disposition {
    pub(crate) fn refusal(self) -> Option<RejectKind> {
        match self {
            Self::Refused(cause) => Some(RejectKind::Undecided(cause)),
            Self::Inconsistent => Some(RejectKind::Inconsistent),
            Self::RulePolicy => Some(RejectKind::RulePolicy),
            _ => None,
        }
    }

    pub(crate) fn published_status(self) -> &'static str {
        match self {
            Self::Marked => "marked",
            Self::Quarantined => "quarantined",
            Self::Refused(_) | Self::Inconsistent | Self::RulePolicy => {
                unreachable!("a published verdict cannot refuse a commit")
            }
        }
    }
}

impl StoreService {
    pub(crate) fn dispose(&self, route: Route<'_>) -> Disposition {
        use crate::ql_consistency::Verdict;
        use Route::{DlCommit, Published, QlCommit};
        use UndecidedPolicy::{Mark, Refuse};
        match (route, self.config().gates_undecided) {
            (
                QlCommit {
                    base,
                    candidate,
                    rule_violation,
                },
                policy,
            ) => {
                if candidate.verdict == Verdict::Inconsistent {
                    let Some(base) = base else {
                        return Disposition::Inconsistent;
                    };
                    if !candidate.keys.is_subset(&base.keys) || rule_violation {
                        return Disposition::Inconsistent;
                    }
                    let certified = |assessment: &crate::ql_consistency::QlAssessment, key| {
                        assessment
                            .certificate
                            .as_ref()
                            .is_some_and(|proof| proof.keys.contains(key))
                    };
                    if candidate
                        .keys
                        .iter()
                        .any(|key| certified(base, key) != certified(candidate, key))
                    {
                        return Disposition::Refused(UndecidedCause::IndeterminateRepair);
                    }
                    return Disposition::Quarantined;
                }
                if rule_violation {
                    return Disposition::RulePolicy;
                }
                if candidate.verdict == Verdict::Undecided && policy == Refuse {
                    return Disposition::Refused(UndecidedCause::OutsideQl);
                }
                Disposition::Marked
            }
            (Published, Mark) => Disposition::Marked,
            (DlCommit, _) => Disposition::Refused(UndecidedCause::ReadsDifferently),
            (Published, Refuse) => Disposition::Quarantined,
        }
    }
}
