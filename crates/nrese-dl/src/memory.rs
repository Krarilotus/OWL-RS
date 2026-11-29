//! The request's memory envelope in the DL engines ([`nrese_exec::Envelope`]). The engines
//! reserve their capacity estimates from it as they grow: context saturation through its
//! observer (`context::Budget::memory`), the hypertableau at its memory checks
//! (`tableau::Config::memory`). Compiling reserves its scratch before it is made where
//! the size is known from the input (a premise's copy), and as each stage's output exists
//! (the normalised clauses, the compiled program): [`Scratch`].
//!
//! The sizes are estimates by capacity and length, like the context core's: hash tables
//! by their load factor, the nested lists of axioms, clauses and sources counted, an
//! expression's own lists not. `tests/scratch_memory.rs` holds them against the
//! allocator.

use nrese_exec::{BudgetExceeded, Envelope, Reservation};
use nrese_owl::Normalised;
pub use nrese_owl::bytes::ontology_bytes;
pub(crate) use nrese_owl::bytes::table;
use nrese_owl::bytes::{interner, vec};

/// Why a DL task stopped when the request's envelope had no room for it: as
/// [`crate::limits::Limit::Envelope`] reports it.
pub const EXHAUSTED: &str =
    "the request's memory envelope (budgets.query_memory) reached (no room for what the run needs)";

/// Compilation scratch held against a request's envelope: released when dropped.
#[derive(Debug, Default)]
pub struct Scratch(Option<Reservation<Envelope>>);

impl Scratch {
    /// Scratch drawing from `envelope`; with none, or one that can't refuse, nothing is
    /// counted (and no size estimated).
    pub fn new(envelope: Option<&Envelope>) -> Self {
        Self(
            envelope
                .and_then(Envelope::bounded)
                .map(|envelope| Reservation::new(envelope.clone())),
        )
    }

    /// Reserves the `bytes` it estimates more, or fails without reserving them; estimates
    /// only where something is counted.
    pub fn charge(&mut self, bytes: impl FnOnce() -> usize) -> Result<(), BudgetExceeded> {
        self.0.as_mut().map_or(Ok(()), |held| held.charge(bytes()))
    }

    /// Returns up to `bytes` of what this holds (a stage's output dropped).
    pub fn release(&mut self, bytes: usize) {
        if let Some(held) = &mut self.0 {
            held.release(bytes);
        }
    }

    pub fn bytes(&self) -> usize {
        self.0.as_ref().map_or(0, Reservation::bytes)
    }
}

/// A builder's growth charged to the scratch: what `nrese_owl::normalise_within` and
/// [`nrese_exec::Held`] charge to.
impl nrese_exec::Meter for Scratch {
    fn charge(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        Scratch::charge(self, || bytes)
    }

    fn release(&mut self, bytes: usize) {
        Scratch::release(self, bytes);
    }
}

/// What `taxonomy` holds besides itself: its lists by capacity and the text of its reasons.
/// O(its reasons).
pub fn taxonomy_bytes(taxonomy: &crate::classify::Taxonomy) -> usize {
    let c = &taxonomy.classification;
    let text = |s: &String| s.capacity();
    let verdict = match &c.consistency {
        crate::verdict::Verdict::Unknown(why) => why.capacity(),
        _ => 0,
    };
    vec(&c.classes, c.classes.capacity())
        + vec(&c.subsumptions, c.subsumptions.capacity())
        + vec(&c.unsatisfiable, c.unsatisfiable.capacity())
        + vec(&c.top, c.top.capacity())
        + verdict
        + vec(&taxonomy.incomplete, taxonomy.incomplete.capacity())
        + taxonomy.incomplete.iter().map(text).sum::<usize>()
}

/// [`nrese_owl::normalise_within`] polled by `poll`, its rewrites' copies charged to
/// `scratch`, then what its output holds ([`normalised_bytes`]) charged there too: refused,
/// the clauses are freed and the request's envelope answers.
pub fn normalised_charged(
    ontology: &nrese_owl::Ontology,
    options: nrese_owl::Options,
    poll: &mut nrese_owl::Poll<'_>,
    scratch: &mut Scratch,
) -> Result<Normalised, nrese_exec::Stop> {
    let normalised = nrese_owl::normalise_within(ontology, options, poll, scratch)?;
    scratch
        .charge(|| normalised_bytes(&normalised))
        .map_err(nrese_exec::Stop::Memory)?;
    Ok(normalised)
}

/// What `normalised` holds. O(clauses).
pub fn normalised_bytes(normalised: &Normalised) -> usize {
    let clauses = vec(&normalised.clauses, normalised.clauses.capacity())
        + normalised
            .clauses
            .iter()
            .map(|c| {
                vec(&c.body, c.body.capacity())
                    + vec(&c.head, c.head.capacity())
                    + vec(&c.sources, c.sources.capacity())
                    + c.sources
                        .iter()
                        .map(|s| vec(s, s.capacity()))
                        .sum::<usize>()
            })
            .sum::<usize>();
    let f = &normalised.facts;
    let facts = vec(&f.concepts, f.concepts.capacity())
        + vec(&f.roles, f.roles.capacity())
        + vec(&f.data, f.data.capacity())
        + vec(&f.same, f.same.capacity())
        + vec(&f.different, f.different.capacity())
        + vec(&f.not_roles, f.not_roles.capacity())
        + vec(&f.not_data, f.not_data.capacity());
    clauses
        + facts
        + vec(&normalised.fresh, normalised.fresh.capacity())
        + vec(&normalised.unsupported, normalised.unsupported.capacity())
        + interner::<nrese_owl::ClassExpr>(normalised.classes.len())
        + interner::<nrese_owl::DataRange>(normalised.ranges.len())
        + vec(&normalised.rules, normalised.rules.capacity())
        + vec(&normalised.definitions, normalised.definitions.capacity())
}
