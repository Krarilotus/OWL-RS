//! User rules (Notation3) through the store: materialised, maintained on every commit,
//! consistency rules rejecting commits, facts of the rules file, and a change of rules
//! making the recorded closure stale.

use std::sync::Arc;

use crate::support::{Writes, in_memory_store_config};
use nrese_reasoner::{
    ReasonerConfig, ReasonerService, ReasoningMode, RuleFormat, RuleProgram, UserRules,
};
use nrese_store::{
    DatasetBackupFormat, DatasetRestoreRequest, MutationCommand, MutationError, MutationPipeline,
    MutationTicket, SparqlUpdateRequest, StoreService,
};

const EX: &str = "http://example.com/";

const FAMILY: &str = r#"
@prefix : <http://example.com/> .
@prefix log: <http://www.w3.org/2000/10/swap/log#> .

{ ?x :parent ?y . ?y :parent ?z } => { ?x :grandparent ?z } .
{ ?x :sibling ?y } => { ?y :sibling ?x } .
{ ?x :parent ?p . ?y :parent ?p . ?x log:notEqualTo ?y } => { ?x :sibling ?y } .
{ ?x :parent ?x } => false .

:parent :label "parent"@en .
"#;

fn rules(text: &str) -> Arc<UserRules> {
    Arc::new(UserRules::n3("family.n3", text).expect("the rules compile"))
}

pub(crate) fn pipeline(mode: ReasoningMode, text: &str) -> MutationPipeline {
    let store = StoreService::new(in_memory_store_config()).expect("store");
    let config = ReasonerConfig::for_mode(mode)
        .with_rules(Some(rules(text)))
        .expect("a mode for the rules");
    MutationPipeline::new(Arc::new(store), Arc::new(ReasonerService::new(config)))
}

fn update(text: String) -> MutationCommand {
    MutationCommand::Update(SparqlUpdateRequest::new(text))
}

fn insert(triples: &str) -> MutationCommand {
    update(format!("INSERT DATA {{ {triples} }}"))
}

fn delete(triples: &str) -> MutationCommand {
    update(format!("DELETE DATA {{ {triples} }}"))
}

fn contains(pipeline: &MutationPipeline, triple: &str) -> bool {
    let result = pipeline
        .store()
        .execute_query_str(&format!("ASK {{ {triple} }}"))
        .expect("ask");
    String::from_utf8(result.payload)
        .expect("utf8")
        .contains("true")
}

#[test]
fn user_rules_follow_commits() {
    let pipeline = pipeline(ReasoningMode::Custom, FAMILY);
    let ticket = MutationTicket::new;
    pipeline
        .apply(
            insert(&format!(
                "<{EX}anna> <{EX}parent> <{EX}ben> . <{EX}ben> <{EX}parent> <{EX}carl> .
                 <{EX}dora> <{EX}parent> <{EX}ben> ."
            )),
            &nrese_store::Requester::all(),
            &ticket(),
        )
        .expect("facts");
    for inferred in [
        format!("<{EX}anna> <{EX}grandparent> <{EX}carl>"),
        format!("<{EX}anna> <{EX}sibling> <{EX}dora>"),
        format!("<{EX}dora> <{EX}sibling> <{EX}anna>"),
        // A fact of the rules file.
        format!("<{EX}parent> <{EX}label> \"parent\"@en"),
    ] {
        assert!(contains(&pipeline, &inferred), "missing {inferred}");
    }
    // `log:notEqualTo`: nobody is their own sibling.
    assert!(!contains(
        &pipeline,
        &format!("<{EX}anna> <{EX}sibling> <{EX}anna>")
    ));
    // Deleting the support retracts the inference.
    pipeline
        .apply(
            delete(&format!("<{EX}ben> <{EX}parent> <{EX}carl>")),
            &nrese_store::Requester::all(),
            &ticket(),
        )
        .expect("delete");
    assert!(!contains(
        &pipeline,
        &format!("<{EX}anna> <{EX}grandparent> <{EX}carl>")
    ));
    // `=> false` rejects the commit that makes it hold.
    let own_parent = format!("<{EX}eve> <{EX}parent> <{EX}eve>");
    let result = pipeline.apply(
        insert(&own_parent),
        &nrese_store::Requester::all(),
        &ticket(),
    );
    let Err(MutationError::Rejected(reject)) = result else {
        panic!("expected a rejection, got {result:?}");
    };
    assert!(reject.detail.contains("family.n3#4"), "{}", reject.detail);
    assert!(!contains(&pipeline, &own_parent));
}

#[test]
fn user_rules_add_to_a_ruleset() {
    let pipeline = pipeline(ReasoningMode::Owl2Rl, FAMILY);
    pipeline
        .apply(
            insert(&format!(
                "<{EX}Person> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <{EX}Agent> .
                 <{EX}anna> a <{EX}Person> .
                 <{EX}anna> <{EX}parent> <{EX}ben> . <{EX}ben> <{EX}parent> <{EX}carl> ."
            )),
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
        )
        .expect("facts");
    assert!(contains(&pipeline, &format!("<{EX}anna> a <{EX}Agent>")));
    assert!(contains(
        &pipeline,
        &format!("<{EX}anna> <{EX}grandparent> <{EX}carl>")
    ));
}

#[test]
fn changed_rules_make_the_recorded_closure_stale() {
    let store = StoreService::new(in_memory_store_config()).expect("store");
    let first = RuleProgram::new(None, Some(rules(FAMILY))).expect("a program");
    store.rematerialise(&first).expect("materialise");
    assert!(store.reasoning_is_current(&first));
    let edited = RuleProgram::new(
        None,
        Some(rules(&FAMILY.replace(":grandparent", ":grandParent"))),
    )
    .expect("a program");
    assert!(!store.reasoning_is_current(&edited));
    // Adding the same rules to a ruleset is another program as well.
    let added = RuleProgram::new(
        Some(nrese_reasoner::rulesets::Ruleset::Rdfs),
        Some(rules(FAMILY)),
    )
    .expect("a program");
    assert!(!store.reasoning_is_current(&added));
}

/// The family rules as a GraphDB ruleset (`.pie`): the same closure, and the consistency
/// check rejecting the same commit.
const FAMILY_PIE: &str = r#"
Prefices
{
  ex : http://example.com/
}

Axioms
{
  <ex:parent> <ex:label> "parent"@en
}

Rules
{
Id: grandparent
  x <ex:parent> y
  y <ex:parent> z
  ---------------
  x <ex:grandparent> z

Id: sibling_symmetric
  x <ex:sibling> y
  ---------------
  y <ex:sibling> x

Id: siblings
  x <ex:parent> p
  y <ex:parent> p     [Constraint x != y]
  ---------------
  x <ex:sibling> y

Consistency: own_parent
  x <ex:parent> x
  ---------------
}
"#;

#[test]
fn graphdb_rulesets_are_read_as_user_rules() {
    let store = StoreService::new(in_memory_store_config()).expect("store");
    let rules = Arc::new(UserRules::pie("family.pie", FAMILY_PIE).expect("the ruleset compiles"));
    let config = ReasonerConfig::for_mode(ReasoningMode::Custom)
        .with_rules(Some(rules))
        .expect("custom rules");
    let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(ReasonerService::new(config)));
    pipeline
        .apply(
            insert(&format!(
                "<{EX}anna> <{EX}parent> <{EX}ben> . <{EX}ben> <{EX}parent> <{EX}carl> .
                 <{EX}dora> <{EX}parent> <{EX}ben> ."
            )),
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
        )
        .expect("facts");
    for inferred in [
        format!("<{EX}anna> <{EX}grandparent> <{EX}carl>"),
        format!("<{EX}anna> <{EX}sibling> <{EX}dora>"),
        format!("<{EX}dora> <{EX}sibling> <{EX}anna>"),
        format!("<{EX}parent> <{EX}label> \"parent\"@en"),
    ] {
        assert!(contains(&pipeline, &inferred), "{inferred}");
    }
    assert!(!contains(
        &pipeline,
        &format!("<{EX}anna> <{EX}sibling> <{EX}anna>")
    ));
    let rejected = pipeline.apply(
        insert(&format!("<{EX}eve> <{EX}parent> <{EX}eve>")),
        &nrese_store::Requester::all(),
        &MutationTicket::new(),
    );
    assert!(
        matches!(rejected, Err(MutationError::Rejected(_))),
        "{rejected:?}"
    );
}

/// Spec: a ruleset an earlier version accepted may derive `"x"^^rdf:langString`, a literal RDF
/// doesn't have (RDF 1.2 Concepts §3.3). An update that copies derived values into the data
/// succeeds and writes the plain string, so the backup restores whole.
#[test]
fn a_value_copied_from_a_stored_rules_conclusion_is_backed_up_and_restored() {
    const LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";
    let text = format!(
        "Prefices\n{{\n  ex : {EX}\n}}\nRules\n{{\nId: labelled\n  s <ex:p> o\n  ---\n  \
         s <ex:label> \"x\"^^<{LANG_STRING}>\n}}\n"
    );
    let (rules, refusal) =
        UserRules::stored("old.pie", &text, RuleFormat::Pie).expect("stored rules open");
    assert!(refusal.is_some(), "a new ruleset is refused");
    let store = StoreService::new(in_memory_store_config()).expect("store");
    let config = ReasonerConfig::for_mode(ReasoningMode::Custom)
        .with_rules(Some(Arc::new(rules)))
        .expect("custom rules");
    let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(ReasonerService::new(config)));
    let everything = nrese_store::Requester::all();
    let copy = format!("INSERT {{ ?s <{EX}copy> ?o }} WHERE {{ ?s <{EX}label> ?o }}");
    for command in [insert(&format!("<{EX}a> <{EX}p> 1")), update(copy)] {
        pipeline
            .apply(command, &everything, &MutationTicket::new())
            .expect("applied");
    }
    let derived = format!("<{EX}a> <{EX}label> ?o FILTER(DATATYPE(?o) = <{LANG_STRING}>)");
    assert!(contains(&pipeline, &derived), "derived as stored");
    let copied = format!("<{EX}a> <{EX}copy> \"x\"");
    assert!(contains(&pipeline, &copied));
    let backup = pipeline
        .store()
        .export_dataset(&nrese_store::ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("a backup");
    let restored = StoreService::new(in_memory_store_config()).expect("store");
    let report = restored
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: backup.payload,
        })
        .expect("restored");
    assert_eq!(report.quad_count, 2);
}

/// A refusal's evidence is the premises that clash. Spec: README, a refused write says why;
/// OWL 2 Profiles §4.3, Table 4: `eq-diff1` over `eq-ref` (`x owl:sameAs x`) forbids
/// `x owl:differentFrom x`, which has one name where its other form has two.
/// A user's consistency rule may have a built-in rule's name, here `eq-diff1` and the datatype
/// check's `prp-adp-value`, or another user rule's: the report shows the premises of the rule
/// that fired and no other fact, and says what a built-in rule means of that rule alone.
#[test]
fn a_refusal_shows_the_premises_of_the_broken_rule_among_rules_of_one_name() {
    const NAMED: &str = r#"
Prefices { ex : http://example.com/ }
Rules
{
Consistency: eq-diff1
  x <ex:parent> y
  y <ex:parent> x
  ---------------

Consistency: two_forms
  x <ex:p> y      [Constraint x != y]
  ---------------

Consistency: two_forms
  x <ex:q> y
  ---------------

Consistency: prp-adp-value
  a <ex:parent> b
  b <ex:parent> c
  c <ex:parent> d
  d <ex:parent> e
  ---------------
}
"#;
    const DIFFERENT: &str = "(resources declared different are the same)";
    const USERS: &str = "(a consistency rule is violated)";
    let owl = "http://www.w3.org/2002/07/owl#";
    let user = Arc::new(UserRules::pie("named.pie", NAMED).expect("the ruleset compiles"));
    let different = |a: &str, b: &str| format!("<{EX}{a}> <{owl}differentFrom> <{EX}{b}>");
    let fact = |a: &str, p: &str, b: &str| format!("<{EX}{a}> <{EX}{p}> <{EX}{b}>");
    let mut wrong = Vec::new();
    for rules in [None, Some(user)] {
        let users = rules.is_some();
        // The facts written beside the broken rule's premises, its premises, its reason.
        let itself = vec![different("eve", "eve")];
        let mut cases = vec![("one name", vec![], itself, DIFFERENT)];
        if users {
            let both = vec![fact("eve", "parent", "ben"), fact("ben", "parent", "eve")];
            cases.push(("the user's", vec![], both, USERS));
            let (guarded, second) = (fact("eve", "p", "eve"), fact("eve", "q", "eve"));
            cases.push(("the second fires", vec![guarded], vec![second], USERS));
            let line = ["ann", "ben", "cid", "dan", "eve"];
            let line = line.windows(2).map(|w| fact(w[0], "parent", w[1]));
            cases.push(("a datatype check's name", vec![], line.collect(), USERS));
        }
        for (case, beside, premises, reason) in cases {
            let config = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl)
                .with_rules(rules.clone())
                .expect("a mode for the rules");
            let store = StoreService::new(in_memory_store_config()).expect("store");
            let pipeline =
                MutationPipeline::new(Arc::new(store), Arc::new(ReasonerService::new(config)));
            let result = pipeline.apply(
                insert(&[beside, premises.clone()].concat().join(" . ")),
                &nrese_store::Requester::all(),
                &MutationTicket::new(),
            );
            let Err(MutationError::Rejected(reject)) = result else {
                panic!("{case}: a refusal, not {result:?}");
            };
            // A user rule's report is beside the built-in rules' where both are kept.
            let reports = reject.explanation.iter();
            let reports = reports.chain(reject.rule_reject.iter().map(|(report, _)| report));
            let mut shown = Vec::new();
            for report in reports {
                let mut evidence: Vec<String> = (report.evidence.iter())
                    .map(|e| format!("<{}> <{}> <{}>", e.subject, e.predicate, e.object))
                    .collect();
                evidence.sort();
                let names = [DIFFERENT, USERS].map(|r| report.summary.contains(r).then_some(r));
                shown.push((evidence, names.into_iter().flatten().collect::<Vec<_>>()));
            }
            let mut expected = premises.clone();
            expected.sort();
            if !shown.contains(&(expected, vec![reason])) {
                wrong.push(format!("user rules: {users}, {case}: {shown:#?}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "other premises or reasons shown: {wrong:#?}"
    );
}
