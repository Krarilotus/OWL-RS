//! The ground program of an `owl:oneOf` list grows linearly with the list (D16-1308).
//!
//! The list makes one bodiless rule (`cls-oo`) with a head for each member, and every head
//! was grounded on the same list facts: two per member and the axiom. Each head keeps that
//! premise list for the explanations. Kept once per head, 2n members cost four times what n do;
//! a list of 20,000 members took the process past its memory. Measured with the
//! allocator (`nrese_exec::measure`), so this file is a test binary of its own.

use nrese_exec::measure;
use nrese_reasoner::batch::Schema;
use nrese_reasoner::delta::{MemoryBase, Rules, program};
use nrese_reasoner::ir::{OWL, RDF, Vocabulary};
use nrese_reasoner::lists::ListVocabulary;
use nrese_reasoner::vocabulary::LocalVocabulary;

#[global_allocator]
static ALLOCATOR: measure::Measured<std::alloc::System> = measure::Measured(std::alloc::System);

/// The most bytes the build of the ground program for one `owl:oneOf` of `members`
/// individuals holds at once, the program included; and the premises one member's type
/// fact keeps.
fn build_peak(members: usize) -> (usize, usize) {
    let mut v = LocalVocabulary::default();
    let schema = Schema::owl(&mut v);
    let lists = ListVocabulary::new(&mut v);
    let first = v.iri(&format!("{RDF}first"));
    let rest = v.iri(&format!("{RDF}rest"));
    let nil = v.iri(&format!("{RDF}nil"));
    let one_of = v.iri(&format!("{OWL}oneOf"));
    let class = v.iri("http://example.com/Listed");
    let cells: Vec<_> = (0..members)
        .map(|i| v.iri(&format!("http://example.com/cell/{i}")))
        .collect();
    let individuals: Vec<_> = (0..members)
        .map(|i| v.iri(&format!("http://example.com/individual/{i}")))
        .collect();
    let mut facts = vec![[class, one_of, cells[0]]];
    for (i, (&cell, &individual)) in cells.iter().zip(&individuals).enumerate() {
        facts.extend([
            [cell, first, individual],
            [cell, rest, cells.get(i + 1).copied().unwrap_or(nil)],
        ]);
    }
    let base = MemoryBase::new(&facts, &[]);
    let rules = Rules {
        rules: &[],
        schema: &schema,
        lists: Some(&lists),
        equality: None,
    };
    let (kept, peak) = measure::measure(|| {
        let ground = program(&base, rules);
        ground
            .bodiless_premises([individuals[0], schema.rdf_type(), class])
            .len()
    });
    (peak, kept)
}

/// Doubling the list's members at most about doubles the build's peak: the premises its
/// heads share are kept once, not once per head. The provenance stays whole: a member's
/// type fact still names the axiom and every cell of the list.
#[test]
fn a_listed_class_builds_in_memory_linear_in_its_members() {
    if !measure::alone() {
        return;
    }
    let n = 1_000;
    let (single, kept) = build_peak(n);
    let (double, kept_double) = build_peak(2 * n);
    assert!(
        double * 2 <= single * 5,
        "the build's peak for {} members, {double} bytes, is more than 2.5 times that for {n}, \
         {single} bytes",
        2 * n
    );
    assert_eq!(kept, 2 * n + 1, "the axiom and both facts of every cell");
    assert_eq!(
        kept_double,
        4 * n + 1,
        "the axiom and both facts of every cell"
    );
}
