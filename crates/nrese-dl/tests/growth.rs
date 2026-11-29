//! Synthetic growth cells for number-model validation, construction and data ranges.

use std::hint::black_box;
use std::time::Instant;

use nrese_dl::datatypes::Ranges;
use nrese_dl::numbers::candidate::{Block, CompressedModelCandidate, Proxy, construct};
use nrese_dl::numbers::closure::{Counts, Unknown};
use nrese_dl::numbers::problem::{Expr, Inclusion, NumberProblem};
use nrese_dl::numbers::validate::validate;
use nrese_owl::{Axiom, Characteristic, DataRange, DataTerms, Literal, ObjProp, Ontology, Term};
use nrese_xsd::owl::Count;

fn measure<T>(cell: &str, n: Term, run: impl Fn() -> T, expected: T)
where
    T: std::fmt::Debug + PartialEq,
{
    for _ in 0..5 {
        let start = Instant::now();
        let answer = black_box(run());
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(answer, expected);
        println!("growth {cell} {n} {elapsed} {answer:?}");
    }
}

/// A cycle spelled as one block per element is a functional relation.
#[test]
#[ignore = "timed growth cell"]
fn functional_blocks() {
    let mut o = Ontology::default();
    o.axioms.push(Axiom::ObjectCharacteristic(
        Characteristic::Functional,
        ObjProp::Named(1),
    ));
    for n in [6144usize, 12288, 24576] {
        let c = CompressedModelCandidate {
            proxies: vec![
                Proxy {
                    classes: vec![],
                    individual: None,
                    multiplicity: 1,
                };
                n
            ],
            blocks: (0..n)
                .map(|x| Block {
                    property: 1,
                    from: x,
                    to: (x + 1) % n,
                    out_degree: 1,
                    in_degree: 1,
                })
                .collect(),
        };
        measure(
            "functional_blocks",
            n as Term,
            || validate(&o, &c).unwrap().elements(),
            n as u64,
        );
    }
}

/// Every role gives the source a distinct class via the same labelled target.
#[test]
#[ignore = "timed growth cell"]
fn derived_labels() {
    for n in [3072, 6144, 12288] {
        let mut counts = Counts {
            values: [(Unknown::Size(1), 1), (Unknown::Size(2), 1)].into(),
        };
        let mut p = NumberProblem::default();
        for r in 3..3 + n {
            counts.values.insert(Unknown::Edges(r), 1);
            p.domains
                .extend([((r, false), Some(1), 0), ((r, true), Some(2), 0)]);
            p.inclusions.push(Inclusion {
                sub: Expr::Some((r, false), Some(2)),
                sup: Expr::Class(r),
                axiom: 0,
            });
        }
        measure(
            "derived_labels",
            n,
            || {
                let c = construct(&p, &counts).unwrap();
                assert_eq!(c.proxies[1].classes, [2]);
                assert!(
                    c.proxies[0]
                        .classes
                        .iter()
                        .copied()
                        .eq([1].into_iter().chain(3..3 + n))
                );
                (c.elements(), c.blocks.len())
            },
            (2, n as usize),
        );
    }
}

/// A string enumeration admits precisely its listed values.
#[test]
#[ignore = "timed growth cell"]
fn distinct_literals() {
    for n in [512, 1024, 2048] {
        let mut data = DataTerms::default();
        for t in 0..n {
            data.literals.insert(
                t,
                Literal {
                    lexical: t.to_string(),
                    datatype: Some("http://www.w3.org/2001/XMLSchema#string".into()),
                    language: None,
                },
            );
        }
        let mut ranges = Ranges::from_parts(Default::default(), data, Default::default());
        let id = ranges.intern(DataRange::OneOf((0..n).collect()));
        measure(
            "distinct_literals",
            n,
            || {
                let mut ranges = ranges.clone();
                ranges.finish();
                let eval = ranges.eval(id);
                assert!(eval.is_exact());
                assert!((0..n).all(|t| eval.under.contains(&ranges.value(t).unwrap())));
                eval.over.count()
            },
            Count::exact(n),
        );
    }
}
