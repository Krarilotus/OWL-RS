//! Step 4: the upper bound U1 in a stack of its own, maintained per commit. The
//! maintained U1 is checked against U1 evaluated afresh after every commit of a random
//! sequence (the design's rule: every incremental path against a clean rebuild), and
//! each performance choice has its guard: an assertion-only commit updates U1 by the
//! delta executor, a schema change rebuilds it, and U1 after an assertion commit proves
//! consistency without a DL engine.

use nrese_owl::fuzz::Rng;

use super::{ask, insert, pipeline, update};

/// A schema with what U1 approximates: existentials (Skolem constants), a union (split),
/// disjointness (clashes), a transitive property, an inverse.
const SCHEMA: &str = ":Person rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :parent ; \
       owl:someValuesFrom :Person ] . \
     :Person owl:equivalentClass [ owl:unionOf ( :Man :Woman ) ] . \
     :Man owl:disjointWith :Woman . \
     :ancestor a owl:TransitiveProperty . :parent rdfs:subPropertyOf :ancestor . \
     :child owl:inverseOf :parent . \
     :Parent owl:equivalentClass [ a owl:Restriction ; owl:onProperty :child ; \
       owl:someValuesFrom owl:Thing ] .";

/// U1's facts with its own terms (Skolem constants, fresh classes) as one name: their
/// numbering follows the clauses', which assertions read with the ontology shift. The
/// count of each of U1's own terms' facts is kept, so a lost or extra one shows.
fn canonical(facts: &[[String; 3]]) -> Vec<([String; 3], usize)> {
    let mut out = std::collections::BTreeMap::new();
    for fact in facts {
        let own = |t: &str| t.strip_prefix('<').is_some_and(nrese_dl::internal::is_made);
        let key = fact.clone().map(|t| match own(&t) {
            true => "<U1's own>".to_owned(),
            false => t,
        });
        *out.entry(key).or_insert(0) += 1;
    }
    out.into_iter().collect()
}

fn assert_matches_fresh(store: &nrese_store::StoreService, context: impl std::fmt::Display) {
    let [stack, eligible] = store.dl_upper_partitions_for_test(false).expect("U1");
    let [fresh_stack, fresh_eligible] =
        store.dl_upper_partitions_for_test(true).expect("U1 afresh");
    assert_eq!(
        canonical(&stack),
        canonical(&fresh_stack),
        "{context}: stack facts"
    );
    assert_eq!(
        canonical(&eligible),
        canonical(&fresh_eligible),
        "{context}: eligible program facts"
    );
}

/// Exercise a program fact leaving and re-entering eligibility as its assertion comes and goes.
fn check_eligible_assertion(pipeline: &nrese_store::MutationPipeline) {
    insert(
        pipeline,
        ":Mark a owl:Class . :marked a owl:NamedIndividual ,
        [ owl:complementOf [ owl:complementOf :Mark ] ] .",
    )
    .expect("eligible program fact");
    insert(pipeline, ":marked a :Mark .").expect("assertion");
    assert_matches_fresh(pipeline.store(), "asserted program fact");
    update(pipeline, "DELETE DATA { :marked a :Mark }").expect("retraction");
    assert_matches_fresh(pipeline.store(), "retracted program fact");
}

#[test]
fn the_maintained_upper_bound_is_the_one_evaluated_afresh() {
    let classes = ["Person", "Man", "Woman", "Parent"];
    let properties = ["parent", "child", "ancestor"];
    for seed in 0..6u64 {
        let dl = super::pipeline_with(nrese_store::DlConfig {
            consistency: nrese_store::DlConsistency::Off,
            ..nrese_store::DlConfig::default()
        });
        insert(&dl, SCHEMA).expect("schema");
        if seed == 0 {
            check_eligible_assertion(&dl);
        }
        let mut rng = Rng::new(seed);
        let mut asserted: Vec<String> = Vec::new();
        for step in 0..12 {
            let fact = if rng.one_in(2) {
                format!(":i{} a :{} .", rng.below(5), classes[rng.below(4) as usize])
            } else {
                format!(
                    ":i{} :{} :i{} .",
                    rng.below(5),
                    properties[rng.below(3) as usize],
                    rng.below(5)
                )
            };
            if !asserted.is_empty() && rng.one_in(3) {
                let gone = asserted.remove(rng.below(asserted.len() as u64) as usize);
                update(&dl, &format!("DELETE DATA {{ {gone} }}")).expect("delete");
            } else {
                insert(&dl, &fact).expect("insert");
                asserted.push(fact);
            }
            assert_matches_fresh(dl.store(), format_args!("seed {seed}, step {step}"));
            assert_eq!(
                dl.store().dl_bounds().last,
                "delta",
                "seed {seed}, step {step}"
            );
        }
    }
}

/// What U1 equates (a functional property over an existential, a key) gives it classes,
/// kept by representatives: a commit then evaluates U1 afresh, one without classes keeps
/// it by the delta executor. Either way the U1 a commit leaves is the one evaluated afresh.
/// `NRESE_FUZZ_CASES` sets the seeds (ADR-0011's equality work: sweep about 200).
#[test]
fn the_upper_bound_with_equality_classes_is_the_one_evaluated_afresh() {
    const EQUALITY: &str = ":Student rdfs:subClassOf [ a owl:Restriction ; \
           owl:onProperty :enrollIn ; owl:someValuesFrom :Dept ] . \
         :enrollIn a owl:FunctionalProperty . :Dept owl:hasKey ( :code ) . \
         :A rdfs:subClassOf [ owl:unionOf ( :Dept :Lab ) ] .";
    let seeds = std::env::var("NRESE_FUZZ_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(8u64);
    let (mut with_classes, mut by_delta) = (0, 0);
    for seed in 0..seeds {
        let dl = super::pipeline_with(nrese_store::DlConfig {
            consistency: nrese_store::DlConsistency::Off,
            ..nrese_store::DlConfig::default()
        });
        insert(&dl, EQUALITY).expect("schema");
        if seed == 0 {
            check_eligible_assertion(&dl);
        }
        let mut rng = Rng::new(seed);
        let mut asserted: Vec<String> = Vec::new();
        for step in 0..10 {
            let (a, b) = (rng.below(5), rng.below(5));
            let fact = match rng.below(4) {
                0 => format!(":i{a} a :Student ."),
                1 => format!(":i{a} :enrollIn :i{b} ."),
                2 => format!(":i{a} :code {} .", rng.below(2)),
                _ => format!(":i{a} a :A ."),
            };
            if !asserted.is_empty() && rng.one_in(3) {
                let gone = asserted.remove(rng.below(asserted.len() as u64) as usize);
                update(&dl, &format!("DELETE DATA {{ {gone} }}")).expect("delete");
            } else {
                insert(&dl, &fact).expect("insert");
                asserted.push(fact);
            }
            assert_matches_fresh(dl.store(), format_args!("seed {seed}, step {step}"));
            match dl.store().dl_bounds().last {
                "delta" => by_delta += 1,
                _ => with_classes += 1,
            }
        }
    }
    // Both ways are taken.
    assert!(
        with_classes > 0 && by_delta > 0,
        "{with_classes} afresh, {by_delta} by delta"
    );
}

/// U1 equates both departments with its one constant for `∃enrollIn.Dept`: a class kept
/// by a representative. Both are departments, as OWL 2 DL has it (each student's only
/// `enrollIn` is a `Dept`), but U1's stack says so of the representative alone: read
/// expanded, U1 bounds both; read as stored, the answer would say complete without one.
/// U1's equality of the two departments is its own (an over-approximation): refuted.
#[test]
fn an_upper_bound_with_equality_classes_is_read_expanded() {
    let dl = pipeline();
    insert(
        &dl,
        ":Student rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :enrollIn ; \
           owl:someValuesFrom :Dept ] . :enrollIn a owl:FunctionalProperty . \
         :s1 a :Student ; :enrollIn :d1 . :s2 a :Student ; :enrollIn :d2 .",
    )
    .expect("data");
    let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x a :Dept }");
    assert_eq!(rows, ["d1", "d2"], "{:?}", status.reasons());
    assert!(status.is_complete(), "{:?}", status.reasons());
    // Guard (holds on the base too): the two constants are decided, U1's equality refuted.
    let (rows, status) = super::queries::query(&dl, "ASK { :d1 owl:sameAs :d2 }");
    assert_eq!(rows, ["false"], "U1's equality is not an answer");
    assert!(status.is_complete(), "{:?}", status.reasons());
    // `?x = :d1` (eq-ref, OWL 2 Profiles table 4) is in neither bound: not complete
    // (RSH-04).
    let (rows, status) = super::queries::query(&dl, "SELECT ?x { :d1 owl:sameAs ?x }");
    assert!(
        !rows.contains(&"d2".to_owned()),
        "U1's equality is not an answer: {rows:?}"
    );
    assert!(!status.is_complete(), "{:?}", status.reasons());
}

#[test]
fn the_upper_bound_is_never_visible_as_inferred_data() {
    let dl = pipeline();
    insert(&dl, &format!("{SCHEMA} :ann a :Person .")).expect("data");
    let report = dl.store().dl_bounds();
    assert!(report.unavailable.is_none(), "{report:?}");
    assert!(report.upper_facts > 0, "U1 has facts beyond L: {report:?}");
    // ann's parent is a Skolem constant in U1, never an answer and never a statement.
    let result = dl
        .store()
        .execute_query_str("SELECT * { ?s ?p ?o }")
        .expect("query");
    let text = String::from_utf8(result.payload).expect("utf8");
    assert!(!text.contains("dl u1 "), "{text}");
    // That ann has a parent is certain; who isn't.
    assert!(ask(&dl, ":ann :parent ?someone"));
    let result = dl
        .store()
        .execute_query_str(&format!(
            "{}SELECT ?p {{ :ann :parent ?p }}",
            super::PREFIXES
        ))
        .expect("query");
    let text = String::from_utf8(result.payload).expect("utf8");
    assert!(!text.contains("\"value\""), "{text}");
}

#[test]
fn assertion_commits_update_the_bound_by_delta_and_schema_commits_rebuild_it() {
    let dl = pipeline();
    insert(&dl, SCHEMA).expect("schema");
    assert_eq!(dl.store().dl_bounds().last, "rebuilt");
    // Not a Person (whom U1's split union would make a Man and a Woman, a clash).
    insert(&dl, ":ann :parent :bob .").expect("an assertion");
    assert_eq!(dl.store().dl_bounds().last, "delta");
    // U1 proves the data consistent: no DL engine ran for the commit.
    let status = dl.store().dl().status().expect("status");
    assert_eq!(status.consistency.engine, "upper-bound");
    assert_eq!(status.consistency.verdict.as_str(), "consistent");
    insert(&dl, ":Parent rdfs:subClassOf :Human .").expect("a schema change");
    assert_eq!(dl.store().dl_bounds().last, "rebuilt");
    // A class U1 wasn't compiled for: rebuilt as well.
    insert(&dl, ":bob a :Martian .").expect("new vocabulary");
    assert_eq!(dl.store().dl_bounds().last, "rebuilt");
}

#[test]
fn a_clash_in_the_upper_bound_sends_the_check_to_a_dl_engine() {
    let dl = pipeline();
    insert(&dl, SCHEMA).expect("schema");
    // ann is a Person: U1 splits the union, making her a Man and a Woman, a clash; only
    // the hypertableau can tell that a model exists.
    insert(&dl, ":ann a :Person .").expect("consistent");
    let status = dl.store().dl().status().expect("status");
    assert_eq!(status.consistency.engine, "hypertableau");
    assert_eq!(status.consistency.verdict.as_str(), "consistent");
}

/// A key is a rule of U1 (over every term: more equalities, still an upper bound), so an
/// ontology with one keeps U1: it bounds the answers and proves consistency on commit,
/// where the key's axiom counted as uncovered sent every commit to the hypertableau.
#[test]
fn a_key_keeps_the_upper_bound() {
    let dl = pipeline();
    insert(
        &dl,
        ":D owl:hasKey ( :k ) . :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . \
         :d1 a :D ; :k 7 . :d2 a :D ; :k 7 . :d1 a :E .",
    )
    .expect("data");
    let bounds = dl.store().dl_bounds();
    assert_eq!(bounds.unavailable, None, "{bounds:?}");
    insert(&dl, ":d3 a :A .").expect("an assertion");
    let status = dl.store().dl().status().expect("status");
    assert_eq!(status.consistency.engine, "upper-bound");
    // The key equates d1 and d2: d2 is an E.
    let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x a :E }");
    assert_eq!(rows, ["d1", "d2"]);
    assert!(status.is_complete(), "{:?}", status.reasons());
}

/// U1 compares data values by value, OWL 2's identity of data values: a key over one
/// value written two ways (`"07"` and `"7"` as `xsd:integer`) equates its individuals:
/// compared by term, U1 would miss that, and the answers without it would say they are
/// complete. A `hasValue` of `7.0` as `xsd:decimal` holds for `7` as `xsd:integer` too.
#[test]
fn data_values_are_compared_by_value() {
    let dl = pipeline();
    insert(
        &dl,
        ":D owl:hasKey ( :k ) . :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . \
         :d1 a :D ; :k \"07\"^^xsd:integer . :d2 a :D ; :k \"7\"^^xsd:integer . :d1 a :E . \
         :Seven owl:equivalentClass [ a owl:Restriction ; owl:onProperty :age ; \
           owl:hasValue \"7.0\"^^xsd:decimal ] . \
         :p :age \"7\"^^xsd:integer ; :name \"Seven\" , \"7\" .",
    )
    .expect("data");
    // Only the literals some rule compares are read by value (the key's: "07" and "7"),
    // never one nothing compares: the `hasValue`'s 7.0 is on `:age`, which no rule
    // compares, nor a name (LUBM's names, e-mail addresses and telephone numbers:
    // 107,410 literals at LUBM(10)).
    assert_eq!(dl.store().dl_bounds().literals_by_value, 2);
    for (q, want) in [
        ("SELECT ?x { ?x a :E }", vec!["d1", "d2"]),
        ("SELECT ?x { ?x a :Seven }", vec!["p"]),
    ] {
        let (rows, status) = super::queries::query(&dl, q);
        assert!(
            rows == want || !status.is_complete(),
            "{q}: {rows:?} said complete without what the equal values entail"
        );
        assert_eq!(rows, want, "{q}: {:?}", status.reasons());
        assert!(status.is_complete(), "{q}: {:?}", status.reasons());
    }
}

/// A value written two ways where a key compares it opens only the predicates that hold it:
/// a read of an unrelated predicate in a store of a few thousand facts is still answered
/// from the lower bound alone, complete.
#[test]
fn a_value_written_two_ways_leaves_an_unrelated_read_closed() {
    let mut data = String::from(
        ":D owl:hasKey ( :k ) . :k a owl:DatatypeProperty . \
         :a a :D ; :k \"07\"^^xsd:integer . :b a :D ; :k \"7\"^^xsd:integer . ",
    );
    for i in 0..2000 {
        data.push_str(&format!(":i{i} :knows :i{} ; :name \"n{i}\" . ", i + 1));
    }
    let dl = pipeline();
    insert(&dl, &data).expect("data");
    let (rows, status) = super::queries::query(&dl, "SELECT ?x { :i0 :knows ?x }");
    assert_eq!(rows, ["i1"]);
    assert!(status.is_complete(), "{:?}", status.reasons());
    assert_eq!(status.paths, ["closed-predicates"]);
}

/// U1 and its read view are the store's to keep, so the queries' memory pays for them while
/// they are kept (SYN-61): kept, they are charged there; where it can't hold them (half of
/// what they took with room), U1 is unavailable instead of kept uncharged.
#[test]
fn the_upper_bound_kept_is_charged_to_the_queries_memory() {
    let store = |limit: usize| {
        let config = nrese_store::StoreConfig {
            total_query_memory_bytes: limit,
            ..crate::support::in_memory_store_config()
        };
        let dl = nrese_store::MutationPipeline::new(
            std::sync::Arc::new(nrese_store::StoreService::new(config).expect("store")),
            std::sync::Arc::new(nrese_reasoner::ReasonerService::new(
                nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Dl),
            )),
        );
        insert(&dl, SCHEMA).expect("schema");
        insert(
            &dl,
            ":ann a :Person . :bob :parent :ann . :cid :child :bob .",
        )
        .expect("data");
        // Seed enough individuals in small batches so U1's own kept memory (without an eager
        // upper-view snapshot) exceeds twice the update evaluator's scratch for `SCHEMA`.
        for batch in 0..20 {
            let mut chunk = String::new();
            for j in 0..5 {
                let i = batch * 5 + j;
                chunk.push_str(&format!(":p{i} a :Person . "));
            }
            insert(&dl, &chunk).expect("batch");
        }
        dl
    };
    let roomy = store(1 << 30);
    let bounds = roomy.store().dl_bounds();
    assert_eq!(bounds.unavailable, None, "{bounds:?}");
    let (used, ..) = roomy.store().query_memory().expect("the queries' pool");
    assert!(
        used > 0,
        "U1 and its view kept with nothing charged: {bounds:?}"
    );
    let tight = store(used / 2);
    let bounds = tight.store().dl_bounds();
    assert!(
        bounds
            .unavailable
            .as_deref()
            .is_some_and(|why| why.contains("memory")),
        "{bounds:?}"
    );
}

/// A key compares its property's values. One U1 can't read may equal another value of the
/// property, so U1, which keeps it apart, may miss an equality the key makes, and its bound
/// can exclude no answer: the store's bounds say they bound none, and then why. Such a value
/// is a literal of a datatype outside the map (under some datatype map it equals any value),
/// on one load, on a later commit and on a subproperty of the key's property; a JSON number,
/// an `xsd:double` (RDF 1.2 Concepts §A.3), so `"7"^^rdf:JSON` is the value of
/// `"7.0E0"^^xsd:double`; and a valid integer too large for the store to represent, which
/// another form of the same integer may equal. Two different values of the map leave the
/// bounds available.
#[test]
fn a_key_value_the_upper_bound_cant_read_leaves_it_bounding_no_answer() {
    const KEY: &str = ":K owl:hasKey ( :id ) . :id a owl:DatatypeProperty . :E a owl:Class . \
         :a a owl:NamedIndividual , :K , :E . \
         :b a owl:NamedIndividual , :K ; :id \"7.0E0\"^^xsd:double .";
    const JSON: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#JSON>";
    let unavailable = |commits: &[String]| {
        let dl = pipeline();
        for (i, commit) in commits.iter().enumerate() {
            insert(&dl, commit).unwrap_or_else(|e| panic!("commit {i}: {e:?}"));
        }
        dl.store().dl_bounds().unavailable
    };
    let (mut wrong, mut worded) = (Vec::new(), Vec::new());
    for (name, commits, bounds_none) in [
        (
            "a value outside the map, in one load",
            vec![format!("{KEY} :a :id \"x\"^^:T .")],
            true,
        ),
        (
            "a value outside the map, in a later commit",
            vec![KEY.to_owned(), ":a :id \"x\"^^:T .".to_owned()],
            true,
        ),
        (
            "a value outside the map on a subproperty of the key's property",
            vec![format!(
                "{KEY} :id2 a owl:DatatypeProperty ; rdfs:subPropertyOf :id . :a :id2 \"x\"^^:T ."
            )],
            true,
        ),
        (
            "a JSON number",
            vec![format!("{KEY} :a :id \"7\"^^{JSON} .")],
            true,
        ),
        (
            "a valid integer too large to represent",
            vec![format!(
                "{KEY} :a :id \"10000000000000000000000000000000000000000\"^^xsd:integer ."
            )],
            true,
        ),
        (
            "two different values of the map",
            vec![format!("{KEY} :a :id 8 .")],
            false,
        ),
    ] {
        let got = unavailable(&commits);
        if got.is_some() != bounds_none {
            wrong.push(format!("{name}: unavailable {got:?}"));
        } else if bounds_none
            && !got
                .as_deref()
                .is_some_and(|why| why.contains("can't be read"))
        {
            worded.push(format!("{name}: unavailable {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "bounding: {}", wrong.join("\n"));
    assert!(worded.is_empty(), "the reason: {}", worded.join("\n"));
}

/// The same key value written two ways, `"1"` followed by forty zeros and the same with a
/// leading zero, both `xsd:integer`: one integer, valid, and too large for the store to
/// represent. The key makes `a` and `b` one individual, so `b` is an `E` as `a` is: the answer
/// holds `b`, or says it is incomplete, on one load and with `a`'s value in a later commit.
/// What guards it is the data's consistency under OWL 2 DL: it stays unknown on a number the
/// store can't represent, so the read is never complete.
#[test]
fn a_key_over_one_large_integer_written_two_ways_never_answers_completely_without_both() {
    const LARGE: &str = "10000000000000000000000000000000000000000";
    let key = format!(
        ":K owl:hasKey ( :id ) . :id a owl:DatatypeProperty . :E a owl:Class . \
         :a a owl:NamedIndividual , :K , :E . \
         :b a owl:NamedIndividual , :K ; :id \"{LARGE}\"^^xsd:integer ."
    );
    let value = format!(":a :id \"0{LARGE}\"^^xsd:integer .");
    let mut wrong = Vec::new();
    for (name, commits) in [
        ("one load", vec![format!("{key} {value}")]),
        ("a later commit", vec![key.clone(), value.clone()]),
    ] {
        let dl = pipeline();
        for (i, commit) in commits.iter().enumerate() {
            insert(&dl, commit).unwrap_or_else(|e| panic!("{name}, commit {i}: {e:?}"));
        }
        let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x a :E }");
        println!(
            "CELL {name}: rows {rows:?}; complete {}; reasons {:?}; paths {:?}; bounds {:?}",
            status.is_complete(),
            status.reasons(),
            status.paths,
            status.bounds
        );
        if !rows.iter().any(|r| r == "b") && status.is_complete() {
            wrong.push(format!("{name}: {rows:?}, said complete"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Whether U1 bounds the answers depends on the values it compares, never on a literal no
/// comparison reaches: `A ⊑ ∃p.{"x"^^:T}` with `p` in no key leaves the bounds available. The
/// same literal where it feeds a key, through `id2 ⊑ id` with the key on `id` and an
/// individual in `A`, may equal the key's other value: the bounds are unavailable.
#[test]
fn a_literal_no_comparison_reaches_leaves_the_bounds_available() {
    let some = |property: &str| {
        format!(
            ":A a owl:Class . :E a owl:Class . :{property} a owl:DatatypeProperty . \
             :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :{property} ; \
               owl:someValuesFrom [ a rdfs:Datatype ; owl:oneOf ( \"x\"^^:T ) ] ] . \
             :a a owl:NamedIndividual , :E ."
        )
    };
    let mut wrong = Vec::new();
    for (name, data, bounds_none) in [
        ("a literal on a property no key reaches", some("p"), false),
        (
            "a literal feeding a key through a subproperty",
            format!(
                "{} :K owl:hasKey ( :id ) . :id a owl:DatatypeProperty . \
                 :id2 rdfs:subPropertyOf :id . :c a owl:NamedIndividual , :K , :A . \
                 :b a owl:NamedIndividual , :K ; :id 7 .",
                some("id2")
            ),
            true,
        ),
    ] {
        let dl = pipeline();
        insert(&dl, &data).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let got = dl.store().dl_bounds().unavailable;
        if got.is_some() != bounds_none {
            wrong.push(format!("{name}: unavailable {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A range of every datatype of the map holds every value a literal of the map has, however
/// large: with `"1"` and forty zeros as `xsd:integer` on `p`, or on another property `q`, U1
/// proves the data consistent. A literal of a datatype outside the map (`"x"^^:T`) may have a
/// value outside every datatype of the map: on `p`, U1 proves nothing. Deleted again, U1's
/// proof is back, as for a load without it.
#[test]
fn the_upper_bound_proves_a_range_of_the_map_over_its_own_values() {
    const RANGE: &str = ":p a owl:DatatypeProperty ; rdfs:range [ a rdfs:Datatype ; \
         owl:unionOf ( owl:real xsd:float xsd:double rdf:PlainLiteral xsd:boolean xsd:hexBinary \
           xsd:base64Binary xsd:anyURI xsd:dateTime rdf:XMLLiteral ) ] . \
         :q a owl:DatatypeProperty . :a a owl:NamedIndividual .";
    const LARGE: &str = "\"10000000000000000000000000000000000000000\"^^xsd:integer";
    let by_upper = |changes: &[String]| {
        let dl = pipeline();
        insert(&dl, RANGE).expect("the range");
        for (i, change) in changes.iter().enumerate() {
            update(&dl, change).unwrap_or_else(|e| panic!("change {i}: {e:?}"));
        }
        let status = dl.store().dl().status().expect("status");
        (
            status.consistency.engine == "upper-bound",
            status.consistency.engine,
        )
    };
    let mut wrong = Vec::new();
    for (name, changes, proved) in [
        (
            "a large integer on p",
            vec![format!("INSERT DATA {{ :a :p {LARGE} }}")],
            true,
        ),
        (
            "a large integer on q",
            vec![format!("INSERT DATA {{ :a :q {LARGE} }}")],
            true,
        ),
        (
            "a literal outside the map on p",
            vec!["INSERT DATA { :a :p \"x\"^^:T }".to_owned()],
            false,
        ),
        (
            "a literal outside the map on p, deleted again",
            vec![
                "INSERT DATA { :a :p \"x\"^^:T }".to_owned(),
                "DELETE DATA { :a :p \"x\"^^:T }".to_owned(),
            ],
            true,
        ),
    ] {
        let (got, engine) = by_upper(&changes);
        if got != proved {
            wrong.push(format!("{name}: decided by {engine:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The bounds after a commit are the bounds a fresh load of the same data gives: an
/// unreadable key value (`"x"^^:T`, a datatype outside the map) inserted, a second one
/// inserted, the first deleted, the second (the last) deleted, and the first inserted again.
/// Beside the key, an unrelated `A ⊑ B ⊔ C` with `A` empty. Each commit is applied to the
/// bounds as a delta; after each, whether they are available, `E`'s rows and whether the
/// answer is complete equal a fresh load's.
#[test]
fn the_bounds_after_inserting_and_deleting_unread_values_are_a_fresh_loads() {
    const BASE: &str = ":K owl:hasKey ( :id ) . :id a owl:DatatypeProperty . :E a owl:Class . \
         :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . \
         :a a owl:NamedIndividual , :K , :E . :b a owl:NamedIndividual , :K ; :id 7 . \
         :c a owl:NamedIndividual , :K .";
    const X: &str = ":a :id \"x\"^^:T .";
    const Y: &str = ":c :id \"y\"^^:T .";
    let seen = |dl: &nrese_store::MutationPipeline| {
        let (rows, status) = super::queries::query(dl, "SELECT ?x { ?x a :E }");
        let bounds = dl.store().dl_bounds();
        (bounds.unavailable.is_some(), rows, status.is_complete())
    };
    let dl = pipeline();
    insert(&dl, BASE).expect("the base");
    let mut wrong = Vec::new();
    for (name, change, after) in [
        (
            "an unread value inserted",
            format!("INSERT DATA {{ {X} }}"),
            vec![X],
        ),
        (
            "a second inserted",
            format!("INSERT DATA {{ {Y} }}"),
            vec![X, Y],
        ),
        (
            "the first deleted",
            format!("DELETE DATA {{ {X} }}"),
            vec![Y],
        ),
        ("the last deleted", format!("DELETE DATA {{ {Y} }}"), vec![]),
        (
            "the first inserted again",
            format!("INSERT DATA {{ {X} }}"),
            vec![X],
        ),
    ] {
        update(&dl, &change).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let last = dl.store().dl_bounds().last;
        let got = seen(&dl);
        let fresh = pipeline();
        insert(&fresh, &format!("{BASE} {}", after.join(" "))).expect("a fresh load");
        let want = seen(&fresh);
        println!(
            "CELL {name}: applied as {last}; (unavailable, rows, complete) {got:?}, fresh {want:?}"
        );
        if last != "delta" {
            wrong.push(format!("{name}: applied as {last}, not a delta"));
        }
        if got != want {
            wrong.push(format!("{name}: {got:?}, a fresh load {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A key joins equal values written on a subproperty; the bound reads the values the rules
/// put on the key's property. A value written on `:id2 ⊑ :id` and an equal one on `:id` are
/// one value, so the key on `:id` makes `a` and `b` one individual, and `b` is an `E` as `a`
/// is: `E`'s instances are `a` and `b`, and the answer says it is complete. Three cells:
/// `"07"` and `"7"` as `xsd:integer` on one load; the same with the subproperty's value in a
/// later commit; and `"7"^^xsd:integer` against `"7.0"^^xsd:decimal` on one load (one value,
/// two datatypes and two forms: no lexical form joins them). Each cell prints which branch it
/// took (`b` present, or incomplete), its status and the bounds, as a `CELL` line.
#[test]
fn a_key_joins_equal_values_written_on_a_subproperty() {
    let key = |b_value: &str| {
        format!(
            ":K owl:hasKey ( :id ) . :id a owl:DatatypeProperty . \
             :id2 a owl:DatatypeProperty ; rdfs:subPropertyOf :id . :E a owl:Class . \
             :a a owl:NamedIndividual , :K , :E . \
             :b a owl:NamedIndividual , :K ; :id {b_value} ."
        )
    };
    let (integer, decimal) = (key("\"7\"^^xsd:integer"), key("\"7.0\"^^xsd:decimal"));
    let value = |a_value: &str| format!(":a :id2 {a_value} .");
    let mut wrong = Vec::new();
    for (name, commits) in [
        (
            "07 and 7, one load",
            vec![format!("{integer} {}", value("\"07\"^^xsd:integer"))],
        ),
        (
            "07 and 7, a later commit",
            vec![integer.clone(), value("\"07\"^^xsd:integer")],
        ),
        (
            "an integer and a decimal, one load",
            vec![format!("{decimal} {}", value("\"7\"^^xsd:integer"))],
        ),
    ] {
        let dl = pipeline();
        for (i, commit) in commits.iter().enumerate() {
            insert(&dl, commit).unwrap_or_else(|e| panic!("{name}, commit {i}: {e:?}"));
        }
        let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x a :E }");
        let has_b = rows.iter().any(|r| r == "b");
        let branch = match (has_b, status.is_complete()) {
            (true, _) => "b present",
            (false, false) => "incomplete",
            (false, true) => "WRONG: a complete answer without b",
        };
        println!(
            "CELL {name}: {branch}; rows {rows:?}; complete {}; reasons {:?}; paths {:?}; \
             bounds {:?}; dl_bounds {:?}",
            status.is_complete(),
            status.reasons(),
            status.paths,
            status.bounds,
            dl.store().dl_bounds()
        );
        if rows != ["a", "b"] || !status.is_complete() {
            wrong.push(format!(
                "{name}: {rows:?}, complete {}: {:?}",
                status.is_complete(),
                status.reasons()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
