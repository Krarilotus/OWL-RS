use nrese_sparql::Completeness;

use super::{PreparedQuery, StoreService, context_outside_dl, dl_context, status_for_its_reader};
use crate::ConsistencyStatus;
use crate::dl::{Verdict, query::Revision};
use crate::entailment::Entailment;

/// The store's assessment of an answer, composed once from the publication and its route.
/// A route supplies evidence ([`Completeness`]); only `StoreService::assess` issues a claim.
///
/// ```compile_fail
/// use nrese_sparql::Completeness;
/// use nrese_store::Claim;
/// fn issue_without_assessment(evidence: Completeness) -> Claim {
///     evidence.into()
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    status: Completeness,
    reported: bool,
    consistency: ConsistencyStatus,
    ql: Option<super::ConsistencyReport>,
    dl_verdict: Option<Verdict>,
    entailment: Option<Entailment>,
    entailment_certificates: Vec<nrese_reasoner::RejectExplanation>,
    dl_answer: Option<crate::dl::entailment::Entailed>,
}

impl std::ops::Deref for Claim {
    type Target = Completeness;

    fn deref(&self) -> &Self::Target {
        &self.status
    }
}

impl Claim {
    /// The consistency assessment of the publication.
    pub fn consistency(&self) -> ConsistencyStatus {
        self.consistency
    }

    /// The OWL 2 QL assessment of this publication, where it applies.
    pub fn ql_report(&self) -> Option<&super::ConsistencyReport> {
        self.ql.as_ref()
    }

    pub(crate) fn consistency_report(&self) -> super::ConsistencyReport {
        self.ql
            .clone()
            .unwrap_or_else(|| super::ConsistencyReport::of(self.consistency, Vec::new()))
    }

    /// The Direct Semantics verdict, where the route has one.
    pub fn dl_verdict(&self) -> Option<&Verdict> {
        self.dl_verdict.as_ref()
    }

    pub(crate) fn into_report(self) -> Option<Self> {
        self.reported.then_some(self)
    }

    pub(crate) fn entailment(&self) -> crate::StoreResult<Entailment> {
        self.entailment
            .or_else(|| (!self.entailment_certificates.is_empty()).then_some(Entailment::Entailed))
            .ok_or_else(|| {
                let why = self
                    .status
                    .reasons
                    .first()
                    .map_or("entailment was not decided", |reason| reason.text.as_str());
                crate::StoreError::Undecided(why.to_owned())
            })
    }

    pub(crate) fn dl_answer(&self) -> Option<&crate::dl::entailment::Entailed> {
        self.dl_answer.as_ref()
    }
}

pub(crate) enum Evidence<'a> {
    Query {
        prepared: &'a PreparedQuery,
        route: Option<Completeness>,
        rewritten: bool,
        cache: Option<&'a mut Vec<u8>>,
    },
    DlQuery {
        prepared: &'a PreparedQuery,
        route: Completeness,
        cache: Option<(crate::DlAnswers, &'a mut Vec<u8>)>,
    },
    Service {
        status: Completeness,
        verdict: Option<Verdict>,
    },
    Classification {
        incomplete: &'a [String],
        verdict: Verdict,
        outside: Option<nrese_sparql::Outside>,
    },
    Printed {
        query: &'a nrese_sparql_syntax::Query,
        status: Completeness,
    },
    Publication(Option<Verdict>),
    RulesEntailment(RulesEntailment),
    DlEntailment {
        premise: Verdict,
        answer: &'a crate::dl::entailment::Entailed,
    },
}

pub(crate) enum RulesEntailment {
    Closure(bool),
    QlProved,
    QlRefuted(Vec<nrese_reasoner::RejectExplanation>),
    QlCountermodel,
    InconsistentPremise,
    Undecided(String),
}

impl StoreService {
    pub(crate) fn assess(&self, at: Revision<'_>, evidence: Evidence<'_>) -> Claim {
        let snapshot = at.snapshot();
        let basis = at.base();
        let ql = super::Certificate::of(basis)
            .and_then(|_| super::ReadBasis::of(basis).and_then(|basis| basis.ql.as_deref()));
        let ql_report = matches!(&evidence, Evidence::Publication(_))
            .then(|| ql.map(|ql| ql.report().clone()))
            .flatten();
        let mut entailment = None;
        let mut entailment_certificates = Vec::new();
        let mut dl_answer = None;
        let (status, consistency, dl_verdict) = match evidence {
            Evidence::Query {
                prepared,
                route,
                rewritten,
                cache,
            } => {
                let mut status = self.compose_query_status(prepared, at, route);
                if let (Some(ql), Some(status)) = (ql, status.as_mut()) {
                    if prepared.access().is_none() {
                        ql.mark(basis, status, prepared.reads());
                    } else if ql.verdict == crate::ql_consistency::Verdict::Inconsistent {
                        status.incomplete(
                            "consistency",
                            "the store is in quarantine, so no read is certified complete"
                                .to_owned(),
                        );
                        crate::dl::query::negation_rule(status, prepared.reads(), "consistency");
                    }
                }
                if let Some(cache) = cache {
                    *cache = context_outside_dl(status.as_ref(), rewritten);
                }
                let told = status_for_its_reader(
                    prepared,
                    status,
                    rewritten,
                    self.config.equality_compact,
                );
                let consistency = if prepared.access().is_none() {
                    ql.map_or(ConsistencyStatus::Unknown, |ql| ql.status())
                } else {
                    ConsistencyStatus::Unknown
                };
                (told, consistency, None)
            }
            Evidence::DlQuery {
                prepared,
                route,
                cache,
            } => {
                let status = self
                    .compose_query_status(prepared, at, Some(route))
                    .unwrap_or_else(Completeness::not_certified);
                if let Some((mode, cache)) = cache {
                    *cache = dl_context(mode, &status);
                }
                let told = status_for_its_reader(
                    prepared,
                    Some(status),
                    false,
                    self.config.equality_compact,
                );
                (told, ConsistencyStatus::Unknown, None)
            }
            Evidence::Service { status, verdict } => {
                (Some(status), ConsistencyStatus::Unknown, verdict)
            }
            Evidence::Classification {
                incomplete,
                verdict,
                outside,
            } => {
                let mut status = Completeness::under(nrese_sparql::Regime::Owl2Dl);
                for why in incomplete {
                    status.incomplete("dl", why.clone());
                }
                status.outside = outside;
                (Some(status), ConsistencyStatus::Unknown, Some(verdict))
            }
            Evidence::Printed { query, mut status } => {
                status.regime = Some(if ql.is_some() {
                    nrese_sparql::Regime::Owl2Ql
                } else {
                    nrese_sparql::Regime::Owl2Rl
                });
                let reads = crate::dl::query::Reads::default();
                crate::dl::query::certify_report(
                    Some(&mut status),
                    (query, &reads),
                    Some(snapshot),
                    self,
                );
                if let Some(ql) = ql {
                    ql.mark(basis, &mut status, (query, &reads));
                }
                (Some(status), ConsistencyStatus::Unknown, None)
            }
            Evidence::Publication(verdict) => (None, self.consistency_at(snapshot, None), verdict),
            Evidence::RulesEntailment(evidence) => {
                let consistency = ql.map_or_else(
                    || super::Certificate::assessment(snapshot, self.config.replica).rules,
                    |ql| ql.status(),
                );
                let regime = super::Certificate::record(snapshot)
                    .map_or(nrese_sparql::Regime::Rdfs, |record| {
                        nrese_sparql::Regime::of_ruleset(&record.state.ruleset)
                    });
                let mut status = Completeness::under(regime);
                entailment = match evidence {
                    _ if let Some(ql) = ql
                        && ql.verdict == crate::ql_consistency::Verdict::Inconsistent =>
                    {
                        entailment_certificates =
                            ql.explanation(&|id| basis.decode(id)).into_iter().collect();
                        Some(Entailment::InconsistentPremise)
                    }
                    RulesEntailment::QlProved => Some(Entailment::Entailed),
                    RulesEntailment::QlRefuted(certificates) => {
                        entailment_certificates = certificates;
                        None
                    }
                    _ if let Some(ql) = ql
                        && ql.verdict == crate::ql_consistency::Verdict::Undecided =>
                    {
                        status.incomplete(
                            "consistency",
                            format!(
                                "the OWL 2 QL premise is undecided ({})",
                                ql.report().causes.join(", ")
                            ),
                        );
                        None
                    }
                    RulesEntailment::Closure(true) => Some(Entailment::Entailed),
                    RulesEntailment::QlCountermodel => Some(Entailment::NotEntailed),
                    RulesEntailment::Closure(false) if ql.is_some() => {
                        status.incomplete(
                            "rules",
                            "the OWL 2 QL closure does not refute this entailment".to_owned(),
                        );
                        None
                    }
                    RulesEntailment::Closure(false) => Some(Entailment::NotEntailed),
                    RulesEntailment::InconsistentPremise => Some(Entailment::InconsistentPremise),
                    RulesEntailment::Undecided(why) => {
                        status.incomplete("rules", why);
                        None
                    }
                };
                (Some(status), consistency, None)
            }
            Evidence::DlEntailment { premise, answer } => {
                use crate::dl::entailment::Entailed;
                let mut status = Completeness::under(nrese_sparql::Regime::Owl2Dl);
                entailment = match (&premise, answer) {
                    (Verdict::Inconsistent, Entailed::Yes) => Some(Entailment::InconsistentPremise),
                    (_, Entailed::Yes) => Some(Entailment::Entailed),
                    (_, Entailed::No) => Some(Entailment::NotEntailed),
                    (_, Entailed::Unknown(why)) => {
                        status.incomplete("dl", format!("under OWL 2 DL: {why}"));
                        None
                    }
                };
                dl_answer = Some(answer.clone());
                (Some(status), ConsistencyStatus::Unknown, Some(premise))
            }
        };
        Claim {
            reported: status.is_some(),
            status: status.unwrap_or_default(),
            consistency,
            ql: ql_report,
            dl_verdict,
            entailment,
            entailment_certificates,
            dl_answer,
        }
    }
}
