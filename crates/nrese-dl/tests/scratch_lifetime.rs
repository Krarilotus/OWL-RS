//! Spec (architecture/contracts.md, Memory): a request's copy of the ontology is
//! booked before it is allocated, and the booking lasts until the copy is freed.
//! A counting allocator watches one buffer of each copy on the test's thread and
//! reads the request's envelope when that buffer is allocated and when it is freed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;

use nrese_dl::islands;
use nrese_dl::tableau::{self, Answer, Config};
use nrese_exec::{Envelope, SharedBudget};
use nrese_owl::{Axiom, Characteristic, ClassExpr, ExprId, ObjProp, Ontology};

/// The first buffer of `layout` allocated while watched, and the envelope's charge
/// at its allocation and at its free.
struct Watch {
    layout: Layout,
    envelope: Envelope,
    address: Option<usize>,
    at_allocation: Option<usize>,
    at_free: Option<usize>,
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

fn observe(f: impl FnOnce(&mut Watch)) {
    let _ = WATCH.try_with(|watch| {
        if let Ok(mut watch) = watch.try_borrow_mut()
            && let Some(watch) = watch.as_mut()
        {
            f(watch);
        }
    });
}

struct Allocator;

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

// SAFETY: Every pointer and layout goes to System unchanged. Observations only read
// the envelope and write to thread-local state, without allocating. A growing buffer
// takes the trait's default `realloc`, which allocates and frees through these two.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller provides a valid allocation layout.
        let ptr = unsafe { System.alloc(layout) };
        observe(|watch| {
            if layout == watch.layout && watch.address.is_none() && !ptr.is_null() {
                watch.address = Some(ptr as usize);
                watch.at_allocation = Some(watch.envelope.used());
            }
        });
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        observe(|watch| {
            if watch.address == Some(ptr as usize) && watch.at_free.is_none() {
                watch.at_free = Some(watch.envelope.used());
            }
        });
        // SAFETY: The caller supplies the live pointer and its original layout.
        unsafe { System.dealloc(ptr, layout) };
    }
}

/// Runs `run` with the first buffer of `layout` watched against `envelope`.
fn watched<T>(layout: Layout, envelope: &Envelope, run: impl FnOnce() -> T) -> (T, Watch) {
    WATCH.replace(Some(Watch {
        layout,
        envelope: envelope.clone(),
        address: None,
        at_allocation: None,
        at_free: None,
    }));
    let out = run();
    (out, WATCH.replace(None).expect("the watch is in place"))
}

fn assert_booked(what: &str, watch: &Watch) {
    let allocated = watch
        .at_allocation
        .expect("the watched buffer is allocated");
    let freed = watch.at_free.expect("the watched buffer is freed");
    let bytes = watch.layout.size();
    assert!(
        allocated >= bytes && freed >= bytes,
        "{what}, {bytes}-byte axiom buffer: {allocated} bytes booked at allocation, {freed} at free"
    );
}

/// The tableau's private copy (`tableau::prepared`, made where a negative assertion
/// is over a non-simple property).
#[test]
fn tableau_copy_is_charged_from_allocation_through_free() {
    let mut ontology = Ontology::default();
    let class = ExprId(ontology.classes.intern(ClassExpr::Class(3)));
    ontology.axioms = vec![
        Axiom::ObjectCharacteristic(Characteristic::Transitive, ObjProp::Named(1)),
        Axiom::ObjectPropertyAssertion(1, 10, 11),
        Axiom::ObjectPropertyAssertion(1, 11, 12),
        Axiom::NegativeObjectPropertyAssertion(1, 10, 12),
    ];
    // Keep the axiom buffer's layout distinct from the other allocations in the check.
    ontology
        .axioms
        .extend((1_000..1_257).map(|id| Axiom::ClassAssertion(class, id)));
    ontology
        .sources
        .resize_with(ontology.axioms.len(), Vec::new);
    // The copy is a clone: its buffer holds exactly the axioms.
    let layout = Layout::array::<Axiom>(ontology.axioms.len()).unwrap();
    let envelope = Envelope::exact(None, Some(SharedBudget::new(32 << 20)));
    let config = Config {
        memory: Some(envelope.clone()),
        lazy_definitions: false,
        ..Config::default()
    };

    let (outcome, watch) = watched(layout, &envelope, || {
        tableau::consistency(&ontology.as_stored().unwrap(), &config)
    });

    assert_eq!(outcome.answer, Answer::Inconsistent);
    assert_booked("tableau copy", &watch);
}

/// The islands' batches (`islands::by_islands`), each an ontology of its own: the
/// TBox, the batch's assertions.
#[test]
fn island_batches_are_charged_from_allocation_through_free() {
    const TBOX: u64 = 600;
    const MEMBERS: u64 = 1_500;
    let mut ontology = Ontology::default();
    let classes: Vec<ExprId> = (0..=TBOX)
        .map(|i| ExprId(ontology.classes.intern(ClassExpr::Class(100_000 + i))))
        .collect();
    ontology.axioms = classes
        .windows(2)
        .map(|pair| Axiom::SubClassOf(pair[0], pair[1]))
        .collect();
    // Each member is an island of its own; together they fit one batch.
    ontology
        .axioms
        .extend((0..MEMBERS).map(|i| Axiom::ClassAssertion(classes[0], 1_000_000 + i)));
    ontology
        .sources
        .resize_with(ontology.axioms.len(), Vec::new);
    // The batch's buffer grows by pushes to the power of two above its 2,100 axioms;
    // no other axiom buffer in the check reaches it (each assertion list stays at 2,048).
    let layout = Layout::array::<Axiom>(((TBOX + MEMBERS) as usize).next_power_of_two()).unwrap();
    let envelope = Envelope::exact(None, Some(SharedBudget::new(256 << 20)));
    let config = Config {
        memory: Some(envelope.clone()),
        ..Config::default()
    };

    let (outcome, watch) = watched(layout, &envelope, || {
        islands::by_islands(&ontology.as_stored().unwrap(), &config)
    });

    assert_eq!(outcome.answer, Answer::Consistent);
    assert_booked("island batch", &watch);
}
