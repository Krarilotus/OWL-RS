//! Spec: an update's `WHERE` is charged as the same pattern is in a query, no more and no less
//! (`crate::compat`, module docs). Measured around evaluation alone, on a budget of its own,
//! the update holds no more beyond its charge than the query does for the same text with the
//! result cache off, its pattern as written and beside an open triple term; and the nested
//! shape of `EXISTS` aliases is refused by the parse's charge through an update as
//! through a query, holding no more than it charged.
//! Under this test binary's counting allocator ([`nrese_exec::measure`]).

use std::sync::{Arc, Mutex};

use nrese_engine::{Engine, EngineConfig};
use nrese_exec::measure::{alone, measure, measure_within};
use nrese_exec::{Envelope, Reservation};
use nrese_rdf::charge::{Charge, Refused};
use nrese_sparql_syntax::{Query, Update};

use crate::{CachedOutput, QueryOptions, Resources, ResultCache, ResultsFormat, UpdateOptions};

/// What a measured route holds besides the pattern's copies: the update's transaction view and
/// its changes' empty lists, the answer's writer.
const MACHINERY: usize = 64 << 10;
/// What a parse may hold uncharged, per byte of its text.
const PER_BYTE: usize = 32;

/// A request's parse charged to an envelope, as the store charges it.
#[derive(Debug)]
struct Charged(Mutex<Reservation>);

impl Charged {
    fn on(envelope: &Envelope) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Reservation::new(Arc::new(
            envelope.part(),
        )))))
    }
}

impl Charge for Charged {
    fn take(&self, bytes: usize) -> Result<(), Refused> {
        let mut held = self.0.lock().unwrap();
        held.charge(bytes).map_err(|e| Refused(Arc::new(e)))
    }

    fn release(&self, bytes: usize) {
        self.0.lock().unwrap().release(bytes);
    }
}

/// A query whose `HAVING` reads a chain of `SELECT` aliases, its pattern `edges`.
fn having_on_aliases(edges: &str) -> String {
    let aliases: String = (1..=16)
        .map(|i| format!(" (CONCAT(?a{0}, ?a{0}) AS ?a{1})", i - 1, i))
        .collect();
    format!(
        "SELECT ?x (\"{}\" AS ?a0){aliases} WHERE {{ {edges} }} GROUP BY ?x HAVING (?a16 = \"\")",
        "a".repeat(1_024)
    )
}

/// The cases: the pattern as written, and beside an open triple term, which both routes
/// rewrite before the optimiser reads it.
const EDGES: [(&str, &str); 2] = [
    ("", "?x <http://example.org/p> ?y"),
    (
        ", beside a triple term",
        "?x <http://example.org/p> ?y . ?x <http://example.org/q> <<( ?x <http://example.org/p> ?y )>>",
    ),
];

/// `query` as an update's `WHERE`.
fn as_update(query: &str) -> String {
    format!(
        "INSERT {{ <http://example.org/s> <http://example.org/r> ?x }} WHERE {{ {{ {query} }} }}"
    )
}

/// What a route held at most, what it charged at most and the most it held beyond its charge.
#[derive(Debug, Clone, Copy)]
struct Figures {
    held: usize,
    charged: usize,
    beyond: usize,
}

/// `route`'s figures, each run on a budget of its own.
fn figures(route: impl Fn(&Envelope)) -> Figures {
    let envelope = Envelope::unlimited();
    let ((), beyond) = measure_within(&envelope, || route(&envelope));
    let charged = envelope.peak();
    let ((), held) = measure(|| route(&Envelope::unlimited()));
    Figures {
        held,
        charged,
        beyond,
    }
}

/// The query's route as the store runs it: the result cache asked first where there is one,
/// then the answer written.
fn query_route(engine: &Engine, query: &Query, cache: Option<&Arc<ResultCache>>) -> Figures {
    figures(|envelope| {
        let snapshot = engine.snapshot();
        let options = QueryOptions {
            resources: Resources {
                memory: envelope.clone(),
                ..Resources::default()
            },
            result_cache: cache.cloned(),
            ..QueryOptions::default()
        };
        let slot = crate::cached_output(&snapshot, query, &options, "application/json", b"");
        let mut out = Vec::new();
        let written = crate::write_results(
            &snapshot,
            query,
            &options,
            ResultsFormat::Json,
            None,
            &mut out,
        );
        written.expect("written directly").expect("answered");
        // Never offered: each run asks the cache anew.
        assert!(
            !matches!(slot, CachedOutput::Hit(..)),
            "answered from the cache"
        );
    })
}

/// The update's route: its `WHERE` evaluated and its changes made, then dropped.
fn update_route(engine: &Engine, update: &Update) -> Figures {
    figures(|envelope| {
        let mut tx = engine.transaction();
        let options = UpdateOptions {
            resources: Resources {
                memory: envelope.clone(),
                ..Resources::default()
            },
            ..UpdateOptions::default()
        };
        crate::apply_update(&mut tx, update, &options).expect("applied");
    })
}

#[test]
fn an_update_s_where_holds_no_more_beyond_its_charge_than_the_query() {
    if !alone() {
        return;
    }
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    for (case, edges) in EDGES {
        let text = having_on_aliases(edges);
        let free = Envelope::unlimited();
        let query = crate::compat::parse_query_charged(&text, None, Charged::on(&free)).unwrap();
        let held = Charged::on(&free);
        let update = crate::compat::parse_update_charged(
            &as_update(&text),
            std::iter::empty(),
            Arc::clone(&held) as _,
        )
        .unwrap();
        let cache = Arc::new(ResultCache::new(1 << 30));
        let off = query_route(&engine, &query, None);
        let on = query_route(&engine, &query, Some(&cache));
        let updated = update_route(&engine, &update);
        // The figures, for the report (run with --nocapture).
        for (route, f) in [
            ("query, cache off", off),
            ("query, cache on", on),
            ("update", updated),
        ] {
            eprintln!(
                "measured: {route}{case}: held {}, charged {}, beyond its charge {}",
                f.held, f.charged, f.beyond
            );
        }
        assert!(
            updated.beyond <= off.beyond + MACHINERY,
            "the update{case} holds {} beyond its charge, the query {}",
            updated.beyond,
            off.beyond
        );
    }
}

/// Grouped queries `n` deep, each the next one's alias inside `EXISTS`, with a `HAVING` on
/// that alias and a trailing `VALUES` of the subject: each alias written out copies what is
/// in it.
fn nested_exists(n: usize) -> String {
    let one = "BIND(<http://e/s0> AS ?s)";
    let mut query = format!("SELECT ?s WHERE {{ {one} BIND(1 AS ?sum) }}");
    for i in 0..n {
        query = format!(
            "SELECT ?s (EXISTS {{ {query} }} AS ?e{i}) WHERE {{ {one} }} GROUP BY ?s HAVING (?e{i}) VALUES ?s {{ <http://e/s0> }}"
        );
    }
    query
}

#[test]
fn the_nested_shape_is_refused_at_its_parse_through_an_update_as_through_a_query() {
    if !alone() {
        return;
    }
    const ROOM: usize = 16 << 20;
    let text = nested_exists(24);
    let update = as_update(&text);
    for (route, text) in [("query", &text), ("update", &update)] {
        let envelope = Envelope::new(Some(ROOM), None);
        let (refused, beyond) = measure_within(&envelope, || {
            let charge = Charged::on(&envelope);
            match route {
                "query" => crate::compat::parse_query_charged(text, None, charge).err(),
                _ => crate::compat::parse_update_charged(text, std::iter::empty(), charge).err(),
            }
        });
        let refused = refused.unwrap_or_else(|| panic!("{route}: read"));
        eprintln!("measured: {route}: refused at parse, beyond its charge {beyond}");
        assert!(refused.memory_refusal().is_some(), "{route}: {refused}");
        assert!(
            beyond <= PER_BYTE * text.len() + MACHINERY,
            "{route}: {beyond} beyond its charge"
        );
    }
}
