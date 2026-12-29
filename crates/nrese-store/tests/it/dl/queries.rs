//! Step 5: the query path. Every answer under `owl2-dl` carries its status; each test
//! names the path that must decide (closed predicates without a second evaluation, the
//! bounds, ground entailment, a rolled-up tree), and the fuzzed differential checks class
//! queries against the hypertableau's realisation of the same ontology.

use std::collections::BTreeSet;

use super::Status as Completeness;
use nrese_store::{
    CancellationToken, DlAnswers, DlConfig, MutationPipeline, SparqlQueryRequest, StoreError,
};

use super::{PREFIXES, insert, pipeline, pipeline_with};

/// The answers of `query` (with [`PREFIXES`]) as `?x` values (local names, or `true` /
/// `false` for ASK), and their status.
pub(super) fn query_with(
    pipeline: &MutationPipeline,
    query: &str,
    mode: Option<DlAnswers>,
) -> Result<(Vec<String>, Completeness), StoreError> {
    let store = pipeline.store();
    let mut request = SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
    request.dl_answers = mode;
    let prepared = store.prepare_query(&request)?;
    let mut out = Vec::new();
    let status = super::run_dl(store, &prepared, &mut out)?.expect("a status under owl2-dl");
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json results");
    if let Some(b) = json.get("boolean") {
        return Ok((vec![b.to_string()], status));
    }
    let mut values: Vec<String> = json["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .map(|row| {
            row["x"]["value"]
                .as_str()
                .unwrap_or("-")
                .trim_start_matches("http://example.com/")
                .to_owned()
        })
        .collect();
    values.sort();
    Ok((values, status))
}

pub(super) fn query(pipeline: &MutationPipeline, query: &str) -> (Vec<String>, Completeness) {
    query_with(pipeline, query, None).expect("query")
}

const UNION: &str = ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
     :C rdfs:subClassOf :D . :x a :A . :y a :B . :z :knows :y . \
     :w a [ owl:unionOf ( :B :C ) ] .";

#[test]
fn minus_over_an_open_dl_gap_does_not_claim_uncertain_answers_are_sound() {
    // Spec: OWL 2 Direct Semantics entails x:C from A subClassOf B union C,
    // NotB equivalentTo complementOf B, x:A and x:NotB. SPARQL MINUS must remove x
    // from certain answers, or the lower-bound result must not be labelled sound.
    let dl = pipeline();
    insert(
        &dl,
        ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] .
        :NotB owl:equivalentClass [ owl:complementOf :B ] . :x a :A, :NotB .",
    )
    .expect("consistent data");
    let (rows, status) = query(&dl, "SELECT ?x { ?x a :A MINUS { ?x a :C } }");
    assert!(
        rows.is_empty() || !status.shared.sound,
        "not a certain answer: {rows:?}, status: {:?}",
        status.shared
    );
}

const EMPLOYEE: &str = ":Employee rdfs:subClassOf [ a owl:Restriction ; \
       owl:onProperty :worksFor ; owl:someValuesFrom :Org ] . \
     :ann a :Employee . :bob :worksFor :acme .";

#[test]
fn closed_predicates_answer_from_the_lower_bound_alone() {
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    let (rows, status) = query(&dl, "SELECT ?x { ?z :knows ?x }");
    assert_eq!(rows, ["y"]);
    assert!(status.is_complete(), "{:?}", status.reasons());
    assert_eq!(status.paths, ["closed-predicates"]);
    // Non-monotone operators over closed predicates are exact too.
    let (rows, status) = query(&dl, "SELECT ?x { ?x :knows ?y OPTIONAL { ?x :hates ?y } }");
    assert_eq!(rows, ["z"]);
    assert!(status.is_complete());
}

#[test]
fn memberships_through_a_union_come_from_the_taxonomy_or_ground_entailment() {
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    let (rows, status) = query(&dl, "SELECT ?x { ?x a :D }");
    // y by RL; x by the TBox's taxonomy (A ⊑ D), in L; w only by reasoning over its
    // assertion, proved by ground entailment.
    assert_eq!(rows, ["w", "x", "y"]);
    assert!(status.is_complete(), "{:?}", status.reasons());
    assert!(status.paths.contains(&"exact-ground-entailment"));
    let b = status.bounds.expect("bounds");
    assert_eq!((b.lower, b.upper, b.proved), (2, Some(3), 1));
    // The guard of L's memberships from the taxonomy: x a D, one fact.
    assert_eq!(dl.store().dl_bounds().lower_facts, 1);
}

/// `s` is an A or a B, and both have the value `v` on `:q`: `s :q v` holds in every model,
/// whatever the value is. `{value}` is that value, `{other}` another value `:q` has.
fn has_value_through_a_union(value: &str, other: &str) -> String {
    format!(
        ":s a [ owl:unionOf ( :A :B ) ] . \
         :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ; owl:hasValue {value} ] . \
         :B rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ; owl:hasValue {value} ] . \
         :z :q {other} ."
    )
}

/// Spec (module docs: every answer is sound and says whether it is complete): a statement
/// that holds in every model is never a complete `false`. Here the property's values are
/// triple terms; the control is the same ontology with IRI values (true, by ground
/// entailment).
///
/// What it holds: the datatype theory's refusal of a value it can't read (the reader takes a
/// triple term for a literal). Read as no value instead, `:A` and `:B` have no model, so
/// this consistent data is rejected as inconsistent: the wrong outcome caught at the insert.
/// The exact services' refusal of a triple-term atom alone isn't held by this test: with the
/// first refusal in place, the answer stays incomplete without it.
#[test]
fn a_value_every_model_gives_through_a_union_is_never_a_complete_false_for_a_triple_term() {
    let triple = pipeline();
    insert(
        &triple,
        &has_value_through_a_union("<<( :a :b :c )>>", "<<( :d :e :f )>>"),
    )
    .expect("data");
    // Exact answers: an answer that isn't complete is the error `Incomplete`.
    let answer = query_with(
        &triple,
        "ASK { :s :q <<( :a :b :c )>> }",
        Some(DlAnswers::Exact),
    );
    let iri = pipeline();
    insert(&iri, &has_value_through_a_union(":v", ":t")).expect("data");
    let control = query_with(&iri, "ASK { :s :q :v }", Some(DlAnswers::Exact));
    let described = |answer: &Result<(Vec<String>, Completeness), StoreError>| match answer {
        Ok((rows, status)) => format!(
            "{rows:?} complete={} paths={:?} reasons={:?} bounds={:?}",
            status.is_complete(),
            status.paths,
            status.reasons(),
            status.bounds
        ),
        Err(error) => format!("{error:?}"),
    };
    assert!(
        match &answer {
            Ok((rows, status)) => *rows == ["true"] || !status.is_complete(),
            Err(error) => matches!(error, StoreError::Incomplete(_)),
        },
        "s :q <<( :a :b :c )>> holds in every model, answered {}; the IRI control: {}",
        described(&answer),
        described(&control),
    );
    assert!(
        matches!(&control, Ok((rows, status)) if *rows == ["true"] && status.is_complete()),
        "{}",
        described(&control)
    );
}

#[test]
fn a_membership_the_taxonomy_gives_closes_its_class() {
    let dl = pipeline();
    insert(
        &dl,
        ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
         :C rdfs:subClassOf :D . :x a :A .",
    )
    .expect("data");
    // U1's only fact on D (x a D) is in L: D is closed, the query runs once.
    let (rows, status) = query(&dl, "SELECT ?x { ?x a :D }");
    assert_eq!(rows, ["x"]);
    assert!(status.is_complete());
    assert_eq!(status.paths, ["closed-predicates"]);
}

#[test]
fn a_candidate_the_union_splits_into_is_refuted() {
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    let (rows, status) = query(&dl, "SELECT ?x { ?x a :C }");
    assert!(rows.is_empty(), "{rows:?}");
    assert!(status.is_complete());
    let b = status.bounds.expect("bounds");
    assert_eq!((b.refuted, b.unresolved), (2, 0), "x and w");
}

const COURSES: &str = ":Student rdfs:subClassOf [ a owl:Restriction ; \
       owl:onProperty :takesCourse ; owl:someValuesFrom :Course ] . \
     :Course rdfs:subClassOf :Work . \
     :ann a :Student ; :takesCourse :c1 . :bob a :Student . :c1 a :Course .";

/// U1's facts beyond L all name a Skolem constant (LUBM's case): where the query has a
/// term or a variable whose value it reads at their ends, they give no answer, and L's
/// answers are complete in one evaluation.
#[test]
fn a_gap_of_skolem_constants_only_costs_one_evaluation_where_no_answer_can_name_them() {
    let dl = pipeline();
    insert(&dl, COURSES).expect("data");
    for (q, want) in [
        ("SELECT ?x { ?x :takesCourse :c1 }", vec!["ann"]),
        ("SELECT ?x ?y { ?x :takesCourse ?y }", vec!["ann"]),
        ("SELECT ?x { ?x a :Course }", vec!["c1"]),
        ("SELECT ?x { ?x a :Work }", vec!["c1"]),
        (
            "SELECT DISTINCT ?x ?y { { ?x :takesCourse ?y } UNION { ?y a :Work . ?x :takesCourse ?y } }",
            vec!["ann"],
        ),
        (
            "SELECT ?x ?y ?s { ?x :takesCourse ?y BIND(STR(?y) AS ?s) }",
            vec!["ann"],
        ),
    ] {
        let (rows, status) = query(&dl, q);
        assert_eq!(rows, want, "{q}");
        assert!(status.is_complete(), "{q}: {:?}", status.reasons());
        assert_eq!(status.paths, ["skolem-only-gap"], "{q}");
    }
    // Where they can: the bounds and the exact services decide.
    for (q, want) in [
        // An existential variable: bob takes some course.
        ("SELECT ?x { ?x :takesCourse ?y }", vec!["ann", "bob"]),
        // A path's inner nodes: bob takes some course, a Course and a Work.
        (
            "SELECT ?x ?w { ?x :takesCourse/rdf:type ?w }",
            vec!["ann", "bob"],
        ),
        // An ASK's variables are all existential.
        ("ASK { :bob :takesCourse ?y }", vec!["true"]),
    ] {
        let (mut rows, status) = query(&dl, q);
        rows.dedup();
        let mut want = want;
        want.dedup();
        assert_eq!(rows, want, "{q}");
        assert!(
            !status.paths.contains(&"skolem-only-gap"),
            "{q}: {status:?}"
        );
    }
}

#[test]
fn an_existential_answer_is_proved_by_rolling_up_the_query() {
    let dl = pipeline();
    insert(&dl, EMPLOYEE).expect("data");
    let (rows, status) = query(&dl, "SELECT ?x { ?x :worksFor ?y }");
    assert_eq!(rows, ["ann", "bob"]);
    assert!(status.is_complete(), "{:?}", status.reasons());
    assert!(
        status.paths.contains(&"exact-internalisable-cq"),
        "{:?}",
        status
    );
    let (rows, _) = query(&dl, "SELECT ?x { ?x :worksFor ?y . ?y a :Org }");
    assert_eq!(rows, ["ann"], "acme isn't known to be an Org");
    // With ?y an answer variable, ann's employer is anonymous: no named answer.
    let (rows, status) = query(&dl, "SELECT ?x ?y { ?x :worksFor ?y }");
    assert_eq!(rows, ["bob"]);
    assert!(status.is_complete());
    // ASK: some employer exists.
    let (rows, status) = query(&dl, "ASK { ?x :worksFor ?y . ?y a :Org }");
    assert_eq!(
        rows,
        ["true"],
        "{:?} {:?} {:?}",
        status.reasons(),
        status.paths,
        status.bounds
    );
    assert!(status.is_complete());
}

#[test]
fn non_monotone_operators_over_an_open_gap_are_sound_only() {
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    let (rows, status) = query(
        &dl,
        "SELECT ?x { ?x :knows ?y FILTER NOT EXISTS { ?y a :C } }",
    );
    assert_eq!(rows, ["z"], "over the lower bound");
    assert!(!status.is_complete());
    assert!(
        status.reasons()[0].contains("EXISTS"),
        "{:?}",
        status.reasons()
    );
}

#[test]
fn schema_vocabulary_and_variable_predicates_are_not_bounded() {
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    // A ⊑ D holds under OWL 2 DL; the RL closure doesn't have it, and U1 bounds no
    // schema statement: never reported complete.
    let (_, status) = query(&dl, "SELECT ?x { :A rdfs:subClassOf ?x }");
    assert!(!status.is_complete());
    assert!(
        status.reasons()[0].contains("subClassOf"),
        "{:?}",
        status.reasons()
    );
    let (_, status) = query(&dl, "SELECT ?x { ?x ?p :y }");
    assert!(status.reasons()[0].contains("variable predicate"));
    // Guard (holds on the base too): rdf:type and owl:sameAs between two distinct terms
    // are bounded.
    let (_, status) = query(&dl, "ASK { :x owl:sameAs :y }");
    assert!(status.is_complete(), "{:?}", status.reasons());
    // Reflexive owl:sameAs (OWL 2 Profiles table 4, eq-ref) is in neither bound: ?x = ?y
    // for every individual is missing, so not complete (RSH-04). A variable end is denied.
    let (_, status) = query(&dl, "SELECT ?x { ?x owl:sameAs ?y }");
    assert!(!status.is_complete(), "{:?}", status.reasons());
    assert!(
        status
            .reasons()
            .iter()
            .any(|r| r.contains("reads <http://www.w3.org/2002/07/owl#sameAs>")),
        "{:?}",
        status.reasons()
    );
}

#[test]
fn the_sound_and_exact_modes() {
    let dl = pipeline_with(DlConfig {
        answers: DlAnswers::Sound,
        ..DlConfig::default()
    });
    insert(&dl, UNION).expect("data");
    let (rows, status) = query(&dl, "SELECT ?x { ?x a :D }");
    assert_eq!(rows, ["x", "y"], "the lower bound alone");
    assert!(!status.is_complete());
    // Asked per query: exact answers, which a union query can't get.
    let (rows, status) =
        query_with(&dl, "SELECT ?x { ?x a :D }", Some(DlAnswers::Exact)).expect("exact");
    assert_eq!(rows, ["w", "x", "y"]);
    assert!(status.is_complete());
    let failed = query_with(
        &dl,
        "SELECT ?x { { ?x a :D } UNION { ?x a :C } }",
        Some(DlAnswers::Exact),
    );
    assert!(
        matches!(failed, Err(StoreError::Incomplete(_))),
        "{failed:?}"
    );
    let (rows, status) = query_with(
        &dl,
        "SELECT ?x { { ?x a :D } UNION { ?x a :C } }",
        Some(DlAnswers::CertainWhereComplete),
    )
    .expect("certain where complete");
    assert_eq!(rows, ["x", "y"]);
    assert!(status.reasons()[0].contains("neither proved nor refuted"));
}

#[test]
fn explain_and_plan_carry_the_status() {
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    let store = dl.store();
    let prepared = store
        .prepare_query(&SparqlQueryRequest::all(format!(
            "{PREFIXES}SELECT ?x {{ ?x a :D }}"
        )))
        .expect("prepared");
    let explained = store
        .explain_query(&prepared, &CancellationToken::new())
        .expect("explain");
    let status = explained.completeness.expect("a status");
    assert!(status.complete);
    assert!(explained.decided_by.contains(&"exact-ground-entailment"));
    let planned = store
        .plan_query(&prepared, &CancellationToken::new())
        .expect("plan");
    assert!(!planned.completeness.expect("a status").complete);
}

/// Term table for generated ontologies.
#[derive(Default)]
pub(super) struct Table {
    pub(super) text: Vec<String>,
    pub(super) ids: std::collections::HashMap<String, u64>,
}

impl Table {
    pub(super) fn id(&mut self, text: String) -> u64 {
        if let Some(&id) = self.ids.get(&text) {
            return id;
        }
        let id = self.text.len() as u64;
        self.ids.insert(text.clone(), id);
        self.text.push(text);
        id
    }
}

impl nrese_owl::Make for Table {
    fn blank(&mut self) -> u64 {
        let n = self.text.len();
        self.id(format!("_:w{n}"))
    }

    fn literal(&mut self, lexical: &str, datatype: &str) -> u64 {
        self.id(format!("\"{lexical}\"^^<{datatype}>"))
    }
}

/// Class queries on random ontologies with assertions: every complete answer is the
/// hypertableau's realisation of that class, and incomplete ones are within it.
#[test]
fn class_queries_answer_as_the_realisation_on_random_ontologies() {
    use nrese_owl::fuzz::{self, Name, Profile, Rng, Signature, Sizes};
    let (mut compared, mut complete) = (0, 0);
    for seed in 0..25u64 {
        let mut table = Table::default();
        for (_, iri) in nrese_owl::Vocabulary::iris() {
            table.id(format!("<{iri}>"));
        }
        let sig = Signature::new(Sizes::default(), &mut |name| match name {
            Name::Iri(iri) => table.id(format!("<{iri}>")),
            Name::Integer(i) => table.id(format!(
                "\"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
            )),
        });
        let profile = Profile {
            data: false,
            nominals: false,
            numbers: false,
            chains: false,
            ..Profile::sroiq()
        };
        let mut ontology = fuzz::ontology(&mut Rng::new(seed), &sig, profile);
        ontology.axioms.extend(sig.declarations());
        ontology.axioms.sort();
        ontology.axioms.dedup();
        ontology.sources = vec![Vec::new(); ontology.axioms.len()];
        let reference = nrese_dl::classify::realise(&ontology, &Default::default());
        if !reference.incomplete.is_empty() || !reference.taxonomy.complete() {
            continue;
        }
        if reference.taxonomy.classification.consistency != nrese_dl::verdict::Verdict::Consistent {
            continue;
        }
        let vocabulary =
            nrese_owl::Vocabulary::new(&|iri| table.ids.get(&format!("<{iri}>")).copied());
        let triples = nrese_owl::write(&ontology, &vocabulary, &mut table);
        let data: String = triples
            .iter()
            .map(|t| t.map(|x| table.text[x as usize].clone()).join(" ") + " .\n")
            .collect();
        let dl = pipeline();
        insert(&dl, &data).expect("a consistent ontology");
        compared += 1;
        let name = |t: u64| table.text[t as usize].trim_matches(['<', '>']).to_owned();
        for &class in &sig.classes {
            let expected: BTreeSet<String> = reference
                .individuals
                .iter()
                .zip(&reference.types)
                .filter(|(_, types)| types.contains(&class))
                .map(|(&a, _)| name(a))
                .collect();
            let q = format!("SELECT ?x {{ ?x a <{}> }}", name(class));
            let (rows, status) = query(&dl, &q);
            let got: BTreeSet<String> = rows
                .into_iter()
                .map(|r| format!("http://example.com/{r}"))
                .map(|r| r.replace("http://example.com/http", "http"))
                .collect();
            assert!(
                got.is_subset(&expected),
                "seed {seed}, {q}: unsound {:?}",
                got.difference(&expected).collect::<Vec<_>>()
            );
            if status.is_complete() {
                complete += 1;
                assert_eq!(
                    got, expected,
                    "seed {seed}, {q}: complete but missing answers"
                );
            }
        }
    }
    assert!(compared >= 15, "only {compared} ontologies compared");
    assert!(complete > 0, "no complete answer");
    eprintln!("{compared} ontologies, {complete} complete class queries");
}

/// A repeated query is answered from the result cache with the status a fresh evaluation
/// reports, and a query asked under another `dl-answers` mode never gets the first
/// mode's answer.
#[test]
fn cached_answers_carry_the_status_of_fresh_ones() {
    let dl = pipeline_with(DlConfig {
        answers: DlAnswers::Sound,
        ..DlConfig::default()
    });
    insert(&dl, UNION).expect("data");
    let ask = |query: &str, mode: Option<DlAnswers>| {
        let (rows, status) = query_with(&dl, query, mode).expect("answered");
        (rows, status.shared, status.paths)
    };
    // Closed predicates: evaluated over the snapshot as any query, so through the cache.
    let closed = "SELECT ?x { ?z :knows ?x }";
    let first = ask(closed, None);
    assert_eq!(first.0, ["y"]);
    let hits = dl.store().query_cache_stats().hits;
    assert_eq!(ask(closed, None), first);
    assert!(
        dl.store().query_cache_stats().hits > hits,
        "the repeat came from the cache: {:?}",
        dl.store().query_cache_stats()
    );
    let open = ask(closed, Some(DlAnswers::Exact));
    assert_eq!(
        (open.0.clone(), open.1.complete),
        (vec!["y".to_owned()], true)
    );
    // The bounds' modes: each answer as the mode decides, repeated.
    let union = "SELECT ?x { ?x a :D }";
    let sound = ask(union, None);
    assert_eq!(sound.0, ["x", "y"], "the lower bound alone");
    let exact = ask(union, Some(DlAnswers::Exact));
    assert_eq!(exact.0, ["w", "x", "y"]);
    assert!(exact.1.complete && !sound.1.complete);
    assert_eq!(ask(union, Some(DlAnswers::Exact)), exact);
    assert_eq!(ask(union, None), sound);
}

/// `w`, a B or a C, is a D in every model; `v`, a B or an E, is one only in some. `y` is a D by
/// its assertion. All three have a `:p` and a `:n`.
const SPLIT: &str = ":B rdfs:subClassOf :D . :C rdfs:subClassOf :D . :y a :B . \
     :w a [ owl:unionOf ( :B :C ) ] . :v a [ owl:unionOf ( :B :E ) ] . \
     :y :p :o ; :n 2 . :w :p :o ; :n 2 . :v :p :o ; :n 2 .";

/// Spec: SPARQL 1.1 §18.5 Join under OWL 2 Direct Semantics: every variable names an
/// individual, so two groups that are entailed are entailed together, and
/// `{ ?x a :D } { ?x :p ?y }` has the certain answers of the two triples in one group: `y` by
/// the lower bound, `w` proved and `v` refuted by the exact services, and nothing left open.
#[test]
fn two_groups_have_the_certain_answers_of_one() {
    let dl = pipeline();
    insert(&dl, SPLIT).expect("data");
    let mut wrong = Vec::new();
    for q in [
        "SELECT ?x ?y { ?x a :D . ?x :p ?y }",
        "SELECT ?x ?y { { ?x a :D } { ?x :p ?y } }",
        "SELECT ?x ?y { { ?x :p ?y } { ?x a :D } }",
    ] {
        let (rows, status) = query(&dl, q);
        let decided = status.bounds.map(|b| (b.lower, b.proved, b.refuted));
        if rows != ["w", "y"] || !status.is_complete() || decided != Some((1, 1, 1)) {
            wrong.push(format!(
                "{q}: {rows:?}, complete={}, {:?}, {:?}, open {:?}",
                status.is_complete(),
                status.bounds,
                status.reasons(),
                status.unresolved
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: SPARQL 1.1 §18.2.2.7: a filter reads its own group, where the other group's `?y` is
/// unbound: `?y > 1` is an error there and keeps no row, though every `:n` is 2, and
/// `COALESCE(?y < 1, true)` keeps every row, though no `:n` is below 1. Such groups are not one
/// pattern under a filter, so the exact services don't decide the second query: its answer is
/// the lower bound's `y`, and it says that it is not complete.
#[test]
fn a_filter_that_reads_the_other_group_keeps_two_groups_apart() {
    let dl = pipeline();
    insert(&dl, SPLIT).expect("data");
    let (rows, status) = query(
        &dl,
        "SELECT ?x ?y { { ?x a :D FILTER(?y > 1) } { ?x :n ?y } }",
    );
    assert!(rows.is_empty(), "{rows:?}, {:?}", status.reasons());
    let kept = "SELECT ?x ?y { { ?x a :D FILTER(COALESCE(?y < 1, true)) } { ?x :n ?y } }";
    let (rows, status) = query(&dl, kept);
    assert_eq!(rows, ["y"], "{:?}", status.reasons());
    assert!(!status.is_complete(), "{:?}", status.bounds);
}

/// Spec (docs/spec/reasoning-semantics.md, "What may be complete"): each reason why no certain row
/// is missing earns the word by itself, so an answer that rests on it is told `complete`: the rules
/// decide the ontology alone; the upper bound has nothing more on what the query reads, or only
/// individuals no answer names; one certain row answers an ASK; every candidate was decided; the
/// two bounds give the query the same rows; and stated facts, which no reasoning adds to.
#[test]
fn each_ground_earns_the_word() {
    let rules = ":Student rdfs:subClassOf :Person . :s a :Student .";
    let mut wrong = Vec::new();
    for (ground, data, q, path) in [
        (
            "the rules alone",
            rules,
            "SELECT ?x { ?x a :Person }",
            Some("closed-predicates"),
        ),
        (
            "closed",
            UNION,
            "SELECT ?x { ?x :knows ?y }",
            Some("closed-predicates"),
        ),
        (
            "closed for answers",
            COURSES,
            "SELECT ?x { ?x a :Course }",
            Some("skolem-only-gap"),
        ),
        (
            "a certain row",
            UNION,
            "ASK { :y a :B }",
            Some("lower-true-ask"),
        ),
        (
            "equal bounds",
            UNION,
            "SELECT ?x { ?x a :B ; :knows ?z }",
            Some("bounds-equal"),
        ),
        ("decided", UNION, "SELECT ?x { ?x a :C }", None),
    ] {
        let dl = pipeline();
        insert(&dl, data).expect("data");
        let (_, status) = query(&dl, q);
        let decided = match path {
            Some(path) => status.paths.contains(&path),
            None => status
                .bounds
                .is_some_and(|b| b.refuted > 0 && b.unresolved == 0),
        };
        if !decided || !status.is_complete() {
            wrong.push(format!(
                "{ground}: {:?}, {:?}",
                status.paths,
                status.reasons()
            ));
        }
    }
    let dl = pipeline();
    insert(&dl, UNION).expect("data");
    let mut stated = SparqlQueryRequest::all(format!("{PREFIXES}SELECT ?x {{ ?x a :B }}"));
    stated.read_model = Some(nrese_store::ReadModel::Asserted);
    stated.dl_answers = Some(DlAnswers::Exact);
    if let Err(refused) = dl.store().execute_query(&stated) {
        wrong.push(format!("stated facts: {refused}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
