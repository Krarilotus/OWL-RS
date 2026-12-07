//! The reasoner over NRESE's engine: what the store calls to reason, over its snapshots and
//! transactions (reasoner-v2 design §4.3, R4). The store decides when; this decides how.
//!
//! - **Compile** a rule program against the engine dictionary: [`Program::compile`].
//! - **Materialise** the closure of a snapshot's asserted statements with the batch
//!   executor, for a rematerialisation that replaces the inferred stack in one revision:
//!   [`materialise`], [`materialise_until`].
//! - **Maintain** a transaction's inferred stack on a commit with the delta executor: it
//!   reads the committed indexes plus the pending changes and applies the inferred changes
//!   inside the same transaction, so asserted and inferred changes publish atomically. The
//!   cost follows the change, plus grounding the rules against the TBox: [`maintain`].
//! - **Explain** a violation, why a statement holds, and its justifications:
//!   [`explain_violation`], [`explain_fact`], [`justify_fact`].
//!
//! Rules match over the union of all graphs and inferences go to the default graph
//! (design §6.2). OWL 2 RL derives some generalised triples, such as a literal typed by a
//! datatype property's range; RDF can't store a literal subject or a non-IRI predicate, so
//! those are dropped. Commits therefore don't see them either, which matters for rules
//! that turn them back into storable facts (an `owl:inverseOf` on a datatype property,
//! which OWL 2 doesn't allow), and for an `owl:sameAs` between two spellings of one value,
//! whose copies of a later commit's statements are missing: the closure and each commit
//! report one ([`Closure::literal_equality`], [`Maintenance::literal_equality`]).

mod datatypes;
mod explain;
mod maintain;
mod materialise;

use std::sync::{Arc, Mutex};

use nrese_engine::{
    EncodedQuad, EncodedTriple, GraphSelector, QuadPattern, ReadModel, Snapshot, TermId, TermKind,
};
use nrese_owl::mapping::AnnotationProperties;
use nrese_rdf::{LiteralRef, NamedNodeRef, TermRef};

use crate::RuleProgram;
use crate::batch::Schema;
use crate::delta;
use crate::eval::GroundProgram;
use crate::ir::{AnnotationIds, Guard, Rule, Triple, Vocabulary};
use crate::lists::ListVocabulary;
use crate::unnamed::UnnamedVocabulary;

pub use explain::{
    InferenceStep, JUSTIFICATIONS_AT_MOST, JustificationAnswer, JustificationMode,
    JustifiedStatement, explain_fact, explain_fact_until, explain_violation,
    explain_violation_until, justify_fact, justify_fact_until,
};
pub use maintain::{
    EngineBase, Maintenance, install_closure, maintain, maintain_with, maintain_with_report_budget,
    maintain_within,
};
pub use materialise::{
    Closure, equality_report_until, equality_report_with, materialise, materialise_until,
    materialise_with, materialise_within,
};

/// A rule program compiled against the engine dictionary: its rules, list vocabulary and
/// schema vocabulary as engine ids. Ids never change once interned, so it is built once.
pub struct Program {
    pub program: RuleProgram,
    rules: Arc<[Rule]>,
    lists: Option<ListVocabulary>,
    schema: Schema,
    /// Leave out memberships in unnamed classes nothing consumes (W7).
    hide_unnamed_classes: bool,
    unnamed: UnnamedVocabulary,
    /// The program makes a declared class's members things
    /// ([`crate::unnamed::members_are_things`]), asked only of a program that hides unnamed
    /// classes.
    things: bool,
    /// For the datatype checks ([`super::datatypes`]).
    rdf_type: u64,
    same_as: Option<u64>,
    /// `owl:propertyDisjointWith`, where the built-in ruleset holds prp-pdw: its facts are
    /// read again by data value ([`datatypes::disjoint_values_within`]).
    property_disjoint_with: Option<u64>,
    /// The built-in prp-pdw's place among the rules, known by where it comes from (the
    /// built-in ruleset's part, [`RuleProgram::rules`]): the value check stands beside it
    /// alone, with its guards. A user's denial, whatever its shape, keeps its own semantics.
    disjoint_denial: Option<usize>,
    /// Full materialisations compute the closure over representatives of the `owl:sameAs`
    /// classes and expand it (W4 stage A): the same closure, without rules copying every
    /// fact to every identity while it is computed (`reasoner.equality`).
    by_representatives: bool,
    /// With `by_representatives`: the inferred stack keeps the closure over
    /// representatives, each other identity stored as `identity sameAs representative`,
    /// and reads expand it (W4 stage B; `reasoner.equality = "compact"`).
    store_representatives: bool,
    /// The ruleset's axiomatic triples, sorted: they seed every closure, and a commit
    /// never retracts them.
    axioms: Vec<Triple>,
    /// The maintenance plan every commit takes where it applies (the differential tests
    /// of each plan); `None`: the cheapest ([`delta::policy`]).
    plan: Option<delta::policy::Plan>,
    /// Whether the axioms' own closure concludes only facts a store can hold, once a first
    /// load asked ([`Self::axioms_conclude_only_storable`]).
    axioms_storable: std::sync::OnceLock<bool>,
    /// Where a rule reads the data's annotation properties ([`Guard::NotAnnotation`]): the
    /// built-in ones and the declaring statements, by the OWL reader's rule.
    annotations: Option<AnnotationProperties>,
    /// The last bound rules and their annotation set, guarded by a leaf lock.
    annotation_binding: Mutex<Option<(AnnotationIds, Arc<[Rule]>)>>,
}

impl std::fmt::Debug for Program {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Program")
            .field("program", &self.program.name())
            .field("rules", &self.rules.len())
            .finish_non_exhaustive()
    }
}

impl Program {
    /// Under QL the asserted-view decider reports invalid lexical forms as
    /// outside OWL 2. RL still checks them under its RDF-based rule semantics.
    fn lexical_invalidity_clashes(&self) -> bool {
        self.program.base() != Some(crate::rulesets::Ruleset::Owl2Ql)
            || self.program.has_closure_denials()
    }

    /// The list vocabulary by `snapshot`'s ids: an IRI it doesn't hold gets an id no statement
    /// uses.
    fn list_vocabulary(snapshot: &Snapshot) -> ListVocabulary {
        let absent = TermId::from_raw(u64::MAX >> 1);
        let intern = |term: TermRef<'_>| {
            Ok::<_, std::convert::Infallible>(snapshot.lookup(term).unwrap_or(absent))
        };
        ListVocabulary::new(&mut Constants {
            intern: &intern,
            refused: None,
        })
    }

    /// Whether a run of a program with list rules over `snapshot` would leave out a list
    /// axiom (any list diagnostic). Only the list vocabulary is bound, by the snapshot's ids
    /// ([`Self::list_vocabulary`]); no rule is compiled.
    pub fn leaves_out_a_list(snapshot: &Snapshot) -> bool {
        let lists = Self::list_vocabulary(snapshot);
        let base = explain::SnapshotBase {
            snapshot,
            axioms: &[],
        };
        let facts =
            crate::eval::AllFacts(&crate::explain::Whole(&base), &crate::eval::Poller::never());
        lists.leaves_out(&facts)
    }

    /// Whether one of `quads` (by `at`'s ids) can change what [`Self::leaves_out_a_list`]
    /// reads: a list fact ([`ListVocabulary::is_list_fact`]); any, where `at`'s reads expand by
    /// `owl:sameAs` classes (compact equality). If none can, a version that differs from its
    /// base by `quads` alone leaves out the lists its base does.
    pub fn touches_a_list(at: &Snapshot, mut quads: impl Iterator<Item = EncodedQuad>) -> bool {
        let lists = Self::list_vocabulary(at);
        at.equality_classes().is_some() || quads.any(|quad| lists.is_list_fact(triple(quad)))
    }

    /// Whether one of `quads` (by `lookup`'s ids) has the shape of either annotation
    /// declaration. A change with one may change the set ([`Self::annotation_set_changed`]).
    pub fn touches_a_declaration(
        lookup: &dyn Fn(TermRef<'_>) -> Option<TermId>,
        mut quads: impl Iterator<Item = EncodedQuad>,
    ) -> bool {
        let mut id = |iri: &str| lookup(NamedNodeRef::new_unchecked(iri).into()).map(TermId::raw);
        let declaring = AnnotationProperties::new(&mut id);
        quads.any(|quad| declaring.declares(triple(quad)))
    }

    /// Whether the asserted statements change the annotation properties read by this program.
    pub fn annotation_set_changed(&self, base: &Snapshot, pending: &Snapshot) -> bool {
        self.changed_annotation_ids(self.annotation_ids(base).as_ref(), pending)
            .is_some()
    }

    /// The pending annotation properties when they differ from the base's.
    fn changed_annotation_ids(
        &self,
        base: Option<&AnnotationIds>,
        pending: &Snapshot,
    ) -> Option<AnnotationIds> {
        self.annotation_ids(pending)
            .filter(|after| Some(after) != base)
    }

    /// The rules for a run over `snapshot`: where a rule reads the annotation properties,
    /// with [`Self::annotation_ids`], fixed for the run.
    fn rules_for(&self, snapshot: &Snapshot) -> Arc<[Rule]> {
        self.rules_with(self.annotation_ids(snapshot).as_ref())
    }

    /// Where a rule reads the annotation properties, those of `snapshot`'s asserted
    /// statements, read as the OWL reader reads them (an IRI it may name one, declared in any
    /// graph, and the built-in ones); `None` where none does.
    fn annotation_ids(&self, snapshot: &Snapshot) -> Option<AnnotationIds> {
        let annotations = self.annotations.as_ref()?;
        #[cfg(test)]
        tests::ANNOTATION_SCANS.set(tests::ANNOTATION_SCANS.get() + 1);
        let mut read = annotations.clone();
        let named = |s: TermId| match snapshot.decode(s) {
            Some(nrese_rdf::Term::NamedNode(n)) => nrese_owl::may_name_annotation(n.as_str()),
            _ => false,
        };
        for [p, o] in annotations.declaring() {
            let declared = pattern([None, Some(p), Some(o)], GraphSelector::Any);
            for quad in snapshot.quads_for_pattern_in(ReadModel::Asserted, &declared) {
                read.read(triple(quad), named(quad.subject));
            }
        }
        Some(AnnotationIds::new(read.properties().collect()))
    }

    /// The rules, where a rule reads the annotation properties, with `set`.
    fn rules_with(&self, set: Option<&AnnotationIds>) -> Arc<[Rule]> {
        let Some(set) = set else {
            return Arc::clone(&self.rules);
        };
        let mut binding = self
            .annotation_binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((saved, rules)) = &*binding
            && saved == set
        {
            return Arc::clone(rules);
        }
        let mut rules = self.rules.to_vec();
        #[cfg(test)]
        tests::ANNOTATION_BINDS.set(tests::ANNOTATION_BINDS.get() + 1);
        crate::rulesets::bind_annotations(&mut rules, set);
        let rules: Arc<[Rule]> = rules.into();
        *binding = Some((set.clone(), Arc::clone(&rules)));
        rules
    }

    /// The built-in prp-pdw among `rules`, this program's rules as a run binds them
    /// ([`Self::rules_for`]): `None` where the built-in ruleset has none.
    pub(crate) fn disjoint_denial<'r>(&self, rules: &'r [Rule]) -> Option<&'r Rule> {
        rules.get(self.disjoint_denial?)
    }

    /// The rules as the delta executor takes them; a rule that reads the annotation
    /// properties with none: a run over a state takes them from [`Self::rules_for`].
    pub fn rules(&self) -> delta::Rules<'_> {
        delta::Rules {
            rules: &self.rules,
            lists: self.lists.as_ref(),
            schema: &self.schema,
            equality: self.same_as,
        }
    }

    /// Compiles `program` against the engine dictionary; `intern` gives ids to the
    /// constants.
    pub fn compile(program: &RuleProgram, intern: &dyn Fn(TermRef<'_>) -> TermId) -> Self {
        match Self::try_compile(program, &|term| {
            Ok::<_, std::convert::Infallible>(intern(term))
        }) {
            Ok(compiled) => compiled,
            Err(never) => match never {},
        }
    }

    /// [`Self::compile`] with an interner that can refuse (a private transaction's, whose
    /// budget charges its terms: dictionary lifecycle V1): the first refusal, and no
    /// program, whose constants would hold no id for the refused term.
    pub fn try_compile<E>(
        program: &RuleProgram,
        intern: &dyn Fn(TermRef<'_>) -> Result<TermId, E>,
    ) -> Result<Self, E> {
        let mut constants = Constants {
            intern,
            refused: None,
        };
        let (rules, built_in) = program
            .rules_by_origin(&mut constants)
            .expect("the built-in rulesets parse (tested), user rules are checked at startup");
        let blank_nodes = constants.blank_node_ids().filter(|_| program.named_keys);
        let lists = program.has_list_rules().then(|| {
            ListVocabulary::new(&mut constants)
                .named_keys(blank_nodes)
                .canonical_disjoints(program.named_keys)
        });
        let schema = Schema::owl(&mut constants);
        let unnamed = UnnamedVocabulary::new(&mut constants);
        let rdf_type = constants.iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
        let same_as = crate::representatives::same_as(&rules, schema.same_as());
        let disjoint_denial = rules[..built_in]
            .iter()
            .position(|rule| rule.name == "prp-pdw");
        let property_disjoint_with = disjoint_denial
            .map(|_| constants.iri("http://www.w3.org/2002/07/owl#propertyDisjointWith"));
        let mut axioms = program
            .axiom_triples(&mut constants)
            .expect("the built-in axioms parse (tested), user facts are checked at startup");
        axioms.sort_unstable();
        let reads =
            |rule: &Rule| (rule.guards.iter()).any(|g| matches!(g, Guard::NotAnnotation(..)));
        let annotations = rules
            .iter()
            .any(reads)
            .then(|| AnnotationProperties::new(&mut |iri| Some(constants.iri(iri))));
        if let Some(refused) = constants.refused {
            return Err(refused);
        }
        Ok(Self {
            program: program.clone(),
            rules: rules.into(),
            lists,
            schema,
            hide_unnamed_classes: false,
            unnamed,
            things: false,
            rdf_type,
            same_as,
            property_disjoint_with,
            disjoint_denial,
            by_representatives: true,
            store_representatives: false,
            axioms,
            plan: None,
            axioms_storable: std::sync::OnceLock::new(),
            annotations,
            annotation_binding: Mutex::default(),
        })
    }

    /// This program computing full closures over representatives of `owl:sameAs` classes
    /// (the default), or with the replacement rules.
    #[must_use]
    pub fn by_representatives(mut self, representatives: bool) -> Self {
        self.by_representatives = representatives;
        self
    }

    /// This program keeping the closure over representatives in the store (with
    /// [`Self::by_representatives`]), or every copy. Only a program whose name says it
    /// closes equality ([`RuleProgram::closes_equality`]) keeps them: that name is what the
    /// read side expands by, a reopened store's included.
    #[must_use]
    pub fn storing_representatives(mut self, store: bool) -> Self {
        self.store_representatives = store && RuleProgram::closes_equality(&self.program.name());
        self
    }

    /// Whether the inferred stack holds the closure over representatives.
    pub fn stores_representatives(&self) -> bool {
        self.by_representatives && self.store_representatives && self.same_as.is_some()
    }

    /// The `owl:sameAs` id the inferred stack is kept over, if it is
    /// ([`Self::stores_representatives`]): what reads expand by.
    pub fn stored_equality(&self) -> Option<TermId> {
        self.same_as
            .filter(|_| self.stores_representatives())
            .map(TermId::from_raw)
    }

    /// This program maintaining every commit by `plan` where it applies, or by the
    /// cheapest plan (`None`, the default).
    #[must_use]
    pub fn maintaining_by(mut self, plan: Option<delta::policy::Plan>) -> Self {
        self.plan = plan;
        self
    }

    /// This program leaving out memberships in unnamed classes nothing consumes, or not; or
    /// the interruption of asking whether its rules make those classes' members things, by
    /// the process's memory limit ([`crate::unnamed::members_are_things`]).
    pub fn hiding_unnamed_classes(mut self, hide: bool) -> Result<Self, delta::Interrupted> {
        self.hide_unnamed_classes = hide;
        self.things = hide && crate::unnamed::members_are_things(&self.program)?;
        Ok(self)
    }

    /// The ruleset's axiomatic triples, sorted.
    pub fn axioms(&self) -> &[Triple] {
        &self.axioms
    }

    /// The ground program of the committed state `snapshot`, as the delta executor
    /// builds it.
    pub fn ground_program(&self, snapshot: &Snapshot) -> GroundProgram {
        self.ground_program_until(snapshot, crate::eval::NEVER)
            .expect("unbounded grounding")
    }

    /// Grounds the snapshot's rules and private tables under the caller's stop.
    pub fn ground_program_until(
        &self,
        snapshot: &Snapshot,
        stop: crate::eval::Stop<'_>,
    ) -> Result<GroundProgram, crate::eval::Stopped> {
        if stop() {
            return Err(crate::eval::Stopped);
        }
        let schema = self.schema_for(snapshot);
        let rules = self.rules_for(snapshot);
        let base = explain::SnapshotBase {
            snapshot,
            axioms: &self.axioms,
        };
        delta::program_until(
            &base,
            delta::Rules {
                rules: &rules,
                schema: &schema,
                ..self.rules()
            },
            stop,
        )
    }

    /// The schema for a run over `snapshot`: with the unnamed classes to leave out, when
    /// the program does.
    fn schema_for(&self, snapshot: &Snapshot) -> Schema {
        if !self.hide_unnamed_classes {
            return self.schema.clone();
        }
        self.schema.clone().hiding(self.hidden_classes(snapshot))
    }

    /// The unnamed classes of `snapshot`'s asserted statements that can be left out.
    fn hidden_classes(&self, snapshot: &Snapshot) -> std::collections::HashMap<u64, bool> {
        let quads = |pattern: QuadPattern| -> Vec<Triple> {
            snapshot
                .quads_for_pattern_in(ReadModel::Asserted, &pattern)
                .map(triple)
                .collect()
        };
        let any =
            |s: Option<u64>, p: Option<u64>, o: Option<u64>| pattern([s, p, o], GraphSelector::Any);
        let union_of = self.unnamed.union_of();
        let mut candidates: Vec<u64> = quads(any(None, Some(union_of), None))
            .into_iter()
            .map(|t| t[0])
            .filter(|&s| TermId::from_raw(s).kind() == TermKind::BlankNode)
            .collect();
        candidates.sort_unstable();
        candidates.dedup();
        crate::unnamed::hidden_classes(
            candidates,
            &|class| {
                let mut out = quads(any(Some(class), None, None));
                out.extend(quads(any(None, None, Some(class))));
                out.extend(quads(any(None, Some(class), None)));
                out
            },
            &self.unnamed,
            self.things,
        )
    }
}

/// Whether an asserted or inferred statement mentions this term in any triple position.
fn mentions(snapshot: &Snapshot, term: u64) -> bool {
    [
        [Some(term), None, None],
        [None, Some(term), None],
        [None, None, Some(term)],
    ]
    .into_iter()
    .any(|terms| snapshot.exists_in(ReadModel::Materialised, &pattern(terms, GraphSelector::Any)))
}

/// An id decoded for reports (`term_text`); `#id` if the dictionary lacks it.
pub fn decoded(term: Option<nrese_rdf::Term>, id: u64) -> String {
    term.map_or_else(|| format!("#{id}"), |term| term_text(&term))
}

/// A term as reject reports show it: an IRI plainly, anything else in N-Triples form.
pub(crate) fn term_text(term: &nrese_rdf::Term) -> String {
    match term {
        nrese_rdf::Term::NamedNode(node) => node.as_str().to_owned(),
        other => other.to_string(),
    }
}

/// Interns the rules' constants into the engine dictionary. A refusal is kept (the first),
/// its constant given a placeholder id that [`Program::try_compile`] never lets out: it
/// returns the refusal instead of the program.
struct Constants<'a, E> {
    intern: &'a dyn Fn(TermRef<'_>) -> Result<TermId, E>,
    refused: Option<E>,
}

impl<E> Constants<'_, E> {
    fn id(&mut self, term: TermRef<'_>) -> u64 {
        match (self.intern)(term) {
            Ok(id) => id.raw(),
            Err(refused) => {
                self.refused.get_or_insert(refused);
                0
            }
        }
    }
}

impl<E> Vocabulary for Constants<'_, E> {
    fn iri(&mut self, iri: &str) -> u64 {
        self.id(NamedNodeRef::new_unchecked(iri).into())
    }

    fn literal(&mut self, lexical: &str, datatype: &str) -> u64 {
        let literal = LiteralRef::new_typed_literal(lexical, NamedNodeRef::new_unchecked(datatype));
        self.id(literal.into())
    }

    fn language_literal(&mut self, lexical: &str, language: &str) -> u64 {
        let literal = LiteralRef::new_language_tagged_literal_unchecked(lexical, language);
        self.id(literal.into())
    }

    fn blank_node_ids(&self) -> Option<(u64, u64)> {
        let (low, high) = TermId::kind_range(TermKind::BlankNode);
        Some((low.raw(), high.raw()))
    }
}

/// Whether RDF can store the triple: an IRI or blank node subject and an IRI predicate.
pub(crate) fn storable(fact @ [subject, predicate, _]: Triple) -> bool {
    if fact.into_iter().any(crate::lists::internal) {
        return false;
    }
    matches!(
        TermId::from_raw(subject).kind(),
        TermKind::Iri | TermKind::BlankNode
    ) && TermId::from_raw(predicate).kind() == TermKind::Iri
}

/// Whether `fact` equates a literal with another term: an `owl:sameAs` (`same_as`) between
/// two different terms whose subject no store holds (a literal: [`storable`]). The rules
/// derive one where a functional property or an at-most-one restriction holds one value in
/// two spellings; dropped, it copies nothing into a later commit's statements.
pub(crate) fn equates_literal([subject, predicate, object]: Triple, same_as: Option<u64>) -> bool {
    Some(predicate) == same_as
        && subject != object
        && !matches!(
            TermId::from_raw(subject).kind(),
            TermKind::Iri | TermKind::BlankNode
        )
}

pub(crate) fn encode([s, p, o]: Triple) -> EncodedTriple {
    EncodedTriple::new(
        TermId::from_raw(s),
        TermId::from_raw(p),
        TermId::from_raw(o),
    )
}

pub(crate) fn triple(quad: EncodedQuad) -> Triple {
    [quad.subject.raw(), quad.predicate.raw(), quad.object.raw()]
}

pub(crate) fn pattern([s, p, o]: [Option<u64>; 3], graph: GraphSelector) -> QuadPattern {
    QuadPattern {
        subject: s.map(TermId::from_raw),
        predicate: p.map(TermId::from_raw),
        object: o.map(TermId::from_raw),
        graph,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    use super::{AnnotationIds, Program, RuleProgram, encode, maintain};
    use crate::program::{EQUALITY_RULES_N3, UserRules};
    use crate::rulesets::{ALL, Ruleset};
    use nrese_engine::{Engine, EngineConfig};
    use nrese_rdf::NamedNodeRef;

    thread_local! {
        pub(super) static ANNOTATION_SCANS: Cell<usize> = const { Cell::new(0) };
        pub(super) static ANNOTATION_BINDS: Cell<usize> = const { Cell::new(0) };
    }

    /// Equal sorted sets yield the same rules as a fresh binding, even after
    /// another set was used. A run with no set shares the unbound rules.
    #[test]
    fn ql_annotation_binding_matches_fresh_rules() {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let tx = engine.transaction();
        let program = Program::compile(&Ruleset::Owl2Ql.into(), &|term| tx.intern(term));
        assert!(Arc::ptr_eq(&program.rules_with(None), &program.rules));
        for seed in 0..16 {
            for ids in [
                vec![seed, seed + 3],
                vec![seed + 3, seed, seed],
                vec![seed + 7],
                vec![seed, seed + 3],
            ] {
                let set = AnnotationIds::new(ids);
                let mut fresh = program.rules.to_vec();
                crate::rulesets::bind_annotations(&mut fresh, &set);
                assert_eq!(&program.rules_with(Some(&set))[..], &fresh[..]);
            }
        }
    }

    /// Ordinary writes each read the declarations and share the first binding
    /// while the asserted annotation set stays equal.
    #[test]
    fn ql_annotation_binding_is_reused_by_ordinary_writes() {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let program = Program::compile(&Ruleset::Owl2Ql.into(), &|term| tx.intern(term));
        let id = |iri| tx.intern(NamedNodeRef::new_unchecked(iri).into()).raw();
        let [a, b, c, d, p, o] = ["urn:a", "urn:b", "urn:c", "urn:d", "urn:p", "urn:o"].map(id);
        tx.insert_encoded(encode([a, p, o]).in_default_graph());
        tx.commit().unwrap();
        ANNOTATION_SCANS.set(0);
        ANNOTATION_BINDS.set(0);
        for subject in [b, c, d] {
            let mut tx = engine.transaction();
            tx.insert_encoded(encode([subject, p, o]).in_default_graph());
            maintain(&program, None, &mut tx, crate::eval::NEVER).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(ANNOTATION_SCANS.get(), 3);
        assert_eq!(ANNOTATION_BINDS.get(), 1);
    }

    /// The reopen verdict for each built-in program must agree with the gate that
    /// lets the engine act on an `owl:sameAs` and report literal equality. User
    /// rules can supply the whole equality module to a program without it.
    #[test]
    fn the_reopen_verdict_follows_the_compiled_equality_gate() {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let tx = engine.transaction();
        for ruleset in ALL {
            let expected = match ruleset {
                Ruleset::Rdfs | Ruleset::RdfsFull | Ruleset::Owl2Ql => false,
                Ruleset::RdfsPlus | Ruleset::OwlHorst | Ruleset::Owl2Rl => true,
            };
            let program = RuleProgram::builtin(ruleset);
            let verdict = program.may_equate_literals();
            assert_eq!(verdict, expected, "{}", ruleset.name());
            let compiled = Program::compile(&program, &|term| tx.intern(term));
            assert_eq!(
                verdict,
                compiled.same_as.is_some(),
                "{}: compiled engine gate",
                ruleset.name()
            );
        }

        let user = Arc::new(UserRules::n3("equality.n3", EQUALITY_RULES_N3).unwrap());
        let ql = RuleProgram::new(Some(Ruleset::Owl2Ql), Some(user)).unwrap();
        let compiled = Program::compile(&ql, &|term| tx.intern(term));
        assert!(
            compiled.same_as.is_some(),
            "OWL 2 QL with user equality rules"
        );
        assert!(
            ql.may_equate_literals(),
            "OWL 2 QL with user equality rules"
        );
    }
}
