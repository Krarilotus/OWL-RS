//! Inconsistencies OWL 2 QL can state, under the `owl2-ql` ruleset: a commit that makes the
//! data inconsistent is refused, and data loaded past the commit gates are found
//! inconsistent at their rebuild, the store is in quarantine, and no read is told
//! `complete` (an inconsistent ontology entails every answer). The empty `owl:Thing` is
//! checked under `owl2-rl` too.
//!
//! Spec: OWL 2 Direct Semantics §2.5: an ontology is consistent if a model of it exists.
//! §2.2: the object domain ΔI is a nonempty set, `(owl:Thing)C = ΔI`, `(owl:Nothing)C = ∅`.
//! Each case below is an OWL 2 QL ontology (OWL 2 Profiles §3.2.3, §3.2.5) with no model:
//! - `SubClassOf(:A ObjectComplementOf(:B))` (a `superObjectComplementOf`, §3.2.3) with
//!   `:x` in `:A` and `:B`: Table 4 gives `ObjectComplementOf(CE)` as `ΔI \ (CE)C`, so
//!   Table 5's `(:A)C ⊆ ΔI \ (:B)C` fails for `:x`.
//! - `EquivalentClasses(owl:Thing owl:Nothing)` (§3.2.5, both are classes): Table 5 needs
//!   `ΔI = ∅`, which §2.2 rules out, whatever individuals there are.
//! - `DisjointClasses(:A :B :D)` (n-ary, §3.2.5) with `:x` in `:A` and `:B`: Table 5 needs
//!   `(:A)C ∩ (:B)C = ∅`.
//! - `DisjointObjectProperties(:p :q :r)` (n-ary, §3.2.5) with `:x :p :y` and `:x :q :y`:
//!   Table 6 needs `(:p)OP ∩ (:q)OP = ∅`.
//!
//! And annotation properties: annotations "have no semantic meaning in OWL 2" (Direct
//! Semantics §1), but the `owl2-ql` rules read an annotation property's statements (its
//! assertions, domain, range and sub-property statements) as any property's, as v1.5.0 did
//! (docs/spec/reasoning-semantics.md, the `owl2-ql` row), and so does the OWL 2 QL consistency
//! assessment, which reads the data as if no property were declared an annotation property. So
//! its domain types its subjects, and a clash through one is found as any other.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    CancellationToken, ConsistencyStatus, MutationCommand, MutationError, MutationPipeline,
    MutationTicket, QlRewritingMode, RejectKind, Requester, SparqlQueryRequest,
    SparqlUpdateRequest, StatementOp, StatementsRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// The cases: a name, the data, and an assertion no statement of the data states (so a
/// consistent store answers `false`), which the inconsistent data entail.
const CLASHES: [(&str, &str, &str); 3] = [
    (
        "complement on the right of a subclass axiom",
        ":A rdfs:subClassOf [ owl:complementOf :B ] . :x a :A , :B . :y a :C .",
        ":y a :D",
    ),
    (
        "owl:Thing equivalent to owl:Nothing, no individual",
        "owl:Thing owl:equivalentClass owl:Nothing .",
        ":y a :D",
    ),
    (
        "owl:Thing equivalent to owl:Nothing, an individual of an undeclared class",
        "owl:Thing owl:equivalentClass owl:Nothing . :y a :C .",
        ":y a :D",
    ),
];

/// [`CLASHES`]' kind, through n-ary disjointness: lists the `owl2-ql` closure doesn't read yet.
const N_ARY_CLASHES: [(&str, &str, &str); 2] = [
    (
        "three disjoint classes",
        "[] a owl:AllDisjointClasses ; owl:members ( :A :B :D ) . :x a :A , :B . :y a :C .",
        ":y a :E",
    ),
    (
        "three disjoint object properties",
        "[] a owl:AllDisjointProperties ; owl:members ( :p :q :r ) . \
         :p a owl:ObjectProperty . :q a owl:ObjectProperty . :r a owl:ObjectProperty . \
         :x :p :y ; :q :y . :y a :C .",
        ":y a :E",
    ),
];

/// The same axioms where no individual meets the clash: each has a model, so the commit is
/// applied, the store is consistent, and the read keeps its status.
const CONTROLS: [(&str, &str, &str); 3] = [
    (
        "complement, members apart",
        ":A rdfs:subClassOf [ owl:complementOf :B ] . :x a :A . :z a :B . :y a :C .",
        ":y a :C",
    ),
    (
        "three disjoint classes, members apart",
        "[] a owl:AllDisjointClasses ; owl:members ( :A :B :D ) . :x a :A . :z a :B . :y a :C .",
        ":y a :C",
    ),
    (
        "three disjoint object properties, pairs apart",
        "[] a owl:AllDisjointProperties ; owl:members ( :p :q :r ) . \
         :p a owl:ObjectProperty . :q a owl:ObjectProperty . :r a owl:ObjectProperty . \
         :x :p :y . :z :q :y . :y a :C .",
        ":y a :C",
    ),
];

/// An annotation property's domain or range (`:note`, declared one) that, read as an object
/// property's as the `owl2-ql` rules and the assessment read it, puts `:alice` (a `:Person`) in `:Doc`, and so into
/// a clash where `:Doc` is disjoint from `:Person`. (In OWL 2 each has a model in which `:alice`
/// isn't a `:Doc`.)
const ANNOTATION_AXIOMS: [(&str, &str); 3] = [
    (
        "an annotation domain beside a disjointness",
        ":note a owl:AnnotationProperty ; rdfs:domain :Doc . :Doc a owl:Class . :Person a owl:Class . \
         :Doc owl:disjointWith :Person . :alice a :Person ; :note \"x\" .",
    ),
    (
        "an annotation domain beside a complement",
        ":note a owl:AnnotationProperty ; rdfs:domain :Doc . :Doc a owl:Class . :Person a owl:Class . \
         :Doc rdfs:subClassOf [ owl:complementOf :Person ] . :alice a :Person ; :note \"x\" .",
    ),
    (
        "an annotation range beside a disjointness",
        ":note a owl:AnnotationProperty ; rdfs:range :Doc . :Doc a owl:Class . :Person a owl:Class . \
         :Doc owl:disjointWith :Person . :alice a :Person . :bob :note :alice .",
    ),
];

fn store(ql: QlRewritingMode) -> Arc<StoreService> {
    Arc::new(
        StoreService::new(StoreConfig {
            ql_rewriting: ql,
            ..crate::support::in_memory_store_config()
                .with_ql_consistency(nrese_store::QlConsistency::On)
        })
        .expect("store"),
    )
}

fn pipeline(store: &Arc<StoreService>, mode: ReasoningMode) -> MutationPipeline {
    MutationPipeline::new(
        Arc::clone(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    )
}

/// Design §2.3.1 allows a clash certificate drawn from the premise's local
/// support. An unrelated assertion provides no evidence for this clash.
#[test]
fn a_refused_fact_write_names_only_its_clash() {
    use std::fmt::Write as _;
    let store = store(QlRewritingMode::Auto);
    let writer = pipeline(&store, ReasoningMode::Owl2Ql);
    let mut data = ":A a owl:Class . :B a owl:Class . :A owl:disjointWith :B .".to_owned();
    for i in 0..1000 {
        write!(data, " :i{i} a :A .").unwrap();
    }
    assert_eq!(commit(&writer, &data), "applied");
    let request = SparqlUpdateRequest::new(format!("{PREFIXES} INSERT DATA {{ :i0 a :B }}"));
    let result = writer.apply(
        MutationCommand::Update(request),
        &Requester::all(),
        &MutationTicket::new(),
    );
    let Err(MutationError::Rejected(reject)) = result else {
        panic!("{result:?}")
    };
    let evidence = &reject
        .explanation
        .as_ref()
        .expect("an OWL certificate")
        .evidence;
    let source = "<http://example.com/i0>";
    assert_eq!(
        evidence.iter().filter(|row| row.subject == source).count(),
        2
    );
    assert!(
        evidence
            .iter()
            .any(|row| row.predicate.ends_with("disjointWith>"))
    );
    assert!(evidence.len() <= 8, "{} premises", evidence.len());
}

/// A commit's outcome: `applied`, `refused` as inconsistent, `refused by a rule check` (a
/// clash the closure's checks find where the assessment doesn't), or `failed` with any other
/// error.
fn commit(pipeline: &MutationPipeline, data: &str) -> String {
    apply(pipeline, &format!("INSERT DATA {{ {data} }}"))
}

/// [`commit`] of `update`, an update request without prefixes.
fn apply(pipeline: &MutationPipeline, update: &str) -> String {
    match pipeline.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{update}"))),
        &Requester::all(),
        &MutationTicket::new(),
    ) {
        Ok(_) => "applied".to_owned(),
        Err(MutationError::Rejected(r)) if r.kind == RejectKind::Inconsistent => {
            "refused".to_owned()
        }
        Err(MutationError::Rejected(r)) if r.kind == RejectKind::RulePolicy => {
            "refused by a rule check".to_owned()
        }
        Err(e) => format!("failed: {e:?}"),
    }
}

/// What the store says of a read of `ASK { question }`: the answer and the status word an
/// HTTP read is told (`NRESE-Completeness`; a read with no status is told `complete`).
fn read(store: &StoreService, question: &str) -> String {
    let request = SparqlQueryRequest::all(format!("{PREFIXES}ASK {{ {question} }}"));
    let result = store.execute_query(&request).expect("query");
    let answer = String::from_utf8_lossy(&result.payload)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .contains("\"boolean\":true");
    let word = result
        .completeness
        .as_ref()
        .map_or("complete", |claim| claim.as_str());
    format!("{answer}, {word}")
}

/// `data` loaded past the commit gates into a store reasoning in `mode` (as
/// `nrese-server load` and a start-up rebuild see them) and rebuilt: the store's verdict,
/// whether it is in quarantine, and what a read of `question` is told.
fn loaded(mode: ReasoningMode, ql: QlRewritingMode, data: &str, question: &str) -> String {
    let (store, _reasoning) = rebuilt(mode, ql, data);
    let verdict = match store.consistency() {
        ConsistencyStatus::Consistent => "consistent",
        ConsistencyStatus::Inconsistent { .. } => "inconsistent",
        ConsistencyStatus::Undecided { .. } => "undecided",
        _ => "other",
    };
    format!(
        "{verdict}, quarantined {}, read {}",
        store.is_quarantined(),
        read(&store, question)
    )
}

/// `data` loaded past the commit gates into a store reasoning in `mode` and rebuilt, with its
/// commits' pipeline.
fn rebuilt(
    mode: ReasoningMode,
    ql: QlRewritingMode,
    data: &str,
) -> (Arc<StoreService>, MutationPipeline) {
    let store = store(ql);
    let reasoning = pipeline(&store, mode);
    crate::support::load_past_the_pipeline(&store, &format!("{PREFIXES}{data}"));
    store.rematerialise(program(mode)).expect("rebuilt");
    (store, reasoning)
}

fn program(mode: ReasoningMode) -> nrese_reasoner::RuleProgram {
    ReasonerConfig::for_mode(mode)
        .materialised_program()
        .expect("a materialised program")
}

/// Spec (module docs): each OWL 2 QL ontology without a model is refused as a commit, and,
/// loaded past the gates, is found inconsistent at its rebuild, puts the store in quarantine,
/// and no read is told `complete`: the read below answers `false` to an assertion the data
/// entail.
#[test]
fn an_inconsistency_owl2_ql_states_is_found() {
    found_inconsistent(ReasoningMode::Owl2Ql, &CLASHES);
}

/// Spec (module docs): as [`an_inconsistency_owl2_ql_states_is_found`], for n-ary
/// `DisjointClasses` and `DisjointObjectProperties` (Direct Semantics Tables 5 and 6).
#[test]
fn an_n_ary_disjointness_owl2_ql_states_is_found() {
    found_inconsistent(ReasoningMode::Owl2Ql, &N_ARY_CLASHES);
}

/// Spec: under `owl2-rl`'s semantics, the OWL 2 RDF-Based Semantics, the universe `IR` is a
/// non-empty set (RDF 1.1 Semantics §5), `ICEXT(I(owl:Thing)) = IR` and
/// `ICEXT(I(owl:Nothing)) = ∅` (OWL 2 RDF-Based Semantics, Table 5.2), and
/// `owl:equivalentClass` makes two classes' extensions equal (§5.9): so
/// `owl:Thing owl:equivalentClass owl:Nothing` has no model, with or without individuals. It
/// is refused as a commit, and found inconsistent when loaded, with no read told `complete`.
#[test]
fn an_empty_owl_thing_is_found_under_owl2_rl() {
    // The two `owl:Thing ≡ owl:Nothing` cases of [`CLASHES`].
    found_inconsistent(ReasoningMode::Owl2Rl, &CLASHES[1..]);
}

/// Spec: a refused write's report names the violated rule and says what its violation means
/// (docs/ops/http-api.md, "Reasoner Reject": `cax-dw (an instance of two disjoint classes)`).
/// For an empty `owl:Thing`, QL identifies the violated constraint in its certificate and RL
/// names the rule `cls-thing-empty`.
#[test]
fn a_refused_empty_owl_thing_says_what_it_means() {
    for mode in [ReasoningMode::Owl2Ql, ReasoningMode::Owl2Rl] {
        let store = store(QlRewritingMode::Auto);
        let result = pipeline(&store, mode).apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!(
                "{PREFIXES}INSERT DATA {{ owl:Thing owl:equivalentClass owl:Nothing . }}"
            ))),
            &Requester::all(),
            &MutationTicket::new(),
        );
        let reject = match result {
            Err(MutationError::Rejected(reject)) => reject,
            other => panic!("{mode:?}: not refused: {other:?}"),
        };
        if mode == ReasoningMode::Owl2Ql {
            let certificate = reject.explanation.as_ref().expect("an OWL certificate");
            assert!(
                certificate.violated_constraint.contains("empty")
                    && certificate.violated_constraint.contains("Thing"),
                "{certificate:?}"
            );
            continue;
        }
        let meaning = reject
            .detail
            .split_once("cls-thing-empty (")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(meaning, _)| meaning.to_owned());
        assert!(
            meaning
                .as_deref()
                .is_some_and(|m| m.contains("owl:Thing") && m.contains("owl:Nothing")),
            "{mode:?}: {}",
            reject.detail
        );
    }
}

/// Each case, under `mode`, refused as a commit, and found inconsistent when loaded, with no
/// read told `complete`.
fn found_inconsistent(mode: ReasoningMode, cases: &[(&str, &str, &str)]) {
    let mut wrong = Vec::new();
    for &(name, data, question) in cases {
        let store = store(QlRewritingMode::Auto);
        let committed = commit(&pipeline(&store, mode), data);
        if committed != "refused" {
            wrong.push(format!("{name}, committed: {committed}"));
        }
        for ql in [QlRewritingMode::Auto, QlRewritingMode::On] {
            let found = loaded(mode, ql, data, question);
            if found != "inconsistent, quarantined true, read false, sound-only" {
                wrong.push(format!("{name}, loaded, {ql:?}: {found}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (module docs): the same axioms with no individual meeting the clash have a model, so
/// the commit is applied and, loaded, the store is consistent, not in quarantine, and a read
/// of an asserted membership is `true`. (The read's status word isn't this test's subject:
/// it depends on what else the store holds, as other tests state.)
#[test]
fn the_same_axioms_without_a_clash_stay_consistent() {
    let mut wrong = Vec::new();
    for (name, data, question) in CONTROLS {
        let store = store(QlRewritingMode::Auto);
        let committed = commit(&pipeline(&store, ReasoningMode::Owl2Ql), data);
        if committed != "applied" {
            wrong.push(format!("{name}, committed: {committed}"));
        }
        for ql in [QlRewritingMode::Auto, QlRewritingMode::On] {
            let found = loaded(ReasoningMode::Owl2Ql, ql, data, question);
            if !found.starts_with("consistent, quarantined false, read true, ") {
                wrong.push(format!("{name}, loaded, {ql:?}: {found}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (module docs): under `owl2-ql` the rules, and the assessment with them, read each of
/// [`ANNOTATION_AXIOMS`] as an object property's domain or range, so `:alice a :Doc` follows,
/// and with it a clash, beside a disjointness or a complement alike: each is found as
/// [`an_inconsistency_owl2_ql_states_is_found`] states, with `:alice a :Asked` (no statement
/// of the data, nor a rule, gives it) the entailed assertion a read answers `false`.
#[test]
fn an_annotation_propertys_domain_and_range_clash_as_any_propertys_under_owl2_ql() {
    let cases = ANNOTATION_AXIOMS.map(|(name, data)| (name, data, ":alice a :Asked"));
    found_inconsistent(ReasoningMode::Owl2Ql, &cases);
}

/// Spec: what keeps its meaning beside
/// [`an_annotation_propertys_domain_and_range_clash_as_any_propertys_under_owl2_ql`].
/// Under `owl2-ql` an object property's domain (`ObjectPropertyDomain`, Direct Semantics
/// Table 6) and an undeclared property's (which the OWL reader reads as an object property's)
/// type its subject: `:alice a :Doc` is read `true`. Under `owl2-rl` (RDF-Based Semantics,
/// where `rdfs:domain` and `rdfs:range` hold for every property: RDFS entailment patterns
/// rdfs2 and rdfs3) each of [`ANNOTATION_AXIOMS`] is refused.
#[test]
fn other_properties_domains_keep_their_meaning() {
    let mut wrong = Vec::new();
    for (name, data) in [
        (
            "an object property's domain",
            ":note a owl:ObjectProperty ; rdfs:domain :Doc . :alice :note :x .",
        ),
        (
            "an undeclared property's domain",
            ":note rdfs:domain :Doc . :alice :note :x .",
        ),
    ] {
        let store = store(QlRewritingMode::Auto);
        let committed = commit(&pipeline(&store, ReasoningMode::Owl2Ql), data);
        let after = read(&store, ":alice a :Doc");
        if committed != "applied" || !after.starts_with("true, ") {
            wrong.push(format!("{name}, committed: {committed}, read {after}"));
        }
    }
    for (name, data) in ANNOTATION_AXIOMS {
        let store = store(QlRewritingMode::Auto);
        let committed = commit(&pipeline(&store, ReasoningMode::Owl2Rl), data);
        if committed != "refused" {
            wrong.push(format!("owl2-rl, {name}, committed: {committed}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Each `owl2-ql` rule beside `prp-dom` / `prp-rng` that can consume what the OWL reader reads
/// as an annotation: an annotation property's assertion (`:x :note :v`), its domain or range,
/// or an `rdfs:subPropertyOf` with an annotation property at either end. `:note` is declared
/// an annotation property, `:p` and `:q` object properties. The case's name is the rule; the
/// question (where there is one) is a consequence only reading the annotation as an axiom
/// gives; where there is none, the rule is a check the data fails read that way. The last
/// four each reach the closure through one of those positions alone (a domain or range's
/// subject; a sub-property statement's subject; its object), so each position is stated on
/// its own.
const ANNOTATION_READINGS: [(&str, &str, Option<&str>); 18] = [
    (
        "prp-spo1",
        ":note rdfs:subPropertyOf :q . :x :note :v .",
        Some(":x :q :v"),
    ),
    (
        "prp-eqp1",
        ":note owl:equivalentProperty :q . :x :note :v .",
        Some(":x :q :v"),
    ),
    (
        "prp-eqp2",
        ":q owl:equivalentProperty :note . :x :note :v .",
        Some(":x :q :v"),
    ),
    (
        "prp-inv1",
        ":note owl:inverseOf :q . :x :note :v .",
        Some(":v :q :x"),
    ),
    (
        "prp-inv2",
        ":q owl:inverseOf :note . :x :note :v .",
        Some(":v :q :x"),
    ),
    (
        "prp-symp",
        ":note a owl:SymmetricProperty . :x :note :v .",
        Some(":v :note :x"),
    ),
    (
        "prp-asyp",
        ":note a owl:AsymmetricProperty . :x :note :v . :v :note :x .",
        None,
    ),
    (
        "prp-irp",
        ":note a owl:IrreflexiveProperty . :x :note :x .",
        None,
    ),
    (
        "prp-pdw",
        ":note owl:propertyDisjointWith :q . :x :note :v ; :q :v .",
        None,
    ),
    (
        "cls-svf2",
        "[ a owl:Restriction ; owl:onProperty :note ; owl:someValuesFrom owl:Thing ] \
         rdfs:subClassOf :D . :x :note :v .",
        Some(":x a :D"),
    ),
    (
        "scm-spo",
        ":p rdfs:subPropertyOf :note . :note rdfs:subPropertyOf :q . :x :p :v .",
        Some(":x :q :v"),
    ),
    (
        "scm-eqp2",
        ":p rdfs:subPropertyOf :note . :note rdfs:subPropertyOf :p . :x :p :v .",
        Some(":x :note :v"),
    ),
    (
        "scm-dom2",
        ":note rdfs:domain :Doc . :p rdfs:subPropertyOf :note . :x :p :v .",
        Some(":x a :Doc"),
    ),
    (
        "scm-rng2",
        ":note rdfs:range :Doc . :p rdfs:subPropertyOf :note . :x :p :v .",
        Some(":v a :Doc"),
    ),
    (
        "scm-dom1",
        ":note rdfs:domain :Doc . :Doc rdfs:subClassOf :Top .",
        Some(":note rdfs:domain :Top"),
    ),
    (
        "scm-rng1",
        ":note rdfs:range :Doc . :Doc rdfs:subClassOf :Top .",
        Some(":note rdfs:range :Top"),
    ),
    (
        "scm-spo, from an annotation property",
        ":note rdfs:subPropertyOf :p . :p rdfs:subPropertyOf :q .",
        Some(":note rdfs:subPropertyOf :q"),
    ),
    (
        "prp-spo1, into an annotation property",
        ":p rdfs:subPropertyOf :note . :x :p :v .",
        Some(":x :note :v"),
    ),
];

/// Spec (module docs): under `owl2-ql` the rules, and the assessment with them, read each of
/// [`ANNOTATION_READINGS`] as an axiom, whether or not `:note` is declared an annotation
/// property. A case with a question is applied as a commit, and its question is read `true`;
/// the three checks (`prp-asyp`, `prp-irp`, `prp-pdw`) are refused as inconsistent. Loaded past
/// the gates and rebuilt, with the QL rewriting on or as configured, a question is read `true`
/// again, and the three checks' data are found inconsistent and held in quarantine, the others
/// not. Each case, committed or loaded, is told the same with the declaration as without it,
/// but for a read's status word, which marks reads that may return the rules' copies of
/// annotation statements (reasoning-semantics.md, "Annotations the rules copy").
#[test]
fn each_owl2_ql_rule_reads_an_annotation_property_as_any_property() {
    let objects = ":p a owl:ObjectProperty . :q a owl:ObjectProperty . ";
    let mut wrong = Vec::new();
    for (rule, data, question) in ANNOTATION_READINGS {
        let asked = question.unwrap_or(":nothing a :Asked");
        let mut told = Vec::new();
        for declaration in ["", ":note a owl:AnnotationProperty . "] {
            let data = format!("{declaration}{objects}{data}");
            let store = store(QlRewritingMode::Auto);
            let committed = commit(&pipeline(&store, ReasoningMode::Owl2Ql), &data);
            let after = read(&store, asked);
            let (outcome, answer) = match question {
                Some(_) => ("applied", "true, "),
                None => ("refused", "false, "),
            };
            if committed != outcome || !after.starts_with(answer) {
                wrong.push(format!(
                    "{rule} {declaration}, committed: {committed}, read {after}"
                ));
            }
            let mut found = Vec::new();
            for ql in [QlRewritingMode::Auto, QlRewritingMode::On] {
                let loaded = loaded(ReasoningMode::Owl2Ql, ql, &data, asked);
                let held = format!(
                    "quarantined {}, read {}, ",
                    question.is_none(),
                    question.is_some()
                );
                if !loaded.contains(&held) {
                    wrong.push(format!("{rule} {declaration}, loaded, {ql:?}: {loaded}"));
                }
                found.push(loaded);
            }
            // Each outcome without its read's status word, the last of its words.
            let unmarked = |told: &str| {
                told.rsplit_once(", ")
                    .map_or(told, |(rest, _)| rest)
                    .to_owned()
            };
            told.push((
                committed,
                unmarked(&after),
                found.iter().map(|f| unmarked(f)).collect::<Vec<_>>(),
            ));
        }
        if told[0] != told[1] {
            wrong.push(format!("{rule}: undeclared, declared: {told:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A property's domain, with `:alice` using it: `:alice a :Doc` follows whether or not `:note`
/// is declared an annotation property, as the `owl2-ql` rules read its domain as any property's.
const UNDECLARED_DOMAIN: &str = ":note rdfs:domain :Doc . :alice :note :x .";
const DECLARATION: &str = ":note a owl:AnnotationProperty .";

/// Spec (module docs): both closures the equality diagnostic compares hold the membership an
/// annotation property's domain gives, as they hold an undeclared property's: two assertions
/// and the membership, or, with the declaration, three assertions and the membership.
#[test]
fn the_ql_equality_diagnostic_counts_an_annotation_domains_membership() {
    let ruleset = nrese_reasoner::rulesets::Ruleset::Owl2Ql;
    for (case, declaration, facts) in [("undeclared", "", 3), ("annotation", DECLARATION, 4)] {
        let store = store(QlRewritingMode::Auto);
        crate::support::load_past_the_pipeline(
            &store,
            &format!("{PREFIXES}{UNDECLARED_DOMAIN} {declaration}"),
        );
        let report = store.equality_report(ruleset);
        assert!(
            report.contains(&format!("replicated closure {facts} facts ")),
            "{case}: {report}"
        );
        assert!(
            report.contains(&format!("representatives {facts} facts ")),
            "{case}: {report}"
        );
    }
}

/// Whether `ASK { question }` holds with `pending` (an update) pending in a client transaction.
fn ask_pending(store: &StoreService, pending: &str, question: &str) -> bool {
    let request = SparqlQueryRequest::all(format!("{PREFIXES}ASK {{ {question} }}"));
    let prepared = store.prepare_query(&request).expect("prepared");
    let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(format!(
        "{PREFIXES}{pending}"
    )))];
    let mut out = Vec::new();
    store
        .run_query_pending(
            &StatementsRequest::new(ops),
            &prepared,
            &CancellationToken::new(),
            &mut out,
        )
        .expect("pending query");
    String::from_utf8_lossy(&out)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .contains("\"boolean\":true")
}

/// Spec (module docs): a read inside a transaction answers by the transaction's own state, and
/// under `owl2-ql` a declaration of `:note` takes no membership away. Over committed
/// [`UNDECLARED_DOMAIN`], `:alice a :Doc` is `true` outside the transaction and inside it with a
/// declaration of `:note` pending; over the declaration committed too, it is `true` outside
/// and inside it with the declaration's retraction pending.
#[test]
fn a_transaction_reads_an_annotation_domain_as_any_domain() {
    let mut wrong = Vec::new();
    let store = store(QlRewritingMode::Auto);
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let committed = commit(&reasoning, UNDECLARED_DOMAIN);
    let (outside, inside) = (
        read(&store, ":alice a :Doc"),
        ask_pending(
            &store,
            &format!("INSERT DATA {{ {DECLARATION} }}"),
            ":alice a :Doc",
        ),
    );
    if committed != "applied" || !outside.starts_with("true, ") || !inside {
        wrong.push(format!(
            "declaration pending: committed {committed}, outside {outside}, inside {inside}"
        ));
    }
    let committed = commit(&reasoning, DECLARATION);
    let (outside, inside) = (
        read(&store, ":alice a :Doc"),
        ask_pending(
            &store,
            &format!("DELETE DATA {{ {DECLARATION} }}"),
            ":alice a :Doc",
        ),
    );
    if committed != "applied" || !outside.starts_with("true, ") || !inside {
        wrong.push(format!(
            "retraction pending: committed {committed}, outside {outside}, inside {inside}"
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: pending statements read the committed closure; their inferences wait for the commit
/// (`run_query_pending`). Removing one graph's copy of a declaration that another graph still
/// asserts leaves a pending assertion visible and its domain inference absent, just as with
/// the pending assertion alone.
#[test]
fn pending_removal_of_a_duplicate_declaration_keeps_the_committed_closure() {
    let store = store(QlRewritingMode::Auto);
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    assert_eq!(
        commit(
            &reasoning,
            &format!("{DECLARATION} GRAPH :copy {{ {DECLARATION} }} :p rdfs:domain :Kind ."),
        ),
        "applied"
    );
    let assertion = "INSERT DATA { :new :p :o }";
    for (case, pending) in [
        ("assertion alone", assertion.to_owned()),
        (
            "one declaration removed",
            format!("DELETE DATA {{ GRAPH :copy {{ {DECLARATION} }} }} ; {assertion}"),
        ),
    ] {
        assert!(
            ask_pending(&store, &pending, ":new :p :o"),
            "{case}: assertion"
        );
        assert!(
            !ask_pending(&store, &pending, ":new a :Kind"),
            "{case}: inferred membership must wait until commit"
        );
    }
}

/// Spec (module docs): a replica answers as its primary at each revision it has taken. Under
/// `owl2-ql` a primary commits [`UNDECLARED_DOMAIN`], then the declaration of `:note`, then its
/// retraction, and `:alice a :Doc` is `true` after each; a replica that takes the primary's
/// records after each commit answers as the primary each time.
#[test]
fn a_replica_follows_its_primary_across_a_declaration() {
    let (at, follows) = (
        tempfile::tempdir().expect("dir"),
        tempfile::tempdir().expect("dir"),
    );
    let on_disk = |dir: &std::path::Path, replica: bool| {
        let store = Arc::new(
            StoreService::new(StoreConfig {
                replica,
                ..StoreConfig::on_disk(dir).with_ql_consistency(nrese_store::QlConsistency::On)
            })
            .expect("store"),
        );
        let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
        (store, reasoning)
    };
    let (primary, reasoning) = on_disk(at.path(), false);
    let (replica, _following) = on_disk(follows.path(), true);
    let mut wrong = Vec::new();
    for (step, data, expected) in [
        (
            "the domain",
            format!("INSERT DATA {{ {UNDECLARED_DOMAIN} }}"),
            "true, ",
        ),
        (
            "the declaration",
            format!("INSERT DATA {{ {DECLARATION} }}"),
            "true, ",
        ),
        (
            "its retraction",
            format!("DELETE DATA {{ {DECLARATION} }}"),
            "true, ",
        ),
    ] {
        reasoning
            .apply(
                MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{data}"))),
                &Requester::all(),
                &MutationTicket::new(),
            )
            .unwrap_or_else(|error| panic!("{step}: {error}"));
        let after = replica.current_revision();
        let batch = primary.replication_log(after, 1 << 20).expect("log");
        let expected_log = nrese_store::LogExpectation {
            after,
            records: batch.records as u64,
            last: batch.last,
            terms: None,
        };
        let stop = nrese_exec::stop::StopSource::new(None, None);
        replica
            .apply_replication_log(&batch.frames, &expected_log, &stop)
            .unwrap_or_else(|error| panic!("{step}, taken: {error}"));
        let (on_primary, on_replica) = (
            read(&primary, ":alice a :Doc"),
            read(&replica, ":alice a :Doc"),
        );
        let same_revision = replica.current_revision() == primary.current_revision();
        let same_answer = on_primary.split(',').next() == on_replica.split(',').next();
        if !on_primary.starts_with(expected) || !same_answer || !same_revision {
            wrong.push(format!(
                "after {step}: primary {on_primary}, replica {on_replica}, same revision {same_revision}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (module docs, §2.2): `owl:Thing` is the whole domain and `owl:Nothing` empty, so
/// `owl:Nothing` under `owl:Thing`, a class equivalent to `owl:Thing`, and an empty class
/// under `owl:Nothing` have a model with `:x` in it. Under `owl2-ql` and `owl2-rl` the commit
/// is applied and, loaded, the store is consistent, not in quarantine, and `:x a :C` is read
/// `true`. (A guard against the empty-`owl:Thing` check firing on its near misses: it is red
/// only when that check is wrong, e.g. with its two terms swapped.)
#[test]
fn owl_thing_and_owl_nothing_in_their_own_places_stay_consistent() {
    let data = "owl:Nothing rdfs:subClassOf owl:Thing . :A owl:equivalentClass owl:Thing . \
                :B rdfs:subClassOf owl:Nothing . :C a owl:Class . :x a :A , :C .";
    let mut wrong = Vec::new();
    for mode in [ReasoningMode::Owl2Ql, ReasoningMode::Owl2Rl] {
        let store = store(QlRewritingMode::Auto);
        let committed = commit(&pipeline(&store, mode), data);
        if committed != "applied" {
            wrong.push(format!("{mode:?}, committed: {committed}"));
        }
        for ql in [QlRewritingMode::Auto, QlRewritingMode::On] {
            let found = loaded(mode, ql, data, ":x a :C");
            if !found.starts_with("consistent, quarantined false, read true, ") {
                wrong.push(format!("{mode:?}, loaded, {ql:?}: {found}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// `:note` an annotation property by inference alone (`:MyAP` under `owl:AnnotationProperty`),
/// with a domain `:alice` uses.
const INFERRED_DECLARATION: &str = ":MyAP rdfs:subClassOf owl:AnnotationProperty . \
                                    :note a :MyAP ; rdfs:domain :Doc . :alice :note :x .";

/// Spec (module docs): under `owl2-ql` an annotation property's domain types its subjects
/// however the property is declared. Over committed [`INFERRED_DECLARATION`], `:alice a :Doc`
/// is read `true`; it stays `true` after committing [`DECLARATION`], whose statement the
/// closure already held, and after retracting it again, while the closure still infers it.
#[test]
fn an_annotation_domain_types_whether_its_declaration_is_asserted_or_inferred() {
    let store = store(QlRewritingMode::Auto);
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let mut wrong = Vec::new();
    for (step, update, read_true) in [
        (
            "inferred only",
            format!("INSERT DATA {{ {INFERRED_DECLARATION} }}"),
            true,
        ),
        ("asserted", format!("INSERT DATA {{ {DECLARATION} }}"), true),
        (
            "retracted, still inferred",
            format!("DELETE DATA {{ {DECLARATION} }}"),
            true,
        ),
    ] {
        let committed = apply(&reasoning, &update);
        let after = read(&store, ":alice a :Doc");
        if committed != "applied" || !after.starts_with(&format!("{read_true}, ")) {
            wrong.push(format!("{step}: committed {committed}, read {after}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (the commit gate: in quarantine a commit is refused for a clash of its own and applied
/// without one, as `mutation_pipeline_tests` states; the module docs for how the `owl2-ql`
/// rules read an annotation property's statements): under `owl2-ql`, over a store in
/// quarantine (`:x` in the disjoint `:A` and `:B`, loaded past the gates), each commit below is
/// refused when it brings a clash and applied when it doesn't, whatever annotation property it
/// declares or retracts: a clash (`:alice` in `:Doc`, disjoint from her `:Person`) alone or with
/// an unrelated declaration; a declaration of `:note` used at once, whose domain still types
/// `:alice` a `:Doc`; the retraction of an irreflexive `:note`'s declaration, whose
/// `:y :note :y` clashed before as after (the assessment reads it alike either way), so that
/// clash is not the commit's own; and,
/// where `:alice a :Doc` clashes both asserted and derived (`:wrote`'s domain), its retraction
/// alone, with an unrelated declaration, or with an unrelated retraction: the fact stays derived,
/// so the clash held before and is not the commit's own.
#[test]
fn a_redeclaring_commit_in_quarantine_is_judged_by_its_own_clashes() {
    let disjoint = ":Doc owl:disjointWith :Person . :alice a :Person . ";
    let derived_clash = format!("{disjoint}:alice a :Doc ; :wrote :w . :wrote rdfs:domain :Doc . ");
    let derived_clash = derived_clash.as_str();
    let mut wrong = Vec::new();
    for (name, base, update, outcome) in [
        (
            "a clash",
            disjoint.to_owned(),
            "INSERT DATA { :alice a :Doc . }",
            "refused",
        ),
        (
            "a clash and a declaration",
            disjoint.to_owned(),
            "INSERT DATA { :alice a :Doc . :other a owl:AnnotationProperty . }",
            "refused",
        ),
        (
            "a declaration used at once",
            format!("{disjoint}:note rdfs:domain :Doc ."),
            "INSERT DATA { :note a owl:AnnotationProperty . :alice :note \"x\" . }",
            "refused",
        ),
        (
            "a retraction",
            ":note a owl:AnnotationProperty , owl:IrreflexiveProperty . :y :note :y .".to_owned(),
            "DELETE DATA { :note a owl:AnnotationProperty . }",
            "applied",
        ),
        (
            "a fact retracted and still derived",
            derived_clash.to_owned(),
            "DELETE DATA { :alice a :Doc . }",
            "applied",
        ),
        (
            "a fact retracted and still derived, and a declaration",
            derived_clash.to_owned(),
            "DELETE DATA { :alice a :Doc . } ; INSERT DATA { :other a owl:AnnotationProperty . }",
            "applied",
        ),
        (
            "a fact retracted and still derived, and a retraction",
            format!("{derived_clash}:other a owl:AnnotationProperty ."),
            "DELETE DATA { :alice a :Doc . :other a owl:AnnotationProperty . }",
            "applied",
        ),
    ] {
        let (store, reasoning) = rebuilt(
            ReasoningMode::Owl2Ql,
            QlRewritingMode::Auto,
            &format!(":A owl:disjointWith :B . :x a :A , :B . {base}"),
        );
        if !store.is_quarantined() {
            wrong.push(format!("{name}: setup: not in quarantine"));
            continue;
        }
        let committed = apply(&reasoning, update);
        if committed != outcome {
            wrong.push(format!("{name}: {committed}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: a commit in quarantine is refused for a clash of its own. Irreflexivity of an
/// inverse property forbids a self-edge on the named property (OWL 2 Direct Semantics,
/// Tables 3 and 6). An unrelated annotation declaration changes neither that clash nor
/// which self-edge witnesses it.
#[test]
fn a_redeclaring_commit_in_quarantine_checks_inverse_property_clashes() {
    let inverse = ":p a owl:ObjectProperty . _:inv owl:inverseOf :p ; a owl:IrreflexiveProperty .";
    let disjoint = format!(
        "{inverse} :A a owl:Class ; owl:disjointWith :B . :B a owl:Class . :old a :A , :B ."
    );
    let self_edge = format!("{inverse} :old :p :old .");
    let declare = "INSERT DATA { :note a owl:AnnotationProperty }";
    let heal = "DELETE DATA { :old a :B }";
    let clash = "INSERT DATA { :x :p :x }";
    let mut wrong = Vec::new();
    for (case, base, update, expected) in [
        ("heal only", &disjoint, heal.to_owned(), ("applied", false)),
        (
            "inverse clash alone",
            &disjoint,
            format!("{heal} ; {clash}"),
            ("refused", true),
        ),
        (
            "inverse clash with declaration",
            &disjoint,
            format!("{heal} ; {clash} ; {declare}"),
            ("refused", true),
        ),
        (
            "old inverse clash with declaration",
            &self_edge,
            declare.to_owned(),
            ("applied", true),
        ),
        (
            "different inverse clash with declaration",
            &self_edge,
            format!("DELETE DATA {{ :old :p :old }} ; {clash} ; {declare}"),
            ("refused", true),
        ),
    ] {
        let mode = ReasoningMode::Owl2Ql;
        let (store, reasoning) = rebuilt(mode, QlRewritingMode::Auto, base);
        assert!(
            store.is_quarantined(),
            "{case}: setup must be in quarantine"
        );
        let verdict = apply(&reasoning, &update);
        store.rematerialise(program(mode)).expect("rebuilt");
        let outcome = (verdict.as_str(), store.is_quarantined());
        if outcome != expected {
            wrong.push(format!("{case}: {outcome:?}, expected {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A reserved declaration changes the QL reading and needs a schema assessment. RL
/// still refutes it by treating the declaration as a class assertion in its rule closure.
#[test]
fn a_refutation_through_a_declaration_is_judged() {
    let conclusion = complement_assertion("http://www.w3.org/2002/07/owl#AnnotationProperty");
    let mut wrong = Vec::new();
    for mode in [ReasoningMode::Owl2Ql, ReasoningMode::Owl2Rl] {
        let (store, _reasoning) = rebuilt(
            mode,
            QlRewritingMode::Auto,
            ":Item owl:disjointWith owl:AnnotationProperty . :other a :Item .",
        );
        let answer = store.entails(program(mode), &conclusion);
        if !match mode {
            ReasoningMode::Owl2Ql => matches!(answer, Err(nrese_store::StoreError::Undecided(_))),
            _ => matches!(answer, Ok(nrese_store::Entailment::Entailed)),
        } {
            wrong.push(format!("{mode:?}: {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An undecided QL basis determines the answer, including its omission cause.
#[test]
fn a_complement_with_an_undecided_opposite_gives_its_cause() {
    let mode = ReasoningMode::Owl2Ql;
    let (store, _reasoning) = rebuilt(
        mode,
        QlRewritingMode::Auto,
        ":Item a owl:Class ; owl:disjointWith :Other . :Other a owl:Class .
         :p a owl:TransitiveProperty .",
    );
    let conclusion = complement_assertion("http://example.com/Item");
    let answer = store.entails(program(mode), &conclusion);
    assert!(
        matches!(&answer, Err(nrese_store::StoreError::Undecided(why))
            if why.contains("premise") && why.contains("omitted-positive")),
        "{answer:?}"
    );
}

/// Lemma S′ preserves supported entailment across an unresolved import. An
/// undeclared property's domain could instead be read as an annotation domain.
#[test]
fn ql_entailment_requires_support_that_survives_import_resolution() {
    use nrese_rdf::{NamedNode, Triple, vocab::rdf};
    use nrese_store::{Entailment, StoreError};
    let mode = ReasoningMode::Owl2Ql;
    let (store, _) = rebuilt(
        mode,
        QlRewritingMode::Auto,
        ":base a owl:Ontology ; owl:imports :unread .
         :p rdfs:domain :A .
         :A owl:disjointWith :B . :C owl:disjointWith :D .
         :other :p :b ; a :C .",
    );
    let class = |concept| {
        vec![Triple::new(
            NamedNode::new_unchecked("http://example.com/other"),
            rdf::TYPE.into_owned(),
            NamedNode::new_unchecked(concept),
        )]
    };
    let mut wrong = Vec::new();
    for (name, question, entailed) in [
        ("local type", class("http://example.com/C"), true),
        (
            "local complement",
            complement_assertion("http://example.com/D").to_vec(),
            true,
        ),
        (
            "import-sensitive domain",
            class("http://example.com/A"),
            false,
        ),
        (
            "import-sensitive complement",
            complement_assertion("http://example.com/B").to_vec(),
            false,
        ),
    ] {
        let answer = store.entails(program(mode), &question);
        let matches = if entailed {
            matches!(answer, Ok(Entailment::Entailed))
        } else {
            matches!(&answer, Err(StoreError::Undecided(why)) if why.contains("unresolved"))
        };
        if !matches {
            wrong.push(format!("{name}: {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Direct Semantics Tables 4 and 5 give the inherited type, disallow its
/// disjoint class, and make Thing hold of a name absent from all assertions.
#[test]
fn ql_class_entailment_uses_the_published_type() {
    use nrese_rdf::{NamedNode, Triple, vocab::rdf};
    use nrese_store::Entailment::{Entailed, NotEntailed};
    let mode = ReasoningMode::Owl2Ql;
    let (store, _) = rebuilt(
        mode,
        QlRewritingMode::Auto,
        ":D rdfs:subClassOf :A . :A owl:disjointWith :B . :other a :D .",
    );
    let class = |individual, concept| {
        Triple::new(
            NamedNode::new_unchecked(individual),
            rdf::TYPE.into_owned(),
            NamedNode::new_unchecked(concept),
        )
    };
    for (question, expected) in [
        (
            vec![class("http://example.com/other", "http://example.com/A")],
            Entailed,
        ),
        (
            vec![class("http://example.com/other", "http://example.com/B")],
            NotEntailed,
        ),
        (
            vec![class(
                "http://example.com/new",
                "http://www.w3.org/2002/07/owl#Thing",
            )],
            Entailed,
        ),
        (
            complement_assertion("http://example.com/B").to_vec(),
            Entailed,
        ),
        (
            complement_assertion("http://example.com/A").to_vec(),
            NotEntailed,
        ),
    ] {
        assert_eq!(
            store.entails(program(mode), &question).unwrap(),
            expected,
            "{question:?}"
        );
    }
}

/// A replica has no local QL assessment with which to refute a complement.
#[test]
fn ql_complement_refuses_on_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let mut config =
        StoreConfig::on_disk(dir.path()).with_ql_consistency(nrese_store::QlConsistency::On);
    config.process_memory_bytes = nrese_store::ProcessMemory::Bytes(0);
    let mode = ReasoningMode::Owl2Ql;
    {
        let primary = StoreService::new(config.clone()).unwrap();
        crate::support::load_past_the_pipeline(
            &primary,
            &format!("{PREFIXES} :Item a owl:Class . :other a owl:NamedIndividual ."),
        );
        primary.rematerialise(program(mode)).unwrap();
    }
    config.replica = true;
    let replica = StoreService::new(config).unwrap();
    let answer = replica.entails(
        program(mode),
        &complement_assertion("http://example.com/Item"),
    );
    assert!(
        matches!(
            answer,
            Err(nrese_store::StoreError::Configuration(_) | nrese_store::StoreError::Undecided(_))
        ),
        "{answer:?}"
    );
}

/// Reopening a QL store under memory pressure exposes an undecided basis and its cause.
#[test]
fn ql_open_with_an_assessment_memory_stop() {
    let dir = tempfile::tempdir().unwrap();
    let mut config =
        StoreConfig::on_disk(dir.path()).with_ql_consistency(nrese_store::QlConsistency::On);
    config.process_memory_bytes = nrese_store::ProcessMemory::Bytes(0);
    {
        let primary = StoreService::new(config.clone()).unwrap();
        crate::support::load_past_the_pipeline(&primary, &format!("{PREFIXES} :other a :Item ."));
        primary
            .rematerialise(program(ReasoningMode::Owl2Ql))
            .unwrap();
    }
    let reopened = StoreService::with_runtime(config, Arc::new(nrese_store::Runtime::new(1, 0)))
        .expect("a QL assessment memory stop leaves the store open");
    let publication = reopened.publication_report();
    let report = publication.claim.ql_report().expect("a QL report");
    assert_eq!(report.verdict, "undecided");
    assert_eq!(report.causes, ["assessment-memory"]);
}

/// A rebuild of an RL store with a rule clash reports the published consistency verdict.
#[test]
fn rl_rebuild_reports_its_consistency_verdict() {
    let store = store(QlRewritingMode::Auto);
    crate::support::load_past_the_pipeline(
        &store,
        &format!("{PREFIXES} :A owl:disjointWith :B . :other a :A , :B ."),
    );
    let report = store.rematerialise(program(ReasoningMode::Owl2Rl)).unwrap();
    assert_eq!(
        store.publication_report().claim.consistency(),
        ConsistencyStatus::Inconsistent {
            violations: report.violations
        },
    );
    assert_eq!(report.consistency.verdict, "inconsistent");
}

fn complement_assertion(class: &str) -> [nrese_rdf::Triple; 2] {
    let node =
        |local: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{local}"));
    let owl = |local: &str| {
        nrese_rdf::NamedNode::new_unchecked(format!("http://www.w3.org/2002/07/owl#{local}"))
    };
    let complement = nrese_rdf::BlankNode::new_unchecked("c");
    let rdf_type =
        nrese_rdf::NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    [
        nrese_rdf::Triple::new(node("other"), rdf_type, complement.clone()),
        nrese_rdf::Triple::new(
            complement,
            owl("complementOf"),
            nrese_rdf::NamedNode::new_unchecked(class),
        ),
    ]
}

/// Spec (module docs; an explanation is a derivation by the rules, the shortest one): under
/// `owl2-ql`, `:alice a :Doc` holds through `:p`, an object property with the domain `:Doc`,
/// which `:alice :p :y` gets from its inverse `:q`, and through `:note`, an annotation property
/// with the domain `:Doc` that `:alice` uses, which the rules read as any property's. Its
/// explanation is the shorter derivation, through `:alice :note :x` and `:note`'s domain, and
/// the union of its justifications holds `:note`'s domain.
#[test]
fn an_explanation_takes_its_step_through_an_annotation_propertys_domain() {
    let data = ":note a owl:AnnotationProperty ; rdfs:domain :Doc . :alice :note :x . \
                :p a owl:ObjectProperty ; owl:inverseOf :q ; rdfs:domain :Doc . \
                :q a owl:ObjectProperty . :y :q :alice .";
    let (store, _reasoning) = rebuilt(ReasoningMode::Owl2Ql, QlRewritingMode::Auto, data);
    let node =
        |local: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{local}"));
    let rdf_type =
        nrese_rdf::NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let (alice, doc) = (node("alice"), node("Doc"));
    let statement: [nrese_rdf::TermRef<'_>; 3] = [
        alice.as_ref().into(),
        rdf_type.as_ref().into(),
        doc.as_ref().into(),
    ];
    let line = |s: &str, p: &str, o: &str| format!("{s} {p} {o}");
    let use_of_note = line(
        "http://example.com/alice",
        "http://example.com/note",
        "http://example.com/x",
    );
    let domain_of_note = line(
        "http://example.com/note",
        "http://www.w3.org/2000/01/rdf-schema#domain",
        "http://example.com/Doc",
    );
    let scope = nrese_store::ReadScope::All;
    let [s, p, o] = statement;
    let steps = (store.explain_statement(program(ReasoningMode::Owl2Ql), &scope, s, p, o))
        .expect("explained")
        .expect("an explanation");
    let steps: Vec<String> = (steps.iter())
        .map(|s| line(&s.subject, &s.predicate, &s.object))
        .collect();
    assert!(
        steps.contains(&use_of_note)
            && steps.contains(&domain_of_note)
            && !(steps.iter().flat_map(|s| s.split(' '))).any(|t| t == "http://example.com/q"),
        "the explanation takes the step through :note, not through :q: {steps:#?}"
    );
    let mode = nrese_store::reasoning::JustificationMode::Union;
    let union = (store.justify_statement(program(ReasoningMode::Owl2Ql), &scope, statement, mode))
        .expect("justified")
        .expect("a justification");
    assert!(
        (union.sets.iter().flatten())
            .any(|s| line(&s.subject, &s.predicate, &s.object) == domain_of_note),
        "the union of the justifications holds :note's domain"
    );
}

/// Spec (module docs): a store's first commit, which the engine materialises at once (a first
/// load), reads the annotation properties it declares as a later commit does, and the program
/// it leaves for the next commit reads them alike. Under `owl2-ql`, a first commit declaring
/// `:note` an annotation property with the domain `:Doc` (disjoint from `:Person`) and an
/// irreflexive characteristic, used by `:alice`, a `:Person`, and by `:y :note :y`, is refused
/// as inconsistent. A first commit declaring it with the domain alone, used by `:alice`,
/// is applied and types her a `:Doc`, and a second commit using `:note` types `:bob` a `:Doc`.
#[test]
fn a_first_load_reads_the_annotation_properties_it_declares() {
    let store = store(QlRewritingMode::Auto);
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let mut wrong = Vec::new();
    for (step, data, outcome) in [
        (
            "first load with clashes",
            ":note a owl:AnnotationProperty , owl:IrreflexiveProperty ; rdfs:domain :Doc . \
             :Doc owl:disjointWith :Person . :alice a :Person ; :note \"x\" . :y :note :y .",
            "refused",
        ),
        (
            "first load",
            ":note a owl:AnnotationProperty ; rdfs:domain :Doc . :alice :note \"x\" .",
            "applied",
        ),
        ("next commit", ":bob :note \"y\" .", "applied"),
    ] {
        let committed = commit(&reasoning, data);
        if committed != outcome {
            wrong.push(format!("{step}: {committed}"));
        }
    }
    for question in [":alice a :Doc", ":bob a :Doc"] {
        let answer = read(&store, question);
        if !answer.starts_with("true, ") {
            wrong.push(format!("{question}: {answer}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/ops/http-api.md, the refusal's `detail`: "mutation violates N consistency
/// check(s); first: …"): a clash the closure's checks find while the assessment finds none (an
/// ill-typed literal under a datatype range, which the assessment leaves undecided) is a
/// consistency check's refusal, named by its rule, `dt-not-type`, as the same clash is with the
/// assessment off; it isn't called a user rule's.
#[test]
fn a_clash_only_the_closure_finds_is_refused_as_a_consistency_check() {
    let store = store(QlRewritingMode::Auto);
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let data = ":d a owl:DatatypeProperty ; rdfs:range <http://www.w3.org/2001/XMLSchema#integer> . \
                :x :d \"abc\"^^<http://www.w3.org/2001/XMLSchema#integer> .";
    let result = reasoning.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!(
            "{PREFIXES}INSERT DATA {{ {data} }}"
        ))),
        &Requester::all(),
        &MutationTicket::new(),
    );
    let Err(MutationError::Rejected(reject)) = result else {
        panic!("{result:?}")
    };
    assert!(
        reject
            .detail
            .starts_with("mutation violates 1 consistency check(s); first: dt-not-type "),
        "{}",
        reject.detail
    );
}
