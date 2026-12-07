//! Disjoint data properties judged by data value: a commit under `owl2-ql`'s defaults (the QL
//! consistency assessment off, so the closure's own denials judge it) and a full closure
//! under `owl2-dl` (its RL rules).
//!
//! Spec: the OWL RL/RDF rules (the Profiles, the rules of its table of properties): prp-pdw
//! makes `x p y` and `x q y` a clash where `p owl:propertyDisjointWith q`, and prp-adp the
//! same for any two members of an `owl:AllDisjointProperties` axiom. For data properties `y`
//! is a data value: the Direct Semantics' `DisjointDataProperties` holds where no individual
//! has one value under both, and data values are compared by value, not by lexical form (the
//! Structural Specification's datatype map: an integer and its spelling with a leading zero
//! are one value). A literal whose value the store's value owner doesn't read has no
//! value to compare: two spellings of it aren't known to be one value, and one spelling is
//! one term, the clash the term comparison finds. The clash is the state's, whichever comes
//! last: a disjointness declared after the facts clashes with them as one declared before.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    MutationCommand, MutationError, MutationPipeline, MutationTicket, RejectKind,
    SparqlUpdateRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

const PAIR: &str = ":p a owl:DatatypeProperty . \
     :q a owl:DatatypeProperty ; owl:propertyDisjointWith :p .";

const MEMBERS: &str = ":p a owl:DatatypeProperty . :q a owl:DatatypeProperty . \
     [] a owl:AllDisjointProperties ; owl:members ( :p :q ) .";

/// An integer past the range the value owner represents (as `datatype_clash_tests`'
/// `UNJUDGED`): a literal no datatype check reads, neither a value nor ill-typed.
const UNREAD: &str = "\"170141183460469231731687303715884105728\"^^xsd:integer";

/// The cases: a name, what is there before (none, or facts the store holds already), the data,
/// whether they clash (a commit refused as inconsistent, a full closure quarantined), and
/// whether a commit under `owl2-ql` is judged: its closure's denials have no `prp-adp`, so the
/// n-ary form is judged by the full closure under `owl2-dl` alone.
fn cases() -> [(&'static str, &'static str, String, bool, bool); 6] {
    let values = |p: &str, q: &str| format!(":a :p {p} . :a :q {q} .");
    [
        (
            "one integer in two spellings, a disjoint pair",
            "",
            format!(
                "{PAIR} {}",
                values("\"1\"^^xsd:integer", "\"01\"^^xsd:integer")
            ),
            true,
            true,
        ),
        (
            "one integer in two spellings, all disjoint",
            "",
            format!(
                "{MEMBERS} {}",
                values("\"1\"^^xsd:integer", "\"01\"^^xsd:integer")
            ),
            true,
            false,
        ),
        (
            "one integer in two spellings, the pair declared after the facts",
            ":p a owl:DatatypeProperty . :q a owl:DatatypeProperty . \
             :a :p \"1\"^^xsd:integer . :a :q \"01\"^^xsd:integer .",
            ":q owl:propertyDisjointWith :p .".to_owned(),
            true,
            true,
        ),
        (
            "two integers, a disjoint pair",
            "",
            format!(
                "{PAIR} {}",
                values("\"1\"^^xsd:integer", "\"2\"^^xsd:integer")
            ),
            false,
            true,
        ),
        (
            "a value the owner doesn't represent, in two spellings",
            "",
            format!("{PAIR} {}", values(UNREAD, &format!("\"0{}", &UNREAD[1..]))),
            false,
            true,
        ),
        (
            "a value the owner doesn't represent, in one spelling",
            "",
            format!("{PAIR} {}", values(UNREAD, UNREAD)),
            true,
            true,
        ),
    ]
}

fn pipeline(store: &Arc<StoreService>, mode: ReasoningMode) -> MutationPipeline {
    MutationPipeline::new(
        Arc::clone(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    )
}

/// The outcome of a commit of `data` under `owl2-ql`'s defaults, on a store that first
/// committed `earlier` (where there is any): whether it was refused as inconsistent. Any
/// other error, or `earlier` refused, is the test's failure.
fn refused_under_ql(earlier: &str, data: &str) -> Result<bool, String> {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let commit = |data: &str| {
        reasoning.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!(
                "{PREFIXES}INSERT DATA {{ {data} }}"
            ))),
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
        )
    };
    if !earlier.is_empty() {
        commit(earlier).map_err(|e| format!("the earlier commit: {e:?}"))?;
    }
    match commit(data) {
        Ok(_) => Ok(false),
        Err(MutationError::Rejected(r)) if r.kind == RejectKind::Inconsistent => Ok(true),
        Err(e) => Err(format!("{e:?}")),
    }
}

/// Whether the full closure of `earlier` and then `data` under `owl2-dl`'s rules leaves the
/// store quarantined: each loaded past the commit's gates, then rebuilt.
fn quarantined_under_dl(earlier: &str, data: &str) -> Result<bool, String> {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let _reasoning = pipeline(&store, ReasoningMode::Owl2Dl);
    for data in [earlier, data].into_iter().filter(|data| !data.is_empty()) {
        crate::support::load_past_the_pipeline(&store, &format!("{PREFIXES}{data}"));
    }
    let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl)
        .materialised_program()
        .expect("a materialised program");
    store.rematerialise(program).map_err(|e| format!("{e:?}"))?;
    Ok(store.is_quarantined())
}

#[test]
fn disjoint_data_properties_clash_by_value_and_keep_the_term_where_no_value_is_read() {
    let mut wrong = Vec::new();
    for (name, earlier, data, clash, under_ql) in cases() {
        let commit = refused_under_ql(earlier, &data);
        if under_ql && commit != Ok(clash) {
            wrong.push(format!(
                "{name}, a commit under owl2-ql: {commit:?}, expected refused {clash}"
            ));
        }
        let rebuilt = quarantined_under_dl(earlier, &data);
        if rebuilt != Ok(clash) {
            wrong.push(format!(
                "{name}, a rebuild under owl2-dl: {rebuilt:?}, expected quarantined {clash}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
