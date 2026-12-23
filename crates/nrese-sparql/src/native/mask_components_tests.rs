//! Compiled filters reading triple-term parts under `FilterMask`'s existing dictionary guard:
//! no per-row recursive lock on `Dictionary::components`, exact agreement with
//! `Snapshot::components` across shared/private views, bounds, colliding ids and a
//! checkpoint base, and unchanged answers for the RDF 1.2 annotation queries. (A compressed
//! base is the engine's own test, `term::mask_components_tests`, with a local fixture.)
//!
//! The lock count reads the engine's `witness` counters, which exist only in debug builds:
//! that test is compiled there alone, and the answer tests in every profile.

use std::cell::Cell;
use std::sync::Arc;

#[cfg(debug_assertions)]
use nrese_engine::witness::{self, Site};
use nrese_engine::{DurabilityConfig, Engine, EngineConfig, Snapshot, TermId, TermKind};
use nrese_exec::{Budget, IdTable};
use nrese_rdf::vocab::xsd;
use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad, Term, Triple, Variable};
use nrese_sparql_syntax::Query;
use nrese_sparql_syntax::algebra::Expression;
#[cfg(debug_assertions)]
use nrese_sparql_syntax::algebra::Function;

use super::expr::Evaluator;
use super::{FilterMask, Solutions, fast};
use crate::{QueryOptions, QueryResults, evaluate_query};

const EX: &str = "http://example.org/fast/";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn quad(s: NamedNode, p: NamedNode, o: Term) -> Quad {
    Quad::new(s, p, o, GraphName::DefaultGraph)
}

fn triple_term(s: &str, p: &str, o: &str) -> Term {
    Triple::new(iri(s), iri(p), Term::from(iri(o))).into()
}

fn triple_id(payload: u64) -> TermId {
    TermId::from_raw(
        (u64::from(TermKind::Triple as u8) << nrese_engine::term::PAYLOAD_BITS) | payload,
    )
}

#[cfg(debug_assertions)]
fn mask_subject_eq(var: &Variable, target: NamedNode) -> Expression {
    Expression::SameTerm(
        Box::new(Expression::FunctionCall(
            Function::Subject,
            vec![Expression::Variable(var.clone())],
        )),
        Box::new(Expression::NamedNode(target)),
    )
}

/// Test 1: evaluating a compiled filter with `SUBJECT(?t)` over N stored triple terms under
/// `FilterMask::rows` takes zero acquisitions of `Dictionary::components`'s read lock per row,
/// for both shared and private snapshots (and for `sameTerm` between two triple terms).
#[cfg(debug_assertions)]
#[test]
fn compiled_filter_subject_part_over_triple_terms_takes_no_components_lock_per_row() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let reifies = NamedNode::new_unchecked(RDF_REIFIES);
    let n = 64usize;
    let mut terms = Vec::with_capacity(n);
    {
        let mut tx = engine.transaction();
        for i in 0..n {
            let subject = if i % 16 == 7 {
                "a7".to_owned()
            } else {
                format!("a{i}")
            };
            let t = triple_term(&subject, "rel", &format!("b{i}"));
            tx.insert(quad(iri(&format!("r{i}")), reifies.clone(), t.clone()).as_ref());
            terms.push(t);
        }
        tx.commit().unwrap();
    }

    let snapshot = engine.snapshot();
    let ids: Vec<u64> = terms
        .iter()
        .map(|t| snapshot.lookup(t.as_ref()).unwrap().raw())
        .collect();
    let var = Variable::new_unchecked("t");
    let expr = mask_subject_eq(&var, iri("a7"));
    let compiled = fast::compile(&expr, &snapshot, &Evaluator::with_base(None))
        .expect("SUBJECT filter compiles");
    let solutions = Solutions {
        vars: vec![var.clone()],
        table: IdTable::from_columns(vec![ids.clone()]),
        ordered: false,
    };
    let evaluator = Evaluator::with_base(None);
    let mask = FilterMask {
        snapshot: &snapshot,
        evaluator: &evaluator,
        compiled: Some(&compiled),
        expression: &expr,
        solutions: &solutions,
    };

    let before = witness::get(Site::DictionaryComponents);
    let kept = mask.rows(0..n, &|_| {
        panic!("compiled filter must decide stored triple terms without fallback")
    });
    let acquisitions = witness::get(Site::DictionaryComponents) - before;
    let expected: Vec<bool> = (0..n).map(|i| i % 16 == 7).collect();
    assert_eq!(kept, expected);
    assert_eq!(
        acquisitions, 0,
        "FilterMask::rows must not acquire Dictionary::components per row (shared)"
    );

    // Same property on `sameTerm(?t, <<( e:a7 e:rel e:b7 )>>)` (distinct triple terms compared).
    let target_triple = snapshot.lookup(terms[7].as_ref()).unwrap();
    let compiled_same = fast::Fast::SameTerm(
        fast::IdTerm::Var(var.clone()),
        fast::IdTerm::Const(fast::Id::Stored(target_triple)),
    );
    let same_mask = FilterMask {
        snapshot: &snapshot,
        evaluator: &evaluator,
        compiled: Some(&compiled_same),
        expression: &expr,
        solutions: &solutions,
    };
    let before = witness::get(Site::DictionaryComponents);
    let kept_same = same_mask.rows(0..n, &|_| {
        panic!("sameTerm on id-keyed triple terms must decide without fallback")
    });
    let same_acquisitions = witness::get(Site::DictionaryComponents) - before;
    let expected_same: Vec<bool> = (0..n).map(|i| i == 7).collect();
    assert_eq!(kept_same, expected_same);
    assert_eq!(
        same_acquisitions, 0,
        "FilterMask::rows must not acquire Dictionary::components on sameTerm"
    );

    // Private view with both shared triple terms (below start) and own triple terms.
    let private_tx = engine.speculative(Arc::new(Budget::unlimited()));
    let mut mixed_ids: Vec<u64> = ids[..32].to_vec();
    let mut expected_private: Vec<bool> = (0..32).map(|i| i % 16 == 7).collect();
    for i in 0..32usize {
        let subject = if i % 8 == 3 {
            "a7".to_owned()
        } else {
            format!("own_s{i}")
        };
        let t = triple_term(&subject, "rel", &format!("own_o{i}"));
        let id = private_tx.try_intern(t.as_ref()).unwrap();
        mixed_ids.push(id.raw());
        expected_private.push(i % 8 == 3);
    }
    let private_snapshot = private_tx.pending_snapshot().unwrap();
    let private_compiled = fast::compile(&expr, &private_snapshot, &Evaluator::with_base(None))
        .expect("SUBJECT filter compiles on private view");
    let private_solutions = Solutions {
        vars: vec![var],
        table: IdTable::from_columns(vec![mixed_ids]),
        ordered: false,
    };
    let private_mask = FilterMask {
        snapshot: &private_snapshot,
        evaluator: &evaluator,
        compiled: Some(&private_compiled),
        expression: &expr,
        solutions: &private_solutions,
    };
    let before = witness::get(Site::DictionaryComponents);
    let kept_private = private_mask.rows(0..64, &|_| {
        panic!("compiled filter must decide private and shared triple terms without fallback")
    });
    let private_acquisitions = witness::get(Site::DictionaryComponents) - before;
    assert_eq!(kept_private, expected_private);
    assert_eq!(
        private_acquisitions, 0,
        "FilterMask::rows must not acquire Dictionary::components per row (private)"
    );
}

/// Checks that `FilterMask::rows`'s `IdTerm::Part` evaluation for `id` agrees with
/// `snapshot.components(id)` on every part (`SUBJECT`, `PREDICATE`, `OBJECT`) and on `None`
/// (distinguishing `Tri::Unknown` fallback from `Tri::Error` for non-triple ids).
fn assert_mask_agrees_with_snapshot_components(
    snapshot: &Snapshot,
    id: TermId,
    sentinel: TermId,
    label: &str,
) {
    let var = Variable::new_unchecked("t");
    let solutions = Solutions {
        vars: vec![var.clone()],
        table: IdTable::from_columns(vec![vec![id.raw()]]),
        ordered: false,
    };
    let dummy_expr = Expression::Bound(var.clone());
    let evaluator = Evaluator::with_base(None);
    let run = |part_index: usize, rhs: TermId| -> (bool, bool) {
        let compiled = fast::Fast::SameTerm(
            fast::IdTerm::Part(Box::new(fast::IdTerm::Var(var.clone())), part_index),
            fast::IdTerm::Const(fast::Id::Stored(rhs)),
        );
        let mask = FilterMask {
            snapshot,
            evaluator: &evaluator,
            compiled: Some(&compiled),
            expression: &dummy_expr,
            solutions: &solutions,
        };
        let fell_back = Cell::new(false);
        let out = mask.rows(0..1, &|_| {
            fell_back.set(true);
            None
        });
        (out[0], fell_back.get())
    };

    match snapshot.components(id) {
        Some(parts) => {
            for (at, part) in parts.into_iter().enumerate() {
                let (matched, fell_back) = run(at, part);
                assert!(
                    !fell_back && matched,
                    "{label}: part {at} expected match without fallback"
                );
                if part != sentinel {
                    let (other_matched, other_fell_back) = run(at, sentinel);
                    assert!(
                        !other_fell_back && !other_matched,
                        "{label}: part {at} against sentinel must be false without fallback"
                    );
                }
            }
        }
        None if id.kind() == TermKind::Triple => {
            for at in 0..3 {
                let (_, fell_back) = run(at, sentinel);
                assert!(
                    fell_back,
                    "{label}: triple id with components == None must fall back on part {at}"
                );
            }
        }
        None => {
            for at in 0..3 {
                let (matched, fell_back) = run(at, sentinel);
                assert!(
                    !fell_back && !matched,
                    "{label}: non-triple id must return Error/false without fallback on part {at}"
                );
            }
        }
    }
}

/// Test 2 (mask level): `FilterMask`'s triple-term part lookup agrees with
/// `Snapshot::components` across shared and private views, ids below/at/past the bound,
/// private own ids colliding with numbers the shared dictionary assigned later, a checkpoint
/// base, and non-triple ids. The process's key encoding is left as it is (a process-wide
/// setting other tests share); compressed keys are the engine's own test's.
#[test]
fn mask_components_matches_snapshot_components_across_views_bounds_and_checkpoint_base() {
    let dir = tempfile::tempdir().unwrap();
    let config = EngineConfig {
        background_maintenance: false,
        durability: DurabilityConfig {
            verify_on_open: true,
            ..DurabilityConfig::default()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::open(dir.path(), config).unwrap();
    let reifies = NamedNode::new_unchecked(RDF_REIFIES);

    // Seed enough diverse terms for a checkpoint base worth reading, plus
    // shared components we reuse to force an exact payload collision with a private overlay.
    let sentinel_iri = iri("sentinel");
    let shared_base_triple = triple_term("base_s", "rel", "base_o");
    let private_only_triple = triple_term("s_a", "rel", "o_a");
    let colliding_shared_triple = triple_term("s_b", "rel", "o_b");
    let past_private_triple = triple_term("s_c", "rel", "o_c");
    {
        let mut tx = engine.transaction();
        for name in ["sentinel", "s_a", "s_b", "s_c", "o_a", "o_b", "o_c", "rel"] {
            tx.insert(quad(iri(name), iri("marker"), Term::from(iri(name))).as_ref());
        }
        tx.insert(quad(iri("r_base"), reifies.clone(), shared_base_triple.clone()).as_ref());
        for i in 0..600u64 {
            let t = triple_term(&format!("seed_s_{i}"), "rel", &format!("seed_o_{i}"));
            tx.insert(quad(iri(&format!("seed_r_{i}")), reifies.clone(), t).as_ref());
        }
        tx.insert(
            quad(
                iri("non_triples"),
                iri("str"),
                Literal::new_simple_literal("plain").into(),
            )
            .as_ref(),
        );
        tx.insert(
            quad(
                iri("non_triples"),
                iri("bnode"),
                BlankNode::new_unchecked("bn0").into(),
            )
            .as_ref(),
        );
        tx.insert(
            quad(
                iri("non_triples"),
                iri("int"),
                Literal::new_typed_literal("42", xsd::INTEGER).into(),
            )
            .as_ref(),
        );
        tx.commit().unwrap();
    }

    // A checkpoint, so that the shared terms so far are read from its base.
    engine.checkpoint().unwrap();

    // A heap triple term after the checkpoint, so both its base and the heap are covered.
    let shared_heap_triple = triple_term("heap_s", "rel", "heap_o");
    {
        let mut tx = engine.transaction();
        tx.insert(quad(iri("r_heap"), reifies.clone(), shared_heap_triple.clone()).as_ref());
        tx.commit().unwrap();
    }

    // Snapshot before the private overlay and later shared commits.
    let shared_before = engine.snapshot();
    let sentinel_id = shared_before.lookup(sentinel_iri.as_ref().into()).unwrap();
    let base_triple_id = shared_before.lookup(shared_base_triple.as_ref()).unwrap();
    let heap_triple_id = shared_before.lookup(shared_heap_triple.as_ref()).unwrap();
    let string_id = shared_before
        .lookup(Literal::new_simple_literal("plain").as_ref().into())
        .unwrap();
    let bnode_id = shared_before
        .lookup(BlankNode::new_unchecked("bn0").as_ref().into())
        .unwrap();
    let int_id = shared_before
        .lookup(
            Literal::new_typed_literal("42", xsd::INTEGER)
                .as_ref()
                .into(),
        )
        .unwrap();

    // Open a private view at `shared_before`'s bound and intern `private_only_triple` whose
    // components are already shared, so it lands at payload `start`.
    let private_tx = engine.speculative(Arc::new(Budget::unlimited()));
    let own_triple_id = private_tx.try_intern(private_only_triple.as_ref()).unwrap();
    let own_nested = Term::from(Triple::new(
        iri("own_nested_s"),
        iri("rel"),
        private_only_triple.clone(),
    ));
    let own_nested_id = private_tx.try_intern(own_nested.as_ref()).unwrap();
    let private_snap = private_tx.pending_snapshot().unwrap();

    // Now commit `colliding_shared_triple` (all components already shared -> lands at the
    // EXACT same payload as `own_triple_id`!) and `past_private_triple` (lands at/past
    // `private_snap`'s frozen end once another shared term advances past `own_nested_id`).
    let (colliding_shared_id, past_private_id) = {
        let mut tx = engine.transaction();
        // Reuse already-shared subject/predicate so `colliding_shared_triple` is the first new
        // entry and lands at `start`, colliding with `own_triple_id`.
        tx.insert(quad(iri("s_b"), reifies.clone(), colliding_shared_triple.clone()).as_ref());
        for i in 0..4u64 {
            tx.insert(
                quad(
                    iri(&format!("pad_{i}")),
                    iri("rel"),
                    Term::from(iri(&format!("pad_o_{i}"))),
                )
                .as_ref(),
            );
        }
        tx.insert(quad(iri("s_c"), reifies, past_private_triple.clone()).as_ref());
        tx.commit().unwrap();
        let after = engine.snapshot();
        (
            after.lookup(colliding_shared_triple.as_ref()).unwrap(),
            after.lookup(past_private_triple.as_ref()).unwrap(),
        )
    };
    assert_eq!(
        own_triple_id, colliding_shared_id,
        "private own triple id must collide with the later shared triple id"
    );
    assert!(
        past_private_id.payload() > own_nested_id.payload(),
        "past_private_id must lie past private_snap's frozen end"
    );
    assert_eq!(shared_before.components(colliding_shared_id), None);
    assert_eq!(shared_before.components(past_private_id), None);
    assert_eq!(private_snap.components(past_private_id), None);
    assert_ne!(
        private_snap.components(own_triple_id),
        engine.snapshot().components(colliding_shared_id),
        "colliding ids must resolve to distinct components in private vs shared views"
    );

    let shared_after = engine.snapshot();
    let far_past = triple_id(past_private_id.payload() + 100);
    let forged_triple_over_iri = triple_id(sentinel_id.payload());
    let probes = [
        ("checkpoint base triple", base_triple_id),
        ("heap triple", heap_triple_id),
        ("at bound / colliding id", own_triple_id),
        ("private nested triple", own_nested_id),
        ("past frozen end", past_private_id),
        ("far past dictionary len", far_past),
        ("forged triple over iri", forged_triple_over_iri),
        ("iri", sentinel_id),
        ("string literal", string_id),
        ("blank node", bnode_id),
        ("inline integer", int_id),
        ("default graph", TermId::DEFAULT_GRAPH),
    ];

    for (snap_name, snap) in [
        ("shared_before", &shared_before),
        ("shared_after", &shared_after),
        ("private", &private_snap),
    ] {
        for (probe_name, id) in probes {
            assert_mask_agrees_with_snapshot_components(
                snap,
                id,
                sentinel_id,
                &format!("{snap_name} / {probe_name}"),
            );
        }
    }
}

/// SplitMix64 generator matching `crates/nrese-store/examples/perf_lab/generate.rs`.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Test 3: `about-a42` and the other two `rdf12` queries (`from-source-7`, `confident`)
/// produce the exact rows and counts predicted by the `rdf12` generator.
#[test]
fn rdf12_queries_match_generator_expectations() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let n = 2_000u64;
    let sources = 100u64;
    let mut rng = SplitMix64(0x2026_1214);
    let mut by_source = vec![0u64; sources as usize];
    let mut expected_confident = 0u64;
    let mut expected_about_a42: Vec<(String, String)> = Vec::new();

    let rel = iri("rel");
    let reifies = NamedNode::new_unchecked(RDF_REIFIES);
    let source_pred = iri("source");
    let confidence_pred = iri("confidence");
    {
        let mut tx = engine.transaction();
        for i in 0..n {
            let s_local = format!("a{}", i / 4);
            let o_local = format!("b{}", rng.below(n / 4));
            let s = iri(&s_local);
            let o = iri(&o_local);
            tx.insert(quad(s.clone(), rel.clone(), Term::from(o.clone())).as_ref());
            let r = iri(&format!("r{i}"));
            let tt: Term = Triple::new(s, rel.clone(), Term::from(o.clone())).into();
            tx.insert(quad(r.clone(), reifies.clone(), tt).as_ref());
            let source = (i % sources) as usize;
            by_source[source] += 1;
            let src = iri(&format!("src{source}"));
            tx.insert(quad(r.clone(), source_pred.clone(), Term::from(src.clone())).as_ref());
            let confidence = rng.below(100);
            expected_confident += u64::from(confidence >= 90);
            let conf_lit = Literal::new_typed_literal(format!("0.{confidence:02}"), xsd::DECIMAL);
            tx.insert(quad(r, confidence_pred.clone(), Term::from(conf_lit)).as_ref());
            if i / 4 == 42 {
                expected_about_a42.push((o.as_str().to_owned(), src.as_str().to_owned()));
            }
        }
        tx.commit().unwrap();
    }
    expected_about_a42.sort();
    assert_eq!(expected_about_a42.len(), 4);

    let snapshot = engine.snapshot();
    let prefixes = "PREFIX e: <http://example.org/fast/>\n\
                    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";

    // 1. about-a42
    let about_text = format!(
        "{prefixes}SELECT ?o ?src WHERE {{ ?r rdf:reifies <<( e:a42 e:rel ?o )>> ; e:source ?src }}"
    );
    let about_query = Query::parse(&about_text, None).unwrap();
    let QueryResults::Solutions(rows) =
        evaluate_query(&snapshot, &about_query, &QueryOptions::default()).unwrap()
    else {
        panic!("about-a42 must return solutions");
    };
    let mut got_about: Vec<(String, String)> = rows
        .map(|row| {
            let row = row.unwrap();
            let Term::NamedNode(o) = row.get("o").unwrap() else {
                panic!("expected IRI for ?o");
            };
            let Term::NamedNode(src) = row.get("src").unwrap() else {
                panic!("expected IRI for ?src");
            };
            (o.as_str().to_owned(), src.as_str().to_owned())
        })
        .collect();
    got_about.sort();
    assert_eq!(got_about, expected_about_a42);

    // 2. from-source-7
    let from_src7_text = format!(
        "{prefixes}SELECT (COUNT(*) AS ?n) WHERE {{ ?r rdf:reifies ?t ; e:source e:src7 }}"
    );
    let from_src7_query = Query::parse(&from_src7_text, None).unwrap();
    let QueryResults::Solutions(rows) =
        evaluate_query(&snapshot, &from_src7_query, &QueryOptions::default()).unwrap()
    else {
        panic!("from-source-7 must return solutions");
    };
    let rows: Vec<_> = rows.map(Result::unwrap).collect();
    assert_eq!(rows.len(), 1);
    let Term::Literal(n_lit) = rows[0].get("n").unwrap() else {
        panic!("expected literal count for from-source-7");
    };
    assert_eq!(n_lit.value().parse::<u64>().unwrap(), by_source[7]);

    // 3. confident
    let confident_text = format!(
        "{prefixes}SELECT (COUNT(*) AS ?n) WHERE {{ ?r rdf:reifies ?t ; e:confidence ?c FILTER(?c >= 0.9) }}"
    );
    let confident_query = Query::parse(&confident_text, None).unwrap();
    let QueryResults::Solutions(rows) =
        evaluate_query(&snapshot, &confident_query, &QueryOptions::default()).unwrap()
    else {
        panic!("confident must return solutions");
    };
    let rows: Vec<_> = rows.map(Result::unwrap).collect();
    assert_eq!(rows.len(), 1);
    let Term::Literal(c_lit) = rows[0].get("n").unwrap() else {
        panic!("expected literal count for confident");
    };
    assert_eq!(c_lit.value().parse::<u64>().unwrap(), expected_confident);
}
