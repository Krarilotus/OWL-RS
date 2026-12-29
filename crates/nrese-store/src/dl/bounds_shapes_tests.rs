//! The RL route's short cut with SHACL content under `owl2-dl`: the kinds the route keeps
//! remember the SHACL predicates and classes the reader read as SHACL content, so a later
//! shape write that uses only those keeps the route without reading the ontology again; a
//! first use of one, or an OWL use of one, reads it again. After each commit the route
//! agrees with a fresh read of the same revision ([`super::afresh`]). Whether a commit read
//! the ontology again is seen at [`Point::Read`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::seam::{self, Point};
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig,
    StoreService,
};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

const PREFIXES: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// An OWL 2 RL ontology the shapes stand beside.
const ONTOLOGY: &str = ":Student rdfs:subClassOf :Person . :knows a owl:ObjectProperty . \
     :ann a :Student ; :knows :bob . :bob a :Person .";

/// A store under `owl2-dl` with [`ONTOLOGY`] committed, on the RL route.
fn on_the_route() -> (Arc<StoreService>, MutationPipeline) {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    update(&store, &pipeline, &format!("INSERT DATA {{ {ONTOLOGY} }}"));
    assert_eq!(
        store.dl_bounds().last,
        "rules",
        "the ontology is in OWL 2 RL"
    );
    (store, pipeline)
}

/// Commits the update `text`: whether it read the ontology again.
fn update(store: &StoreService, pipeline: &MutationPipeline, text: &str) -> bool {
    let read = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&read);
    seam::set(&store.dl().bounds, Point::Read, move || {
        seen.store(true, Ordering::SeqCst)
    });
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{text}"))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .expect("the commit is consistent");
    let read = read.load(Ordering::SeqCst);
    // An unfired hook would fire at a later commit's read.
    seam::set(&store.dl().bounds, Point::Read, || {});
    read
}

/// The route after the last commit, `rules` or another, and whether a fresh read of the same
/// revision takes the rules' route: they must agree.
fn route(store: &StoreService) -> (&'static str, bool) {
    let last = store.dl_bounds().last;
    let snapshot = store.read_snapshot(None).unwrap();
    (last, super::afresh(store, &snapshot).1.is_some())
}

/// Spec (the route's kept kinds, `Kinds::keep`: a commit that gives no term a new kind keeps
/// the route without reading the ontology again): on an OWL 2 RL ontology, a first
/// shape write reads the ontology again and keeps the route; a second write of the same SHACL
/// vocabulary, a shape without lists, keeps it without a read; so does a deletion of one of
/// its statements; an OWL axiom on a SHACL term (`sh:path` declared an object property) reads
/// again and leaves the route. Each step's route agrees with a fresh read of its revision.
#[test]
fn shape_writes_keep_the_route_and_an_axiom_on_a_shacl_term_leaves_it() {
    let (store, pipeline) = on_the_route();
    let steps = [
        (
            "first shape",
            "INSERT DATA { :S1 a sh:NodeShape ; sh:targetClass :Person ; sh:property :P1 . \
             :P1 sh:path :knows ; sh:class :Person . }",
            true,
            true,
        ),
        (
            "second shape",
            "INSERT DATA { :S2 a sh:NodeShape ; sh:targetClass :Student ; sh:property :P2 . \
             :P2 sh:path :knows ; sh:class :Person . }",
            false,
            true,
        ),
        (
            "deletion",
            "DELETE DATA { :S1 sh:targetClass :Person . }",
            false,
            true,
        ),
        (
            "axiom on sh:path",
            "INSERT DATA { sh:path a owl:ObjectProperty . }",
            true,
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, text, reads, routed) in steps {
        let read = update(&store, &pipeline, text);
        let (last, fresh) = route(&store);
        let line = format!("{what}: route {last}, fresh read routed {fresh}, read again {read}");
        eprintln!("{line}");
        if (last == "rules") != routed || fresh != routed || read != reads {
            wrong.push(line);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (OWL 2 Structural Specification §5.9, punning: a SHACL term used as an individual is
/// punned; the kept kinds take SHACL terms as names, with no exemption of the namespace): with
/// shapes on the route, a later commit that makes `sh:path` an individual (`sh:path owl:sameAs :alias`)
/// reads the ontology again and leaves the route, as a fresh read of the revision does.
#[test]
fn a_later_equality_on_a_shacl_predicate_reads_again_and_leaves_the_route() {
    let (store, pipeline) = on_the_route();
    update(
        &store,
        &pipeline,
        "INSERT DATA { :S1 a sh:NodeShape ; sh:targetClass :Person ; sh:property :P1 . \
         :P1 sh:path :knows . }",
    );
    let read = update(
        &store,
        &pipeline,
        "INSERT DATA { sh:path owl:sameAs :alias . }",
    );
    let (last, fresh) = route(&store);
    eprintln!("route {last}, fresh read routed {fresh}, read again {read}");
    assert_ne!(last, "rules");
    assert!(!fresh, "a fresh read took the rules' route");
    assert!(read, "the commit read the ontology again");
}

/// An ontology off the rules' route (an existential), with `:knows` an object property.
const OFF_THE_ROUTE: &str = ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
     owl:someValuesFrom :B ] . :a a :A . :knows a owl:ObjectProperty . :ann :knows :bob .";

/// The SHACL property a prior state already names before its first content, and that first
/// content, as the integration tests' family has them (`tests/it/dl/shapes.rs`): (a) declared
/// an annotation property, beside other SHACL content; (b) declared another kind; (c) used as
/// an individual; (d) named in a SHACL list; (e) named by an axiom. The last field is the route
/// the reading rule gives a fresh read after the content (`true`: the rules'): off it in each
/// case, a SHACL statement then read as any other punning `:knows`.
const NAMED_BEFORE: [(&str, &str, &str, bool); 5] = [
    (
        "(a) declared an annotation property",
        "sh:message a owl:AnnotationProperty . :s sh:path :knows .",
        ":s sh:message \"hint\" .",
        false,
    ),
    (
        "(b) declared another kind",
        "sh:path a owl:ObjectProperty .",
        ":s sh:path :knows .",
        false,
    ),
    (
        "(c) used as an individual",
        ":x :knows sh:path .",
        ":s sh:path :knows .",
        false,
    ),
    (
        "(d) named in a list",
        ":s sh:in ( sh:path ) .",
        ":s sh:path :knows .",
        false,
    ),
    (
        "(e) named by an axiom",
        "sh:path rdfs:subPropertyOf :knows .",
        ":s sh:path :knows .",
        false,
    ),
];

/// The reads a commit's store and a fresh one are compared by, as the integration tests'
/// (`tests/it/dl/shapes.rs`): through `sh:path`, of `owl:Thing`, through any predicate.
const READS: [&str; 3] = [
    "SELECT ?x { ?x sh:path ?o }",
    "SELECT ?x { ?x a owl:Thing }",
    "SELECT ?x { ?x ?p :q }",
];

/// The answers of a one-variable `read`, sorted, and their status whole (soundness,
/// completeness, the reasons' texts, the bounds' counts: every public field): an IRI written
/// whole, a literal quoted, each blank node `_:` with the number of answers it is, so that two
/// stores' answers are equal exactly when they are equal up to a renaming of blank nodes (RDF
/// 1.1 Concepts §3.6).
fn answers(store: &StoreService, read: &str) -> (Vec<String>, crate::Claim) {
    let request = crate::SparqlQueryRequest::all(format!("{PREFIXES}{read}"));
    let prepared = store.prepare_query(&request).expect("query");
    let mut out = Vec::new();
    let (status, _) = store
        .run_query_dl(&prepared, &crate::CancellationToken::new(), &mut out)
        .expect("query")
        .expect("a status under owl2-dl");
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json results");
    let cells: Vec<(&str, &str)> = json["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .map(|row| {
            let x = &row["x"];
            (
                x["type"].as_str().unwrap_or("-"),
                x["value"].as_str().unwrap_or("-"),
            )
        })
        .collect();
    let mut rows: Vec<String> = cells
        .iter()
        .map(|&(kind, value)| match kind {
            "bnode" => {
                let n = cells.iter().filter(|&&c| c == (kind, value)).count();
                format!("_:{n}")
            }
            "uri" => format!("<{value}>"),
            _ => format!("{value:?}"),
        })
        .collect();
    rows.sort();
    (rows, status)
}

/// U1's facts beyond L, sorted: U1's own terms (Skolem constants, fresh classes) as one name,
/// as the integration tests' `canonical` writes them (their numbering follows the clauses'),
/// each blank node (`_:…`) `_:` with the number of facts it is in. Facts equal up to a renaming
/// of blank nodes compare equal, and different ones compare different unless two blank nodes in
/// as many facts trade places, which these cases' data, with one blank node an individual at
/// most (the list of `(d)`), can't give. `None` where U1 isn't built.
fn facts(store: &StoreService) -> Option<Vec<[String; 3]>> {
    let facts = super::upper_facts(store, false)?;
    let in_facts = |b: &str| facts.iter().filter(|f| f.iter().any(|t| t == b)).count();
    let own = |t: &str| t.strip_prefix('<').is_some_and(nrese_dl::internal::is_made);
    let renamed = |t: String| {
        if own(&t) {
            "<U1's own>".to_owned()
        } else if t.starts_with("_:") {
            format!("_:{}", in_facts(&t))
        } else {
            t
        }
    };
    let mut renamed: Vec<[String; 3]> = facts.iter().map(|f| f.clone().map(renamed)).collect();
    renamed.sort();
    Some(renamed)
}

/// Spec (a store's reading after any history equals a fresh read of its statements): off the
/// rules' route with the upper bound unavailable (the test seam gives the build an expired
/// deadline), a commit giving a SHACL property its first content, where the
/// store already names it ([`NAMED_BEFORE`]), takes the route a fresh read of the revision
/// takes, and the route, U1's facts and the answers of a store given the same statements in one
/// commit.
/// All five cases run by default and with `NRESE_CHECK_TIER=nightly`.
#[test]
fn a_later_shacl_content_of_a_named_property_reads_as_a_fresh_store_with_the_bound_unavailable() {
    // No case needs it to pass: the one build that gives up is stopped by the seam.
    let timeout = std::time::Duration::from_secs(10);
    let config = || StoreConfig {
        dl: crate::dl::DlConfig {
            timeout: Some(timeout),
            ..crate::dl::DlConfig::default()
        },
        ..StoreConfig::in_memory()
    };
    let pipeline_for = |store: &Arc<StoreService>| {
        MutationPipeline::new(
            Arc::clone(store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        )
    };
    let mut wrong = Vec::new();
    for (what, prior, content, routed) in NAMED_BEFORE {
        let store = Arc::new(StoreService::new(config()).unwrap());
        let pipeline = pipeline_for(&store);
        let data = format!("{PREFIXES} INSERT DATA {{ {OFF_THE_ROUTE} {prior} }}");
        store.update_str_ungated(&data).unwrap();
        // The revision's upper bound gives up: its build begins past its deadline.
        seam::set(&store.dl().bounds, Point::BuildDeadline, || {});
        let unavailable = super::report(&store).unavailable;
        update(&store, &pipeline, &format!("INSERT DATA {{ {content} }}"));
        let (last, fresh_routed) = route(&store);
        let later = super::report(&store);
        // The store compared with is read as a user's store is: given the same statements in
        // one commit, so it has the rules' closure and the status a user's read has (a write
        // past the pipeline has neither).
        let fresh = Arc::new(StoreService::new(config()).unwrap());
        let all = format!("INSERT DATA {{ {OFF_THE_ROUTE} {prior} {content} }}");
        update(&fresh, &pipeline_for(&fresh), &all);
        let once = super::report(&fresh);
        let line = format!(
            "{what}, off the route, the upper bound unavailable ({unavailable:?}): route {last}, \
             a fresh read routed {fresh_routed}, in one commit {}; the bound {:?}, in one \
             commit {:?}",
            once.last, later.unavailable, once.unavailable
        );
        eprintln!("{line}");
        if unavailable.is_none()
            || (last == "rules") != routed
            || fresh_routed != routed
            || (once.last == "rules") != routed
            || later.unavailable != once.unavailable
            || (!routed && once.unavailable.is_some())
        {
            wrong.push(line);
        }
        // Off the rules' route the answers rest on U1: the store compared with has it built,
        // and the commit's store holds its facts (two unbuilt ones don't pass).
        let (kept, built) = (facts(&store), facts(&fresh));
        if !routed && (built.is_none() || kept != built) {
            wrong.push(format!(
                "{what}: U1's facts {kept:?}, in one commit {built:?}"
            ));
        }
        for read in READS {
            let (a, b) = (answers(&store, read), answers(&fresh, read));
            if a != b {
                wrong.push(format!("{what}: {read}: {a:?}, in one commit {b:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
