//! The ground program of an `owl:oneOf` list grows linearly with the list (D16-1308).
//!
//! The list makes one bodiless rule (`cls-oo`) with a head for each member, and every head
//! was grounded on the same list facts: two per member and the axiom. Each head keeps that
//! premise list for the explanations. Kept once per head, 2n members cost four times what n do;
//! a list of 20,000 members took the process past its memory. A second list of the same members
//! for the same class grounds every fact again, on its own cells: those are kept as the facts'
//! alternatives, and once per head they cost the same. Measured with the allocator
//! (`nrese_exec::measure`), so this file is a test binary of its own.

use nrese_exec::measure;
use nrese_reasoner::batch::Schema;
use nrese_reasoner::delta::{MemoryBase, Rules, program};
use nrese_reasoner::eval::Grounding;
use nrese_reasoner::ir::{OWL, RDF, Vocabulary};
use nrese_reasoner::lists::ListVocabulary;
use nrese_reasoner::vocabulary::LocalVocabulary;

#[global_allocator]
static ALLOCATOR: measure::Measured<std::alloc::System> = measure::Measured(std::alloc::System);

/// Sets of premises, each sorted.
type Proofs = Vec<Vec<[u64; 3]>>;

/// The build of the ground program for `lists` `owl:oneOf` lists of the same `members`
/// individuals for one class, each list with cells of its own: the most bytes it holds at
/// once, the program included; every set of premises the program keeps for one member's
/// type fact, read after the measurement; and the premises each list grounds that fact on
/// (its axiom and every cell's two facts). Both lists of sets are sorted, each set too.
fn build(members: usize, lists: usize) -> (usize, Proofs, Proofs) {
    let mut v = LocalVocabulary::default();
    let schema = Schema::owl(&mut v);
    let list_vocabulary = ListVocabulary::new(&mut v);
    let first = v.iri(&format!("{RDF}first"));
    let rest = v.iri(&format!("{RDF}rest"));
    let nil = v.iri(&format!("{RDF}nil"));
    let one_of = v.iri(&format!("{OWL}oneOf"));
    let class = v.iri("http://example.com/Listed");
    let individuals: Vec<_> = (0..members)
        .map(|i| v.iri(&format!("http://example.com/individual/{i}")))
        .collect();
    let (mut facts, mut grounded_on) = (Vec::new(), Vec::new());
    for list in 0..lists {
        let cells: Vec<_> = (0..members)
            .map(|i| v.iri(&format!("http://example.com/list/{list}/cell/{i}")))
            .collect();
        let mut premises = vec![[class, one_of, cells[0]]];
        for (i, (&cell, &individual)) in cells.iter().zip(&individuals).enumerate() {
            premises.extend([
                [cell, first, individual],
                [cell, rest, cells.get(i + 1).copied().unwrap_or(nil)],
            ]);
        }
        facts.extend(premises.iter().copied());
        premises.sort_unstable();
        grounded_on.push(premises);
    }
    let base = MemoryBase::new(&facts, &[]);
    let rules = Rules {
        rules: &[],
        schema: &schema,
        lists: Some(&list_vocabulary),
        equality: None,
    };
    let (ground, peak) = measure::measure(|| program(&base, rules));
    let fact = [individuals[0], schema.rdf_type(), class];
    let mut kept: Proofs = ground
        .unpolled()
        .premise_alternatives(Grounding::Bodiless(fact))
        .into_iter()
        .map(|premises| {
            let mut premises = premises.to_vec();
            premises.sort_unstable();
            premises
        })
        .collect();
    kept.sort_unstable();
    grounded_on.sort_unstable();
    (peak, kept, grounded_on)
}

/// Doubling the members at most about doubles the build's peak, with one list or two of the
/// same members: the premises one rule's heads share are kept once, not once per head, and so
/// are a second list's. The provenance stays whole: a member's type fact keeps one proof per
/// list, each naming that list's axiom and every cell of it.
#[test]
fn a_listed_class_builds_in_memory_linear_in_its_members() {
    if !measure::alone() {
        return;
    }
    let n = 1_000;
    for lists in [1, 2] {
        let (single, kept, grounded_on) = build(n, lists);
        let (double, kept_double, grounded_on_double) = build(2 * n, lists);
        assert!(
            double * 2 <= single * 5,
            "{lists} list(s): the build's peak for {} members, {double} bytes, is more than 2.5 \
             times that for {n}, {single} bytes",
            2 * n
        );
        assert_eq!(
            kept, grounded_on,
            "{lists} list(s), {n} members: one proof per list, each its axiom and both facts \
             of every cell"
        );
        assert_eq!(
            kept_double,
            grounded_on_double,
            "{lists} list(s), {} members: one proof per list, each its axiom and both facts \
             of every cell",
            2 * n
        );
    }
}
