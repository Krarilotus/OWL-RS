use std::fmt::Write;
use std::time::{Duration, Instant};

use super::{Axiom, EX, Statement, Table, load, read};

/// Spec: reading ordinary assertions has bounded work per statement, independent of how
/// many statements share the subject. Every edge of a high-degree individual still reads.
#[test]
fn a_high_degree_individual_reads_without_repeated_group_scans() {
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

    let start = Instant::now();
    let ontology = read(&statements, &table);
    let elapsed = start.elapsed();
    assert_eq!(
        ontology
            .axioms_where(|axiom| {
                matches!(axiom, Axiom::ObjectPropertyAssertion(p, s, _) if *p == property && *s == subject)
            })
            .count(),
        EDGES
    );
    eprintln!("read {EDGES} edges in {elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "read took {elapsed:?}");
}

/// Spec: D16-1301 G5. Reified mains are matched across graphs, with bounded work per
/// lookup even where every reification names a high-degree subject.
#[test]
fn reified_mains_are_looked_up_without_rescanning_the_hub() {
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

    let started = Instant::now();
    let ontology = read(&statements, &table);
    let elapsed = started.elapsed();
    assert!(
        ontology.diagnostics.is_empty(),
        "{:?}",
        ontology.diagnostics
    );
    assert_eq!(ontology.annotations, 4 * REIFICATIONS);
    eprintln!("read {REIFICATIONS} reifications in {elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "read took {elapsed:?}");
}
