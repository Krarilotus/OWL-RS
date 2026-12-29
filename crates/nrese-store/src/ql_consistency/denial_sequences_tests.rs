use std::fmt::Write as _;

use super::*;
use crate::ql_consistency::tests::raw_quads;

const CLASSES: usize = 30;
const ROLES: usize = 12;
const DATA_PROPERTIES: usize = 6;

#[test]
fn fixed_schema_denials_match_fresh_over_fact_batches() {
    replay_denials(3, 40, 4);
}

#[test]
#[ignore = "full schema and fact denial differential"]
fn fixed_schema_denials_match_fresh_over_full_fact_sequences() {
    replay_denials(200, 500, crate::config::DEFAULT_QL_HUB_DEGREE);
}

#[test]
#[ignore = "full denial differential with a low hub bound"]
fn fixed_schema_denials_match_fresh_over_full_fact_sequences_with_small_hubs() {
    replay_denials(200, 500, 4);
}

struct Choices(u64);

impl Choices {
    fn pick(&mut self, count: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((self.0 >> 32) as usize) % count
    }

    fn selected(&mut self) -> bool {
        self.pick(5) == 0
    }
}

fn schema(choices: &mut Choices) -> String {
    let mut ontology = String::new();
    for class in 0..CLASSES {
        writeln!(ontology, ":C{class} a owl:Class .").unwrap();
        if class > 0 && choices.selected() {
            writeln!(ontology, ":C{class} rdfs:subClassOf owl:Nothing .").unwrap();
        }
        for other in class + 1..CLASSES {
            if choices.selected() {
                writeln!(ontology, ":C{class} owl:disjointWith :C{other} .").unwrap();
            }
        }
    }
    for role in 0..ROLES {
        writeln!(ontology, ":p{role} a owl:ObjectProperty .").unwrap();
        if role.is_multiple_of(5) {
            writeln!(ontology, ":p{role} a owl:ReflexiveProperty .").unwrap();
        } else {
            if choices.selected() {
                writeln!(ontology, ":p{role} a owl:IrreflexiveProperty .").unwrap();
            }
            if choices.selected() {
                writeln!(ontology, ":p{role} a owl:AsymmetricProperty .").unwrap();
            }
        }
        for other in role + 1..ROLES {
            if !(role.is_multiple_of(5) && other.is_multiple_of(5)) && choices.selected() {
                writeln!(ontology, ":p{role} owl:propertyDisjointWith :p{other} .").unwrap();
            }
        }
    }
    for data in 0..DATA_PROPERTIES {
        writeln!(ontology, ":d{data} a owl:DatatypeProperty .").unwrap();
        for other in data + 1..DATA_PROPERTIES {
            if choices.selected() {
                writeln!(ontology, ":d{data} owl:propertyDisjointWith :d{other} .").unwrap();
            }
        }
    }
    ontology.push_str(
        ":d0 rdfs:subPropertyOf :d1 . :d1 rdfs:range xsd:integer .
         :C0 rdfs:subClassOf [ owl:onProperty :p1 ; owl:someValuesFrom :C2 ] .
         [ owl:onProperty :p2 ; owl:someValuesFrom :C3 ] rdfs:subClassOf :C4 .
         :C5 rdfs:subClassOf [ owl:onProperty :d0 ; owl:someValuesFrom xsd:integer ] .
         [ owl:onProperty :d2 ; owl:someValuesFrom xsd:string ] rdfs:subClassOf :C6 .",
    );
    ontology
}

fn replay_denials(schemas: usize, batches: usize, hub_degree: usize) {
    let questions = raw_quads(":a0 a :C0, :C1 ; :p0 :a1 ; :d0 1 .")
        .into_iter()
        .map(nrese_rdf::Triple::from)
        .collect::<Vec<_>>();
    let config = crate::StoreConfig {
        ql_hub_degree: hub_degree,
        ..crate::StoreConfig::in_memory()
    };
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let mut local = 0;
    let mut graph_edits = 0;
    for index in 0..schemas {
        let seed = generate::seed(17, index);
        let mut choices = Choices(seed);
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in raw_quads(&schema(&mut choices)) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let mut base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
        assert!(
            base.keys.is_empty(),
            "schema {index} must permit a model without facts"
        );
        let mut slots = BTreeMap::new();
        for slot in 0..72 {
            let source = choices.pick(4);
            let fact = match slot % 4 {
                0 => format!(":a{source} a :C{} .", choices.pick(CLASSES)),
                1 => format!(
                    ":a{source} :p{} :a{} .",
                    choices.pick(ROLES),
                    choices.pick(4)
                ),
                2 => format!(
                    ":a{source} :d{} {} .",
                    choices.pick(DATA_PROPERTIES),
                    choices.pick(5)
                ),
                _ => format!(
                    r#":a{source} :d{} "value{}" ."#,
                    choices.pick(DATA_PROPERTIES),
                    choices.pick(5)
                ),
            };
            slots.insert(fact, false);
        }
        let mut slots: Vec<_> = slots
            .into_iter()
            .enumerate()
            .flat_map(|(index, (text, present))| {
                let quad = raw_quads(&text).remove(0);
                let copy = (index % 4 == 0).then(|| {
                    let mut copy = quad.clone();
                    copy.graph_name =
                        nrese_rdf::NamedNode::new_unchecked("http://example.com/copy").into();
                    (copy, present)
                });
                std::iter::once((quad, present)).chain(copy)
            })
            .collect();
        for batch in 0..batches {
            let mut tx = engine.transaction();
            for _ in 0..=choices.pick(4) {
                let slot = choices.pick(slots.len());
                let (quad, present) = &mut slots[slot];
                graph_edits += usize::from(!quad.graph_name.is_default_graph());
                if *present {
                    tx.remove(quad.as_ref());
                } else {
                    tx.insert(quad.as_ref());
                }
                *present = !*present;
            }
            let at = tx.pending_snapshot();
            let fresh = stored::reference(&at, binding(), &config, None).unwrap();
            let next = if let Some(next) = base
                .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
                .unwrap()
            {
                local += 1;
                next
            } else {
                decide_with_config(&at, binding(), &config, None).unwrap()
            };
            let equal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                next.assert_reference(&fresh, &at);
                next.assert_questions(&fresh, &at, &questions);
                assert_oracle(&next, &at, binding());
            }));
            assert!(equal.is_ok(), "seed {seed}, schema {index}, batch {batch}");
            tx.commit().unwrap();
            base = next;
        }
    }
    assert!(
        local > schemas * batches / 2,
        "only {local} batches stayed local"
    );
    assert!(graph_edits > 0, "replay must exercise named graph changes");
    println!(
        "{schemas} schemas, {} batches, {local} local writes",
        schemas * batches
    );
}
