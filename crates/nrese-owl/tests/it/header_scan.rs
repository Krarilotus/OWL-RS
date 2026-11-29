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
