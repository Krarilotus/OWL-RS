use nrese_sparql::{Completeness, Rows};

use super::{PreparedQuery, StoreService, context_outside_dl, dl_context, status_for_its_reader};
use crate::ConsistencyStatus;
use crate::dl::{
    Verdict,
    query::{DL_CLASH, Revision},
};
use crate::entailment::Entailment;

const QUARANTINE: &str = "the store is in quarantine (the consistency rules found violations and \
                          have not found the data clean since), and as inconsistent data entail \
                          every answer, no read is certified complete until it leaves";
const CLASH: &str = "the data is inconsistent, so it entails every answer";
const RULES_HOLD: &str =
    "the store is in quarantine after the materialisation rules found consistency violations";
const RULES_CLASH: &str = "the materialisation rules found a consistency clash";
const QL_CLASH: &str = "the asserted data are inconsistent under OWL 2 QL";
const QL_SCOPE_HOLD: &str = "the store is in quarantine, so no read is certified complete";
const QL_UNDECIDED: &str = "consistency under OWL 2 QL is undecided (";
const QL_PREMISE_UNDECIDED: &str = "the OWL 2 QL premise is undecided (";

/// The store's assessment of an answer, composed once from the publication and its route.
/// A route supplies evidence ([`Completeness`]); only `StoreService::assess` issues a claim, but for
/// a read of data nothing was ever reasoned over.
///
/// ```compile_fail
/// use nrese_sparql::Completeness;
/// use nrese_store::Claim;
/// fn issue_without_assessment(evidence: Completeness) -> Claim {
///     evidence.into()
/// }
/// ```
///
/// ```compile_fail
/// use nrese_store::Claim;
/// fn raise(mut claim: Claim) {
///     claim.complete = true;
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    status: Completeness,
    reported: bool,
    consistency: ConsistencyStatus,
    ground: Option<&'static str>,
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
    /// The claim of a read without the QL rewriting of data nothing was ever reasoned over, as its
    /// check says: none, unreported. The one claim [`StoreService::assess`] doesn't make.
    pub(crate) fn unreasoned(_checked: Unreasoned) -> Self {
        Self {
            reported: false,
            status: Completeness::default().stated(Rows::Asserted),
            consistency: ConsistencyStatus::Unknown,
            ground: None,
            ql: None,
            dl_verdict: None,
            entailment: None,
            entailment_certificates: Vec::new(),
            dl_answer: None,
        }
    }

    fn lower(&mut self, source: &'static str, reason: &str) {
        self.status.doubt();
        self.note(source, reason);
    }

    fn note(&mut self, source: &'static str, reason: &str) {
        self.reported = true;
        // Keep the primary reason for an undecided answer, with room for the
        // mandatory reason in the header. A rules hold ranks ahead of QL omissions.
        let after_primary = reason != QUARANTINE
            || !self
                .status
                .reasons
                .iter()
                .any(|reason| reason.text.starts_with(QL_UNDECIDED));
        let at = usize::from(after_primary && !self.status.reasons.is_empty());
        let reason = match self
            .status
            .reasons
            .iter()
            .position(|r| r.source == source && r.text == reason)
        {
            Some(current) if current <= at => return,
            Some(current) => self.status.reasons.remove(current),
            None => nrese_sparql::completeness::Reason {
                source,
                text: reason.to_owned(),
            },
        };
        self.status.reasons.insert(at, reason);
    }

    /// The mandatory consistency reason this reader is allowed to see.
    pub fn consistency_reason(&self) -> Option<&str> {
        self.status
            .reasons
            .iter()
            .find(|r| {
                matches!(
                    r.text.as_str(),
                    QUARANTINE
                        | CLASH
                        | RULES_HOLD
                        | RULES_CLASH
                        | DL_CLASH
                        | QL_CLASH
                        | QL_SCOPE_HOLD
                        | QL_NOT_ASSESSED
                ) || (r.source == "consistency"
                    && (r.text.starts_with(QL_UNDECIDED)
                        || r.text.starts_with(QL_PREMISE_UNDECIDED)))
            })
            .map(|r| r.text.as_str())
    }

    /// The consistency assessment of the publication.
    pub fn consistency(&self) -> ConsistencyStatus {
        self.consistency
    }

    /// What [`Self::consistency`]'s `Consistent` rests on, where this is a publication's. `proven`: a
    /// check of this version found that its data can all be true together (OWL 2 DL's, or OWL 2 QL's
    /// own). `rules`: the rules in use found no contradiction, also where they alone decide the
    /// ontology under OWL 2 DL.
    pub fn ground(&self) -> Option<&'static str> {
        self.ground
    }

    /// The OWL 2 QL assessment of this publication, where it applies.
    pub fn ql_report(&self) -> Option<&super::ConsistencyReport> {
        self.ql.as_ref()
    }

    pub(crate) fn consistency_report(&self) -> super::ConsistencyReport {
        let report = super::ConsistencyReport::of(self.consistency, Vec::new());
        super::ConsistencyReport {
            ground: self.ground,
            ..self.ql.clone().unwrap_or(report)
        }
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

/// That nothing was ever reasoned over what a read reads: made by the check alone.
pub(crate) struct Unreasoned(());

impl Unreasoned {
    pub(crate) fn check(at: Revision<'_>) -> Option<Self> {
        use super::PublicationBasis;
        let (snapshot, basis) = (at.snapshot(), at.base());
        let bare = |of| PublicationBasis::of(of).is_some_and(|b| b.bare_unreasoned);
        (bare(basis)
            && snapshot.shared_state().is_some()
            && snapshot.len_in(crate::ReadModel::Inferred) == 0
            && (snapshot.same_version(basis) || bare(snapshot)))
        .then_some(Self(()))
    }
}

pub(crate) enum Evidence<'a> {
    /// A read by support before it runs: its status is its view's.
    Unviewed,
    Query {
        prepared: &'a PreparedQuery,
        /// The QL rewriting's certified report, where it answered.
        rewriting: Option<&'a nrese_sparql::ql::QlReport>,
        cache: Option<&'a mut Vec<u8>>,
    },
    DlQuery {
        prepared: &'a PreparedQuery,
        route: Completeness,
        verdict: Option<Verdict>,
        cache: Option<(crate::DlAnswers, &'a mut Vec<u8>)>,
    },
    /// Justifications of a statement, found by the rules or the engines.
    Justified {
        regime: nrese_sparql::Regime,
        mode: crate::reasoning::JustificationMode,
        /// Whether a limit cut the search.
        cut: bool,
        /// Why OWL 2 DL may have others, if it may ([`crate::dl::explain::limit_claim`]).
        beyond: Option<String>,
        /// What the engines' proof leaves open.
        open: Vec<String>,
    },
    /// No answer on a statement: which `source` can't give one, and why.
    Unexplained {
        regime: nrese_sparql::Regime,
        source: &'static str,
        why: String,
    },
    Classification {
        incomplete: &'a [String],
        verdict: Verdict,
        outside: Option<nrese_sparql::Outside>,
        joined_kinds: Option<String>,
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

const QL_NOT_ASSESSED: &str = "consistency-not-assessed";
const UNSTATED: &str = "nothing states why every answer is there";
const PRINTED: &str = "the store holds named graphs: what follows from their statements may be \
                       missing from the printed query's answers";

impl StoreService {
    pub(crate) fn assess(&self, at: Revision<'_>, evidence: Evidence<'_>) -> Claim {
        let snapshot = at.snapshot();
        let basis = at.base();
        let ql = super::Certificate::of(basis)
            .and_then(|_| super::PublicationBasis::ql_at(basis).map(AsRef::as_ref));
        let publication = matches!(&evidence, Evidence::Publication(_));
        let ql_report = publication
            .then(|| ql.map(|ql| ql.report().clone()))
            .flatten();
        let printing = match &evidence {
            Evidence::Printed { query, .. } => Some(*query),
            _ => None,
        };
        let dl_query = matches!(&evidence, Evidence::DlQuery { .. });
        let query = match &evidence {
            Evidence::Query { prepared, .. } | Evidence::DlQuery { prepared, .. } => {
                Some(prepared.reads())
            }
            _ => None,
        };
        let restricted = match &evidence {
            Evidence::Query { prepared, .. } | Evidence::DlQuery { prepared, .. } => {
                prepared.access().is_some()
            }
            _ => false,
        };
        let ql_not_assessed = !restricted
            && !dl_query
            && !self.config.replica
            && super::Certificate::of(basis).is_some_and(|record| {
                !record.dl && record.uses_owl2_ql() && !self.assesses_ql(&record.state.ruleset)
            });
        let mut entailment = None;
        let mut entailment_certificates = Vec::new();
        let mut dl_answer = None;
        // What an ontology that isn't loaded may add, where the regime reads imports.
        let import = |regime| crate::dl::query::import_beside(snapshot, regime);
        let mut header_cache = None;
        let (mut status, consistency, dl_verdict) = match evidence {
            Evidence::Unviewed => (
                Some(Completeness::not_certified()),
                ConsistencyStatus::Unknown,
                None,
            ),
            Evidence::Query {
                prepared,
                rewriting,
                cache,
            } => {
                let rewritten = rewriting.is_some();
                let route = || match rewriting {
                    Some(report) => Some(report.completeness.clone()),
                    None => self.status_without_dl_at(prepared, at),
                };
                let mut status = self.compose_query_status(prepared, at, route, rewritten);
                if !restricted && let (Some(ql), Some(status)) = (ql, status.as_mut()) {
                    ql.mark(basis, status, prepared.reads());
                }
                if let Some(cache) = cache {
                    *cache = context_outside_dl(status.as_ref(), rewritten);
                    header_cache = Some(cache);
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
                verdict,
                cache,
            } => {
                let status = self
                    .compose_query_status(prepared, at, || Some(route), false)
                    .unwrap_or_else(Completeness::not_certified);
                if let Some((mode, cache)) = cache {
                    *cache = dl_context(mode, &status);
                    header_cache = Some(cache);
                }
                let told = status_for_its_reader(
                    prepared,
                    Some(status),
                    false,
                    self.config.equality_compact,
                );
                let verdict = verdict.filter(|_| prepared.access().is_none());
                (told, ConsistencyStatus::Unknown, verdict)
            }
            Evidence::Justified {
                regime,
                mode,
                cut,
                beyond,
                open,
            } => {
                use crate::dl::explain::{limit_claim, others_missing, unknown_consistency};
                let mut status = Completeness::under(regime);
                let of_all = mode != crate::reasoning::JustificationMode::One;
                // Under OWL 2 DL first: of data nobody knows to be consistent anything may follow.
                if of_all
                    && beyond.is_some()
                    && let Some(why) = unknown_consistency(snapshot)
                {
                    others_missing(&mut status, mode, "dl", why);
                }
                for why in open {
                    status.incomplete("dl", why);
                }
                status.state(Rows::Finished);
                limit_claim(&mut status, mode, cut, beyond);
                // The one asked for was found; what is said of every one may lack the import's.
                if of_all && let Some((source, why)) = import(status.regime) {
                    others_missing(&mut status, mode, source, why);
                }
                (Some(status), ConsistencyStatus::Unknown, None)
            }
            Evidence::Unexplained {
                regime,
                source,
                why,
            } => {
                let mut status = Completeness::under(regime);
                status.incomplete(source, why);
                (Some(status), ConsistencyStatus::Unknown, None)
            }
            Evidence::Classification {
                incomplete,
                verdict,
                outside,
                joined_kinds,
            } => {
                let mut status = Completeness::under(nrese_sparql::Regime::Owl2Dl);
                status.state(Rows::Finished);
                for why in incomplete {
                    status.incomplete("dl", why.clone());
                }
                if let Some(why) = joined_kinds {
                    status.unsound("dl", why);
                }
                status.outside = outside;
                (Some(status), ConsistencyStatus::Unknown, Some(verdict))
            }
            Evidence::Printed { query, mut status } => {
                status.regime = Some(
                    super::Certificate::of(basis)
                        .filter(|record| record.uses_owl2_ql())
                        .map_or(nrese_sparql::Regime::Owl2Rl, |_| {
                            nrese_sparql::Regime::Owl2Ql
                        }),
                );
                let reads = crate::dl::query::Reads::default();
                if snapshot.named_graphs().next().is_some() {
                    status.incomplete("ql", PRINTED.to_owned());
                }
                crate::dl::query::certify_report(
                    Some(&mut status),
                    (query, &reads),
                    Some((basis, snapshot)),
                    false,
                    self,
                    None,
                );
                if let Some(ql) = ql {
                    ql.mark(basis, &mut status, (query, &reads));
                }
                (
                    Some(status),
                    ql.map_or(ConsistencyStatus::Unknown, |ql| ql.status()),
                    None,
                )
            }
            // OWL 2 DL's known clash, with the violations the rules found in this version.
            Evidence::Publication(verdict) if self.dl_holds(verdict.as_ref()) => {
                let rules = super::Certificate::assessment(snapshot, self.config.replica).rules;
                let violations = match rules {
                    ConsistencyStatus::Inconsistent { violations }
                    | ConsistencyStatus::Undecided { violations, .. } => violations,
                    _ => 0,
                };
                (
                    None,
                    ConsistencyStatus::Inconsistent { violations },
                    verdict,
                )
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
                let mut status = Completeness::under(regime).stated(Rows::Finished);
                entailment = match evidence {
                    _ if let Some(ql) = ql
                        && matches!(
                            ql.decision,
                            crate::ql_consistency::Decision::Inconsistent(_)
                        ) =>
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
                        && matches!(ql.decision, crate::ql_consistency::Decision::Undecided(_)) =>
                    {
                        status.incomplete(
                            "consistency",
                            format!("{QL_PREMISE_UNDECIDED}{})", ql.report().causes.join(", ")),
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
                status.state(Rows::Finished);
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
        // "Doesn't follow" is of the data with all they import.
        if entailment == Some(Entailment::NotEntailed)
            && let Some(status) = &mut status
            && let Some((source, why)) = import(status.regime)
        {
            entailment = None;
            dl_answer = dl_answer.map(|_| crate::dl::entailment::Entailed::Unknown(why.clone()));
            status.incomplete(source, why);
        }
        // A route that neither states why every row is there nor says what speaks against it: the
        // one place where such an answer loses the word. A route forgot; the tests stop here.
        if let Some(status) = &mut status
            && status.undoubted()
            && !status.complete
        {
            debug_assert!(status.complete, "{UNSTATED}: {status:?}");
            status.incomplete("status", UNSTATED.to_owned());
            if let Some(query) = query {
                crate::dl::query::negation_rule(status, query, "status");
            }
        }
        // Every field by name: one added later has to be decided here.
        let mut claim = Claim {
            reported: status.is_some(),
            status: status.unwrap_or_else(|| Completeness::default().stated(Rows::Asserted)),
            consistency,
            ground: None,
            ql: ql_report,
            dl_verdict,
            entailment,
            entailment_certificates,
            dl_answer,
        };
        let base = super::Certificate::assessment(at.base(), self.config.replica);
        let clash = matches!(base.rules, ConsistencyStatus::Inconsistent { .. });
        if clash && ql.is_none() {
            claim.consistency = base.rules;
        }
        let dl_clash = matches!(claim.dl_verdict, Some(Verdict::Inconsistent));
        let lowers = claim.reported && (query.is_some() || printing.is_some());
        let skipped = lowers && ql_not_assessed && claim.regime.is_some();
        if skipped {
            claim.consistency = claim.consistency.without_ql_assessment(base.held);
        }
        let ql_reason = ql.and_then(|ql| match ql.decision {
            crate::ql_consistency::Decision::Inconsistent(_) => {
                Some(if restricted { QL_SCOPE_HOLD } else { QL_CLASH }.to_owned())
            }
            crate::ql_consistency::Decision::Undecided(_) if !restricted && !base.held => claim
                .consistency_reason()
                .filter(|reason| {
                    reason.starts_with(QL_UNDECIDED) || reason.starts_with(QL_PREMISE_UNDECIDED)
                })
                .map(str::to_owned),
            _ => None,
        });
        let consistency_reason = if query.is_some() && !claim.reported {
            None
        } else if ql_reason.is_some() {
            ql_reason.as_deref()
        } else if dl_clash && (dl_query || !lowers) {
            Some(DL_CLASH)
        } else if base.held {
            Some(if !lowers || (dl_query && clash) {
                RULES_HOLD
            } else {
                QUARANTINE
            })
        } else if clash && (dl_query || !lowers) {
            Some(RULES_CLASH)
        } else if clash || dl_clash {
            Some(CLASH)
        } else if skipped {
            Some(QL_NOT_ASSESSED)
        } else {
            None
        };
        if let Some(reason) = consistency_reason {
            let source = if reason == DL_CLASH && dl_query {
                "dl"
            } else {
                "consistency"
            };
            // A clash can leave query rows missing. It can also be the complete
            // answer of a service that decides whether the ontology has a model.
            if lowers {
                let newly_incomplete = claim.undoubted();
                if reason == QL_CLASH {
                    claim.note(source, QL_SCOPE_HOLD);
                }
                claim.lower(source, reason);
                if newly_incomplete || matches!(reason, QL_SCOPE_HOLD | QL_NOT_ASSESSED) {
                    let reads = crate::dl::query::Reads::default();
                    if let Some(query) = query.or(printing.map(|query| (query, &reads))) {
                        crate::dl::query::negation_rule(&mut claim.status, query, "consistency");
                    }
                }
            } else {
                claim.note(source, reason);
            }
        }
        if publication && claim.consistency == ConsistencyStatus::Consistent {
            // On an ontology in OWL 2 RL the rules decide, past a value they don't judge too.
            let by_rules = |status: crate::dl::DlStatus| status.consistency.engine == "rules";
            let proven = ql.is_some()
                || claim.dl_verdict == Some(Verdict::Consistent)
                    && !self.known_dl(snapshot).is_some_and(by_rules);
            claim.ground = Some(if proven { "proven" } else { "rules" });
        }
        if let Some(cache) = header_cache {
            cache.push(match consistency_reason {
                Some(QUARANTINE) => 2,
                Some(RULES_HOLD) => 3,
                Some(RULES_CLASH) => 4,
                Some(DL_CLASH) => 5,
                Some(QL_CLASH) => 6,
                Some(QL_SCOPE_HOLD) => 7,
                Some(reason) if reason.starts_with(QL_UNDECIDED) => 8,
                Some(QL_NOT_ASSESSED) => 9,
                Some(_) => 1,
                None => 0,
            });
        }
        claim
    }
}
