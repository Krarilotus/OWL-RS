//! What the inferred stack is exact for: the ruleset, the semantics it was computed with
//! and whether the data was consistent under it.
//!
//! [`StoreService::rematerialise`](crate::StoreService::rematerialise) records the state;
//! reasoner-v2 commits keep it (they maintain the inferred stack and reject new
//! violations); writes that bypass reasoning drop it. On-disk stores persist it as
//! `reasoning.state`, so a restart can skip rematerialisation, but only when both the
//! ruleset name **and** its semantic fingerprint match: an upgrade that changes what a
//! ruleset derives forces a rebuild.
//!
//! **Consistency.** Commit-path reasoning checks only the facts a commit adds, so it relies
//! on a consistent baseline. A rematerialisation that finds violations therefore puts the
//! store in *quarantine*: the data stays readable for diagnosis and consistent commits
//! (repairs) are accepted, but the store doesn't report itself ready, and every commit
//! revalidates until no violation is left.

use nrese_reasoner::RuleProgram;

/// What the fingerprint's line ends in where [`ReasoningState::literals_clear`].
const CLEAR: &str = " literals-clear";

/// The persisted reasoning state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningState {
    pub ruleset: String,
    /// [`RuleProgram::fingerprint`] of the semantics the stack was computed with.
    pub fingerprint: u64,
    /// Consistency violations in the materialised closure.
    pub violations: usize,
    /// Why `owl2-dl` doesn't decide the violations, where it doesn't: derived when the state
    /// is recorded or read at open (`dl::undecided`), never written.
    pub(crate) undecided: Option<WhyUndecided>,
    /// The inferred stack holds the closure over representatives of the `owl:sameAs`
    /// classes, which reads expand (`reasoner.equality = "compact"`).
    pub compact_equality: bool,
    /// The closure reads lists through `rdf:nil`'s equality class, as the replacement rules
    /// do (`nrese_reasoner::batch::Materialisation::nil_merged`): every state written since
    /// 27 Oct 2026 except a compact stack's, which keeps the old reading. A state without it
    /// is current only for data that doesn't equate `rdf:nil` with another term, so only a
    /// store whose data does rebuilds, once.
    pub nil_lists: bool,
    /// The rules have equated no literal with another term, from the rebuild that wrote this
    /// on: a commit that equates two takes it back before it is logged. The marker says so on the
    /// fingerprint's line, which a version that doesn't know it can't read: it rebuilds.
    pub literals_clear: bool,
}

/// Whether the stored data is consistent under the configured ruleset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsistencyStatus {
    /// No current reasoning state (reasoning off, or not yet materialised); or, under
    /// `owl2-dl`, no clash while the data hold an ill-typed literal, which OWL 2
    /// doesn't admit, or before they are checked for one (`StoreService::consistency`).
    Unknown,
    /// The OWL 2 QL consistency assessment was skipped.
    NotAssessed,
    Consistent,
    /// Known clashes in the assessed publication.
    Inconsistent {
        violations: usize,
    },
    /// Consistency could not be decided. The rules may have found violations.
    Undecided {
        violations: usize,
        why: WhyUndecided,
    },
}

impl ConsistencyStatus {
    /// With the full OWL 2 QL assessment skipped, keep any rules verdict of a
    /// clash and the status of a held publication.
    pub(crate) fn without_ql_assessment(self, held: bool) -> Self {
        match (self, held) {
            (Self::Consistent | Self::Unknown, false) => Self::NotAssessed,
            _ => self,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::NotAssessed => "not-assessed",
            Self::Consistent => "consistent",
            Self::Inconsistent { .. } => "inconsistent",
            Self::Undecided { .. } => "undecided",
        }
    }
}

/// Why the active profile does not decide consistency in this release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhyUndecided {
    /// The OWL 2 QL assessment could establish neither consistency nor a clash.
    OutsideQl,
    /// The ontology has annotation-property axioms or a punned name, or an empty
    /// intersection or union, or a list's cell used outside its list, or a structure no
    /// axiom uses or a name used as two kinds that the rules read otherwise
    /// (`nrese_owl::profile::rules_read_differently`), or a part the reader left out whose
    /// statements the rules still read (`nrese_owl::Diagnostic::leaves_out`).
    ReadsDifferently,
    /// The check whether it has didn't finish within its budget.
    Unchecked,
}

impl WhyUndecided {
    /// What is known, and the ways out: the one text for each place that says it.
    pub fn text(self, violations: usize) -> String {
        let why = match self {
            Self::OutsideQl => {
                return "the assertions do not establish a consistency verdict under owl2-ql"
                    .to_owned();
            }
            Self::ReadsDifferently => {
                "the ontology has annotation-property axioms or a punned name, or an empty \
                 intersection or union, or a list's cell used outside its list, or a \
                 structure no axiom uses, or a name used as two kinds, or a part not read as \
                 OWL 2 DL whose statements the rules still read, which OWL 2 DL reads \
                 differently"
            }
            Self::Unchecked => {
                "the check whether OWL 2 DL reads this ontology differently did not finish \
                 within its budget"
            }
        };
        format!(
            "the OWL 2 RL rules find {violations} clash(es), and {why}; this release doesn't \
             decide whether the data is consistent under OWL 2 DL. Remove the statements \
             behind the clash, remove the annotation property's domain, range or \
             super-property, give the individual its own IRI, remove the unused structure, \
             or declare each name as one kind"
        )
    }
}

/// The fingerprint of `program` as the store runs it: leaving out unnamed classes'
/// memberships is another closure. Bump its fingerprint when membership maintenance
/// changes so older closures that hide unnamed classes rebuild once.
pub(crate) fn fingerprint(
    program: &RuleProgram,
    hide_unnamed_classes: bool,
    compact_equality: bool,
) -> u64 {
    const HIDDEN_UNNAMED_CLASSES: u64 = 0x5717_c1a5_5e5f_0009;
    // Another form of the stack, not another closure; still not interchangeable.
    const COMPACT_EQUALITY: u64 = 0x0e9a_11c0_3a5c_0b02;
    program.fingerprint()
        ^ if hide_unnamed_classes {
            HIDDEN_UNNAMED_CLASSES
        } else {
            0
        }
        ^ if compact_equality {
            COMPACT_EQUALITY
        } else {
            0
        }
}

/// Whether `snapshot` equates `rdf:nil` with another term, asserted or inferred
/// ([`ReasoningState::nil_lists`]).
pub(crate) fn nil_equated(snapshot: &nrese_engine::Snapshot) -> bool {
    use nrese_engine::{GraphSelector, QuadPattern, ReadModel};
    use nrese_rdf::vocab::{owl, rdf};
    let (Some(nil), Some(same_as)) = (
        snapshot.lookup(rdf::NIL.into()),
        snapshot.lookup(owl::SAME_AS.into()),
    ) else {
        return false;
    };
    let pattern = |subject, object| QuadPattern {
        subject,
        predicate: Some(same_as),
        object,
        graph: GraphSelector::Any,
    };
    [ReadModel::Asserted, ReadModel::Inferred]
        .into_iter()
        .any(|model| {
            (snapshot.quads_for_pattern_in(model, &pattern(Some(nil), None)))
                .any(|quad| quad.object != nil)
                || (snapshot.quads_for_pattern_in(model, &pattern(None, Some(nil))))
                    .any(|quad| quad.subject != nil)
        })
}

impl ReasoningState {
    #[cfg(test)]
    pub(crate) fn of(program: &RuleProgram, violations: usize) -> Self {
        Self::of_with(program, false, false, violations)
    }

    pub(crate) fn of_with(
        program: &RuleProgram,
        hide_unnamed_classes: bool,
        compact_equality: bool,
        violations: usize,
    ) -> Self {
        Self {
            ruleset: program.name(),
            fingerprint: fingerprint(program, hide_unnamed_classes, compact_equality),
            violations,
            undecided: None,
            compact_equality,
            nil_lists: !compact_equality,
            literals_clear: false,
        }
    }

    /// Whether the inferred stack is exactly `program`'s closure of the asserted data. Not
    /// knowing the data, a state without [`Self::nil_lists`] is taken as stale.
    pub fn is_current_for(&self, program: impl Into<RuleProgram>) -> bool {
        self.is_current_with(&program.into(), false, false, || true)
    }

    /// [`Self::is_current_for`] with unnamed classes' memberships left out or not and
    /// equality stored compactly or not; `nil_equated` tells whether the data equates
    /// `rdf:nil` with another term, asked only of a state without [`Self::nil_lists`].
    pub fn is_current_with(
        &self,
        program: &RuleProgram,
        hide_unnamed_classes: bool,
        compact_equality: bool,
        nil_equated: impl FnOnce() -> bool,
    ) -> bool {
        self.ruleset == program.name()
            && self.fingerprint == fingerprint(program, hide_unnamed_classes, compact_equality)
            && self.compact_equality == compact_equality
            && (compact_equality || self.nil_lists || !nil_equated())
    }

    /// Whether `program` made the stack this state records, unnamed classes' memberships left
    /// out or not (`hide_unnamed_classes`), in the state's own form of equality: the one
    /// comparison by which the store vouches for a stack under the rules registered
    /// and refuses a reader of some graphs who sees inferences a
    /// stack other rules made (`support::made_with_other_rules`).
    pub(crate) fn made_by(&self, program: &RuleProgram, hide_unnamed_classes: bool) -> bool {
        self.fingerprint == fingerprint(program, hide_unnamed_classes, self.compact_equality)
    }

    /// The rules' word as this record has it. It isn't the version's: a replica's record vouches for
    /// none, and under `owl2-dl` a check may have found more ([`crate::StoreService::consistency`]).
    pub fn consistency(&self) -> ConsistencyStatus {
        match (self.violations, self.undecided) {
            (0, _) => ConsistencyStatus::Consistent,
            (violations, Some(why)) => ConsistencyStatus::Undecided { violations, why },
            (violations, None) => ConsistencyStatus::Inconsistent { violations },
        }
    }

    /// The file form: `key value` lines.
    pub(crate) fn to_text(&self) -> String {
        let mut text = format!(
            "ruleset {}\nfingerprint {:016x}{}\nviolations {}\n",
            self.ruleset,
            self.fingerprint,
            if self.literals_clear { CLEAR } else { "" },
            self.violations
        );
        if self.compact_equality {
            text.push_str("equality compact\n");
        }
        if self.nil_lists {
            text.push_str("lists nil-class\n");
        }
        text
    }

    /// Parses [`to_text`](Self::to_text); `None` for anything else, a line or a value a later
    /// version may add and the older marker that held only the ruleset name included (the store
    /// then rematerialises once).
    pub(crate) fn from_text(text: &str) -> Option<Self> {
        let (mut ruleset, mut fingerprint, mut violations) = (None, None, None);
        let (mut compact_equality, mut nil_lists, mut literals_clear) = (false, false, false);
        for line in text.lines() {
            let (key, value) = line.split_once(' ')?;
            match key {
                "ruleset" => ruleset = Some(value.to_owned()),
                "fingerprint" => {
                    let clear = value.strip_suffix(CLEAR);
                    literals_clear = clear.is_some();
                    fingerprint = u64::from_str_radix(clear.unwrap_or(value), 16).ok();
                }
                "violations" => violations = value.parse().ok(),
                "equality" if value == "compact" => compact_equality = true,
                "lists" if value == "nil-class" => nil_lists = true,
                _ => return None,
            }
        }
        Some(Self {
            ruleset: ruleset?,
            fingerprint: fingerprint?,
            violations: violations?,
            undecided: None,
            compact_equality,
            nil_lists,
            literals_clear,
        })
    }
}

#[cfg(test)]
mod tests {
    use nrese_reasoner::rulesets::Ruleset;

    use super::*;

    /// Spec: a certificate from before hidden membership withdrawal requires a rebuild
    /// in skip mode. Certificates for the same rules in derive mode stay current.
    #[test]
    fn earlier_certificates_are_stale_only_for_hidden_unnamed_classes() {
        let program = RuleProgram::builtin(Ruleset::Owl2Rl);
        let old = ReasoningState {
            fingerprint: program.fingerprint(),
            ..ReasoningState::of(&program, 0)
        };
        let old_hidden = ReasoningState {
            fingerprint: old.fingerprint ^ 0x5717_c1a5_5e5f_0008,
            ..old.clone()
        };
        assert!(!old_hidden.is_current_with(&program, true, false, || false));
        assert!(old.is_current_for(&program));
    }

    #[test]
    fn state_round_trips_and_old_markers_are_not_current() {
        let state = ReasoningState::of(&RuleProgram::builtin(Ruleset::Owl2Rl), 3);
        assert_eq!(
            ReasoningState::from_text(&state.to_text()),
            Some(state.clone())
        );
        assert!(state.is_current_for(Ruleset::Owl2Rl));
        assert!(!state.is_current_for(Ruleset::Rdfs));
        assert_eq!(
            state.consistency(),
            ConsistencyStatus::Inconsistent { violations: 3 }
        );
        // The marker before semantic fingerprints: just the name.
        assert_eq!(ReasoningState::from_text("owl2-rl"), None);
        // That no literals were equated stands with the fingerprint, on the one line every
        // version reads as a hexadecimal number: an earlier one, which would keep a line of its
        // own while it equates two, finds no state there and rebuilds.
        let clear = format!(
            "ruleset owl2-rl\nfingerprint {:016x} literals-clear\nviolations 3\nlists nil-class\n",
            state.fingerprint
        );
        let read = ReasoningState::from_text(&clear).map(|read| read.to_text());
        assert_eq!(read, Some(clear.clone()));
        assert_ne!(clear, state.to_text());
        let value = clear.lines().nth(1).unwrap().split_once(' ').unwrap().1;
        assert!(u64::from_str_radix(value, 16).is_err());
        for other in ["other", "literals-clear literals-clear"] {
            let text = clear.replace("literals-clear", other);
            assert_eq!(ReasoningState::from_text(&text), None, "{other}");
        }
        // A line or a value this version doesn't know may change what the rest says: the store
        // rebuilds rather than trust it.
        for unknown in ["equality other\n", "lists other\n", "later yes\n"] {
            let text = format!("{}{unknown}", state.to_text());
            assert_eq!(ReasoningState::from_text(&text), None, "{unknown}");
        }
        // Another fingerprint (changed semantics) is not current.
        let stale = ReasoningState {
            fingerprint: state.fingerprint ^ 1,
            ..state
        };
        assert!(!stale.is_current_for(Ruleset::Owl2Rl));
    }

    /// A state written before [`ReasoningState::nil_lists`] stays current for a store whose
    /// data doesn't equate `rdf:nil` with another term and is stale for one whose data does:
    /// only that store rebuilds. A state written since stays current when a commit equates
    /// it, so the next write doesn't rebuild.
    #[test]
    fn only_data_equating_nil_makes_an_older_state_stale() {
        use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
        use std::sync::Arc;
        let config = || ReasonerConfig::for_mode(ReasoningMode::Owl2Rl);
        let program = config().materialised_program().unwrap();
        for (other, older_is_current) in [
            ("urn:m", true),
            ("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let open = || {
                let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path()));
                crate::MutationPipeline::new(
                    Arc::new(store.unwrap()),
                    Arc::new(ReasonerService::new(config())),
                )
            };
            let pipeline = open();
            let update = format!(
                "INSERT DATA {{ <urn:l> <http://www.w3.org/2002/07/owl#sameAs> <{other}> }}"
            );
            pipeline
                .apply(
                    crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(update)),
                    &crate::Requester::all(),
                    &crate::MutationTicket::new(),
                )
                .unwrap();
            let current = |pipeline: &crate::MutationPipeline| {
                pipeline.store().reasoning_is_current(&program)
            };
            assert!(current(&pipeline), "{other}: a state written since");
            drop(pipeline);
            // As the store wrote it before.
            let older = format!(
                "ruleset {}\nfingerprint {:016x}\nviolations 0\n",
                program.name(),
                program.fingerprint()
            );
            std::fs::write(dir.path().join("reasoning.state"), older).unwrap();
            assert_eq!(
                current(&open()),
                older_is_current,
                "{other}: a state written before"
            );
        }
    }

    /// Spec: whether `owl2-dl` decides the rules' clash is read from the ontology once for a
    /// state, however often the mode is registered again as it is: where the open rebuilds the
    /// inferences, and where it finds them current. The clash is undecided throughout.
    #[test]
    fn an_open_reads_once_whether_owl2_dl_decides_a_clash() {
        use crate::witness::{Site, get};
        use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = || {
            let config = crate::StoreConfig::on_disk(dir.path());
            Arc::new(crate::StoreService::new(config).unwrap())
        };
        let reasoner = |mode| Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode)));
        // The rules read the annotation property's domain, OWL 2 DL doesn't.
        crate::MutationPipeline::new(store(), reasoner(ReasoningMode::Disabled))
            .execute_update_str(
                "PREFIX : <http://example.org/> PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 INSERT DATA { :note a owl:AnnotationProperty ; rdfs:domain :C .
                               :C owl:disjointWith :D . :x a :D ; :note 1 }",
            )
            .unwrap();
        let reasoner = reasoner(ReasoningMode::Owl2Dl);
        for (open, rebuilds) in [("without inferences", true), ("with current ones", false)] {
            let store = store();
            let before = get(Site::ClashRead);
            crate::MutationPipeline::open(Arc::clone(&store), Arc::clone(&reasoner)).unwrap();
            crate::MutationPipeline::new(Arc::clone(&store), Arc::clone(&reasoner));
            let reads = get(Site::ClashRead) - before;
            let rebuilt = store.last_materialisation().is_some();
            let said = store.consistency();
            assert_eq!((rebuilt, reads), (rebuilds, 1), "{open}: {said:?}");
            assert!(
                matches!(
                    said,
                    ConsistencyStatus::Undecided {
                        why: WhyUndecided::ReadsDifferently,
                        ..
                    }
                ),
                "{open}: {said:?}"
            );
        }
    }

    /// `store`'s pipeline under `config`, opened while the marker can't be removed.
    fn open_fails_at_the_marker(
        store: &std::sync::Arc<crate::StoreService>,
        config: nrese_reasoner::ReasonerConfig,
    ) {
        let reasoner = std::sync::Arc::new(nrese_reasoner::ReasonerService::new(config));
        crate::metadata::tests::FAIL_REMOVE.set(true);
        let opened = crate::MutationPipeline::open(std::sync::Arc::clone(store), reasoner);
        crate::metadata::tests::FAIL_REMOVE.set(false);
        assert!(
            matches!(opened, Err(crate::StoreError::Io(_))),
            "{opened:?}"
        );
    }

    /// Spec: an open with reasoning off that fails before it cleared the inferences changes
    /// nothing: a clash `owl2-dl` doesn't decide proves no conclusion, also after a write of
    /// the pipeline there was. The hold stays, and the next open clears both.
    #[test]
    fn a_failed_open_without_reasoning_draws_nothing_from_an_undecided_clash() {
        use nrese_rdf::{NamedNode, Triple, vocab::rdf};
        use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap();
        let store = Arc::new(store);
        let config = |mode| ReasonerConfig::for_mode(mode);
        let open = |mode| {
            let reasoner = Arc::new(ReasonerService::new(config(mode)));
            crate::MutationPipeline::open(Arc::clone(&store), reasoner).unwrap()
        };
        // The rules read the annotation property's domain, OWL 2 DL doesn't.
        open(ReasoningMode::Disabled)
            .execute_update_str(
                "PREFIX : <http://example.org/> PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 INSERT DATA { :note a owl:AnnotationProperty ; rdfs:domain :C .
                               :C owl:disjointWith :D . :x a :D ; :note 1 }",
            )
            .unwrap();
        let dl = open(ReasoningMode::Owl2Dl);
        let program = config(ReasoningMode::Owl2Dl)
            .materialised_program()
            .unwrap();
        let iri = |name| NamedNode::new_unchecked(format!("http://example.org/{name}"));
        let unrelated = [Triple::new(iri("x"), rdf::TYPE, iri("E"))];
        let asked = || store.entails(program.clone(), &unrelated);
        let before = asked();
        open_fails_at_the_marker(&store, config(ReasoningMode::Disabled));
        let failed = asked();
        assert!(store.is_quarantined(), "the hold is kept");
        dl.execute_update_str("INSERT DATA { <urn:a> <urn:p> <urn:b> }")
            .unwrap();
        let answers = [before, failed, asked()];
        let undecided = |a: &_| matches!(a, Err(crate::StoreError::Undecided(_)));
        assert!(answers.iter().all(undecided), "{answers:?}");
        open(ReasoningMode::Disabled);
        assert!(!store.is_quarantined(), "the next open clears it");
    }

    /// Spec: an open under other rules that fails before it replaced the inferences changes
    /// nothing: an answer from the old ones has the status it had, also after a write of the
    /// pipeline there was, and an open under the old rules finds them current.
    #[test]
    fn a_failed_open_under_other_rules_changes_no_status_and_the_old_rules_need_no_rebuild() {
        use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, UserRules};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = || {
            let config = crate::StoreConfig::on_disk(dir.path());
            Arc::new(crate::StoreService::new(config).unwrap())
        };
        let plain = || ReasonerConfig::for_mode(ReasoningMode::Owl2Dl);
        let special = "{ ?x a <http://example.org/D> } => { ?x a <http://example.org/Special> } .";
        let rules = Arc::new(UserRules::n3("special.n3", special).unwrap());
        let ruled = |store| {
            let config = plain().with_rules(Some(Arc::clone(&rules))).unwrap();
            crate::MutationPipeline::open(store, Arc::new(ReasonerService::new(config))).unwrap()
        };
        let told = |store: &crate::StoreService| {
            let ask = "ASK { <http://example.org/y> a <http://example.org/Special> }";
            let answer = store.execute_query_str(ask).unwrap();
            let yes = String::from_utf8_lossy(&answer.payload).contains("true");
            (yes, answer.completeness.map(|claim| claim.header()))
        };
        let kept = ruled(store());
        kept.execute_update_str(
            "PREFIX : <http://example.org/> PREFIX owl: <http://www.w3.org/2002/07/owl#>
             INSERT DATA { :D a owl:Class . :Special a owl:Class . :y a :D }",
        )
        .unwrap();
        let before = told(kept.store());
        let caveat = |status: &str| status.contains("user rules");
        assert!(
            before.0 && before.1.as_deref().is_some_and(caveat),
            "setup: {before:?}"
        );
        open_fails_at_the_marker(kept.store(), plain());
        let failed = told(kept.store());
        kept.execute_update_str("INSERT DATA { <urn:a> <urn:p> <urn:b> }")
            .unwrap();
        let written = told(kept.store());
        assert_eq!([&failed, &written], [&before, &before]);
        drop(kept);
        let again = ruled(store());
        let rebuilt = again.store().last_materialisation();
        assert!(rebuilt.is_none(), "{rebuilt:?}");
        assert_eq!(told(again.store()), before);
    }

    /// A closure semantics version 2 wrote is recomputed by a build of another version, at
    /// the first write after opening (PR #58): version 2's maintenance could
    /// recompute an `owl:sameAs` split without what schema statements alone derive, here
    /// `C owl:equivalentClass C` from `C rdfs:subClassOf C`. The marker is the one version 2
    /// wrote for this store, as it wrote it (tests audit DC-09: never recomputed from
    /// today's constants).
    #[test]
    fn a_closure_version_2_wrote_is_recomputed_after_opening() {
        use nrese_engine::EncodedTriple;
        use nrese_rdf::NamedNode;
        use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
        use std::sync::Arc;
        /// The marker of an on-disk OWL 2 RL store under semantics version 2 (b36d7316,
        /// fleet lane-m-g2-w1-marker-probe).
        const VERSION_2: &str =
            "ruleset owl2-rl\nfingerprint 9ba81328ee5cf5c7\nviolations 0\nlists nil-class\n";
        const OWL: &str = "http://www.w3.org/2002/07/owl#";
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path()));
            crate::MutationPipeline::new(
                Arc::new(store.unwrap()),
                Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                    ReasoningMode::Owl2Rl,
                ))),
            )
        };
        let update = |pipeline: &crate::MutationPipeline, text: &str| {
            pipeline
                .apply(
                    crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(format!(
                        "PREFIX owl: <{OWL}> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> {text}"
                    ))),
                    &crate::Requester::all(),
                    &crate::MutationTicket::new(),
                )
                .unwrap();
        };
        let kept = |pipeline: &crate::MutationPipeline| {
            let ask = format!("ASK {{ <urn:C> <{OWL}equivalentClass> <urn:C> }}");
            let result = pipeline.store().execute_query_str(&ask).unwrap();
            String::from_utf8(result.payload).unwrap().contains("true")
        };
        let pipeline = open();
        update(
            &pipeline,
            "INSERT DATA { <urn:C> rdfs:subClassOf <urn:C> . <urn:C> owl:sameAs <urn:D> }",
        );
        update(&pipeline, "DELETE DATA { <urn:C> owl:sameAs <urn:D> }");
        assert!(kept(&pipeline), "today's maintenance keeps it");
        // The closure version 2 left: the same, without `C owl:equivalentClass C`.
        {
            let mut tx = pipeline.store().engine().transaction();
            let id = |iri: &str| tx.intern(NamedNode::new_unchecked(iri).as_ref().into());
            let (c, equivalent) = (id("urn:C"), id(&format!("{OWL}equivalentClass")));
            assert!(tx.remove_inferred(EncodedTriple::new(c, equivalent, c)));
            tx.commit().unwrap();
        }
        assert!(!kept(&pipeline), "the closure version 2 left");
        drop(pipeline);
        std::fs::write(dir.path().join("reasoning.state"), VERSION_2).unwrap();
        let pipeline = open();
        update(&pipeline, "INSERT DATA { <urn:x> <urn:p> <urn:y> }");
        assert!(kept(&pipeline), "recomputed after opening");
    }
}
