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

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, UserRules};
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
    refused_under(
        ReasonerConfig::for_mode(ReasoningMode::Owl2Ql),
        earlier,
        data,
    )
}

/// [`refused_under_ql`] under `config`.
fn refused_under(config: ReasonerConfig, earlier: &str, data: &str) -> Result<bool, String> {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let reasoning =
        MutationPipeline::new(Arc::clone(&store), Arc::new(ReasonerService::new(config)));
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

/// A disjointness the rules infer: a sub-property of `owl:propertyDisjointWith` relates `:p`
/// and `:q`.
const INFERRED: &str = "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     INSERT DATA { :p a owl:DatatypeProperty . :q a owl:DatatypeProperty . \
     :disjoint rdfs:subPropertyOf owl:propertyDisjointWith . :p :disjoint :q . }";

/// Spec (prp-pdw judges the state a commit leaves: a clash where that state holds
/// `p owl:propertyDisjointWith q`): a disjointness the rules inferred, which the same commit
/// takes away, holds no longer, so the facts that commit adds under the two properties with
/// one value don't clash. On a store of its own, the facts added without taking it away
/// clash: the inferred disjointness is judged.
#[test]
fn a_disjointness_the_commit_takes_away_judges_none_of_its_facts() {
    let facts = ":a :p \"1\"^^xsd:integer . :a :q \"01\"^^xsd:integer .";
    let commit = |reasoning: &MutationPipeline, update: &str| {
        reasoning.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{update}"))),
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
        )
    };
    let refused = |result: &Result<_, MutationError>| matches!(result, Err(MutationError::Rejected(r)) if r.kind == RejectKind::Inconsistent);
    let twin = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let twin = pipeline(&twin, ReasoningMode::Owl2Ql);
    commit(&twin, INFERRED).expect("the inferred disjointness");
    let kept = commit(&twin, &format!("INSERT DATA {{ {facts} }}"));
    assert!(
        refused(&kept),
        "premise: the inferred disjointness judges the facts: {kept:?}"
    );
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    commit(&reasoning, INFERRED).expect("the inferred disjointness");
    let taken = commit(
        &reasoning,
        &format!("DELETE DATA {{ :p :disjoint :q }} ; INSERT DATA {{ {facts} }}"),
    );
    assert!(taken.is_ok(), "{taken:?}");
}

/// Spec (`owl2-ql`'s built-in rules skip annotation assertions, as the Direct Semantics does:
/// prp-pdw there judges no fact of an annotation property): two annotation properties declared
/// disjoint that give one subject one integer in two spellings don't clash under `owl2-ql`,
/// by data value as by term; a commit of them is kept.
#[test]
fn annotation_properties_declared_disjoint_dont_clash_by_value_under_ql() {
    let data = ":p a owl:AnnotationProperty . :q a owl:AnnotationProperty ; \
                owl:propertyDisjointWith :p . \
                :a :p \"1\"^^xsd:integer . :a :q \"01\"^^xsd:integer .";
    assert_eq!(refused_under_ql("", data), Ok(false));
}

/// Spec (a refusal names the premises of the rule it breaks: prp-pdw's are the declaration
/// and the two facts): a commit refused because two disjoint data properties give one
/// subject one integer in two spellings names the two facts and the declaration that makes
/// them clash.
#[test]
fn a_refusal_by_value_names_the_disjointness_declared() {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let data = format!("{PAIR} :a :p \"1\"^^xsd:integer . :a :q \"01\"^^xsd:integer .");
    let result = reasoning.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!(
            "{PREFIXES}INSERT DATA {{ {data} }}"
        ))),
        &nrese_store::Requester::all(),
        &MutationTicket::new(),
    );
    let Err(MutationError::Rejected(reject)) = result else {
        panic!("premise: the commit is refused: {result:?}")
    };
    let evidence = &reject
        .explanation
        .as_ref()
        .expect("premise: the refusal is explained")
        .evidence;
    assert!(
        evidence
            .iter()
            .filter(|row| row.subject == "http://example.com/a")
            .count()
            == 2,
        "premise: the two facts: {evidence:?}"
    );
    assert!(
        evidence
            .iter()
            .any(|row| row.predicate.ends_with("#propertyDisjointWith")),
        "{evidence:?}"
    );
}

/// Spec (a refusal's focus is the instance the violation is about, as the rules list their
/// schema premise first): a commit refused because two disjoint data properties give one
/// subject one integer in two spellings is about that subject.
#[test]
fn a_refusal_by_value_is_about_the_subject_of_its_facts() {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store"));
    let reasoning = pipeline(&store, ReasoningMode::Owl2Ql);
    let data = format!("{PAIR} :a :p \"1\"^^xsd:integer . :a :q \"01\"^^xsd:integer .");
    let result = reasoning.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!(
            "{PREFIXES}INSERT DATA {{ {data} }}"
        ))),
        &nrese_store::Requester::all(),
        &MutationTicket::new(),
    );
    let Err(MutationError::Rejected(reject)) = result else {
        panic!("premise: the commit is refused: {result:?}")
    };
    let explanation = reject
        .explanation
        .expect("premise: the refusal is explained");
    assert_eq!(explanation.focus_resource, "http://example.com/a");
}

/// A user's disjointness denial, as prp-pdw but for every declaration whose first property
/// isn't `:p`.
const USER_DENIAL: &str = "@prefix owl: <http://www.w3.org/2002/07/owl#> .
     @prefix log: <http://www.w3.org/2000/10/swap/log#> .
     { ?p owl:propertyDisjointWith ?q . ?x ?p ?y . ?x ?q ?y .
       ?p log:notEqualTo <http://example.com/p> } => false .";

/// `mode` with [`USER_DENIAL`] as the user's rules.
fn with_user_denial(mode: ReasoningMode) -> ReasonerConfig {
    let rules = UserRules::n3("disjoint.n3", USER_DENIAL).expect("the rules compile");
    ReasonerConfig::for_mode(mode)
        .with_rules(Some(Arc::new(rules)))
        .expect("a mode for the rules")
}

/// `:p` declared disjoint with `:q`, and one subject given one integer in two spellings by
/// each.
const EXEMPT: &str = ":p owl:propertyDisjointWith :q . \
     :a :p \"1\"^^xsd:integer . :a :q \"01\"^^xsd:integer .";

/// Spec (the user's rules are the user's: their denials judge as they are written, by term,
/// within their own guards; the comparison by data value stands beside the built-in rulesets'
/// prp-pdw and prp-adp alone): under the user's rules alone, a disjointness denial that exempts
/// `:p`'s declarations accepts `:p`'s and `:q`'s facts that give one subject one integer in
/// two spellings.
#[test]
fn a_user_denial_of_the_disjoint_shape_keeps_its_guard_and_its_terms() {
    assert_eq!(
        refused_under(with_user_denial(ReasoningMode::Custom), "", EXEMPT),
        Ok(false)
    );
}

/// Spec (the built-in rulesets' prp-pdw compares data values, whatever user rules stand beside
/// it): the same commit under `owl2-rl` with the same user rules is refused. A control, to the
/// user's rules alone.
#[test]
fn the_built_in_disjointness_beside_a_user_denial_still_clashes_by_value() {
    assert_eq!(
        refused_under(with_user_denial(ReasoningMode::Owl2Rl), "", EXEMPT),
        Ok(true)
    );
}
