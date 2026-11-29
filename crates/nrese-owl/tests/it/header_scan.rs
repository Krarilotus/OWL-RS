use std::fmt::Write;

use super::{Axiom, EX, Statement, Table, load};

/// Spec: every edge of a high-degree individual reads as an object property assertion,
/// with bounded outgoing group work per statement.
#[test]
fn all_edges_of_a_high_degree_individual_read() {
    const EDGES: usize = 160_000;
    let mut table = Table::default();
    let mut statements = load(
        &mut table,
        "ex:p a owl:ObjectProperty . ex:ontology a owl:Ontology .",
    );
    let subject = table.iri_id(&format!("{EX}hub"));
    let property = table.iri_id(&format!("{EX}p"));
    statements.extend((0..EDGES).map(|i| Statement {
        triple: [subject, property, table.iri_id(&format!("{EX}spoke{i}"))],
        graph: 0,
    }));

    let (ontology, work) = nrese_owl::read_counted(&statements, &table);
    assert_eq!(
        ontology
            .axioms_where(|axiom| {
                matches!(axiom, Axiom::ObjectPropertyAssertion(p, s, _) if *p == property && *s == subject)
            })
            .count(),
        EDGES
    );
    let visits = work.group_visits();
    eprintln!("{visits} group visits for {} statements", statements.len());
    assert!(visits <= statements.len(), "{visits} group visits");
}

/// Spec: OWL 2 Mapping to RDF, Table 17. A reified main matches across graphs even
/// when many reifications name an edge of the same high-degree subject. Main
/// candidates are visited at most a constant number of times per input row.
#[test]
fn reifications_of_a_high_degree_individual_match_a_main_in_another_graph() {
    const EDGES: usize = 160_000;
    const REIFICATIONS: usize = 120_000;
    let mut table = Table::default();
    let mut data = String::from("ex:p a owl:ObjectProperty .");
    for i in 0..REIFICATIONS {
        write!(
            data,
            " _:r{i} a owl:Axiom ; owl:annotatedSource ex:hub ;
               owl:annotatedProperty ex:p ; owl:annotatedTarget ex:main ."
        )
        .unwrap();
    }
    let mut statements = load(&mut table, &data);
    let subject = table.iri_id(&format!("{EX}hub"));
    let property = table.iri_id(&format!("{EX}p"));
    let graph = table.iri_id(&format!("{EX}otherGraph"));
    statements.extend((0..EDGES).map(|i| Statement {
        triple: [subject, property, table.iri_id(&format!("{EX}node{i}"))],
        graph,
    }));
    statements.push(Statement {
        triple: [subject, property, table.iri_id(&format!("{EX}main"))],
        graph,
    });

    let (ontology, work) = nrese_owl::read_counted(&statements, &table);
    assert!(
        ontology.diagnostics.is_empty(),
        "{:?}",
        ontology.diagnostics
    );
    assert_eq!(ontology.annotations, 4 * REIFICATIONS);
    let probes = work.main_probes();
    let bound = statements.len() + REIFICATIONS;
    eprintln!("{probes} main probes for {REIFICATIONS} reifications, bound {bound}");
    assert!(probes <= bound, "{probes} main probes, bound {bound}");
}

/// Spec: reasoning-semantics.md § budgets. A reader stopped inside
/// either streaming phase returns the stop without publishing partial evidence.
#[test]
fn a_stop_in_either_folded_phase_is_distinct_from_end_of_input() {
    use std::cell::Cell;

    let mut table = Table::default();
    let mut statements = load(&mut table, "ex:p a owl:ObjectProperty .");
    let [s, p, o] = ["a", "p", "b"].map(|name| table.iri_id(&format!("{EX}{name}")));
    statements.extend((0..16_384).map(|graph| Statement {
        triple: [s, p, o],
        graph,
    }));
    for stopped_phase in [1, 2] {
        let phase = Cell::new(0);
        let seen = Cell::new(0);
        let scan = || {
            phase.set(phase.get() + 1);
            seen.set(0);
            statements.iter().copied().map(|statement| {
                seen.set(seen.get() + 1);
                Ok(statement)
            })
        };
        let stop = || phase.get() == stopped_phase && seen.get() >= 4100;
        let result =
            nrese_owl::read_folded(scan, |_| Ok(false), None::<fn(u64) -> bool>, &table, &stop);
        assert!(matches!(result, Err(nrese_exec::Stop::Cancelled)));
        assert_eq!(phase.get(), stopped_phase);
        assert!((4100..statements.len()).contains(&seen.get()));
    }
}
