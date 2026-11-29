use super::*;
use crate::model::ObjProp;

#[test]
fn nested_counting_records_filler_terms_once() {
    let depth = 4_000;
    let mut o = Ontology::default();
    let mut expr = ExprId(o.classes.intern(ClassExpr::Class(1)));
    for _ in 0..depth {
        expr = ExprId(o.classes.intern(ClassExpr::Max(1, ObjProp::Named(2), expr)));
    }
    let mut collect = Collect {
        o: &o,
        found: Vec::new(),
        counted: Vec::new(),
    };
    collect.walk(expr, Place::Right(None));
    assert_eq!(
        collect.counted.len(),
        depth,
        "each term occurrence in the outer filler is recorded once"
    );
}

// The original walk recorded the terms of every counted filler, even inside another one.
fn walk_all_counted_fillers(collect: &mut Collect<'_>, expr: ExprId, place: Place) {
    let mut stack = vec![(expr, place, false)];
    while let Some((expr, place, _)) = stack.pop() {
        collect.walk_one(expr, place, false, &mut stack);
    }
}

#[test]
fn nested_counting_preserves_published_hazards() {
    let read = Read {
        unread: &Default::default(),
        partial: &[0],
        rl: false,
    };
    let basic = |id| Basic::Class(Term::from(id));
    for seed in 1..=128_u64 {
        let mut state = seed;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut o = Ontology::default();
        let mut add = |expr| ExprId(o.classes.intern(expr));
        let shared = add(ClassExpr::Class(1));
        let second_only = add(ClassExpr::Class(2));
        let other_side = add(ClassExpr::Class(3));
        let mut nested = add(ClassExpr::Class(4));
        for _ in 0..1 + next() % 48 {
            let role = ObjProp::Named(20 + next() % 5);
            let expr = match next() % 10 {
                0 => ClassExpr::Exact(1, role, nested),
                1 => ClassExpr::Max(1, role, nested),
                2 => ClassExpr::Some(role, nested),
                3 => ClassExpr::All(role, nested),
                4 => ClassExpr::And(vec![shared, nested]),
                5 => ClassExpr::Or(vec![shared, nested]),
                6 => {
                    let leaf = add(ClassExpr::OneOf(vec![30]));
                    ClassExpr::And(vec![nested.min(leaf), nested.max(leaf)])
                }
                7 => {
                    let leaf = add(ClassExpr::HasValue(role, 30));
                    ClassExpr::Or(vec![nested.min(leaf), nested.max(leaf)])
                }
                8 => ClassExpr::Not(nested),
                _ => ClassExpr::Min(0, role, nested),
            };
            nested = add(expr);
        }
        let first_filler = add(ClassExpr::And(vec![shared, nested]));
        let second_filler = add(ClassExpr::And(vec![shared, second_only]));
        let first = add(ClassExpr::Max(1, ObjProp::Named(10), first_filler));
        let second = add(ClassExpr::Exact(1, ObjProp::Named(11), second_filler));
        let counted = add(ClassExpr::And(vec![first, second]));
        let axiom = if seed % 2 == 0 {
            Axiom::SubClassOf(counted, other_side)
        } else {
            Axiom::SubClassOf(other_side, counted)
        };
        o.axioms.push(axiom);

        // Probe each filler with its own anonymous type so the chosen reason is visible.
        for (concept, hazard) in [
            (1, Hazard::Cardinality(10)),
            (2, Hazard::Cardinality(11)),
            (4, Hazard::Cardinality(10)),
        ] {
            let types = [Type {
                role: ObjProp::Named(40),
                data: false,
                concepts: HashSet::from([concept]),
                children: Vec::new(),
            }];
            let expected = hazards_with_walk(&o, &types, &read, &basic, walk_all_counted_fillers);
            let actual = hazards(&o, &types, &read, &basic);
            assert_eq!(
                expected.global,
                Some(hazard),
                "seed {seed}, class {concept}"
            );
            assert_eq!(
                actual.global, expected.global,
                "seed {seed}, class {concept}"
            );
            assert_eq!(
                actual.affected, expected.affected,
                "seed {seed}, class {concept}"
            );
            assert_eq!(
                actual.constructs, expected.constructs,
                "seed {seed}, class {concept}"
            );
        }
    }
}
