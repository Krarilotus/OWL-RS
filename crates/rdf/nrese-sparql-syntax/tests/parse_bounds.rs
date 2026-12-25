//! The work of one parse is bounded. The parser reads a text at most three times to choose
//! the prefix of the names it generates, up to the routes' text limits, and holds about what
//! a text of the same shape with other names holds. The proof runs each test in a process of
//! its own under a time limit.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use nrese_rdf::charge::{Charge, Refused};
use nrese_sparql_syntax::SparqlParser;

/// The server's default text limits for a query and for an update.
const QUERY_LIMIT: usize = 1 << 20;
const UPDATE_LIMIT: usize = 16 << 20;

thread_local! {
    /// Bytes allocated on this thread and not yet freed, and their peak since it was reset.
    static LIVE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// The charge a parse on this thread holds now, the bytes live when it began, and the most
    /// it has held beyond that and its charge at once.
    static BEYOND: Cell<(usize, usize, usize)> = const { Cell::new((0, 0, 0)) };
}

fn count(grown: usize, shrunk: usize) {
    let Ok(now) = LIVE.try_with(|live| {
        let (now, peak) = live.get();
        let now = (now + grown).saturating_sub(shrunk);
        live.set((now, peak.max(now)));
        now
    }) else {
        return;
    };
    let _ = BEYOND.try_with(|beyond| {
        let (charged, before, most) = beyond.get();
        beyond.set((
            charged,
            before,
            most.max(now.saturating_sub(before + charged)),
        ));
    });
}

/// The charge held now by the parse on this thread.
fn charged_now(charged: usize) {
    let _ = BEYOND.try_with(|beyond| {
        let (_, before, most) = beyond.get();
        beyond.set((charged, before, most));
    });
}

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; counting has no other effect.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc` is the system allocator's.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            count(layout.size(), 0);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from the system allocator with `layout`, as the caller guarantees.
        unsafe { System.dealloc(ptr, layout) };
        count(0, layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract for `realloc` is the system allocator's.
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            count(new_size, layout.size());
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A charge that refuses past `limit`, and keeps its peak and the releases it was given.
#[derive(Debug)]
struct Meter {
    limit: usize,
    taken: AtomicUsize,
    peak: AtomicUsize,
    releases: AtomicUsize,
}

impl Charge for Meter {
    fn take(&self, bytes: usize) -> Result<(), Refused> {
        let now = self.taken.load(Relaxed) + bytes;
        if now > self.limit {
            return Err(Refused(Arc::new(std::fmt::Error)));
        }
        self.taken.store(now, Relaxed);
        self.peak.fetch_max(now, Relaxed);
        charged_now(now);
        Ok(())
    }

    fn release(&self, bytes: usize) {
        charged_now(self.taken.fetch_sub(bytes, Relaxed) - bytes);
        self.releases.fetch_add(1, Relaxed);
    }
}

#[derive(Clone, Copy, Debug)]
enum Route {
    Query,
    Update,
}

/// One parse: its readings (a reading the parser discards releases its charge), its time,
/// the most it held (allocated on this thread) and was charged at once, the most it held
/// beyond its charge at any moment, and whether the charge refused it.
#[derive(Debug)]
struct Parse {
    readings: usize,
    time: Duration,
    held: usize,
    charged: usize,
    beyond: usize,
    refused: bool,
}

fn parse(route: Route, text: &str, limit: usize) -> Parse {
    let meter = Arc::new(Meter {
        limit,
        taken: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
    });
    let parser = SparqlParser::charged(Arc::clone(&meter) as _);
    let before = LIVE.with(|live| {
        let now = live.get().0;
        live.set((now, now));
        now
    });
    BEYOND.with(|beyond| beyond.set((0, before, 0)));
    let begun = Instant::now();
    let outcome = match route {
        Route::Query => parser.parse_query(text).map(drop),
        Route::Update => parser.parse_update(text).map(drop),
    };
    let time = begun.elapsed();
    let held = LIVE.with(|live| live.get().1) - before;
    let beyond = BEYOND.with(|beyond| beyond.get().2);
    let refused = match outcome {
        Ok(()) => false,
        Err(error) if error.memory_refusal().is_some() => true,
        Err(error) => panic!("{route:?} of {} bytes: {error}", text.len()),
    };
    Parse {
        readings: meter.releases.load(Relaxed) + 1,
        time,
        held,
        charged: meter.peak.load(Relaxed),
        beyond,
        refused,
    }
}

/// A parse of `text`, read at most three times.
fn read(route: Route, text: &str, limit: usize) -> Parse {
    let parse = parse(route, text, limit);
    assert!(
        parse.readings <= 3,
        "{route:?} of {} bytes read {} times",
        text.len(),
        parse.readings
    );
    parse
}

/// The fastest of five parses of each text, the two read in turn, so that a change in the
/// host's load falls on both.
fn fastest(route: Route, texts: [&str; 2], limit: usize) -> [Parse; 2] {
    let mut best: [Option<Parse>; 2] = [None, None];
    for _ in 0..5 {
        for (text, best) in texts.iter().zip(&mut best) {
            let parse = read(route, text, limit);
            if best.as_ref().is_none_or(|best| parse.time < best.time) {
                *best = Some(parse);
            }
        }
    }
    best.map(|best| best.expect("five reps"))
}

/// `head`, then `fill` repeated until the text is about `bytes` long, then `tail`.
fn filled(head: &str, fill: impl Fn(usize) -> String, tail: &str, bytes: usize) -> String {
    let mut text = String::from(head);
    let mut i = 0;
    while text.len() + tail.len() < bytes {
        text.push_str(&fill(i));
        i += 1;
    }
    text.push_str(tail);
    text
}

/// A query of about `bytes` whose one written variable has a run of `run` leading
/// underscores.
fn query_text(bytes: usize, run: usize) -> String {
    let name = format!("{}n", "_".repeat(run));
    filled(
        "PREFIX e: <http://e/>\nSELECT ?u WHERE { VALUES ?u { ",
        |i| format!("e:u{i} "),
        &format!("}} ?u e:name ?{name} }} LIMIT 0\n"),
        bytes,
    )
}

/// An update of about `bytes` whose one written variable, written twice, has a run of `run`
/// leading underscores.
fn update_text(bytes: usize, run: usize) -> String {
    let name = format!("{}n", "_".repeat(run));
    filled(
        &format!("PREFIX e: <http://e/>\nINSERT {{ ?u e:name ?{name} }} WHERE {{ VALUES ?u {{ "),
        |i| format!("e:u{i} "),
        &format!("}} ?u e:p ?{name} }}\n"),
        bytes,
    )
}

/// The runs each route is read with: a fixed one, and one about half the text.
fn runs(route: Route, bytes: usize) -> [usize; 2] {
    let half = match route {
        Route::Query => bytes / 2,
        Route::Update => bytes / 4,
    };
    [4_000, half]
}

fn read_at_most_three_times(route: Route, limit: usize, make: fn(usize, usize) -> String) {
    for bytes in [limit / 4, limit] {
        for run in runs(route, bytes) {
            read(route, &make(bytes, run), usize::MAX);
        }
    }
}

/// The prefix of generated names is chosen in at most three readings of a query, at the
/// query text limit and at a quarter of it; also with nested queries.
#[test]
fn a_query_is_read_at_most_three_times() {
    read_at_most_three_times(Route::Query, QUERY_LIMIT, query_text);
    let subqueries = filled(
        "SELECT * WHERE { ",
        |i| {
            let run = "_".repeat(i + 2);
            format!("{{ SELECT (1 AS ?{run}group{i}) WHERE {{}} GROUP BY (1) }} ")
        },
        "}",
        QUERY_LIMIT,
    );
    assert!(!read(Route::Query, &subqueries, usize::MAX).refused);
}

/// As for a query, at the update text limit and at a quarter of it.
#[test]
fn an_update_is_read_at_most_three_times() {
    read_at_most_three_times(Route::Update, UPDATE_LIMIT, update_text);
}

/// A parse holds little beyond what it is charged, whatever names its text uses: about
/// what a text of the same shape with other names holds. The shapes: blank nodes in
/// triples, and one aggregate used again in `ORDER BY`. With the plain names each parse has
/// room; with the others the charge's limit refuses it, for the triples in about the time
/// the plain one takes.
#[test]
fn a_parse_holds_little_beyond_its_charge() {
    fn name(first: char) -> String {
        first.to_string().repeat(1 << 16)
    }
    let triples = |first: char| {
        filled(
            &format!("SELECT * WHERE {{ ?{}x <urn:p> 1 . ", name(first)),
            |_| "[] <urn:p> [] . ".to_owned(),
            "}",
            QUERY_LIMIT / 2,
        )
    };
    let aggregate = |first: char| {
        filled(
            &format!(
                "SELECT ?y WHERE {{ ?{}x <urn:p> ?y }} GROUP BY ?y ORDER BY ",
                name(first)
            ),
            |_| "COUNT(?y) ".to_owned(),
            "",
            (1 << 16) + (20 << 10),
        )
    };
    let limit = 64 << 20;
    // Whether the refused parse's time is checked.
    for (shape, text, timed) in [
        ("triples", triples as fn(char) -> String, true),
        ("aggregate", aggregate, false),
    ] {
        let [plain, other] = fastest(Route::Query, [&text('x'), &text('_')], limit);
        let uncharged = |p: &Parse| p.held.saturating_sub(p.charged);
        eprintln!(
            "{shape}: held - charged: {} B, against {} B with other names; {other:?}, {plain:?}",
            uncharged(&other),
            uncharged(&plain)
        );
        assert!(!plain.refused, "{shape}: {plain:?}");
        assert!(
            uncharged(&other) <= uncharged(&plain) * 2 + (1 << 20),
            "{shape}: held beyond the charge: {other:?}, with other names {plain:?}"
        );
        assert!(other.refused, "{shape}: {other:?}");
        assert!(
            !timed || other.time <= plain.time * 4 + Duration::from_millis(20),
            "{shape}: {other:?}, with other names {plain:?}"
        );
    }
}

/// The bytes a parse of the shapes of
/// [`what_a_parse_holds_beyond_its_charge_is_in_proportion_to_its_text`] may hold beyond its
/// charge for each byte of its text: the most measured on them, with a margin.
const BEYOND_PER_BYTE: usize = 32;

/// For each shape here, what a parse holds beyond its charge is at most [`BEYOND_PER_BYTE`]
/// times its text, at its most at any moment of the parse, for a text and one twice as long.
/// The shapes: groups nested in OPTIONAL with BINDs, a VALUES list, many aggregates, and
/// prefixed names of a long namespace, whose copies are charged. A projection and a GROUP BY
/// condition after many distinct variables are charged at least a hash for each.
#[test]
fn what_a_parse_holds_beyond_its_charge_is_in_proportion_to_its_text() {
    fn nested(bytes: usize) -> String {
        let mut unit = "{ ?s ?p ?x }".to_owned();
        for k in (1..=60).rev() {
            unit = format!(
                "{{ ?s ?p ?o OPTIONAL {unit} BIND(1 AS ?b{k}) BIND(2 AS ?c{k}) BIND(3 AS ?d{k}) }}"
            );
        }
        filled("ASK { ", |_| format!("{unit} "), "}", bytes)
    }
    fn values(bytes: usize) -> String {
        filled("ASK { VALUES (", |i| format!("?x{i} "), ") { } }", bytes)
    }
    fn aggregates(bytes: usize) -> String {
        filled(
            "SELECT ?y WHERE { ?s <urn:p> ?y } GROUP BY ?y ORDER BY ",
            |i| format!("COUNT(?a{i}) "),
            "",
            bytes,
        )
    }
    fn prefixed(bytes: usize) -> String {
        let namespace = format!("http://e/{}/", "n".repeat(1 << 10));
        filled(
            &format!("PREFIX e: <{namespace}>\nASK {{ "),
            |i| format!("e:s e:p e:o{i} . "),
            "}",
            bytes,
        )
    }
    let bytes = 128 << 10;
    let mut failed = Vec::new();
    for (shape, text) in [
        ("nested groups", nested as fn(usize) -> String),
        ("VALUES", values),
        ("aggregates", aggregates),
        ("prefixed names", prefixed),
    ] {
        for text in [text(bytes), text(2 * bytes)] {
            let parse = read(Route::Query, &text, usize::MAX);
            eprintln!(
                "{shape}, {} B: {} B beyond the charge, {:.1} per byte; {parse:?}",
                text.len(),
                parse.beyond,
                parse.beyond as f64 / text.len() as f64
            );
            if parse.beyond > BEYOND_PER_BYTE * text.len() {
                failed.push(format!(
                    "{shape}, {} B: held beyond the charge: {parse:?}",
                    text.len()
                ));
            }
        }
    }
    let names = 8_000;
    let triples: String = (0..names).map(|i| format!("?x{i} <urn:p> 1 . ")).collect();
    let projected: String = (0..names).map(|i| format!("?x{i} ")).collect();
    for (shape, text) in [
        ("a projection", format!("SELECT {projected}WHERE {{ }}")),
        (
            "GROUP BY",
            format!("SELECT (COUNT(*) AS ?c) WHERE {{ {triples}}} GROUP BY (1 AS ?g)"),
        ),
    ] {
        let parse = read(Route::Query, &text, usize::MAX);
        eprintln!("{shape}: {parse:?}");
        if parse.charged < names * size_of::<u64>() {
            failed.push(format!(
                "{shape}: less than a hash for each name charged: {parse:?}"
            ));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
