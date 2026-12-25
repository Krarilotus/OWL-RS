//! A disjunction of universals, `C ⊑ ∀p.A_1 ⊔ … ⊔ ∀p.A_k`, is one clause with a successor
//! per universal. Spec (`Options::max_clause_variables`): a clause within the width is
//! made as it always was; a universal whose successor would pass the width stands for a
//! fresh name `Q ⊑ ∀p.A_i` instead, so no clause has more variables than the width.

use std::collections::HashSet;

use nrese_owl::{
    Axiom, BodyAtom, ClassExpr, Clause, Concept, ExprId, HeadAtom, ObjProp, Ontology, Options, Var,
    normalise_with,
};

const P: u64 = 1;
const C: u64 = 2;
/// The engines' width in this test.
const WIDTH: usize = 6;

fn class(o: &mut Ontology, e: ClassExpr) -> ExprId {
    ExprId(o.classes.intern(e))
}

/// `C ⊑ ∀p.A_1 ⊔ … ⊔ ∀p.A_k`.
fn universals(k: u64) -> Ontology {
    let mut o = Ontology::default();
    let c = class(&mut o, ClassExpr::Class(C));
    let mut disjuncts: Vec<ExprId> = (0..k)
        .map(|i| {
            let a = class(&mut o, ClassExpr::Class(100 + i));
            class(&mut o, ClassExpr::All(ObjProp::Named(P), a))
        })
        .collect();
    disjuncts.sort_unstable();
    let or = class(&mut o, ClassExpr::Or(disjuncts));
    o.axioms.push(Axiom::SubClassOf(c, or));
    o.sources.push(Vec::new());
    o
}

fn variables(clause: &Clause) -> usize {
    let mut vars: HashSet<Var> = HashSet::new();
    for atom in &clause.body {
        match *atom {
            BodyAtom::Concept(_, v) | BodyAtom::Nominal(_, v) => {
                vars.insert(v);
            }
            BodyAtom::Role(_, a, b) | BodyAtom::Data(_, a, b) => {
                vars.extend([a, b]);
            }
        }
    }
    for atom in &clause.head {
        if let HeadAtom::Concept(_, v) = *atom {
            vars.insert(v);
        }
    }
    vars.len()
}

/// The clauses of `C ⊑ …` under the width, and the fresh names they use.
fn clauses(k: u64, width: usize) -> (Vec<Clause>, usize) {
    let options = Options {
        max_clause_variables: width,
        ..Options::default()
    };
    let n = normalise_with(&universals(k), options);
    (n.clauses, n.fresh.len())
}

/// The clause whose body holds `C(x)`.
fn of_c(clauses: &[Clause]) -> &Clause {
    let mut of_c = clauses.iter().filter(|c| {
        c.body
            .contains(&BodyAtom::Concept(Concept::Named(C), Var::X))
    });
    let clause = of_c.next().expect("a clause of C");
    assert!(of_c.next().is_none(), "one clause of C");
    clause
}

#[test]
fn a_clause_within_the_width_is_made_as_it_was() {
    // `x` and `WIDTH - 1` successors: exactly the width.
    let k = WIDTH as u64 - 1;
    let (within, fresh) = clauses(k, WIDTH);
    let (unbounded, _) = clauses(k, usize::MAX);
    assert_eq!(within, unbounded);
    assert_eq!(fresh, 0);
    assert_eq!(variables(of_c(&within)), WIDTH);
}

#[test]
fn a_universal_past_the_width_stands_for_a_fresh_name() {
    // One successor more than the width holds: that universal is named.
    let k = WIDTH as u64;
    let (named, fresh) = clauses(k, WIDTH);
    let clause = of_c(&named);
    assert_eq!(fresh, 1);
    assert_eq!(variables(clause), WIDTH);
    assert!(
        clause
            .head
            .iter()
            .any(|h| matches!(h, HeadAtom::Concept(Concept::Fresh(_), Var::X))),
        "{clause:?}"
    );
    assert!(named.iter().all(|c| variables(c) <= WIDTH), "{named:?}");
    // Unbounded, the clause has a successor per universal.
    let (unbounded, _) = clauses(k, usize::MAX);
    assert_eq!(variables(of_c(&unbounded)), WIDTH + 1);
}
