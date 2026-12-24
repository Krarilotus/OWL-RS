//! One value in two spellings on a functional property (OWL 2 Profiles §4.3, Table 5
//! prp-fp; Table 6 cls-maxc2 for an at-most-one restriction): the rules equate the two
//! literals, and that `owl:sameAs` has a literal subject, which no store holds. A value
//! written in a later commit then gets no copy in the other spelling (Table 4 eq-rep-o),
//! where the same data in one commit do; under compact equality not even in one commit.
//! While the rules have derived such an equality, a read of a property that holds literals
//! is not told `complete` (docs/limits.md, "two spellings across commits"). The
//! answers stay as they are: only the word drops.

use std::{path::Path, sync::Arc};

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    MutationCommand, MutationPipeline, MutationTicket, QlRewritingMode, Requester,
    SolutionsResultFormat, SparqlQueryRequest, SparqlUpdateRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

const INTEGER: &str = "\"1\"^^xsd:integer";
const DECIMAL: &str = "\"1.0\"^^xsd:decimal";

/// The sources of the equality: a functional property, and an at-most-one restriction.
const SOURCES: [&str; 2] = [
    ":p a owl:FunctionalProperty .",
    ":s a :C . :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
     owl:maxCardinality \"1\"^^xsd:nonNegativeInteger ] .",
];

/// The reads of the later value: its values, and their number.
const READS: [&str; 2] = [
    "SELECT ?v WHERE { :t :q ?v }",
    "SELECT (COUNT(*) AS ?n) WHERE { :t :q ?v }",
];

/// The words the withheld status's reason holds.
const REASON: &str = "an owl:sameAs between literals";

const RULESETS: [&str; 2] = ["owl2-dl", "owl2-rl"];
const MODES: [&str; 3] = ["replication", "representatives", "compact"];

fn config(mode: &str, dir: Option<&Path>) -> StoreConfig {
    let mut config = dir.map_or_else(StoreConfig::in_memory, StoreConfig::on_disk);
    config.equality_by_representatives = mode != "replication";
    config.equality_compact = mode == "compact";
    config
}

fn open(ruleset: &str, mut config: StoreConfig) -> MutationPipeline {
    let mode = match ruleset {
        "owl2-dl" => ReasoningMode::Owl2Dl,
        "owl2-rl" => {
            config.ql_rewriting = QlRewritingMode::On;
            ReasoningMode::Owl2Rl
        }
        other => panic!("no ruleset {other}"),
    };
    MutationPipeline::new(
        Arc::new(StoreService::new(config).expect("store")),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    )
}

fn update(pipeline: &MutationPipeline, body: &str) {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{body}"))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .unwrap_or_else(|error| panic!("{body}: {error:?}"));
}

fn insert(pipeline: &MutationPipeline, data: &str) {
    update(pipeline, &format!("INSERT DATA {{ {data} }}"));
}

/// `query`'s answer (its JSON) and its status: the word and the reasons' texts.
fn read(store: &StoreService, query: &str) -> (String, String, Vec<String>) {
    read_as(store, query, nrese_store::ReadScope::All)
}

/// [`read`] by a reader of `scope`.
fn read_as(
    store: &StoreService,
    query: &str,
    scope: nrese_store::ReadScope,
) -> (String, String, Vec<String>) {
    let mut request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope);
    request.solutions_format = SolutionsResultFormat::Json;
    let result = store.execute_query(&request).expect("read");
    let status = result.completeness.expect("a reasoned read has a status");
    (
        String::from_utf8(result.payload).expect("utf8"),
        status.as_str().to_owned(),
        status.reasons.iter().map(|r| r.text.clone()).collect(),
    )
}

/// Each read of [`READS`] on `store` that is told `complete`, or not for the literal
/// equality, as `case: read: word reasons`.
fn told_otherwise(store: &StoreService, case: &str, unmet: &mut Vec<String>) {
    for query in READS {
        let (_, word, reasons) = read(store, query);
        if word == "complete" || !reasons.iter().any(|r| r.contains(REASON)) {
            unmet.push(format!("{case}: {query}: {word} {reasons:?}"));
        }
    }
}

/// The value written later and the other spelling in the pair, both ways round.
fn spellings() -> [(&'static str, &'static str); 2] {
    [(INTEGER, DECIMAL), (DECIMAL, INTEGER)]
}

#[test]
fn a_value_read_after_two_spellings_were_equated_is_not_complete() {
    let mut unmet = Vec::new();
    let mut controls = Vec::new();
    for ruleset in RULESETS {
        for mode in MODES {
            for (source, axiom) in SOURCES.iter().enumerate() {
                for (written, other) in spellings() {
                    let pair = format!("{axiom} :s :p {written} , {other} .");
                    let later = format!(":t :q {written} .");
                    let case = format!("{ruleset} {mode} source {source} {written}");
                    let two = open(ruleset, config(mode, None));
                    insert(&two, &pair);
                    insert(&two, &later);
                    told_otherwise(two.store(), &format!("{case} two commits"), &mut unmet);
                    let one = open(ruleset, config(mode, None));
                    insert(&one, &format!("{pair} {later}"));
                    told_otherwise(one.store(), &format!("{case} one commit"), &mut unmet);
                    // The same values with no equality between them: the word stays.
                    let plain = open(ruleset, config(mode, None));
                    insert(&plain, &format!(":s :p {written} , {other} . {later}"));
                    let (_, word, reasons) = read(plain.store(), READS[0]);
                    if word != "complete" {
                        controls.push(format!("{case}: {word} {reasons:?}"));
                    }
                }
            }
        }
    }
    assert!(
        unmet.is_empty(),
        "a read after a literal equality is told complete, or not for it:\n{}",
        unmet.join("\n")
    );
    assert!(
        controls.is_empty(),
        "with no equality between the spellings the read is complete:\n{}",
        controls.join("\n")
    );
}

/// Strings have spellings too: a plain string is its `xsd:token` spelling where it has no
/// spaces to collapse (OWL 2 Structural Specification §4.3: `xsd:token` is derived from
/// `xsd:string`), and `"Rex@en"^^rdf:PlainLiteral` is the language-tagged `"Rex"@en`
/// (rdf:PlainLiteral §3). Each pair, then the later string as written.
const STRINGS: [(&str, &str); 2] = [
    ("\"Rex\"", "\"Rex\"^^xsd:token"),
    ("\"Rex\"@en", "\"Rex@en\"^^rdf:PlainLiteral"),
];

/// A plain or a language-tagged string read after its other spelling was equated: the
/// property read holds strings only, and the later string lacks its copy all the same.
#[test]
fn a_string_read_after_another_spelling_was_equated_is_not_complete() {
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        for mode in MODES {
            for (written, other) in STRINGS {
                let pipeline = open(ruleset, config(mode, None));
                insert(
                    &pipeline,
                    &format!("{} :s :p {written} , {other} .", SOURCES[0]),
                );
                insert(&pipeline, &format!(":t :q {written} ."));
                let case = format!("{ruleset} {mode} {written}");
                told_otherwise(pipeline.store(), &case, &mut unmet);
            }
        }
    }
    assert!(
        unmet.is_empty(),
        "a string read after another spelling was equated is told complete:\n{}",
        unmet.join("\n")
    );
}

/// An equality met in a commit on a store that already holds data (the commit's
/// maintenance, not a first closure): the later value is withheld as well.
#[test]
fn an_equality_met_on_a_store_holding_data_is_withheld() {
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        for mode in MODES {
            for (source, axiom) in SOURCES.iter().enumerate() {
                let pipeline = open(ruleset, config(mode, None));
                insert(&pipeline, ":u :r :w .");
                insert(&pipeline, &format!("{axiom} :s :p {INTEGER} , {DECIMAL} ."));
                insert(&pipeline, &format!(":t :q {INTEGER} ."));
                let case = format!("{ruleset} {mode} source {source}");
                told_otherwise(pipeline.store(), &case, &mut unmet);
            }
        }
    }
    assert!(
        unmet.is_empty(),
        "an equality met on a store holding data is told complete:\n{}",
        unmet.join("\n")
    );
}

/// `owl:FunctionalProperty` named through an equality (Table 4 eq-rep-o): `:p` is functional
/// only through `:F`.
const ALIASED: &str = ":F owl:sameAs owl:FunctionalProperty . :p a :F .";

/// A store reopened from disk without a rebuild says of its reads of literals what it said before:
/// they are withheld where the rules equated two literals, and told `complete` where its marker
/// says that they equated none. The pair on a functional
/// property; that property made functional through an equality ([`ALIASED`], `owl2-rl`); the
/// pair written under compact equality and reopened with it off (rebuilt at the first write);
/// and two spellings with nothing to equate them, the one that is told `complete`.
#[test]
fn a_store_reopened_without_a_rebuild_keeps_its_word_on_literals() {
    let words = |store: &StoreService| READS.map(|query| read(store, query).1);
    let pair = format!(":s :p {INTEGER} , {DECIMAL} .");
    // Name, axiom, the mode it is reopened in (else its own), whether the rules equate the pair.
    let cases = [
        ("functional", SOURCES[0], None, true),
        ("aliased", ALIASED, None, true),
        (
            "compact reopened expanded",
            SOURCES[0],
            Some("representatives"),
            true,
        ),
        ("no equality", "", None, false),
    ];
    let mut unmet = Vec::new();
    for ruleset in RULESETS {
        for mode in MODES {
            for (name, axiom, reopened, equated) in cases {
                if (name == "aliased" && ruleset != "owl2-rl")
                    || (reopened.is_some() && mode != "compact")
                {
                    continue;
                }
                let case = format!("{ruleset} {mode} {name}");
                let dir = tempfile::tempdir().expect("dir");
                {
                    let before = open(ruleset, config(mode, Some(dir.path())));
                    insert(&before, &format!("{axiom} {pair}"));
                }
                let after = open(ruleset, config(reopened.unwrap_or(mode), Some(dir.path())));
                insert(&after, &format!(":t :q {INTEGER} ."));
                let store = after.store();
                // A compact stack opened with compact equality off is another form of the
                // stack: its first write rebuilds it, and that rebuild says.
                assert!(
                    reopened.is_some() || store.last_materialisation().is_none(),
                    "{case}: the reopened store was rematerialised"
                );
                if equated {
                    told_otherwise(store, &format!("{case} reopened"), &mut unmet);
                } else if words(store) != ["complete", "complete"] {
                    unmet.push(format!("{case} reopened: {:?}", words(store)));
                }
                let rules = after.reasoner().config().materialised_program();
                store.rematerialise(rules.expect("rules")).expect("rebuild");
                if equated {
                    told_otherwise(store, &format!("{case} rebuilt"), &mut unmet);
                } else if words(store) != ["complete", "complete"] {
                    unmet.push(format!("{case} rebuilt: {:?}", words(store)));
                }
            }
        }
    }
    assert!(
        unmet.is_empty(),
        "a store reopened without a rebuild is told otherwise:\n{}",
        unmet.join("\n")
    );
}

/// The words the reason holds where the store was opened without a rebuild.
const REOPENED: &str = "opened without a rebuild";

/// RDFS keeps its closure status across a reopen, even when its subproperty rule
/// derives a raw `owl:sameAs`. Its reason stays the same as after a rebuild.
/// This guard also passes before narrowing. The marker test covers the change
/// to the RDFS certificate's reopen flags.
#[test]
fn a_reopened_rdfs_literal_read_matches_a_fresh_rebuild() {
    use nrese_reasoner::rulesets::Ruleset;

    let (rebuilt, reopened) =
        literal_read_over_reopened_subproperty(Ruleset::Rdfs, QlRewritingMode::Auto);
    assert_eq!(reopened, rebuilt);
    assert_eq!(reopened.1, "sound-only", "{:?}", reopened.2);
    assert!(!reopened.2.iter().any(|r| r.contains(REOPENED)));
}

/// The same subproperty case under OWL 2 RL keeps withholding after a reopen,
/// because its rules enable equality handling.
#[test]
fn a_reopened_owl2_rl_store_withholds_literal_reads_after_registration() {
    use nrese_reasoner::rulesets::Ruleset;

    let (rebuilt, reopened) =
        literal_read_over_reopened_subproperty(Ruleset::Owl2Rl, QlRewritingMode::On);
    assert_eq!(reopened.1, "sound-only", "{:?}", reopened.2);
    assert!(
        reopened.2.iter().any(|r| r.contains(REOPENED)),
        "{:?}",
        reopened.2
    );
    assert_eq!(reopened.0, rebuilt.0, "answer changed on reopen");
}

type LiteralRead = (String, String, Vec<String>);

fn literal_read_over_reopened_subproperty(
    ruleset: nrese_reasoner::rulesets::Ruleset,
    ql_rewriting: QlRewritingMode,
) -> (LiteralRead, LiteralRead) {
    use crate::support::Writes;

    let dir = tempfile::tempdir().expect("dir");
    let config = || StoreConfig {
        ql_rewriting,
        ..StoreConfig::on_disk(dir.path())
    };
    let query = "SELECT ?value { :a :p ?value }";
    let rebuilt = {
        let store = StoreService::new(config()).expect("store");
        store
            .execute_update(&SparqlUpdateRequest::new(format!(
                "{PREFIXES}INSERT DATA {{ :p rdfs:subPropertyOf owl:sameAs . :a :p \"Rex\" }}"
            )))
            .expect("data");
        store.rematerialise(ruleset).expect("rebuild");
        read(&store, query)
    };
    let store = StoreService::new(config()).expect("reopen");
    store.use_reasoning_rules(Some(ruleset.into()));
    store.use_dl(false, false);
    let reopened = read(&store, query);
    assert!(store.last_materialisation().is_none());
    (rebuilt, reopened)
}

/// On reopen with matching rules, unrestricted reads stay complete with this data and restricted
/// reads by support keep the grant cap, under OWL 2 QL and OWL 2 RL; neither is given the
/// reopen as a reason.
#[test]
fn reopened_literal_reads_follow_the_matching_program() {
    use nrese_reasoner::rulesets::Ruleset;
    use nrese_store::ReadScope;

    use crate::support::Writes;
    let data = format!(
        "{PREFIXES}INSERT DATA {{ :p a owl:DatatypeProperty . GRAPH :open {{ :a :p \"Rex\" }} }}"
    );
    let query = "SELECT ?x ?n { GRAPH :open { ?x :p ?n } }";
    let mut unmet = Vec::new();
    for (regime, ruleset, ql) in [
        ("owl2-ql", Ruleset::Owl2Ql, QlRewritingMode::Auto),
        ("owl2-rl rewriting on", Ruleset::Owl2Rl, QlRewritingMode::On),
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let config = || StoreConfig {
            ql_rewriting: ql,
            ..StoreConfig::on_disk(dir.path()).with_ql_consistency(nrese_store::QlConsistency::On)
        };
        let reads = |store: &StoreService, phase: &str, unmet: &mut Vec<String>| {
            [
                ("unrestricted", ReadScope::All, false),
                (
                    "by support",
                    reader_of_open(true),
                    ruleset == Ruleset::Owl2Ql,
                ),
            ]
            .map(|(reader, scope, capped)| {
                let expected = if capped { "sound-only" } else { "complete" };
                let (answer, word, reasons) = read_as(store, query, scope);
                if word != expected
                    || reasons.iter().any(|r| r.contains(REOPENED))
                    || reasons.iter().any(|r| r.contains("can't read every graph")) != capped
                {
                    unmet.push(format!("{regime} {reader} {phase}: {word} {reasons:?}"));
                }
                answer
            })
        };
        let rebuilt_answers = {
            let store = StoreService::new(config()).expect("store");
            (store.execute_update(&SparqlUpdateRequest::new(data.clone()))).expect("data");
            store.rematerialise(ruleset).expect("rebuild");
            store.use_reasoning_rules(Some(ruleset.into()));
            reads(&store, "before reopen", &mut unmet)
        };
        let store = StoreService::new(config()).expect("reopen");
        store.use_reasoning_rules(Some(ruleset.into()));
        assert!(
            store.last_materialisation().is_none(),
            "{regime}: the reopened store was rematerialised"
        );
        let reopened_answers = reads(&store, "reopened", &mut unmet);
        if reopened_answers != rebuilt_answers {
            unmet.push(format!(
                "{regime} reopened answers: {reopened_answers:?} != {rebuilt_answers:?}"
            ));
        }
        store.rematerialise(ruleset).expect("rebuild");
        reads(&store, "rebuilt", &mut unmet);
    }
    assert!(
        unmet.is_empty(),
        "a reader of a store reopened without a rebuild is told otherwise:\n{}",
        unmet.join("\n")
    );
}

/// The condition stays while the store holds the pair's derivation, a delete of its premise
/// included (the commit can't tell which later value lacks a copy); a rebuild that finds no
/// literal equality clears it, and one that finds it again keeps it.
#[test]
fn only_a_rebuild_that_finds_no_literal_equality_gives_the_word_back() {
    for mode in MODES {
        let pipeline = open("owl2-rl", config(mode, None));
        let store = pipeline.store();
        insert(
            &pipeline,
            &format!("{} :s :p {INTEGER} , {DECIMAL} .", SOURCES[0]),
        );
        insert(&pipeline, &format!(":t :q {INTEGER} ."));
        let rules = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl)
            .materialised_program()
            .expect("owl2-rl rules");
        store.rematerialise(rules.clone()).expect("rebuild");
        let mut unmet = Vec::new();
        told_otherwise(store, &format!("{mode} rebuilt with the pair"), &mut unmet);
        update(&pipeline, &format!("DELETE DATA {{ :s :p {DECIMAL} }}"));
        told_otherwise(store, &format!("{mode} the pair deleted"), &mut unmet);
        assert!(
            unmet.is_empty(),
            "withheld until a clean rebuild:\n{}",
            unmet.join("\n")
        );
        store.rematerialise(rules).expect("rebuild");
        let (_, word, reasons) = read(store, READS[0]);
        assert_eq!(
            word, "complete",
            "{mode}: a rebuild with no literal equality gives the word back: {reasons:?}"
        );
    }
}

/// A reader of some graphs is told nothing of a graph it can't read (docs/spec/
/// reasoning-semantics.md, "What may be `complete`": a restricted reader's status says
/// nothing about graphs they can't read). With the two spellings equated in such a graph,
/// and the same values there with nothing to equate them, its reads of the same data it
/// reads are told alike, word and reasons: whether it sees every inference or those its
/// graphs support, under `owl2-rl` with the rewriting and without, and under `owl2-dl`; and
/// whether the store has just been written, was opened again or was rebuilt after that. With
/// the pair equated in a graph it reads, a reader by support is told it.
#[test]
fn a_reader_of_some_graphs_is_told_alike_with_a_hidden_literal_equality_and_without() {
    use nrese_store::ReadScope;
    let visible = format!(":t :q {INTEGER} . :t a :A . GRAPH :open {{ :u :q {DECIMAL} . }}");
    let reads = [
        "SELECT ?v WHERE { :t :q ?v }",
        "SELECT ?x WHERE { ?x a :A }",
    ];
    let reader = reader_of_open;
    let mut unmet = Vec::new();
    for (ruleset, rewriting) in [
        ("owl2-rl", None),
        ("owl2-rl", Some(QlRewritingMode::Off)),
        ("owl2-dl", None),
    ] {
        let dirs = [(); 3].map(|()| tempfile::tempdir().expect("dir"));
        for phase in ["written", "reopened", "rebuilt"] {
            let store = |at: usize, graph: &str, axiom: &str| {
                let pipeline = open(ruleset, config("replication", Some(dirs[at].path())));
                if let Some(mode) = rewriting {
                    pipeline.store().set_ql_rewriting(mode);
                }
                if phase == "written" {
                    let pair = format!("GRAPH {graph} {{ {axiom} :s :p {INTEGER} , {DECIMAL} . }}");
                    insert(&pipeline, &format!("{visible} {pair}"));
                } else {
                    let current = pipeline.store().last_materialisation().is_none();
                    assert!(current, "{ruleset} {phase}: rebuilt at the open");
                }
                if phase == "rebuilt" {
                    let rules = pipeline.reasoner().config().materialised_program();
                    (pipeline.store().rematerialise(rules.expect("rules"))).expect("rebuild");
                }
                pipeline
            };
            let case = format!("{ruleset} {rewriting:?} {phase}");
            let (equated, plain) = (store(0, ":hidden", SOURCES[0]), store(1, ":hidden", ""));
            let every = read_as(equated.store(), reads[0], ReadScope::All).2;
            if !every.iter().any(|r| r.contains(REASON)) {
                unmet.push(format!(
                    "setup: {case}: a reader of every graph isn't told: {every:?}"
                ));
            }
            // The control: the pair equated in a graph it reads, a reader by support is told,
            // under the rules (`owl2-dl` tells every reader of some graphs `not-certified`).
            if ruleset == "owl2-rl" {
                let own = store(2, ":open", SOURCES[0]);
                let (_, word, reasons) = read_as(own.store(), reads[0], reader(true));
                if word == "complete" || !reasons.iter().any(|r| r.contains(REASON)) {
                    unmet.push(format!("{case}: in a graph it reads: {word} {reasons:?}"));
                }
            }
            for by_support in [false, true] {
                for query in reads {
                    let told = read_as(equated.store(), query, reader(by_support));
                    let alone = read_as(plain.store(), query, reader(by_support));
                    if (&told.1, &told.2) != (&alone.1, &alone.2) {
                        unmet.push(format!(
                            "{case} by support {by_support}: {query}: {} {:?}, not {} {:?}",
                            told.1, told.2, alone.1, alone.2
                        ));
                    }
                }
            }
        }
    }
    assert!(
        unmet.is_empty(),
        "a reader of some graphs is told of an equality in a graph it can't read:\n{}",
        unmet.join("\n")
    );
}

/// A reader of the default graph and `:open`, not `:hidden`, who sees every inference
/// (`inferred = "visible"`) or, `by_support`, those its graphs support.
fn reader_of_open(by_support: bool) -> nrese_store::ReadScope {
    nrese_store::ReadScope::Graphs(Arc::new(nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            graphs: vec!["http://example.com/open".to_owned()],
            default_graph: true,
            ..nrese_sparql::GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: by_support,
        ..nrese_sparql::GraphAccess::default()
    }))
}

/// A property made functional by what the rules derive from a graph the reader by support
/// reads (`:F rdfs:subClassOf owl:FunctionalProperty`, Table 7 cax-sco), with the two
/// spellings there: its view holds the functional property as an inference, and the rules
/// equate the two literals, so a read of a later value is told so, as where that graph
/// declares the property functional.
#[test]
fn a_reader_by_support_is_told_of_an_equality_its_graphs_derive() {
    let data = format!(
        ":t :q {INTEGER} . GRAPH :open {{ :F rdfs:subClassOf owl:FunctionalProperty . \
         :p a :F . :s :p {INTEGER} , {DECIMAL} . }}"
    );
    let mut unmet = Vec::new();
    for rewriting in [None, Some(QlRewritingMode::Off)] {
        let pipeline = open("owl2-rl", config("replication", None));
        if let Some(mode) = rewriting {
            pipeline.store().set_ql_rewriting(mode);
        }
        insert(&pipeline, &data);
        let every = read(pipeline.store(), READS[0]).2;
        if !every.iter().any(|r| r.contains(REASON)) {
            unmet.push(format!(
                "setup: {rewriting:?}: a reader of every graph isn't told: {every:?}"
            ));
        }
        let (_, word, reasons) = read_as(pipeline.store(), READS[0], reader_of_open(true));
        if word == "complete" || !reasons.iter().any(|r| r.contains(REASON)) {
            unmet.push(format!("{rewriting:?}: {word} {reasons:?}"));
        }
    }
    assert!(
        unmet.is_empty(),
        "a reader by support isn't told of an equality its own graphs derive:\n{}",
        unmet.join("\n")
    );
}

/// The status a claim gives: its word and its reasons' texts.
fn told(claim: Option<nrese_store::Claim>) -> (String, Vec<String>) {
    let claim = claim.expect("a reasoned read has a status");
    let reasons = claim.reasons.iter().map(|r| r.text.clone()).collect();
    (claim.as_str().to_owned(), reasons)
}

/// A read of a literal while the rules equate two, with the QL rewriting on (its report is what
/// the status starts from) and off (there is none). Spec: a reader of every graph and one by
/// support, whose graphs hold the pair, are told of the equality, once and not `complete`, by the
/// run, the plan, EXPLAIN and inside a transaction with a statement pending; the run, the plan and
/// EXPLAIN tell the same. The report an answer carries repeats the answer's own status, so it
/// shows only that the rewriting ran.
#[test]
fn a_literal_equality_is_told_alike_however_the_read_is_answered() {
    use nrese_store::{CancellationToken, ReadScope, StatementOp, StatementsRequest};

    let mut unmet = Vec::new();
    for rewriting in [QlRewritingMode::On, QlRewritingMode::Off] {
        let pipeline = open("owl2-rl", config("replication", None));
        let store = pipeline.store();
        store.set_ql_rewriting(rewriting);
        insert(
            &pipeline,
            &format!("{} :s :p {INTEGER} , {DECIMAL} .", SOURCES[0]),
        );
        insert(&pipeline, &format!(":t :q {INTEGER} ."));
        for (reader, scope) in [
            ("every graph", ReadScope::All),
            ("by support", reader_of_open(true)),
        ] {
            for query in READS {
                let case = format!("{rewriting:?}, {reader}: {query}");
                let request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope.clone());
                let result = store.execute_query(&request).expect("read");
                let run = told(result.completeness);
                let mut places = vec![("run", run.clone())];
                let report = result.ql.is_some();
                if report != (rewriting == QlRewritingMode::On) {
                    unmet.push(format!("setup: {case}: a report: {report}"));
                }
                let prepared = store.prepare_query(&request).expect("prepared");
                let token = CancellationToken::new();
                let plan = store.plan_query(&prepared, &token).expect("planned");
                places.push(("plan", told(plan.completeness)));
                let explained = store.explain_query(&prepared, &token).expect("explained");
                places.push(("EXPLAIN", told(explained.completeness)));
                for (place, status) in &places {
                    if *status != run {
                        unmet.push(format!("{case}: the {place} {status:?}, the run {run:?}"));
                    }
                }
                let add = StatementOp::Update(SparqlUpdateRequest::new(format!(
                    "{PREFIXES}INSERT DATA {{ :u :r :w }}"
                )));
                let mut pending = None;
                store
                    .run_query_pending_reporting(
                        &StatementsRequest::new(vec![add]),
                        &prepared,
                        &token,
                        Vec::new(),
                        |status, _| {
                            pending = status;
                            None
                        },
                    )
                    .expect("read in a transaction");
                places.push(("transaction", told(pending)));
                for (place, (word, reasons)) in &places {
                    let times = reasons.iter().filter(|r| r.contains(REASON)).count();
                    if word == "complete" || times != 1 {
                        unmet.push(format!("{case}: {place}: {word} {reasons:?}"));
                    }
                }
            }
        }
    }
    assert!(
        unmet.is_empty(),
        "a literal equality isn't told alike:\n{}",
        unmet.join("\n")
    );
}

/// Certification suspended by rules of another ruleset (`use_reasoning_rules`, as an embedding
/// caller may) while the store keeps its `owl2-rl` record: the `owl2-rl` pipeline still
/// maintains the closure, and a commit that equates two literals then has no certificate to
/// mark. Certified again under `owl2-rl`, a read of a later value is still withheld, also after
/// a reopen.
#[test]
fn an_equality_committed_while_certification_is_suspended_stays_withheld() {
    use nrese_reasoner::rulesets::Ruleset;
    let mut unmet = Vec::new();
    for mode in MODES {
        let dir = tempfile::tempdir().expect("dir");
        let pipeline = open("owl2-rl", config(mode, Some(dir.path())));
        let store = pipeline.store();
        insert(&pipeline, ":u :r :w .");
        assert!(marker(dir.path()).contains(CLEAR), "{mode}: the setup");
        store.use_reasoning_rules(Some(Ruleset::Rdfs.into()));
        insert(
            &pipeline,
            &format!("{} :s :p {INTEGER} , {DECIMAL} .", SOURCES[0]),
        );
        store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
        insert(&pipeline, &format!(":t :q {INTEGER} ."));
        told_otherwise(store, mode, &mut unmet);
        drop(pipeline);
        let reopened = open("owl2-rl", config(mode, Some(dir.path())));
        told_otherwise(reopened.store(), &format!("{mode} reopened"), &mut unmet);
    }
    assert!(
        unmet.is_empty(),
        "an equality committed while certification was suspended is told complete after:\n{}",
        unmet.join("\n")
    );
}

const CLEAR: &str = " literals-clear\n";

fn marker(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("reasoning.state")).expect("a marker")
}

/// Spec (docs/spec/reasoning-semantics.md, freshness): the marker says `literals-clear` where a rebuild
/// equated no literals, whatever format the store is in.
#[test]
fn only_a_rebuild_without_a_literal_equality_says_so() {
    use nrese_store::StoreFormat;
    for (ruleset, format) in [
        ("owl2-dl", StoreFormat::Raised),
        ("owl2-rl", StoreFormat::Raised),
        ("owl2-rl", StoreFormat::AsFound),
    ] {
        for mode in MODES {
            for (axiom, equated) in [("", false), (SOURCES[0], true)] {
                let dir = tempfile::tempdir().expect("dir");
                let mut config = config(mode, Some(dir.path()));
                config.format = format;
                let pipeline = open(ruleset, config);
                insert(&pipeline, &format!("{axiom} :s :p {INTEGER} , {DECIMAL} ."));
                let rules = pipeline.reasoner().config().materialised_program();
                let store = pipeline.store();
                store.rematerialise(rules.expect("rules")).expect("rebuild");
                let text = marker(dir.path());
                let case = format!("{ruleset} {mode} {format:?} equated {equated}: {text}");
                assert_eq!(text.contains(CLEAR), !equated, "{case}");
            }
        }
    }
}

/// Spec: a commit that equates two literals takes the marker's word back before it is logged. Where
/// that can't be written, the commit is refused, nothing is changed, and the same commit goes
/// through later. A stop between the two leaves a store that says less than it could, never
/// more; a commit that equates none leaves the marker alone.
#[test]
fn a_commit_that_equates_literals_takes_the_markers_word_back_first() {
    for ruleset in RULESETS {
        let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
        let [dir, stopped] = &dirs;
        let on_disk = |dir: &Path| config("representatives", Some(dir));
        let equate = format!("INSERT DATA {{ :s :p {DECIMAL} }}");
        {
            let pipeline = open(ruleset, on_disk(dir.path()));
            insert(&pipeline, &format!("{} :s :p {INTEGER} .", SOURCES[0]));
            insert(&pipeline, &format!(":t :q {INTEGER} ."));
            assert!(marker(dir.path()).contains(CLEAR), "{ruleset}: the setup");
        }
        crate::support::copy_dir(dir.path(), stopped.path());
        let pipeline = open(ruleset, on_disk(dir.path()));
        let revision = pipeline.store().current_revision();
        // A directory where the marker is written first: its file can't be made.
        let aside = dir.path().join("reasoning.state.tmp");
        std::fs::create_dir(&aside).expect("a directory");
        let command =
            || MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{equate}")));
        let refused = pipeline.apply(command(), &Requester::all(), &MutationTicket::new());
        assert!(refused.is_err(), "{ruleset}: committed without the marker");
        assert_eq!(pipeline.store().current_revision(), revision, "{ruleset}");
        assert!(marker(dir.path()).contains(CLEAR), "{ruleset}: as it was");
        assert_eq!(read(pipeline.store(), READS[0]).1, "complete", "{ruleset}");
        std::fs::remove_dir(&aside).expect("removed");
        update(&pipeline, &equate);
        assert_eq!(
            pipeline.store().current_revision(),
            revision + 1,
            "{ruleset}"
        );
        assert!(!marker(dir.path()).contains(CLEAR), "{ruleset}: taken back");
        drop(pipeline);

        // What a stop after the marker's write and before the log's leaves.
        std::fs::copy(
            dir.path().join("reasoning.state"),
            stopped.path().join("reasoning.state"),
        )
        .expect("copied");
        for (what, dir, spellings) in [("after it", dir, 2), ("stopped before it", stopped, 1)] {
            let pipeline = open(ruleset, on_disk(dir.path()));
            let store = pipeline.store();
            assert!(store.last_materialisation().is_none(), "{ruleset}, {what}");
            let mut unmet = Vec::new();
            told_otherwise(store, &format!("{ruleset}, {what}"), &mut unmet);
            assert!(unmet.is_empty(), "{unmet:#?}");
            let (answer, _, _) = read(store, "SELECT (COUNT(*) AS ?n) WHERE { :s :p ?v }");
            assert!(
                answer.contains(&format!("\"{spellings}\"")),
                "{ruleset}, {what}: {answer}"
            );
        }
    }
}

/// Spec: a marker that was removed isn't made again by a commit that would only take back what it says.
/// A clear of the inferences removes it and then fails once its checkpoint has its name, by a
/// sync of the directory: the store takes no more writes, and the next open finds the cleared
/// inferences. No marker calls them current, so they are made again.
#[test]
fn a_refused_commit_does_not_bring_a_removed_marker_back() {
    let mut shown = 0;
    for passes in 0..8 {
        let dir = tempfile::tempdir().expect("dir");
        let pipeline = open("owl2-rl", config("representatives", Some(dir.path())));
        insert(&pipeline, &format!("{} :s :p {INTEGER} .", SOURCES[0]));
        insert(&pipeline, ":C rdfs:subClassOf :D . :a a :C .");
        let before = checkpoints(dir.path());
        nrese_engine::fault_points::fail_dir_sync_after(Some((dir.path(), passes)));
        let cleared = pipeline.store().clear_inferred();
        nrese_engine::fault_points::fail_dir_sync_after(None);
        let marked = || dir.path().join("reasoning.state").exists();
        if cleared.is_ok() || marked() || checkpoints(dir.path()) == before {
            continue;
        }
        shown += 1;
        let equate = format!("{PREFIXES}INSERT DATA {{ :s :p {DECIMAL} }}");
        let refused = pipeline.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(equate)),
            &Requester::all(),
            &MutationTicket::new(),
        );
        assert!(refused.is_err(), "{passes}: the log takes no more writes");
        let brought_back = marked();
        drop(pipeline);
        let pipeline = open("owl2-rl", config("representatives", Some(dir.path())));
        let store = pipeline.store();
        let rules = pipeline.reasoner().config().materialised_program();
        let rules = rules.expect("rules");
        // As a server's start does.
        if !store.reasoning_is_current(&rules) {
            store.rematerialise(&rules).expect("rebuild");
        }
        let (answer, _, _) = read(store, "SELECT ?t WHERE { :a a ?t FILTER(?t = :D) }");
        assert!(
            answer.contains("http://example.com/D"),
            "{passes}: {answer}"
        );
        assert!(!brought_back, "{passes}: the marker is back");
    }
    assert!(
        shown > 0,
        "no clear failed after its checkpoint had its name"
    );
}

fn checkpoints(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = (std::fs::read_dir(dir).expect("a listing"))
        .map(|entry| entry.expect("an entry").file_name())
        .filter(|name| name.to_string_lossy().ends_with(".nck"))
        .collect();
    names.sort_unstable();
    names
}
