//! Step 2: consistency on commit through the DL engines, rejected as the RL gate rejects.
//! Each inconsistency here is one the OWL 2 RL rules miss (checked under `owl2-rl`), and
//! each test names the engine that must decide it (the dispatch is a performance choice:
//! the context core where the ontology is Horn, the hypertableau otherwise).

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    DlConfig, DlConsistency, MutationError, MutationPipeline, RejectKind, StoreService,
};

use super::{ask, insert, pipeline, pipeline_with};

/// `A ⊑ B ⊔ C`, `B` and `C` disjoint from `D`: an `A` that is a `D` has no model. RL
/// can't use a union on the right, so only the DL engines see it.
const UNION: &str = ":A owl:equivalentClass [ owl:unionOf ( :B :C ) ] . \
     :B owl:disjointWith :D . :C owl:disjointWith :D .";

/// `A ⊑ ∃r.B ⊓ ∀r.C` with `B`, `C` disjoint: no `A` can exist. Horn; RL needs an `r`
/// edge to fire `cls-avf`, and the existential gives none.
pub(crate) const EXISTENTIAL: &str = ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; \
       owl:someValuesFrom :B ] , \
     [ a owl:Restriction ; owl:onProperty :r ; owl:allValuesFrom :C ] . \
     :B owl:disjointWith :C .";

fn rl_pipeline() -> MutationPipeline {
    rules_pipeline(ReasoningMode::Owl2Rl)
}

fn rules_pipeline(mode: ReasoningMode) -> MutationPipeline {
    let store = StoreService::new(crate::support::in_memory_store_config()).expect("store");
    MutationPipeline::new(
        Arc::new(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    )
}

/// An empty store whose inferences the RDFS rules make, judged under OWL 2 DL: what only a
/// program that embeds the store can set up.
fn rdfs_rules_under_owl2_dl() -> MutationPipeline {
    let rdfs = rules_pipeline(ReasoningMode::Rdfs);
    let program = rdfs.reasoner().config().materialised_program().unwrap();
    rdfs.store().rematerialise(program).expect("a rebuild");
    rdfs.store().use_dl(true, false);
    rdfs
}

fn rejected(result: Result<u64, MutationError>) -> String {
    match result {
        Err(MutationError::Rejected(reject)) => {
            let explanation = reject.explanation.expect("an explanation");
            assert_eq!(explanation.violated_constraint, "owl2-dl-consistency");
            reject.detail
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn status(pipeline: &MutationPipeline) -> nrese_store::dl::DlStatus {
    pipeline.store().dl().status().expect("a DL status")
}

#[test]
fn an_inconsistency_through_a_union_is_rejected_by_the_hypertableau() {
    let rl = rl_pipeline();
    insert(&rl, UNION).expect("schema");
    insert(&rl, ":x a :A , :D .").expect("RL alone accepts it");

    let dl = pipeline();
    let revision = insert(&dl, UNION).expect("schema");
    let current = status(&dl);
    assert_eq!(current.revision, revision);
    assert_eq!(
        current.consistency.verdict,
        nrese_store::dl::Verdict::Consistent
    );
    // The schema alone: the upper bound proves it consistent, no DL engine runs.
    assert_eq!(current.consistency.engine, "upper-bound");
    let detail = rejected(insert(&dl, ":x a :A , :D ."));
    assert!(detail.contains("OWL 2 DL"), "{detail}");
    assert!(detail.contains("hypertableau"), "{detail}");
    assert!(!ask(&dl, ":x a :D"));
    // The status still describes the committed revision.
    assert_eq!(status(&dl).revision, revision);
    insert(&dl, ":y a :A .").expect("a consistent commit");
}

#[test]
fn an_inconsistency_through_an_existential_is_rejected_by_the_context_core() {
    let rl = rl_pipeline();
    insert(&rl, &format!("{EXISTENTIAL} :x a :A .")).expect("RL alone accepts it");

    let dl = pipeline();
    insert(&dl, EXISTENTIAL).expect("schema");
    let detail = rejected(insert(&dl, ":x a :A ."));
    assert!(detail.contains("context-core"), "{detail}");
    assert!(!ask(&dl, ":x a :A"));
}

#[test]
fn with_the_check_off_commits_pass_and_the_status_is_unknown() {
    let dl = pipeline_with(DlConfig {
        consistency: DlConsistency::Off,
        ..DlConfig::default()
    });
    insert(&dl, &format!("{UNION} :x a :A , :D .")).expect("not checked");
    let current = status(&dl);
    assert_eq!(current.consistency.verdict.as_str(), "unknown");
    assert!(
        current
            .consistency
            .verdict
            .reason()
            .unwrap()
            .contains("off")
    );
}

#[test]
fn inconsistent_data_loaded_past_the_gate_is_quarantined_not_locked() {
    let dl = pipeline();
    // Loaded past the pipeline, by a bulk load.
    let data = format!("{}\n{UNION} :x a :A , :D .", super::PREFIXES);
    crate::support::load_past_the_pipeline(dl.store(), &data);
    // A commit that leaves it inconsistent is accepted, and says so.
    insert(&dl, ":z a :B .").expect("accepted in quarantine");
    assert_eq!(status(&dl).consistency.verdict.as_str(), "inconsistent");
    // The repair makes it consistent.
    super::update(&dl, "DELETE DATA { :x a :D . }").expect("repair");
    assert_eq!(status(&dl).consistency.verdict.as_str(), "consistent");
    rejected(insert(&dl, ":x a :D ."));
}

/// The gate's incremental paths (docs/design/owl2-dl.md §9) against a cold rebuild: after
/// each commit of a random sequence of assertion changes, the gate accepts exactly what a
/// fresh store given the same data in one commit accepts. The schema needs the
/// hypertableau (a union U1 can't decide: `:r`'s ends are `:A` and `:E`, consistent
/// through `:B`, a clash in U1, which derives `:C` too) and splits the ABox into islands
/// (`:r` carries nothing between its ends, `:s` does). The
/// test counts the commits each path decided, so it can't pass by checking everything
/// whole.
#[test]
fn incremental_consistency_on_commit_is_the_cold_check() {
    const SCHEMA: &str = ":A owl:equivalentClass [ owl:unionOf ( :B :C ) ] . \
         :B owl:disjointWith :D . :C owl:disjointWith :D . :C owl:disjointWith :E . \
         :r rdfs:domain :A . :r rdfs:range :E . \
         :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:allValuesFrom :D ] .";
    let classes = ["A", "B", "C", "D", "E", "F"];
    let mut engines: std::collections::HashMap<&'static str, usize> = Default::default();
    let (mut accepted, mut refused) = (0, 0);
    let seeds = std::env::var("NRESE_FUZZ_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(8u64);
    for seed in 0..seeds {
        let dl = pipeline();
        insert(&dl, SCHEMA).expect("schema");
        let mut rng = nrese_owl::fuzz::Rng::new(seed);
        let mut asserted: Vec<String> = Vec::new();
        for step in 0..16 {
            let removal = !asserted.is_empty() && rng.one_in(4);
            let (command, candidate) = if removal {
                let gone = asserted[rng.below(asserted.len() as u64) as usize].clone();
                let rest: Vec<String> = asserted.iter().filter(|f| **f != gone).cloned().collect();
                (format!("DELETE DATA {{ {gone} }}"), rest)
            } else {
                let fact = if rng.one_in(2) {
                    format!(":i{} a :{} .", rng.below(6), classes[rng.below(6) as usize])
                } else {
                    let p = if rng.one_in(2) { "r" } else { "s" };
                    format!(":i{} :{p} :i{} .", rng.below(6), rng.below(6))
                };
                let mut with = asserted.clone();
                with.push(fact.clone());
                (format!("INSERT DATA {{ {fact} }}"), with)
            };
            // The cold check: a fresh store, the schema and the data in one commit.
            let cold = pipeline();
            let cold_ok = insert(&cold, &format!("{SCHEMA} {}", candidate.join(" "))).is_ok();
            let warm_ok = super::update(&dl, &command).is_ok();
            assert_eq!(warm_ok, cold_ok, "seed {seed}, step {step}: {command}");
            if warm_ok {
                accepted += 1;
                asserted = candidate;
                *engines.entry(status(&dl).consistency.engine).or_default() += 1;
            } else {
                refused += 1;
            }
        }
    }
    eprintln!("{accepted} accepted, {refused} refused, by engine {engines:?}");
    assert!(refused > 0, "no commit was refused");
    assert!(
        engines.get("touched-islands").copied().unwrap_or(0) > 0,
        "{engines:?}"
    );
    assert!(
        engines.get("monotone").copied().unwrap_or(0) > 0,
        "{engines:?}"
    );
}

/// A property declared both an object and a data property isn't OWL 2 DL: the reader
/// leaves it out (a fatal diagnostic), and an engine's "consistent" for what is left
/// becomes `unknown` ("`Consistent` only if nothing of the source was left out"). U1's
/// proof must give the same verdict on the same left-out part, and no answer is then
/// `complete`. The engine path is taken with a U1 that clashes (`⊥` blocks a disjunct:
/// the strengthening derives both), so a DL engine decides.
#[test]
fn a_left_out_part_leaves_consistency_unknown_whoever_decides() {
    const LEFT_OUT: &str = ":d a owl:ObjectProperty , owl:DatatypeProperty . :y :d :z .";
    let verdict = |data: &str| {
        let dl = pipeline();
        insert(&dl, &format!("{data} {LEFT_OUT}")).expect("accepted");
        let status = dl.store().dl().status().expect("a DL status");
        let (_, answer) = super::queries::query(&dl, "SELECT ?x { ?x a :B }");
        (
            status.consistency.verdict.as_str().to_owned(),
            status.consistency.engine,
            dl.store().dl_bounds().last,
            answer.shared.as_str(),
        )
    };
    let engine = verdict(
        ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B owl:disjointWith :E . \
         :C rdfs:subClassOf :D . :y a :A , :E .",
    );
    let upper = verdict(":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :y a :B .");
    let mut wrong = Vec::new();
    // Guard: the engine path leaves it unknown.
    if engine.0 != "unknown" || engine.1 == "upper-bound" {
        wrong.push(format!("guard, the engine path: {engine:?}"));
    }
    if upper.0 != engine.0 || upper.3 == "complete" {
        wrong.push(format!("U1's path {upper:?}, the engine's {engine:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*OWL 2 Structural Specification* §5.1 and §9.1.4: `owl:Thing` and `owl:Nothing` are
/// classes, and a disjoint union's first argument is a class): a disjoint union of `:A` and
/// `:B` on `owl:Thing`, with both under `:C`, makes everything a `:C`, so an individual
/// outside `:C` has no model; one on `owl:Nothing` makes `:A` empty, so an `:A` has none. Each
/// such commit is rejected; each case's outcome printed.
#[test]
fn a_disjoint_union_on_the_top_or_bottom_class_is_read_as_that_class() {
    let mut wrong = Vec::new();
    for (schema, data) in [
        (
            "owl:Thing owl:disjointUnionOf ( :A :B ) . :A rdfs:subClassOf :C . \
             :B rdfs:subClassOf :C .",
            ":x a [ owl:complementOf :C ] .",
        ),
        ("owl:Nothing owl:disjointUnionOf ( :A :B ) .", ":a a :A ."),
    ] {
        let dl = pipeline();
        insert(&dl, schema).expect("schema");
        let outcome = match insert(&dl, data) {
            Err(MutationError::Rejected(reject)) => format!("rejected: {}", reject.detail),
            other => format!("not rejected: {other:?}"),
        };
        eprintln!("DISJOINT UNION {schema} then {data}: {outcome}");
        if !outcome.starts_with("rejected") || !outcome.contains("OWL 2 DL") {
            wrong.push(format!("{schema} then {data}: {outcome}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*OWL 2 Direct Semantics* Table 6: a disjoint union's operands are pairwise disjoint;
/// *Mapping to RDF* Table 16 reads each list member): `owl:disjointUnionOf ( :A :A )`, or of
/// `≥ 1 :p` and `≥ 1 :p.⊤` (one expression twice), empties that operand and so `:C`; an
/// individual in `:C` has no model, and the commit is rejected. Each case's outcome printed.
#[test]
fn a_disjoint_union_whose_operands_read_as_one_empties_its_class() {
    let mut wrong = Vec::new();
    for schema in [
        ":C owl:disjointUnionOf ( :A :A ) .",
        ":p a owl:ObjectProperty . :C owl:disjointUnionOf ( \
         [ a owl:Restriction ; owl:onProperty :p ; owl:minCardinality \"1\"^^xsd:nonNegativeInteger ] \
         [ a owl:Restriction ; owl:onProperty :p ; \
           owl:minQualifiedCardinality \"1\"^^xsd:nonNegativeInteger ; owl:onClass owl:Thing ] ) .",
    ] {
        let dl = pipeline();
        insert(&dl, schema).expect("schema");
        let outcome = match insert(&dl, ":c a :C .") {
            Err(MutationError::Rejected(reject)) => format!("rejected: {}", reject.detail),
            other => format!("not rejected: {other:?}"),
        };
        eprintln!("REPEATED DISJOINT UNION {schema}: {outcome}");
        if !outcome.starts_with("rejected") || !outcome.contains("OWL 2 DL") {
            wrong.push(format!("{schema}: {outcome}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The neighbours of [`a_disjoint_union_whose_operands_read_as_one_empties_its_class`]. Spec
/// (*OWL 2 Direct Semantics* Table 6): a disjoint union of two classes keeps them disjoint, so
/// an individual of both has no model and the commit is rejected. Spec (*OWL 2 Profiles* §4.3,
/// theorem PR1, and table 9's cax-dw, which reads `:E owl:disjointWith :E` as written): an
/// OWL 2 RL ontology whose one repeat is that binary disjointness stays on the rules' route,
/// and an `:E` is still refused there. Each case's outcome printed.
#[test]
fn the_neighbours_of_a_repeated_disjoint_union_keep_their_refusal_and_their_route() {
    let mut wrong = Vec::new();
    let dl = pipeline();
    insert(&dl, ":C owl:disjointUnionOf ( :A :B ) .").expect("schema");
    let outcome = match insert(&dl, ":c a :A , :B .") {
        Err(MutationError::Rejected(reject)) => format!("rejected: {}", reject.detail),
        other => format!("not rejected: {other:?}"),
    };
    eprintln!("UNION NEIGHBOUR an individual of both operands: {outcome}");
    if !outcome.starts_with("rejected") {
        wrong.push(format!("an individual of both operands: {outcome}"));
    }
    let dl = pipeline();
    insert(
        &dl,
        ":Dog rdfs:subClassOf :Animal . :E owl:disjointWith :E . :rex a :Dog .",
    )
    .expect("an RL ontology");
    let route = dl.store().dl_bounds().last;
    let outcome = match insert(&dl, ":e a :E .") {
        Err(MutationError::Rejected(reject)) => format!("rejected: {}", reject.detail),
        other => format!("not rejected: {other:?}"),
    };
    eprintln!("UNION NEIGHBOUR the RL ontology: route {route:?}; an :E {outcome}");
    if route != "rules" || !outcome.starts_with("rejected") {
        wrong.push(format!("the RL ontology: route {route:?}; an :E {outcome}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*OWL 2 Direct Semantics* §2.3: `owl:Nothing` has no instance; *OWL 2 Profiles* §4.3,
/// table 6's cls-nothing2): beside a disjoint union whose operands read as one, an individual
/// of `owl:Nothing` is a clash the OWL 2 RL rules find and OWL 2 DL shares, so the commit is
/// refused as an inconsistency, not as undecided. Its outcome printed.
#[test]
fn a_separate_clash_beside_a_read_as_one_union_is_refused_as_an_inconsistency() {
    let dl = pipeline();
    insert(&dl, ":C owl:disjointUnionOf ( :A :A ) .").expect("schema");
    let result = insert(&dl, ":x a owl:Nothing .");
    let outcome = match &result {
        Err(MutationError::Rejected(reject)) => format!("{:?}: {}", reject.kind, reject.detail),
        other => format!("not rejected: {other:?}"),
    };
    eprintln!("SEPARATE CLASH :x a owl:Nothing: {outcome}");
    let Err(MutationError::Rejected(reject)) = &result else {
        panic!("{outcome}");
    };
    assert_eq!(reject.kind, RejectKind::Inconsistent, "{outcome}");
}

/// Spec (docs/spec/reasoning-semantics.md, "Consistency is checked on commit": a commit that makes
/// consistent data inconsistent under OWL 2 DL is rejected): what a read before it found changes
/// nothing of that. The data are loaded past the gate, so no commit has checked them; the upper
/// bound proves them consistent for the read. The engines may hold one node, which the check of
/// the whole ontology doesn't need and one of the touched individuals would.
#[test]
fn a_read_before_it_doesnt_let_an_inconsistent_commit_in() {
    for read_first in [false, true] {
        let dl = pipeline_with(DlConfig {
            max_nodes: Some(1),
            ..DlConfig::default()
        });
        let schema = format!("{}{EXISTENTIAL}", super::PREFIXES);
        crate::support::load_past_the_pipeline(dl.store(), &schema);
        let program = dl.reasoner().config().materialised_program().unwrap();
        dl.store().rematerialise(program).expect("rebuild");
        if read_first {
            let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x a :A }");
            assert!(
                rows.is_empty() && status.is_complete(),
                "{:?}",
                status.reasons()
            );
        }
        let refused = insert(&dl, ":x a :A . :y a :A .");
        assert!(
            matches!(&refused, Err(MutationError::Rejected(_))),
            "a read first: {read_first}: {refused:?}"
        );
        let detail = rejected(refused);
        assert!(
            detail.contains("context-core"),
            "a read first: {read_first}: {detail}"
        );
    }
}

/// Spec (docs/spec/reasoning-semantics.md, "Consistency is checked on commit"; the `owl2-dl` row:
/// on an ontology in OWL 2 RL the OWL 2 RL rules decide): over another ruleset's closure a commit
/// is checked by the engines, though the ontology is in OWL 2 RL. `:x` in the empty class is a
/// contradiction that no RDFS rule finds; it is refused, on the empty store and after a commit
/// the check found consistent.
#[test]
fn a_commit_over_an_rdfs_closure_is_checked_under_owl2_dl() {
    let dl = rdfs_rules_under_owl2_dl();
    rejected(insert(&dl, ":x a owl:Nothing ."));
    insert(&dl, EXISTENTIAL).expect("a consistent commit");
    assert_eq!(
        status(&dl).consistency.verdict,
        nrese_store::dl::Verdict::Consistent
    );
    rejected(insert(&dl, ":x a owl:Nothing ."));
}

/// Spec: as above, for a read: the RDFS rules read no `owl:SymmetricProperty`, so their closure
/// lacks `:b :p :a`, which OWL 2 DL entails. The engines give it, and no answer without it is
/// told complete.
#[test]
fn a_read_over_an_rdfs_closure_is_not_told_complete_without_an_answer() {
    let dl = rdfs_rules_under_owl2_dl();
    insert(&dl, ":p a owl:SymmetricProperty . :a :p :b .").expect("a consistent commit");
    for _ in 0..2 {
        let (rows, status) = super::queries::query(&dl, "SELECT ?x { ?x :p :a }");
        let regime = status.shared.regime;
        assert_eq!(regime, Some(nrese_sparql::Regime::Owl2Dl));
        assert_eq!(rows, ["b"], "{:?}", status.reasons());
        // The same data read afresh: the rebuild takes the mode of its rules, so it is switched
        // on again.
        let program = dl.reasoner().config().materialised_program().unwrap();
        dl.store().rematerialise(program).expect("a rebuild");
        dl.store().use_dl(true, false);
    }
}

/// Spec (docs/spec/reasoning-semantics.md, the `owl2-dl` row: on an ontology in OWL 2 RL the
/// OWL 2 RL rules decide): another ruleset's closure proves nothing under OWL 2 DL. `:x` in the
/// empty class is a contradiction that no RDFS rule finds.
#[test]
fn an_rdfs_closure_proves_no_consistency_under_owl2_dl() {
    use nrese_reasoner::rulesets::Ruleset;
    let store = StoreService::new(crate::support::in_memory_store_config()).expect("store");
    let data = format!("{}:x a owl:Nothing .", super::PREFIXES);
    crate::support::load_past_the_pipeline(&store, &data);
    store
        .rematerialise(Ruleset::Rdfs)
        .expect("the RDFS closure");
    store.use_dl(true, false);
    let query = "SELECT ?x { ?x a <http://www.w3.org/2002/07/owl#Nothing> }";
    store.execute_query_str(query).expect("an answer");
    let claim = store.publication_report().claim;
    assert_eq!(claim.dl_verdict().map(|v| v.as_str()), Some("inconsistent"));
    assert_eq!(claim.consistency().as_str(), "inconsistent");
}
