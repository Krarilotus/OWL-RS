//! A search of the algebra ([`GraphPattern::find`]) allocates nothing: it runs on every query
//! before evaluation, several times (the native executor's rewrite checks, its triple-term
//! check), and a microsecond query paid for a vector at every node (profile
//! smallq-attrib-7d1e9109-1110). Counted
//! with an allocator of this test binary's own, on this thread only. The same allocator shows
//! what a charged parse makes before its charge refuses.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Arc, Mutex};

use nrese_rdf::charge::{Charge, Refused};

use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::visit::Node;
use nrese_sparql_syntax::{Query, SparqlParser};

thread_local! {
    /// Allocations on this thread while counting; `None` while not counting.
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
    /// The bytes allocated on this thread while measuring, in all; `None` while not.
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

struct Counting;

// SAFETY: every call goes to the system allocator unchanged; counting has no other effect.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get().map(|n| n + 1)));
        ALLOCATED.with(|n| n.set(n.get().map(|n| n + layout.size())));
        // SAFETY: the caller's contract for `alloc` is the system allocator's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from the system allocator with `layout`, as the caller guarantees.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The allocations `f` makes on this thread.
fn allocations(f: impl FnOnce()) -> usize {
    ALLOCATIONS.with(|n| n.set(Some(0)));
    f();
    ALLOCATIONS.with(|n| n.replace(None)).unwrap()
}

/// A budget that keeps the size of each take, and refuses the take numbered `refuse` (from
/// 0) after noting the bytes this thread had allocated by then, as [`ALLOCATED`] counts them.
#[derive(Debug, Default)]
struct Takes {
    refuse: Option<usize>,
    taken: Mutex<Vec<usize>>,
    allocated: Mutex<Option<usize>>,
}

impl Charge for Takes {
    fn take(&self, bytes: usize) -> Result<(), Refused> {
        let mut taken = self.taken.lock().unwrap();
        if self.refuse == Some(taken.len()) {
            *self.allocated.lock().unwrap() = ALLOCATED.with(Cell::get);
            return Err(Refused(Arc::new(std::fmt::Error)));
        }
        taken.push(bytes);
        Ok(())
    }

    fn release(&self, _: usize) {}
}

/// Spec: a parse charges what it holds beyond the text before it holds it. A prefixed name
/// is charged before anything of it is copied: when its charge is refused, the parse has
/// allocated about what it allocates for a one-letter name in the same place, refused at the
/// same take, however long its local part. The refusal is at the name, where it ends in the
/// text.
#[test]
fn a_prefixed_name_past_the_budget_is_refused_before_anything_of_it_is_copied() {
    let head = "PREFIX e: <http://e/> SELECT * WHERE { e:";
    let text = |local: &str| format!("{head}{local} ?p ?o }}");
    let (long, short) = ("a".repeat(1 << 20), "a".to_owned());
    // The takes of each, granted: the first where they differ is the name's.
    let taken = |local: &str| {
        let budget = Arc::new(Takes::default());
        SparqlParser::charged(budget.clone())
            .parse_query(&text(local))
            .expect("parses");
        budget.taken.lock().unwrap().clone()
    };
    let (long_takes, short_takes) = (taken(&long), taken(&short));
    let name = (0..long_takes.len().min(short_takes.len()))
        .find(|&i| long_takes[i] != short_takes[i])
        .expect("the name's take");
    // Each refused at the name's take: the bytes allocated by then, and the refusal.
    let refused = |local: &str| {
        let budget = Arc::new(Takes {
            refuse: Some(name),
            ..Takes::default()
        });
        let (parser, text) = (SparqlParser::charged(budget.clone()), text(local));
        ALLOCATED.with(|n| n.set(Some(0)));
        let parsed = parser.parse_query(&text);
        ALLOCATED.with(|n| n.set(None));
        let refused = parsed.unwrap_err();
        assert!(refused.memory_refusal().is_some(), "{refused}");
        let at = refused.location().expect("the refusal's place");
        assert_eq!(at.offset, (head.len() + local.len()) as u64, "{refused}");
        budget
            .allocated
            .lock()
            .unwrap()
            .expect("refused at the name")
    };
    let (long_then, short_then) = (refused(&long), refused(&short));
    // A copy of the name made before its charge, whole or in parts, is as long as the name in
    // all: half of it is the margin.
    assert!(
        long_then.saturating_sub(short_then) < long.len() / 2,
        "before its charge, a name of {} bytes made {long_then} bytes of allocations, one of 1 \
         byte {short_then}",
        long.len()
    );
}

#[test]
fn a_search_of_a_query_s_algebra_allocates_nothing() {
    // Every pattern kind with nodes in it, expressions with operands, and an EXISTS pattern.
    let text = "SELECT DISTINCT ?x (SUM(?n) AS ?s) (COUNT(*) AS ?c) WHERE {
          { ?x <urn:p> ?n } UNION { GRAPH ?g { ?x <urn:q> ?n } }
          OPTIONAL { ?x <urn:r> ?m FILTER(?m > 1 && ?m < 9 || ?m = 0) }
          MINUS { ?x <urn:s> ?n }
          BIND(IF(?n IN (1, 2), COALESCE(-?n + +?n, ?n * 2 / 3), !BOUND(?m)) AS ?b)
          FILTER EXISTS { ?x <urn:v> ?n FILTER(STRLEN(STR(?x)) >= 0) }
        } GROUP BY ?x ORDER BY DESC(?s - 1) LIMIT 5";
    let Query::Select { pattern, .. } = SparqlParser::new().parse_query(text).unwrap() else {
        unreachable!()
    };
    let mut nodes = 0;
    // A search that finds nothing visits every node.
    let made = allocations(|| {
        pattern.find(&mut |_| {
            nodes += 1;
            false
        });
    });
    assert!(nodes > 30, "{nodes} nodes visited");
    assert_eq!(made, 0, "allocations in a search of {nodes} nodes");
    // And a search that stops early.
    let made = allocations(|| {
        assert!(pattern.find(&mut |node| matches!(node, Node::Pattern(GraphPattern::Bgp { .. }))));
    });
    assert_eq!(made, 0);
}
