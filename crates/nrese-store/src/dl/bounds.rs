//! The bounds of the store's latest revision (docs/design/owl2-dl.md §8): the lower bound
//! L is the inferred stack (the OWL 2 RL closure); the upper bound U1 ([`super::upper`])
//! is kept here, beside the engine's stacks, and maintained per commit.
//!
//! - **On commit** ([`prepare`], [`install`]): the commit's change to U1 is computed
//!   inside the commit (by the delta executor, or a rebuild where the schema changed) and
//!   applied once the commit is done; U1 after the change also answers the commit's
//!   consistency check where it can (no clash and every `⊥` checked: consistent, with no
//!   DL engine run).
//! - **On query** ([`view`]): the revision's read view, built once per revision: a
//!   snapshot with U1's facts in its inferred stack, never published, and which
//!   predicates and classes U1 has facts on beyond L (the gap's signature). A revision U1
//!   doesn't describe (a write past the pipeline, a start) gets U1 built afresh.
//!
//! Every U1 evaluation carries this store's `MemoryWatch` through `Stop`, including
//! embedded reads and diagnostic rebuilds. A stopped U1 is unavailable, never complete;
//! zero disables the store's watch without changing the process owner's fallback.

use nrese_dl::classify::Taxonomy;
use nrese_dl::limits::Deadline;
use nrese_exec::ChargedVec;
use nrese_exec::cell::{BuildCell, Claim, End, Ended, Joined, Kind};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use nrese_engine::{
    CompactionPolicy, EncodedQuad, EncodedTriple, GraphSelector, PendingView, QuadPattern,
    ReadModel, Snapshot, TermId, Transaction, TripleVersion,
};
use nrese_owl::{Ontology, ReadView};
use nrese_reasoner::eval::Stop;
use nrese_reasoner::ir::Triple;

use super::source;
use super::upper::{Change, GaveUp, Upper, UpperVersion};
use crate::{StoreService, service::PublicationBasis};

#[cfg(test)]
#[path = "bounds_memory_tests.rs"]
mod memory_tests;

#[cfg(test)]
#[path = "bounds_token_tests.rs"]
mod token_tests;

#[cfg(test)]
#[path = "bounds_lock_tests.rs"]
mod lock_tests;

#[cfg(test)]
#[path = "bounds_kinds_tests.rs"]
mod kinds_tests;

#[path = "bounds_carry.rs"]
mod carry;

#[cfg(test)]
#[path = "bounds_carry_tests.rs"]
mod carry_tests;

#[cfg(test)]
#[path = "bounds_shapes_tests.rs"]
mod shapes_tests;

/// Where the lock tests hold U1's work mid-way: a hook run once, on the thread doing that
/// work, for the store whose bounds it names.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Point {
        /// A commit's change of U1, U1 taken and the change not begun.
        Change,
        /// U1 built afresh for a read, not begun.
        Build,
        /// Make the next read's U1 build start past its deadline.
        BuildDeadline,
        /// Make the next read's taxonomy of the TBox start past its deadline.
        TaxonomyDeadline,
        /// The TBox's taxonomy for a read, not begun.
        Taxonomy,
        /// The TBox's taxonomy for a read built, its charge not begun.
        TaxonomyCharge,
        /// The TBox's taxonomy for a read charged, or its charge refused ([`charged`]).
        TaxonomyCharged,
        /// A read has pinned the publication's upper bound.
        Eligible,
        /// A commit built the next eligible set and is about to build the stack.
        StageStack,
        /// A commit finished the stack build attempt.
        StackAttempted,
        /// A revision's read view, not begun.
        View,
        /// A view's lazy upper snapshot (L ∪ U1), not begun.
        UpperSnapshot,
        /// A view's gap read from U1's summary ([`super::parts`]).
        GapSummary,
        /// A view's gap found by scanning U1's stack and eligible facts ([`super::parts`]).
        GapScan,
        /// A commit's ontology read again, not begun.
        Read,
        /// A read's check whether its pending operations keep their base's record, not begun.
        Record,
    }

    type Hook = Box<dyn FnOnce() + Send>;
    /// One hook a store and point: tests running at once, each on its own store, keep theirs.
    static HOOKS: Mutex<Vec<(usize, Point, Hook)>> = Mutex::new(Vec::new());

    /// A taxonomy's charge as a watching test sees it: held weakly, with its bytes.
    pub(crate) type Charge = (
        std::sync::Weak<nrese_exec::cell::Kept<super::Taxonomy>>,
        usize,
    );
    /// The taxonomy charges of the stores tests watch ([`watch_charges`]), by store.
    static CHARGES: Mutex<Vec<(usize, Vec<Charge>)>> = Mutex::new(Vec::new());

    /// Records the taxonomy charges of `bounds`' reads from now on, until [`charges`].
    pub(crate) fn watch_charges(bounds: &super::Bounds) {
        let mut watched = CHARGES.lock().unwrap_or_else(|p| p.into_inner());
        watched.retain(|(k, _)| *k != key(bounds));
        watched.push((key(bounds), Vec::new()));
    }

    /// The taxonomy charges recorded for `bounds` since [`watch_charges`], whose watch ends.
    pub(crate) fn charges(bounds: &super::Bounds) -> Vec<Charge> {
        let mut watched = CHARGES.lock().unwrap_or_else(|p| p.into_inner());
        let at = watched.iter().position(|(k, _)| *k == key(bounds));
        at.map(|at| watched.swap_remove(at).1).unwrap_or_default()
    }

    /// A read's taxonomy charged (`Some`) or its charge refused (`None`): recorded where
    /// `bounds` is watched, then [`Point::TaxonomyCharged`]'s hook run.
    pub(crate) fn charged(
        bounds: &super::Bounds,
        charge: Option<&Arc<nrese_exec::cell::Kept<super::Taxonomy>>>,
    ) {
        if let Some(charge) = charge {
            let mut watched = CHARGES.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((_, charges)) = watched.iter_mut().find(|(k, _)| *k == key(bounds)) {
                charges.push((Arc::downgrade(charge), charge.bytes()));
            }
        }
        at(bounds, Point::TaxonomyCharged);
    }

    struct Probes {
        store: Arc<super::StoreService>,
        total: usize,
        locked: usize,
    }

    thread_local! {
        static PROBES: RefCell<Option<Probes>> = const { RefCell::new(None) };
    }

    /// Counts the read's probes on this thread, and which found its store's state locked.
    pub(super) fn count_probes(
        store: &Arc<super::StoreService>,
        read: impl FnOnce(),
    ) -> (usize, usize) {
        PROBES.set(Some(Probes {
            store: Arc::clone(store),
            total: 0,
            locked: 0,
        }));
        read();
        let probes = PROBES.take().unwrap();
        (probes.total, probes.locked)
    }

    pub(super) fn snapshot_probe() {
        PROBES.with_borrow_mut(|probes| {
            if let Some(probes) = probes {
                probes.total += 1;
                if probes.store.dl().bounds.state.try_lock().is_err() {
                    probes.locked += 1;
                }
            }
        });
    }

    pub(super) fn key(bounds: &super::Bounds) -> usize {
        std::ptr::from_ref(bounds) as usize
    }

    pub(crate) fn set(bounds: &super::Bounds, point: Point, hook: impl FnOnce() + Send + 'static) {
        let mut hooks = HOOKS.lock().unwrap_or_else(|p| p.into_inner());
        hooks.retain(|(k, p, _)| !(*k == key(bounds) && *p == point));
        hooks.push((key(bounds), point, Box::new(hook)));
    }

    pub(crate) fn at(bounds: &super::Bounds, point: Point) -> bool {
        at_key(key(bounds), point)
    }

    /// [`at`] for work that holds only its store's [`key`] (a view's lazy upper snapshot).
    pub(super) fn at_key(bounds: usize, point: Point) -> bool {
        let hook = {
            let mut hooks = HOOKS.lock().unwrap_or_else(|p| p.into_inner());
            let at = hooks
                .iter()
                .position(|(k, p, _)| *k == bounds && *p == point);
            at.map(|at| hooks.swap_remove(at))
        };
        if let Some((_, _, hook)) = hook {
            hook();
            return true;
        }
        false
    }
}

/// U1 at a revision.
struct State {
    revision: u64,
    /// Shared with the commit computing its change ([`prepare`]). Readers get the
    /// immutable evidence from the publication itself.
    upper: Result<Arc<Upper>, GaveUp>,
    /// How U1 got to this revision: `delta` (the delta executor), `rebuilt` (compiled
    /// and evaluated afresh on commit), `read` (afresh for a query), `kept` (U1 gave up
    /// and nothing it is compiled from changed).
    last: &'static str,
    /// Which compilation of U1 this is: a new one each time U1 is compiled afresh, kept
    /// by a commit's change. The taxonomy's key.
    compiled: u64,
    /// `Some`: the ontology is in OWL 2 RL, so the RL rules decide it (theorem PR1 of OWL 2
    /// Profiles: complete for its assertions and its consistency) and U1 isn't compiled;
    /// with the kinds the route was decided on.
    kinds: Option<Arc<Kinds>>,
    /// Off the route, why ([`Off`]): a commit keeps it off only while it stands. `None` there:
    /// not known (the read stopped first), so the next commit reads.
    off: Option<Arc<Off>>,
}

/// The published half of U1. Taxonomy work is shared by publications of one compilation.
#[derive(Clone)]
pub(crate) struct Published {
    pub(super) upper: Result<UpperVersion, GaveUp>,
    compiled: u64,
    taxonomy: Arc<Mutex<Option<KeptTaxonomy>>>,
    last: &'static str,
}

impl Published {
    fn new(bounds: &Bounds, upper: Result<UpperVersion, GaveUp>, last: &'static str) -> Self {
        Self {
            upper,
            compiled: bounds.compiled(),
            taxonomy: Arc::default(),
            last,
        }
    }

    pub(crate) fn compiled(&self) -> u64 {
        self.compiled
    }

    pub(crate) fn refused(&self) -> bool {
        self.upper.as_ref().is_err_and(|g| g.refused)
    }
}

/// The bounds' U1 (`None`: none), and the revision below which nothing is published: what
/// is published only moves forward (U1-P), a generation let go included (SYN-61).
#[derive(Default)]
struct Slot {
    current: Option<State>,
    floor: u64,
    // The report survives a U1 eviction or a commit that did not read the ontology.
    anonymous: Option<(u64, Option<String>)>,
}

impl std::ops::Deref for Slot {
    type Target = Option<State>;
    fn deref(&self) -> &Option<State> {
        &self.current
    }
}

impl Slot {
    fn record_anonymous(&mut self, revision: u64, read: Option<Option<String>>) {
        if self
            .anonymous
            .as_ref()
            .is_some_and(|(at, _)| *at > revision || (*at == revision && read.is_none()))
        {
            return;
        }
        let note = match read {
            Some(note) => note.map(|text| format!("{text} as of revision {revision}")),
            None => self.anonymous.take().and_then(|(_, note)| note),
        };
        self.anonymous = Some((revision, note));
    }

    fn get_mut(&mut self) -> Option<&mut State> {
        self.current.as_mut()
    }

    /// Lets U1 go as `revision` supersedes it: nothing older is published after.
    fn clear(&mut self, revision: u64) -> Option<State> {
        self.floor = self.floor.max(revision);
        self.current.take()
    }

    /// Lets U1 of `revision` go where it is another compilation than `compiled`, without
    /// raising the floor: the latest publication's read that built `compiled` takes its place.
    fn displace(&mut self, revision: u64, compiled: u64) -> Option<State> {
        self.current
            .take_if(|s| s.revision == revision && s.compiled != compiled)
    }

    /// Lets U1 go if `revision` supersedes it.
    fn evict_below(&mut self, revision: u64) -> Option<State> {
        if self.current.as_ref().is_some_and(|s| s.revision < revision) {
            self.clear(revision)
        } else {
            None
        }
    }
}

/// Installs `state` unless the bounds describe its revision or a later one already, or let
/// a generation go for a later one: what is published only moves forward, and U1 of a
/// revision, once there, stands.
fn publish(slot: &mut Slot, state: State) {
    let forward = slot
        .current
        .as_ref()
        .is_none_or(|s| s.revision < state.revision);
    if forward && state.revision >= slot.floor {
        slot.current = Some(state);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why the store is off the RL route, recorded with it: what a commit has to leave standing
/// to keep the route off without reading the store ([`stays_off`]).
enum Off {
    /// The profile's reason (`nrese_owl::profile::Outside`).
    Profile(nrese_owl::profile::Outside),
    /// The ontology is in OWL 2 RL, but the closure leaves out a list axiom.
    Lists,
}

/// The route the ontology's profile gives (`nrese_owl::profile::outside_rl_within`): an OWL 2
/// RL ontology (its data's literals of RL's datatypes too) to the RL rules alone where the
/// premise of their closure holds, the graph exactly the mapping of what the reader read
/// (`nrese_owl::profile::premise`; `query::reads_differently` says what a break costs), and
/// the closure, the store's own, leaves out no list axiom (`lists_left_out`, asked only on
/// the profile's route): the rules lack that axiom's conclusions. `None`: the RL route; else
/// why the store is off it. The profile's walk polled by `poll`: a stop is its own answer.
fn off_route_within(
    ontology: &ReadView,
    lists_left_out: impl FnOnce() -> bool,
    poll: &mut nrese_owl::Poll<'_>,
) -> Result<Option<Off>, nrese_exec::Stop> {
    let off = match nrese_owl::profile::outside_rl_within(ontology, poll)? {
        Some(outside) => Some(Off::Profile(outside)),
        None => lists_left_out().then_some(Off::Lists),
    };
    Ok(off)
}

/// Whether the profile alone puts `ontology` on the RL route ([`off_route_within`]): a fresh
/// read's route, for the tests to compare a carried one with.
#[cfg(test)]
fn routed_to_rules_within(
    ontology: &ReadView,
    poll: &mut nrese_owl::Poll<'_>,
) -> Result<bool, nrese_exec::Stop> {
    Ok(off_route_within(ontology, || false, poll)?.is_none())
}

/// Whether the commit `tx` leaves standing `off`, the reason its base is off the RL route,
/// so the store stays off it: no statement of the profile's reason deleted
/// (`nrese_owl::profile::Outside::stands_without`), or the closure still leaving out a list
/// axiom (`lists_left_out`, the commit's; `None` where it isn't known). An insert takes no
/// reason away: one that changes how the reader types a term changes the schema or retypes a
/// property, which every carry-over reads. `None`, no reason recorded: the commit reads.
fn stays_off(off: Option<&Off>, tx: &impl PendingView, lists_left_out: Option<bool>) -> bool {
    match off {
        Some(Off::Profile(outside)) => tx.deleted().all(|q| outside.stands_without(quad_triple(q))),
        Some(Off::Lists) => lists_left_out == Some(true),
        None => false,
    }
}

/// The preparation a stop ended before U1 was built: U1 gave up, refused where the
/// process's memory stopped it.
fn stopped_before_upper(base: u64, memory_hit: &std::sync::atomic::AtomicBool) -> Preparation {
    Preparation {
        base,
        prepared: Prepared::Rebuilt(Box::new(Err(GaveUp::new(
            "the upper bound's preparation was stopped",
        )
        .by_memory(memory_hit)))),
        decided_by: "upper-bound",
        proves_consistency: false,
        anonymous: None,
        left_out: None,
        off: None,
    }
}

/// What the RL route was decided on: the TBox signature as the reader typed it, the
/// built-in annotation properties among its names and annotation properties, the SHACL properties
/// whose statements were read as SHACL content (`Ontology::shacl`), and the ids of
/// `rdf:type`, `owl:sameAs` and `rdf:first` (`None`: not in the dictionary then).
pub(crate) struct Kinds {
    signature: nrese_owl::profile::Signature,
    shacl: std::collections::BTreeSet<u64>,
    rdf_type: Option<u64>,
    same_as: Option<u64>,
    first: Option<u64>,
}

impl Kinds {
    /// The kinds of `ontology`, its signature's walk polled by `poll`.
    fn of(
        ontology: &ReadView,
        lookup: &dyn Fn(&str) -> Option<TermId>,
        poll: &mut nrese_owl::Poll<'_>,
    ) -> Result<Arc<Self>, nrese_exec::Stop> {
        let id = |iri: &str| lookup(iri).map(TermId::raw);
        let mut signature = nrese_owl::profile::signature_within(ontology, poll)?;
        // Used or not, so that a first use changes no kind.
        for builtin in nrese_owl::BUILTIN_ANNOTATIONS
            .iter()
            .filter_map(|iri| id(iri))
        {
            signature.annotations.insert(builtin);
            signature.names.insert(builtin);
        }
        Ok(Arc::new(Self {
            signature,
            shacl: ontology.shacl.clone(),
            rdf_type: id("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            same_as: id("http://www.w3.org/2002/07/owl#sameAs"),
            first: id("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
        }))
    }

    /// Whether `t` may be a list's cell at `tx`'s base: a blank node with an asserted
    /// `rdf:first` there, or one `probe` can't tell (a bounded probe of the committed index;
    /// the pending changes aren't scanned, so a commit's cost stays linear in its
    /// statements). The reader reports a cell that a statement outside its list names
    /// (`Ontology::list_cell_outside`), so such a statement is read. A cell new in the commit
    /// has its own pending `rdf:first`, which [`changes_schema`] already sends to the reader;
    /// without `rdf:first` in the dictionary at the route's revision there was no cell at the
    /// base.
    fn cell(&self, tx: &impl PendingView, probe: &carry::Probe<'_>, t: u64) -> bool {
        let id = TermId::from_raw(t);
        let Some(first) = self.first else {
            return false;
        };
        id.kind() == nrese_engine::TermKind::BlankNode
            && probe.exists(tx.base(), Some(id), TermId::from_raw(first), None) != Some(false)
    }

    /// Whether an asserted triple, inserted or deleted, leaves the kinds the reader gave
    /// (`nrese_owl::profile::Signature`) and the RL route as they were, `pending` being the
    /// commit's whole asserted state. Each arm accepts only by asking the fact's owner, and
    /// any other edit is read:
    /// - a statement of a SHACL property the reader read as content: the property still has
    ///   an asserted statement ([`carry::Probe::shacl_use`]); its first content, or a statement that
    ///   names one elsewhere, reaches [`reserved_named`] below;
    /// - a known annotation property's, which is no SHACL property, and one the mapper lets
    ///   name an annotation property (`nrese_owl::may_name_annotation`);
    /// - any other leaves the schema as it is, names no class or property, and no name of the
    ///   reserved vocabulary, as subject or IRI object, nor the ontology's node ([`header`]);
    ///   its predicate is `rdf:type` with a known class, `owl:sameAs` between individuals, or
    ///   a property of the kind its object needs whose kind by the mapper's own function is
    ///   the same before and after ([`may_retype`]); a literal is one the profile admits
    ///   (`nrese_owl::profile::rl_datatype` on its decoded datatype);
    /// - a deleted one leaves its class or property a declaration or, where the probe says
    ///   there is none, another plain assertion of the same kind ([`Self::kept_by`]).
    ///
    /// A statement that names a list's cell ([`Self::cell`]), an annotation too, is read, and
    /// so is one where a probe of `probe`'s answers unknown.
    fn keep(
        &self,
        tx: &impl PendingView,
        (pending, probe): (&Snapshot, &carry::Probe<'_>),
        triple @ [s, p, o]: Triple,
        deleted: bool,
    ) -> bool {
        use nrese_engine::TermKind;
        use nrese_owl::EntityKind;

        let k = &self.signature;
        if self.cell(tx, probe, s) || self.cell(tx, probe, o) {
            return false;
        }
        let (predicate, object) = (TermId::from_raw(p), TermId::from_raw(o));
        if self.shacl.contains(&p) {
            return probe.shacl_use(pending, predicate) == Some(true);
        }
        if k.annotations.contains(&p) && !named(tx, p, None) {
            return iri(tx, p).is_some_and(|iri| nrese_owl::may_name_annotation(&iri));
        }
        if changes_schema(tx, triple)
            || k.names.contains(&s)
            || reserved_named(tx, triple)
            || header(tx, probe, s)
        {
            return false;
        }
        if Some(p) == self.rdf_type {
            k.classes.contains(&o)
                && (!deleted
                    || self.kept_by(
                        tx,
                        probe,
                        probe.is_declared(pending, object, EntityKind::Class),
                        || probe.first(pending, None, predicate, Some(object)),
                    ))
        } else if Some(p) == self.same_as {
            object.kind() == TermKind::Iri && !k.names.contains(&o)
        } else if object.kind() == TermKind::Iri {
            !k.names.contains(&o)
                && k.objects.contains(&p)
                && !k.data.contains(&p)
                && !may_retype(tx.base(), pending, probe, predicate)
                && (!deleted
                    || self.kept_by(
                        tx,
                        probe,
                        probe.is_declared(pending, predicate, EntityKind::ObjectProperty),
                        || probe.first_value(pending, predicate, TermKind::Iri, TermKind::Iri),
                    ))
        } else {
            k.data.contains(&p)
                && !k.objects.contains(&p)
                && carry::rl_literal(pending, object)
                && !may_retype(tx.base(), pending, probe, predicate)
                && (!deleted
                    || k.declared_data.contains(&p)
                    || self.assertion_witness(
                        tx,
                        probe,
                        probe
                            .first_value(
                                pending,
                                predicate,
                                TermKind::String,
                                TermKind::DerivedInteger,
                            )
                            .flatten()
                            .filter(|q| carry::rl_literal(pending, q.object)),
                    ))
        }
    }

    /// Whether a deleted assertion's class or property keeps its kind: `declared` so, or, only
    /// where the probe says it isn't (`Some(false)`), by `first`, the first assertion of that
    /// kind left ([`Self::assertion_witness`]). A declaration probe that can't tell declines.
    fn kept_by(
        &self,
        tx: &impl PendingView,
        probe: &carry::Probe<'_>,
        declared: Option<bool>,
        first: impl FnOnce() -> Option<Option<EncodedQuad>>,
    ) -> bool {
        declared.is_some_and(|declared| {
            declared || self.assertion_witness(tx, probe, first().flatten())
        })
    }

    /// Whether `quad`, the first asserted statement left of the deleted one's kind, is a
    /// plain assertion, which gives its class or property that kind: an IRI subject that is
    /// no name, no reserved name and not the ontology's node. A first one that isn't sends
    /// the commit to the reader, without searching the rest of the row.
    fn assertion_witness(
        &self,
        tx: &impl PendingView,
        probe: &carry::Probe<'_>,
        quad: Option<EncodedQuad>,
    ) -> bool {
        quad.is_some_and(|q| {
            q.subject.kind() == nrese_engine::TermKind::Iri
                && !self.signature.names.contains(&q.subject.raw())
                && !reserved_named(tx, quad_triple(q))
                && !header(tx, probe, q.subject.raw())
        })
    }
}

/// Whether `s` may be the ontology's node at `tx`'s base: typed `owl:Ontology` there, or
/// `probe` can't tell (a bounded probe of the committed index). A statement about it is an
/// annotation or an assertion by its property's declarations (*Mapping to RDF* Table 10),
/// which only the reader tells: so it is read. A node typed so in the commit itself is read
/// by that statement, OWL's vocabulary.
fn header(tx: &impl PendingView, probe: &carry::Probe<'_>, s: u64) -> bool {
    let id = |iri: &str| tx.lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into());
    let (Some(ty), Some(ontology)) = (
        id("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        id("http://www.w3.org/2002/07/owl#Ontology"),
    ) else {
        return false;
    };
    let node = Some(TermId::from_raw(s));
    probe.exists(tx.base(), node, ty, Some(ontology)) != Some(false)
}

/// U1's place on the RL route: not compiled.
fn not_compiled() -> GaveUp {
    GaveUp::new("not compiled: the ontology is in OWL 2 RL, which the RL rules decide")
}

/// The store's bounds: U1 for the revision it describes, and the read view of the latest
/// revision a query asked for.
///
/// **No lock here is held across Rayon work, a wait, or a call into the engine**, but for a
/// read's check of its publication (`published_for_read`, contracts.md), which under `state`
/// takes the engine snapshot's two read locks one after the other: the current version's,
/// released before the canonical-view budget's. Otherwise under `state` and `view` runs only
/// serial work over what is in memory. U1's change, its builds, its taxonomy, a view's runs and its
/// lazy upper snapshot all run with none held, so whoever waits for one of these locks waits
/// for a holder that waits for nothing but those two locks: a `state` waiter can wait behind
/// a writer of either. A build several readers want is built once through a
/// [`BuildCell`]: a reader off the pool waits for it with its own deadline and stop; one on a
/// Rayon worker builds its own (the bounded rule, `research-designs.md` §8). Lock order: the
/// engine's writer slot, the pipeline's ground cache, then `state` (a leaf but for that check); a cell's own lock, then `view` or
/// `state`; every dictionary lock after them. Inside a build cell, the end of a build nests
/// the cell's `building` mutex → the build's `state` mutex → its terminal's lock; nothing
/// takes an outer one of these while holding an inner one.
#[derive(Default)]
pub(crate) struct Bounds {
    state: Mutex<Slot>,
    view: Mutex<Option<(ReadKey, Arc<View>)>>,
    /// Read views being built, by publication (U1 built afresh among them).
    views: BuildCell<ReadKey, View>,
    /// Taxonomies being built, by U1's compilation ([`State::compiled`]).
    /// What a build hands its waiters is the taxonomy with its charge (SYN-61), or that it
    /// stopped with none ([`Built`]).
    taxonomies: BuildCell<u64, Built>,
    compilations: AtomicU64,
    compaction: Compaction,
    /// What the bounds keep is charged here while they keep it (SYN-61): the store's, within
    /// the queries' memory ([`Bounds::set_kept`]); unlimited until the store sets it.
    kept: std::sync::OnceLock<Arc<nrese_exec::Budget>>,
}

type ReadKey = (nrese_engine::SnapshotIdentity, Option<u64>);

/// A single background owner prepares large merges for the next writer. Its mailbox is
/// advanced when the writer installs; a finished merge splices into that newer pair.
/// Readers own the lists in their publications and never wait for this owner.
#[derive(Default)]
struct Compaction(Arc<Mutex<Compacting>>);

#[derive(Default)]
struct Compacting {
    /// The lists a merge is for, with U1's revision and compilation ([`State::compiled`]).
    latest: Option<(u64, u64, TripleVersion, TripleVersion)>,
    active: bool,
    #[cfg(test)]
    panic_before_merge: bool,
}

struct CompactionOwner<'a>(Option<&'a Mutex<Compacting>>);

impl CompactionOwner<'_> {
    /// Release while holding the mailbox so a publisher can see that it should start work.
    fn finish(&mut self, slot: &mut Compacting) {
        slot.active = false;
        self.0 = None;
    }
}

impl Drop for CompactionOwner<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.0.take() {
            lock(shared).active = false;
        }
    }
}

impl Compaction {
    /// The merged lists of U1 at `revision`, only for its compilation `compiled`.
    fn take(&self, revision: u64, compiled: u64) -> Option<(TripleVersion, TripleVersion)> {
        let slot = lock(&self.0);
        let (.., stack, eligible) =
            (slot.latest.as_ref()).filter(|(at, of, ..)| (*at, *of) == (revision, compiled))?;
        Some((stack.clone(), eligible.clone()))
    }

    fn publish(&self, revision: u64, compiled: u64, upper: Option<&UpperVersion>) {
        let policy = CompactionPolicy::default();
        let mut slot = lock(&self.0);
        slot.latest = upper
            .filter(|u| {
                slot.active
                    || u.stack.needs_compaction(policy)
                    || u.eligible.needs_compaction(policy)
            })
            .map(|u| (revision, compiled, u.stack.clone(), u.eligible.clone()));
        if slot.latest.is_none() || slot.active {
            return;
        }
        slot.active = true;
        let shared = Arc::clone(&self.0);
        drop(slot);
        rayon::spawn(move || {
            let mut owner = CompactionOwner(Some(&shared));
            loop {
                let mut slot = lock(&shared);
                let Some((revision, compiled, stack, eligible)) = slot.latest.as_ref() else {
                    owner.finish(&mut slot);
                    return;
                };
                let (revision, compiled) = (*revision, *compiled);
                let stack = stack.plan_compaction(policy);
                let eligible = eligible.plan_compaction(policy);
                #[cfg(test)]
                let panic_before_merge = std::mem::take(&mut slot.panic_before_merge);
                drop(slot);
                #[cfg(test)]
                assert!(!panic_before_merge, "injected compaction panic");
                let stack = stack.map(|plan| plan.build());
                let eligible = eligible.map(|plan| plan.build());
                let mut slot = lock(&shared);
                let Some((latest, of, current_stack, current_eligible)) = &mut slot.latest else {
                    owner.finish(&mut slot);
                    return;
                };
                // Spliced only into its own compilation's lists: a displaced one's merge is let go.
                let own = *of == compiled;
                let (stack, eligible) = (stack.filter(|_| own), eligible.filter(|_| own));
                let mut again = *latest != revision || !own;
                if let Some(Ok(splice)) = stack
                    && let Ok(Some(merged)) = splice(current_stack)
                {
                    *current_stack = merged;
                    again |= current_stack.needs_compaction(policy);
                }
                if let Some(Ok(splice)) = eligible
                    && let Ok(Some(merged)) = splice(current_eligible)
                {
                    *current_eligible = merged;
                    again |= current_eligible.needs_compaction(policy);
                }
                if !again {
                    owner.finish(&mut slot);
                    return;
                }
            }
        });
    }
}

impl Bounds {
    /// A new compilation's number.
    fn compiled(&self) -> u64 {
        self.compilations.fetch_add(1, Ordering::Relaxed)
    }

    /// The budget what the bounds keep is charged to: set once, by the store, before any read.
    pub(crate) fn set_kept(&self, budget: Arc<nrese_exec::Budget>) {
        let _ = self.kept.set(budget);
    }

    /// What the bounds keep is charged to (`Bounds::set_kept`).
    pub(crate) fn kept(&self) -> &Arc<nrese_exec::Budget> {
        self.kept
            .get_or_init(|| Arc::new(nrese_exec::Budget::unlimited()))
    }

    pub(super) fn anonymous(&self, revision: u64) -> Option<String> {
        lock(&self.state)
            .anonymous
            .as_ref()
            .filter(|(at, _)| *at == revision)
            .and_then(|(_, note)| note.clone())
    }

    pub(super) fn publish_anonymous(&self, revision: u64, ontology: &Ontology) {
        let report = anonymous_report(ontology);
        lock(&self.state).record_anonymous(revision, Some(report));
    }

    /// Whether the commit `tx` keeps the RL route its base is on ([`route_kept`]), by the kinds
    /// kept at the base's revision; taken under the state, checked without it.
    /// Its probes ask `stop`, the commit's.
    pub(crate) fn keeps_route(
        &self,
        tx: &Transaction<'_>,
        lists_left_out: bool,
        stop: &dyn Fn() -> bool,
    ) -> bool {
        let base = tx.base().revision();
        let kinds = lock(&self.state)
            .as_ref()
            .filter(|s| s.revision == base)
            .and_then(|s| s.kinds.clone());
        let kept = |kinds: Arc<Kinds>| route_kept(&kinds, tx, &tx.pending_snapshot(), stop);
        !lists_left_out && kinds.is_some_and(kept)
    }
}

/// Whether the commit `tx`, whose state is `pending`, keeps the RL route `kinds` was decided
/// on: no asserted change gives a term a new kind or takes its last support
/// ([`Kinds::keep`]), and none is a reified triple ([`changes_reified`]). Its probes ask
/// `stop`, the commit's ([`carry::Probe`]). The caller also checks that the closure leaves
/// out no list axiom.
fn route_kept(
    kinds: &Kinds,
    tx: &impl PendingView,
    pending: &Snapshot,
    stop: &dyn Fn() -> bool,
) -> bool {
    let probe = carry::Probe::of(pending, stop);
    let views = (pending, &probe);
    tx.inserted()
        .all(|q| kinds.keep(tx, views, quad_triple(q), false))
        && tx
            .deleted()
            .all(|q| kinds.keep(tx, views, quad_triple(q), true))
        && !changes_reified(tx, &probe)
}

/// The one guard list of every carry-over that keeps the store off the RL route without
/// reading it (the delta, an unavailable U1, [`Bounds::keeps_record`]): the base's reason
/// stands ([`stays_off`]) and the transaction's changes leave what the reader reads of the
/// base as it was but for them ([`probed_assertions`]). `tx`'s changed triples, for U1's own
/// part ([`upper_keeps`]); `None`: the commit reads. Its probes ask `stop`, the commit's.
fn carried_off_route(
    off: Option<&Off>,
    tx: &impl PendingView,
    pending: &Snapshot,
    lists_left_out: Option<bool>,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<Triple>> {
    if !stays_off(off, tx, lists_left_out) {
        return None;
    }
    probed_assertions(tx, pending, stop)
}

/// The delta's carry-over as far as the transaction tells it, which reads the engine and the
/// dictionary: `tx`'s changed triples, inserted and deleted, where none may change the schema
/// ([`changes_schema`]: a blank node, OWL's, RDF's or RDFS's vocabulary as predicate but
/// `rdf:type` with another class and `owl:sameAs`), names a reserved name or SHACL property
/// ([`reserved_named`]) or says something about the ontology's node ([`header`]), no changed
/// statement's property changes its kind between the base and `pending` ([`may_retype`]),
/// and none is a reified triple ([`changes_reified`]); `None` otherwise. Whether the route
/// stays off RL is the route's own reason's to tell ([`stays_off`]). Its probes ask `stop`,
/// the commit's.
fn probed_assertions(
    tx: &impl PendingView,
    pending: &Snapshot,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<Triple>> {
    let triples: Vec<Triple> = tx.inserted().chain(tx.deleted()).map(quad_triple).collect();
    let probe = carry::Probe::of(pending, stop);
    let probed = triples.iter().all(|&t| {
        !changes_schema(tx, t)
            && !reserved_named(tx, t)
            && !header(tx, &probe, t[0])
            && !may_retype(tx.base(), pending, &probe, TermId::from_raw(t[1]))
    }) && !changes_reified(tx, &probe);
    probed.then_some(triples)
}

/// The delta's carry-over as far as U1 tells it, which reads U1 alone: no equality classes
/// (one with them is evaluated afresh: `Upper`'s module docs), and each triple only asserts
/// something about individuals over U1's signature ([`Upper::is_assertion`], which no schema
/// change passes: its sets and its term ids' kind bits).
fn upper_keeps(upper: &Upper, triples: &[Triple]) -> bool {
    upper.classes().is_empty() && triples.iter().all(|&t| upper.is_assertion(t))
}

/// Whether a changed triple of `tx`, inserted or deleted, is the main triple a node names
/// (`owl:annotatedSource`, `owl:annotatedProperty`, `owl:annotatedTarget`): an annotated
/// axiom's reification or an annotation's annotation (*Mapping to RDF* Table 17). Deleting it
/// leaves the node annotating nothing, which the reader reports (`Diagnostic::Malformed`);
/// inserting it gives a node that annotated nothing its triple back: either way what the
/// reader left out changes. Any such node counts, whatever its type: one the reader doesn't
/// take for a reification only costs a read.
///
/// The base's nodes: an edit of a node's role statements uses OWL's vocabulary as predicate,
/// which both carry-overs refuse beside this ([`changes_schema`], [`vocabulary_predicate`]),
/// so where this answer counts, the roles are the base's. Its cost: one bounded probe of the
/// base's indexes ([`carry::Probe`]) per changed triple, and two per node it finds, at most
/// [`REIFIED_CANDIDATES`] of them; more is told as a reified triple, so the carry-over reads
/// again, as is a probe that can't tell; none of the pending changes.
fn changes_reified(tx: &impl PendingView, probe: &carry::Probe<'_>) -> bool {
    let base = tx.base();
    let id = |local: &str| {
        let iri = format!("http://www.w3.org/2002/07/owl#{local}");
        base.lookup(nrese_rdf::NamedNodeRef::new_unchecked(&iri).into())
    };
    let (Some(source), Some(property), Some(target)) = (
        id("annotatedSource"),
        id("annotatedProperty"),
        id("annotatedTarget"),
    ) else {
        return false;
    };
    // One past the bound: more than it are told by their count alone.
    let sources =
        |s: u64| probe.subjects(base, source, TermId::from_raw(s), REIFIED_CANDIDATES + 1);
    let holds = |node: TermId, role: TermId, term: u64| {
        probe.exists(base, Some(node), role, Some(TermId::from_raw(term))) != Some(false)
    };
    let mut changed = tx.inserted().chain(tx.deleted()).map(quad_triple);
    changed.any(|[s, p, o]| {
        sources(s).is_none_or(|nodes| {
            nodes.len() > REIFIED_CANDIDATES
                || (nodes.iter()).any(|&node| holds(node, property, p) && holds(node, target, o))
        })
    })
}

/// How many nodes naming one subject as their `owl:annotatedSource` [`changes_reified`] checks
/// per changed triple of it: so many annotated statements of one subject are rare, and past
/// them a commit reads the ontology, as any other it can't carry over, once. Kept: no index
/// answers the join of a node's three roles in a fixed number of seeks, and a commit past it
/// reads, which is correct.
const REIFIED_CANDIDATES: usize = 32;

impl Bounds {
    /// Whether what the reader left out at `tx`'s base, as the base's commit recorded it, is
    /// what it leaves out of the data as `tx`'s changes leave it: where their commit would
    /// take its record without reading the ontology (the commit's record: the RL route kept,
    /// or the delta executor's change, [`carried_off_route`]), and every change is on the short
    /// list whose effect on the reader the base's declarations fix ([`listed`]). `false`
    /// where the bounds describe another revision than the base's. The list axioms the
    /// closure leaves out are no part of the record.
    ///
    /// Taken as the commit takes it ([`Self::keeps_route`]): no bounds guard is held across
    /// the engine or the dictionary (`docs/architecture/contracts.md`). Under the state only
    /// the revision check, the RL route's kinds (an `Arc`, cloned), and U1's part
    /// ([`upper_keeps`], which reads U1 alone, never keeping it: a commit installs its change
    /// in place); every probe of the transaction runs without it. Its probes ask `stop`, the
    /// reading request's.
    pub(crate) fn keeps_record(&self, tx: &impl PendingView, stop: &dyn Fn() -> bool) -> bool {
        #[cfg(test)]
        seam::at(self, seam::Point::Record);
        let base = tx.base().revision();
        let route = lock(&self.state)
            .as_ref()
            .filter(|s| s.revision == base)
            .map(|s| (s.kinds.clone(), s.off.clone()));
        if route.is_none() || !listed(tx, stop) {
            return false;
        }
        let Ok(pending) = tx.pending_snapshot_within(self.kept()) else {
            return false;
        };
        match route {
            Some((Some(kinds), _)) => route_kept(&kinds, tx, &pending, stop),
            // Off the route: kept while its reason stands, the closure's lists not known here.
            Some((None, off)) => {
                let Some(triples) = carried_off_route(off.as_deref(), tx, &pending, None, stop)
                else {
                    return false;
                };
                let state = lock(&self.state);
                matches!(
                    state.as_ref().filter(|s| s.revision == base),
                    Some(State { kinds: None, upper: Ok(upper), .. })
                        if upper_keeps(upper, &triples)
                )
            }
            None => false,
        }
    }
}

/// Whether every change of `tx`, inserted or deleted, is on the short list whose effect on
/// what the reader reads the base's declarations fix, so a read inside the transaction may
/// take its base's clean record ([`Bounds::keeps_record`], beside the commit's own tests):
/// `s a C` with `C` declared `owl:Class`, `s p o` with `p` declared `owl:ObjectProperty`
/// and `o` an IRI, `s p "v"` with `p` declared `owl:DatatypeProperty`; each declared so and
/// as no other kind by the reader's own table (`nrese_owl::DECLARATION_KINDS`: `rdfs:Class`
/// is a class, `owl:NamedIndividual` an individual), its subject (and its object, an IRI)
/// named and outside RDF's, RDFS's, OWL's, XSD's and SHACL's namespaces, no reserved or SHACL
/// name ([`reserved_named`]), not the ontology's node ([`header`]) and not a reification's
/// node (no `owl:annotatedSource`). The commit's tests already refuse a reified triple
/// ([`changes_reified`]).
///
/// Why a list: the commit's tests prove "the reader reads the data as before" from guards
/// over the syntax, for any change the RL route or the delta takes, and each review of them
/// found another change that alters what the reader reports. A change on this list alters
/// nothing the reader reads but an individual's membership or value under a name whose
/// kind the base declares; any other reads its own ontology, the cost before the record
/// was taken at all, never another record. Each lookup is a counted probe asking `stop`, the
/// reading request's ([`carry::Probe`]); one that can't tell declines.
fn listed(tx: &impl PendingView, stop: &dyn Fn() -> bool) -> bool {
    use nrese_owl::EntityKind;
    let base = tx.base();
    let id = |iri: &str| base.lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into());
    let owl = |local: &str| id(&format!("http://www.w3.org/2002/07/owl#{local}"));
    let Some(rdf_type) = id(RDF_TYPE) else {
        return false;
    };
    let source = owl("annotatedSource");
    // The reader's declaring classes, by id, each with the kind it declares.
    let declaring: Vec<(TermId, EntityKind)> = (nrese_owl::DECLARATION_KINDS.iter())
        .filter_map(|&(iri, kind)| id(iri).map(|t| (t, kind)))
        .collect();
    let probe = carry::Probe::of(base, stop);
    let has =
        |s: u64, p: TermId, o: Option<TermId>| probe.exists(base, Some(TermId::from_raw(s)), p, o);
    // Whether `t` is declared `kind` by `admitting` and by no class of another kind.
    let only = |t: u64, admitting: Option<TermId>, kind: EntityKind| {
        admitting.is_some_and(|a| has(t, rdf_type, Some(a)) == Some(true))
            && (declaring.iter())
                .all(|&(d, k)| k == kind || has(t, rdf_type, Some(d)) == Some(false))
    };
    let named = |t: u64| {
        TermId::from_raw(t).kind() == nrese_engine::TermKind::Iri
            && !iri(tx, t).is_some_and(|i| vocabulary(&i) || own_namespace(&i))
    };
    let plain = |t: u64| {
        !header(tx, &probe, t) && source.is_none_or(|source| has(t, source, None) == Some(false))
    };
    let (class, object, data) = (owl("Class"), owl("ObjectProperty"), owl("DatatypeProperty"));
    let mut changed = tx.inserted().chain(tx.deleted()).map(quad_triple);
    changed.all(|triple @ [s, p, o]| {
        let iri_object = TermId::from_raw(o).kind() == nrese_engine::TermKind::Iri;
        let kind = || {
            if TermId::from_raw(p) == rdf_type {
                named(o) && only(o, class, EntityKind::Class)
            } else if iri_object {
                named(o) && only(p, object, EntityKind::ObjectProperty)
            } else {
                TermId::from_raw(o).kind().is_literal() && only(p, data, EntityKind::DataProperty)
            }
        };
        named(s) && kind() && plain(s) && (!iri_object || plain(o)) && !reserved_named(tx, triple)
    })
}

/// Whether `iri` is in XSD's or SHACL's namespace (beside [`vocabulary`]'s three).
fn own_namespace(iri: &str) -> bool {
    iri.starts_with("http://www.w3.org/2001/XMLSchema#")
        || iri.starts_with("http://www.w3.org/ns/shacl#")
}

impl std::fmt::Debug for Bounds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bounds").finish_non_exhaustive()
    }
}

/// Reason reported whenever the upper bound's derived snapshot cannot fit the queries' pool.
pub(crate) const UPPER_VIEW_REFUSED: &str =
    "the upper bound isn't available: its view doesn't fit the queries' memory";

/// Reason reported where a value the upper bound's rules compare can't be read
/// ([`super::upper::UpperVersion::values_unread`]).
pub(crate) const UNREAD_VALUE: &str = "a data value the upper bound compares can't be read (a \
     literal of a datatype outside the map, an ill-typed one, or a valid value too large to \
     represent): it may equal another value the bound keeps apart, so the bound excludes no answer";

/// Why a caller could not obtain a [`View`]'s lazily materialised upper snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpperError {
    /// The upper snapshot did not fit the bounds' kept memory budget.
    Refused,
    /// This caller's deadline expired or its stop fired before the upper snapshot was available
    /// (any in-flight build continues for other readers; no new build was started).
    Left,
    /// The in-flight upper snapshot build ended without producing a snapshot (e.g. panicked).
    Failed,
}

/// Lazy materialisation of L ∪ U1 as a derived [`Snapshot`]. Closed queries and lower-only
/// paths never build the derived snapshot; point existence checks answer directly from
/// `view.lower` plus `upper.stack` and `upper.eligible` when U1 has no equality classes.
///
/// Materialisation runs through an opaque [`BuildCell`] with no lock held across
/// `with_inferred_derived_within` or Rayon work: waiters off the pool join with their own
/// deadline and stop, Rayon workers build their own without waiting, and a memory-refused or
/// abandoned build leaves `built` unset so a later request retries once room is free.
struct LazyUpper {
    snapshot: Snapshot,
    upper: UpperVersion,
    /// Whether U1's only gaps are data values ([`View::invents_only`]), read once.
    invents_only: bool,
    /// L's taxonomy memberships beyond the RL closure, kept charged to `kept` until dropped.
    lower: ChargedVec<Triple>,
    kept: Arc<nrese_exec::Budget>,
    builds: BuildCell<(), Snapshot>,
    built: OnceLock<Arc<Snapshot>>,
    /// [`View::equates_beyond_lower`] of any name.
    equates: OnceLock<bool>,
    /// The store's bounds, for the lock tests' seam ([`seam::Point::UpperSnapshot`]).
    #[cfg(test)]
    bounds: usize,
}

impl LazyUpper {
    fn build(&self) -> Result<Arc<Snapshot>, UpperError> {
        #[cfg(test)]
        seam::at_key(self.bounds, seam::Point::UpperSnapshot);
        let classes = self.upper.classes();
        let clash = self.upper.program.names.clash;
        let encode = |[s, p, o]: Triple| {
            EncodedTriple::new(
                TermId::from_raw(s),
                TermId::from_raw(p),
                TermId::from_raw(o),
            )
        };
        let capacity = self
            .lower
            .len()
            .checked_add(self.upper.stack.len())
            .and_then(|n| n.checked_add(self.upper.eligible.len()))
            .ok_or(UpperError::Refused)?;
        let mut triples = ChargedVec::with_capacity(Arc::clone(&self.kept), capacity)
            .map_err(|_| UpperError::Refused)?;
        if classes.is_empty() {
            for &t in self.lower.iter() {
                triples.push(encode(t)).map_err(|_| UpperError::Refused)?;
            }
        } else {
            for &[s, p, o] in self.lower.iter() {
                triples
                    .push(encode([
                        classes.representative(s),
                        p,
                        classes.representative(o),
                    ]))
                    .map_err(|_| UpperError::Refused)?;
            }
        }
        for t @ [_, p, _] in self
            .upper
            .stack
            .scan([None; 3])
            .chain(self.upper.eligible.scan([None; 3]))
        {
            if held_by_lower(&self.lower, classes, t) || p == clash {
                continue;
            }
            triples.push(encode(t)).map_err(|_| UpperError::Refused)?;
        }
        // Derived from `snapshot` alone, so the view keeps its publication (dictionary 3.0b):
        // one of the method's two allowed callers (the workspace's clippy.toml).
        #[allow(clippy::disallowed_methods)]
        let upper_view = self
            .snapshot
            .with_inferred_derived_within(&triples, &self.kept)
            .map_err(|_| UpperError::Refused)?;
        drop(triples);
        // Read expanded to every identity of U1's classes (the stack keeps representatives).
        let upper_view = match classes.is_empty() {
            true => upper_view,
            false => upper_view.with_equality(Some(TermId::from_raw(self.upper.same_as()))),
        };
        Ok(Arc::new(upper_view))
    }

    fn snapshot_until(
        &self,
        deadline: Option<std::time::Instant>,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<Arc<Snapshot>, UpperError> {
        if let Some(snapshot) = self.built.get() {
            return Ok(Arc::clone(snapshot));
        }
        // A stopped caller claims no build. One past its deadline still builds one nobody is
        // building: the view it holds stood for L ∪ U1 before the snapshot was made lazy.
        let stopped = || stop.is_some_and(|stop| stop());
        if stopped() {
            return Err(UpperError::Left);
        }
        match self.builds.claim((), Kind::Opaque, || {
            self.built.get().map(|s| Some(Arc::clone(s)))
        }) {
            Claim::Build(builder) => match self.build() {
                Ok(snapshot) => {
                    let _ = self.built.set(Arc::clone(&snapshot));
                    let kept = self.built.get().map_or(snapshot, Arc::clone);
                    builder.end(End::Kept(Arc::clone(&kept)));
                    Ok(kept)
                }
                Err(err) => {
                    builder.end(End::Unkept(None));
                    Err(err)
                }
            },
            Claim::Wait(flight) => match flight.join(deadline, &stopped) {
                Joined::Told(Ended::End(End::Kept(snapshot) | End::Unkept(Some(snapshot)))) => {
                    Ok(snapshot)
                }
                Joined::Told(Ended::End(End::Unkept(None))) => Err(UpperError::Refused),
                Joined::Told(Ended::End(End::Empty | End::Later) | Ended::Abandoned) => {
                    Err(UpperError::Failed)
                }
                Joined::Busy => self.build(),
                Joined::Left => Err(UpperError::Left),
            },
        }
    }

    fn exists_until(
        &self,
        lower_view: &Snapshot,
        subject: Option<TermId>,
        predicate: TermId,
        object: Option<TermId>,
        deadline: Option<std::time::Instant>,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<bool, UpperError> {
        let pattern = QuadPattern {
            subject,
            predicate: Some(predicate),
            object,
            graph: GraphSelector::Any,
        };
        if let Some(snapshot) = self.built.get() {
            return Ok(snapshot.exists_in(ReadModel::Materialised, &pattern));
        }
        if self.upper.classes().is_empty() {
            if lower_view.exists_in(ReadModel::Materialised, &pattern) {
                return Ok(true);
            }
            if predicate.raw() == self.upper.program.names.clash {
                return Ok(false);
            }
            let key = [
                subject.map(TermId::raw),
                Some(predicate.raw()),
                object.map(TermId::raw),
            ];
            return Ok(self.upper.stack.scan(key).next().is_some()
                || self.upper.eligible.scan(key).next().is_some());
        }
        let snapshot = self.snapshot_until(deadline, stop)?;
        Ok(snapshot.exists_in(ReadModel::Materialised, &pattern))
    }
}

/// What a query reads of the bounds at a revision.
pub(crate) struct View {
    pub revision: u64,
    /// L: the inferred stack with the memberships the TBox's taxonomy adds
    /// ([`super::lower`]); the snapshot itself where it adds none.
    pub lower: Snapshot,
    /// Those memberships.
    pub lower_facts: usize,
    /// L ∪ U1 materialised lazily on first open-query use (`None`: U1 isn't available).
    upper: Option<LazyUpper>,
    /// Why U1 can't bound the answers (not built, gave up, or axioms it doesn't cover).
    pub unavailable: Option<String>,
    /// Classes U1 has memberships in beyond L, and the other predicates it has facts on
    /// beyond L (Skolem constants included): the gap's signature, by member of U1's
    /// `owl:sameAs` classes, as a query names them ([`parts`]).
    pub gap_classes: HashSet<u64>,
    pub gap_predicates: HashSet<u64>,
    /// Those of them with a fact beyond L that names no Skolem constant (a membership of
    /// a named individual; a property value between two): the others' facts beyond L
    /// all have a Skolem constant, which is never an answer.
    pub named_gap_classes: HashSet<u64>,
    pub named_gap_predicates: HashSet<u64>,
    /// U1's facts beyond L.
    pub facts: usize,
    /// U1 has no clash and checks every `⊥`: the data is consistent.
    pub proves_consistency: bool,
    /// The ontology is in OWL 2 RL: L is complete for every predicate, and the RL rules
    /// decide its consistency, per snapshot ([`rules_prove`]): never kept in the view, which
    /// a rebuild at its revision may outlive.
    pub rules: bool,
}

impl View {
    /// Whether this view holds an upper bound (even if its derived snapshot has not yet been
    /// materialised).
    pub(crate) fn has_upper(&self) -> bool {
        self.upper.is_some()
    }

    /// Whether U1's only gaps are data values, one it invents
    /// ([`nrese_dl::bounds::INVENTED_VALUE`]) or one it can't read ([`UNREAD_VALUE`]): then it
    /// bounds no answer, but a candidate of it the exact engines prove is one. Not where they
    /// could prove one from a value outside the datatype map being impossible
    /// ([`nrese_dl::bounds::Program::leaves_room`]).
    pub(crate) fn invents_only(&self) -> bool {
        self.upper.as_ref().is_some_and(|lazy| lazy.invents_only)
    }

    /// Whether a fact matching `(subject, predicate, object)` exists in L ∪ U1, answering
    /// directly without materialising the derived upper snapshot when U1 has no equality classes,
    /// and respecting the caller's deadline and stop whenever materialisation is required.
    pub(crate) fn upper_exists_until(
        &self,
        subject: Option<TermId>,
        predicate: TermId,
        object: Option<TermId>,
        deadline: Option<std::time::Instant>,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Option<Result<bool, UpperError>> {
        self.upper.as_ref().map(|upper| {
            upper.exists_until(&self.lower, subject, predicate, object, deadline, stop)
        })
    }

    /// Whether U1 equates `name` (any, for `None`: found once) with another name that L doesn't
    /// equate with it, U1's own terms aside. Its classes hold every equality of two terms it has
    /// ([`UpperVersion::classes`]), so no snapshot is built. A name's class is looked at only where
    /// some name is equated so.
    pub(crate) fn equates_beyond_lower(&self, name: Option<TermId>) -> bool {
        let Some(LazyUpper { upper, equates, .. }) = &self.upper else {
            return false;
        };
        let (classes, id) = (upper.classes(), TermId::from_raw);
        let known = self.lower.equality_classes();
        let held = |a: u64, b: u64| match &known {
            Some(known) => known.representative(id(a)) == known.representative(id(b)),
            None => {
                let (s, p, o) = (Some(id(a)), Some(id(upper.same_as())), Some(id(b)));
                let same = QuadPattern {
                    subject: s,
                    predicate: p,
                    object: o,
                    ..QuadPattern::all()
                };
                self.lower.exists_in(ReadModel::Materialised, &same)
            }
        };
        let own = |t: &u64| !upper.is_internal(*t);
        let apart = |name: u64, class: &[u64]| {
            (class.iter()).any(|&other| other != name && own(&other) && !held(name, other))
        };
        match name.map(TermId::raw) {
            Some(name) => {
                self.equates_beyond_lower(None)
                    && (classes.class_of(name)).is_some_and(|class| apart(name, class))
            }
            None => *equates.get_or_init(|| {
                let named = |class: &[u64]| class.iter().copied().find(own);
                (classes.classes()).any(|(_, c)| named(c).is_some_and(|name| apart(name, c)))
            }),
        }
    }

    /// L ∪ U1 as a derived [`Snapshot`], built on first use through an opaque [`BuildCell`]
    /// and charged to the bounds' budget, respecting the caller's deadline and stop.
    pub(crate) fn upper_snapshot_until(
        &self,
        deadline: Option<std::time::Instant>,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Option<Result<Arc<Snapshot>, UpperError>> {
        self.upper
            .as_ref()
            .map(|upper| upper.snapshot_until(deadline, stop))
    }

    #[cfg(test)]
    pub(crate) fn upper_snapshot(&self) -> Option<Result<Arc<Snapshot>, UpperError>> {
        self.upper_snapshot_until(None, None)
    }

    #[cfg(test)]
    pub(crate) fn is_upper_materialised(&self) -> bool {
        self.upper
            .as_ref()
            .is_some_and(|upper| upper.built.get().is_some())
    }

    #[cfg(test)]
    pub(crate) fn unproved_for_test(snapshot: &Snapshot) -> Self {
        Self {
            revision: snapshot.revision(),
            lower: snapshot.clone(),
            lower_facts: 0,
            upper: None,
            unavailable: None,
            gap_classes: HashSet::new(),
            gap_predicates: HashSet::new(),
            named_gap_classes: HashSet::new(),
            named_gap_predicates: HashSet::new(),
            facts: 0,
            proves_consistency: false,
            rules: false,
        }
    }
}

fn triple(q: EncodedTriple) -> Triple {
    [q.subject.raw(), q.predicate.raw(), q.object.raw()]
}

pub(crate) fn quad_triple(q: EncodedQuad) -> Triple {
    [q.subject.raw(), q.predicate.raw(), q.object.raw()]
}

/// What a commit prepared for U1, applied by [`install`] once the commit is done.
pub(crate) enum Prepared {
    /// The delta executor's change to U1.
    Delta(Box<(Change, Published)>),
    /// U1 compiled and evaluated afresh (the schema changed, or U1 described another
    /// revision), or why that gave up.
    Rebuilt(Box<Result<Upper, GaveUp>>),
    /// U1 had given up, and nothing it was compiled from changed.
    Unavailable,
    /// The ontology is (still) in OWL 2 RL: the RL rules decide it, no U1.
    Rules(Arc<Kinds>),
}

/// A commit's preparation: what to install, and what U1 after the commit says about
/// consistency.
pub(crate) struct Preparation {
    base: u64,
    // A full read with no finding replaces an earlier note; no read keeps it.
    anonymous: Option<Option<String>>,
    pub prepared: Prepared,
    /// U1 after the commit proves the data consistent (or, on the RL route, the RL
    /// rules do: [`Preparation::decided_by`]; only where they assessed the base's own
    /// revision clean, [`rules_prove`], since otherwise their gate checks the commit's own
    /// facts only).
    pub proves_consistency: bool,
    /// `upper-bound`, or `rules` on the RL route.
    pub decided_by: &'static str,
    /// An omission record from the commit's read. An unread premise has no record.
    pub left_out: Option<Option<String>>,
    /// Off the RL route, why, where U1 is rebuilt ([`State::off`]); a change or an unavailable
    /// U1 keeps its base's.
    off: Option<Arc<Off>>,
}

impl Preparation {
    pub(crate) fn record_gate_read(&mut self, ontology: &Ontology, left_out: Option<String>) {
        self.anonymous
            .get_or_insert_with(|| anonymous_report(ontology));
        self.left_out = Some(left_out);
    }

    /// The read evidence travels with the engine publication, ahead of writer maintenance.
    pub(crate) fn published(&self, store: &StoreService, base: &Snapshot) -> Published {
        let bounds = &store.dl().bounds;
        match &self.prepared {
            Prepared::Delta(change) => change.1.clone(),
            Prepared::Rebuilt(upper) => Published::new(
                bounds,
                upper
                    .as_ref()
                    .as_ref()
                    .map(|u| u.version.clone())
                    .map_err(Clone::clone),
                "rebuilt",
            ),
            Prepared::Unavailable => {
                let mut base = PublicationBasis::upper(base)
                    .expect("the unavailable bound belongs to the base publication");
                base.last = "kept";
                base
            }
            Prepared::Rules(_) => Published::new(bounds, Err(not_compiled()), "rules"),
        }
    }
}

/// Prepares U1 for the commit `tx` (after the RL reasoning applied its changes): the
/// change by the delta executor where only assertions over U1's signature changed, else
/// U1 afresh. Cost: the change's, or the closure's on a rebuild. `lists_left_out`: whether
/// the closure the commit leaves leaves out a list axiom (then never the RL route).
#[cfg(test)]
pub(crate) fn prepare(
    store: &StoreService,
    tx: &Transaction<'_>,
    stop: Stop<'_>,
    lists_left_out: bool,
) -> Preparation {
    let memory = store.memory_stop();
    prepare_with_memory(store, tx, stop, &memory, lists_left_out)
}

/// Prepares U1 for the commit `tx` sharing the commit's existing process-memory watch
/// (`memory`) instead of taking a second reading mid-commit. `stop` reports only caller
/// cancellation or retirement so a memory trip still latches `memory_hit` and refuses U1
/// without keeping it.
pub(crate) fn prepare_with_memory(
    store: &StoreService,
    tx: &Transaction<'_>,
    stop: Stop<'_>,
    memory: &crate::service::MemoryStop,
    lists_left_out: bool,
) -> Preparation {
    let base = tx.base().revision();
    let pending = tx.pending_snapshot();
    let deadline = Deadline::after(store.config().dl.timeout);
    // Whether the memory watch stopped U1: then it is refused, never kept (REAS-3, C17).
    let memory_hit = std::sync::atomic::AtomicBool::new(false);
    let hit = &memory_hit;
    let stop = move || {
        stop()
            || deadline.passed()
            || (memory.exceeded() && {
                hit.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            })
    };
    // U1 at the base, taken under the state and changed without it (U1-I): readers never
    // wait for a commit's (parallel) change.
    let compiled = PublicationBasis::upper(tx.base()).map(|u| u.compiled);
    let current = lock(&store.dl().bounds.state)
        .as_ref()
        .filter(|s| s.revision == base && compiled.is_some_and(|id| s.compiled == id))
        .map(|s| (s.kinds.clone(), s.upper.clone(), s.off.clone()));
    // The commit's asserted changes, read from the transaction each time: no copy of them.
    let asserted = || tx.inserted().chain(tx.deleted()).map(quad_triple);
    let changed = || {
        asserted()
            .chain(tx.inferred_inserted().map(triple))
            .chain(tx.inferred_deleted().map(triple))
    };
    // On the RL route, a commit that gives no term a new kind leaves what the reader reads,
    // and so the route, as they were; any other is read again below.
    if let Some((Some(kinds), ..)) = &current
        && !lists_left_out
        && route_kept(kinds, tx, &pending, &stop)
    {
        return Preparation {
            base,
            prepared: Prepared::Rules(Arc::clone(kinds)),
            proves_consistency: rules_prove(tx.base()),
            decided_by: "rules",
            anonymous: None,
            left_out: None,
            off: None,
        };
    }
    // Off the route only: on it there is no U1, and "nothing U1 is compiled from changed"
    // would keep a route the commit may change. Both arms keep the route off only through the
    // one guard list ([`carried_off_route`]).
    let reading = pending.identity().equality;
    let stable_equality = tx.base().identity().equality == reading
        && reading.is_none_or(|id| !changed().any(|[s, p, o]| p == id.raw() && s != o));
    if let Some((None, upper, off)) = current
        && let Some(triples) =
            carried_off_route(off.as_deref(), tx, &pending, Some(lists_left_out), &stop)
    {
        match upper.as_deref() {
            // The delta executor changes U1 for `tx`'s asserted changes, U1's part told by U1.
            Ok(upper) if stable_equality && upper_keeps(upper, &triples) => {
                let before = tx.base();
                let inserted: Vec<Triple> = tx
                    .inserted()
                    .map(quad_triple)
                    .chain(tx.inferred_inserted().map(triple))
                    .filter(|t| !in_view(before, *t))
                    .collect();
                let deleted: Vec<Triple> = tx
                    .deleted()
                    .map(quad_triple)
                    .chain(tx.inferred_deleted().map(triple))
                    .collect();
                #[cfg(test)]
                seam::at(&store.dl().bounds, seam::Point::Change);
                let change =
                    upper
                        .change(&pending, &inserted, &deleted, &stop)
                        .and_then(|change| {
                            if change.merges() {
                                return Ok(None);
                            }
                            let compacted = (compiled)
                                .and_then(|id| store.dl().bounds.compaction.take(base, id));
                            upper
                                .stage(
                                    change,
                                    changed(),
                                    &pending,
                                    store.dl().bounds.kept(),
                                    compacted,
                                    &stop,
                                    #[cfg(test)]
                                    &store.dl().bounds,
                                )
                                .map(Some)
                        });
                match change {
                    Ok(Some((version, change))) => {
                        let proves_consistency = version.proves_consistency(&pending);
                        let mut published = PublicationBasis::upper(before)
                            .expect("the delta advances the base publication's upper bound");
                        published.upper = Ok(version);
                        published.last = "delta";
                        return Preparation {
                            base,
                            decided_by: "upper-bound",
                            proves_consistency,
                            prepared: Prepared::Delta(Box::new((change, published))),
                            anonymous: None,
                            left_out: None,
                            off: None,
                        };
                    }
                    // The commit equates terms: U1 afresh, by representatives (below).
                    Ok(None) => {}
                    Err(gave_up) => {
                        return Preparation {
                            base,
                            prepared: Prepared::Rebuilt(Box::new(Err(
                                gave_up.by_memory(&memory_hit)
                            ))),
                            decided_by: "upper-bound",
                            proves_consistency: false,
                            anonymous: None,
                            left_out: None,
                            off,
                        };
                    }
                }
            }
            // No U1 to tell its part: the guard list alone carries it.
            Err(_) => {
                return Preparation {
                    base,
                    prepared: Prepared::Unavailable,
                    decided_by: "upper-bound",
                    proves_consistency: false,
                    anonymous: None,
                    left_out: None,
                    off: None,
                };
            }
            _ => {}
        }
    }
    source::intern_vocabulary(tx);
    #[cfg(test)]
    seam::at(&store.dl().bounds, seam::Point::Read);
    let treatments = &store.config().dl.treatments;
    let Ok(read) = source::fold_pending(tx, treatments, None, &stop) else {
        return stopped_before_upper(base, &memory_hit);
    };
    let ontology = read.ontology;
    let anonymous = Some(anonymous_report(&ontology));
    // The profile's walk and the normalisation poll the commit's stop by their work.
    let Ok(mut poll) = nrese_owl::Poll::new(&stop) else {
        return stopped_before_upper(base, &memory_hit);
    };
    let Ok(off) = off_route_within(&ontology, || lists_left_out, &mut poll) else {
        return stopped_before_upper(base, &memory_hit);
    };
    let Some(off) = off else {
        // The RL gate that ran before has decided the commit's consistency.
        let lookup = |iri: &str| tx.lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into());
        let Ok(kinds) = Kinds::of(&ontology, &lookup, &mut poll) else {
            return stopped_before_upper(base, &memory_hit);
        };
        return Preparation {
            base,
            prepared: Prepared::Rules(kinds),
            proves_consistency: rules_prove(tx.base()),
            decided_by: "rules",
            anonymous,
            left_out: None,
            off: None,
        };
    };
    let name = |t| super::consistency::named(tx, t);
    let Ok(left_out) = super::query::left_out_within(&ontology, &name, &mut poll) else {
        return stopped_before_upper(base, &memory_hit);
    };
    let Ok(normalised) =
        nrese_owl::normalise_within(&ontology, nrese_owl::Options::default(), &mut poll)
    else {
        return stopped_before_upper(base, &memory_hit);
    };
    let upper = Upper::build(
        &ontology,
        &normalised,
        &pending,
        &|t| Some(tx.intern(t)),
        &stop,
        store.dl().bounds.kept(),
    )
    .map_err(|gave_up| gave_up.by_memory(&memory_hit));
    Preparation {
        base,
        decided_by: "upper-bound",
        proves_consistency: upper.as_ref().is_ok_and(|u| u.proves_consistency(&pending)),
        prepared: Prepared::Rebuilt(Box::new(upper)),
        anonymous,
        left_out: Some(left_out),
        off: Some(Arc::new(off)),
    }
}

/// Whether a statement's subject or object is a name the reader leaves out in its place, or
/// it names a SHACL property (`nrese_owl::shacl_properties`) anywhere, which can change
/// whether the reader reads SHACL content as content or as any other statement
/// (`Ontology::shacl`). The object of `rdf:type` is a class's place
/// (`nrese_owl::diagnostics::reserved_name`); the subject, and any other object, is taken as
/// an individual's (`reserved_as_individual`, which also refuses `owl:Thing` and the five
/// other names OWL 2 gives a class or a property). Where the reader reads such a statement
/// otherwise (an annotation's subject, OWL's vocabulary) that only reads again.
fn reserved_named(tx: &impl PendingView, [s, p, o]: Triple) -> bool {
    use nrese_owl::diagnostics::{reserved_as_individual, reserved_name};
    let object: fn(&str) -> bool = if iri(tx, p).is_some_and(|p| p == RDF_TYPE) {
        reserved_name
    } else {
        reserved_as_individual
    };
    named(tx, s, Some(reserved_as_individual)) || named(tx, o, Some(object)) || named(tx, p, None)
}

/// Whether the term `t` is a SHACL property (`nrese_owl::shacl_properties`) or one `reserved`
/// leaves out.
fn named(tx: &impl PendingView, t: u64, reserved: Option<fn(&str) -> bool>) -> bool {
    match tx.decode(TermId::from_raw(t)) {
        Some(nrese_rdf::Term::NamedNode(n)) => {
            let iri = n.as_str();
            nrese_owl::is_shacl_property(iri) || reserved.is_some_and(|reserved| reserved(iri))
        }
        _ => false,
    }
}

/// Whether `property`'s kind for the reader may differ between `base` and `pending`, each the
/// whole asserted state: the mapper's own function (`nrese_owl::mapping::use_kind`) over
/// existence facts each read by a bounded index seek ([`carry::Probe::property_kind`]). Both directions
/// follow from it: a first literal, a last one, a node value added and removed in one
/// commit. A probe that answers unknown may. `rdf:type` and `owl:sameAs` type no property.
/// `probe`: the commit's, its ids looked up once in `pending`.
fn may_retype(base: &Snapshot, pending: &Snapshot, probe: &carry::Probe, property: TermId) -> bool {
    if [probe.rdf_type, probe.same_as].contains(&Some(property)) {
        return false;
    }
    probe
        .property_kind(base, property)
        .zip(probe.property_kind(pending, property))
        .is_none_or(|(before, after)| before != after)
}

/// Whether a changed statement may change the ontology's schema (and so U1's rules),
/// judged without U1's signature: a blank node, OWL's, RDF's or RDFS's vocabulary as
/// predicate (but `rdf:type` with another class, and `owl:sameAs`).
pub(crate) fn changes_schema(tx: &impl PendingView, [s, p, o]: Triple) -> bool {
    use nrese_engine::TermKind;
    let kind = |t: u64| TermId::from_raw(t).kind();
    if kind(s) == TermKind::BlankNode || kind(o) == TermKind::BlankNode {
        return true;
    }
    match iri(tx, p).as_deref() {
        Some(RDF_TYPE) => iri(tx, o).is_some_and(|o| vocabulary(&o)),
        _ => vocabulary_predicate(tx, p),
    }
}

/// Whether `p` is OWL's, RDF's or RDFS's vocabulary as a predicate, but `rdf:type` and
/// `owl:sameAs`: a statement of it is no assertion about individuals (the role statements
/// of a reification among them), whatever the reader made of its terms elsewhere.
fn vocabulary_predicate(tx: &impl PendingView, p: u64) -> bool {
    match iri(tx, p).as_deref() {
        Some(RDF_TYPE | OWL_SAME_AS) | None => false,
        Some(p) => vocabulary(p),
    }
}

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const OWL_SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";

/// Whether `iri` is in OWL's, RDF's or RDFS's namespace.
fn vocabulary(iri: &str) -> bool {
    iri.starts_with("http://www.w3.org/1999/02/22-rdf-syntax-ns#")
        || iri.starts_with("http://www.w3.org/2000/01/rdf-schema#")
        || iri.starts_with("http://www.w3.org/2002/07/owl#")
}

/// The IRI the term `t` is, where it is one.
fn iri(tx: &impl PendingView, t: u64) -> Option<String> {
    match tx.decode(TermId::from_raw(t)) {
        Some(nrese_rdf::Term::NamedNode(n)) => Some(n.into_string()),
        _ => None,
    }
}

/// A gap signature by representative as one by member: every member of each
/// representative's class, U1's own terms (never a query's) left out.
fn by_member(
    representatives: HashSet<u64>,
    classes: &nrese_reasoner::representatives::EqualityClasses,
    internal: impl Fn(u64) -> bool,
) -> HashSet<u64> {
    representatives
        .into_iter()
        .flat_map(|r| {
            let class = classes.class_of(r);
            class
                .unwrap_or(&[])
                .iter()
                .copied()
                .chain(class.is_none().then_some(r))
        })
        .filter(|&t| !internal(t))
        .collect()
}

/// Whether L (`lower`, sorted) holds `fact`, one of U1's facts over representatives, for
/// every identity it stands for: the expanded reads give it each member of `classes`'
/// classes. Only then is it certain and no gap; L holding it for the representative alone
/// leaves the other members' facts to U1. Stops at the first member L lacks; a fact L holds
/// whole costs one search per expanded fact, each of them in L.
fn held_by_lower(
    lower: &[Triple],
    classes: &nrese_reasoner::representatives::EqualityClasses,
    [s, p, o]: Triple,
) -> bool {
    let (ms, mp, mo) = (
        classes.class_of(s).unwrap_or(std::slice::from_ref(&s)),
        classes.class_of(p).unwrap_or(std::slice::from_ref(&p)),
        classes.class_of(o).unwrap_or(std::slice::from_ref(&o)),
    );
    ms.iter().all(|&s| {
        mp.iter()
            .all(|&p| mo.iter().all(|&o| lower.binary_search(&[s, p, o]).is_ok()))
    })
}

pub(super) fn in_view(view: &Snapshot, [s, p, o]: Triple) -> bool {
    #[cfg(test)]
    seam::snapshot_probe();
    view.quads_for_pattern_in(
        ReadModel::Materialised,
        &nrese_engine::QuadPattern {
            subject: Some(TermId::from_raw(s)),
            predicate: Some(TermId::from_raw(p)),
            object: Some(TermId::from_raw(o)),
            graph: nrese_engine::GraphSelector::Any,
        },
    )
    .next()
    .is_some()
}

/// Installs a commit's preparation for its new `revision`.
pub(crate) fn install(
    store: &StoreService,
    preparation: Preparation,
    compiled: u64,
    revision: u64,
) {
    let bounds = &store.dl().bounds;
    if revision == preparation.base {
        return;
    }
    let mut state = lock(&bounds.state);
    state.record_anonymous(revision, preparation.anonymous);
    match preparation.prepared {
        // Refused for memory: not kept, so a read of the revision builds it again (SYN-61);
        // the generation it would have replaced is superseded, and goes with its charge.
        Prepared::Rebuilt(upper) if upper.as_ref().as_ref().is_err_and(|g| g.refused) => {
            let superseded = state.evict_below(revision);
            drop(state);
            drop(superseded);
            bounds.compaction.publish(revision, compiled, None);
            return;
        }
        Prepared::Rebuilt(upper) => publish(
            &mut state,
            State {
                revision,
                upper: upper.map(Arc::new),
                last: "rebuilt",
                compiled,
                kinds: None,
                off: preparation.off,
            },
        ),
        Prepared::Rules(kinds) => publish(
            &mut state,
            State {
                revision,
                upper: Err(not_compiled()),
                last: "rules",
                compiled,
                kinds: Some(kinds),
                off: None,
            },
        ),
        Prepared::Delta(change) => match state.get_mut() {
            // Only to the compilation the change was computed from.
            Some(s) if s.revision == preparation.base && s.compiled == change.1.compiled => {
                if let Ok(upper) = &mut s.upper {
                    let Some(upper) = Arc::get_mut(upper) else {
                        debug_assert!(false, "U1 shared at its commit's install");
                        drop(state.clear(revision));
                        return;
                    };
                    let (change, published) = *change;
                    upper.apply(change, published.upper.expect("the staged upper bound"));
                }
                s.revision = revision;
                s.last = "delta";
                s.compiled = compiled;
            }
            // A query built U1 for the new revision (or a later one) meanwhile: it stands.
            Some(s) if s.revision >= revision => {}
            // Its base let go (or never built): the next read builds the revision afresh.
            _ => drop(state.clear(revision)),
        },
        Prepared::Unavailable => {
            if let Some(s) = state.get_mut()
                && s.revision == preparation.base
            {
                s.revision = revision;
                s.last = "kept";
            }
        }
    }
    if let Some(s) = state.as_ref().filter(|s| s.revision == revision) {
        let upper = s.upper.as_deref().ok().map(|u| &u.version);
        bounds.compaction.publish(revision, s.compiled, upper);
    }
}

/// The read view for one pinned snapshot of the store. A failed build may retry the same
/// snapshot; a concurrent publication cannot change which version is answered.
pub(crate) fn view(store: &StoreService) -> (Snapshot, Arc<View>) {
    let snapshot = store.engine().snapshot();
    loop {
        if let Some(Ok(view)) = view_until(store, &snapshot, None, None) {
            return (snapshot, view);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    /// The build ended with no view (a panic or an early return).
    Failed,
}

/// The pinned snapshot's view, or `None` if this caller stopped waiting for it. A build
/// claimed here finishes even if the caller's request expires, since others can join it.
pub(crate) fn view_until(
    store: &StoreService,
    snapshot: &Snapshot,
    deadline: Option<std::time::Instant>,
    stop: Option<&dyn Fn() -> bool>,
) -> Option<Result<Arc<View>, Missing>> {
    let bounds = &store.dl().bounds;
    let key = (
        snapshot.identity(),
        PublicationBasis::of(snapshot).map(|basis| basis.id),
    );
    let cached = || {
        lock(&bounds.view)
            .as_ref()
            .filter(|(at, _)| *at == key)
            .map(|(_, view)| Arc::clone(view))
    };
    if let Some(view) = cached() {
        return Some(Ok(view));
    }
    let stopped = || stop.is_some_and(|stop| stop());
    if deadline.is_some_and(|at| std::time::Instant::now() >= at) || stopped() {
        return None;
    }
    let built = match bounds.views.claim(key, Kind::Opaque, || cached().map(Some)) {
        Claim::Build(builder) => {
            let (view, kept) = read(store, snapshot, key);
            builder.end(match kept {
                true => End::Kept(Arc::clone(&view)),
                false => End::Unkept(Some(Arc::clone(&view))),
            });
            Ok(view)
        }
        Claim::Wait(flight) => match flight.join(deadline, &stopped) {
            Joined::Told(Ended::End(End::Kept(view) | End::Unkept(Some(view)))) => Ok(view),
            Joined::Told(
                Ended::End(End::Empty | End::Later | End::Unkept(None)) | Ended::Abandoned,
            ) => Err(Missing::Failed),
            Joined::Busy => Ok(read(store, snapshot, key).0),
            Joined::Left => return None,
        },
    };
    Some(built)
}

fn published_for_read(store: &StoreService, snapshot: &Snapshot) -> Published {
    if let Some(published) = PublicationBasis::upper(snapshot).filter(|u| !u.refused()) {
        return published;
    }
    let bounds = &store.dl().bounds;
    let revision = snapshot.revision();
    let current = || snapshot.same_version(&store.engine().snapshot());
    if current() {
        let superseded = lock(&bounds.state).evict_below(revision);
        drop(superseded);
        store.dl().query_ontology.evict_below(revision);
    }
    let (upper, kinds, anonymous, off) = afresh(store, snapshot);
    let last = if kinds.is_some() { "rules" } else { "read" };
    let published = Published::new(
        bounds,
        upper
            .as_ref()
            .map(|u| u.version.clone())
            .map_err(Clone::clone),
        last,
    );
    if !upper.as_ref().is_err_and(|g| g.refused) {
        let recorded = PublicationBasis::record_upper(snapshot, published.clone());
        if recorded.compiled != published.compiled {
            return recorded;
        }
        // Retained and superseded readers can finish without replacing the writer's root. The
        // latest publication's read replaces a root of another compilation of its revision,
        // which the next commit's change could not follow.
        let mut slot = lock(&bounds.state);
        if current() {
            slot.record_anonymous(revision, anonymous);
            let displaced = slot.displace(revision, published.compiled);
            publish(
                &mut slot,
                State {
                    revision,
                    upper: upper.map(Arc::new),
                    last,
                    compiled: published.compiled,
                    kinds,
                    off,
                },
            );
            drop(slot);
            drop(displaced);
        }
    }
    published
}

/// Build only from the evidence of the pinned publication. No writer state is consulted.
fn read(store: &StoreService, snapshot: &Snapshot, key: ReadKey) -> (Arc<View>, bool) {
    let bounds = &store.dl().bounds;
    let revision = snapshot.revision();
    let stale = {
        let mut cached = lock(&bounds.view);
        if cached
            .as_ref()
            .is_some_and(|(at, _)| at.0.revision < revision)
        {
            cached.take()
        } else {
            None
        }
    };
    drop(stale);
    let published = published_for_read(store, snapshot);
    #[cfg(test)]
    seam::at(bounds, seam::Point::Eligible);
    let kept = bounds.kept();
    let mut keep = !published.refused();
    let rules = published.last == "rules";
    let lower = match &published.upper {
        Ok(upper) => {
            let taxonomy = taxonomy(store, snapshot, &published);
            keep &= taxonomy.is_ok();
            let rdf_type = upper.program.names.rdf_type;
            of(&taxonomy)
                .and_then(|read| super::lower::memberships(snapshot, read, rdf_type, kept).ok())
        }
        _ => Some(ChargedVec::new(Arc::clone(kept))),
    };
    let Some(parts) = lower.and_then(|lower| {
        parts(
            snapshot,
            revision,
            published.upper.as_ref(),
            rules,
            lower,
            kept,
            #[cfg(test)]
            seam::key(bounds),
        )
    }) else {
        return (Arc::new(refused(snapshot, revision)), false);
    };
    #[cfg(test)]
    seam::at(bounds, seam::Point::View);
    let (view, charged) = assemble(snapshot, parts, kept);
    let view = Arc::new(view);
    if charged && keep && snapshot.same_version(&store.engine().snapshot()) {
        let mut cached = lock(&bounds.view);
        if cached
            .as_ref()
            .is_none_or(|(at, _)| at.0.revision <= revision)
        {
            *cached = Some((key, Arc::clone(&view)));
        }
    }
    (view, charged && keep)
}

/// The RL rules prove consistency only on a vouched DL version with a consistent assessment.
/// An ill-typed literal can still make the DL verdict unknown ([`holds_ill_typed`]).
pub(crate) fn rules_prove(snapshot: &Snapshot) -> bool {
    use crate::service::Certificate;
    Certificate::of(snapshot).is_some_and(|c| c.dl)
        && Certificate::assessment(snapshot, false).rules == crate::ConsistencyStatus::Consistent
}

/// Whether `snapshot`'s version holds an ill-typed literal, which OWL 2 doesn't admit; `None`
/// without a certificate, or where the search stopped (`Certificate::ill_typed`), by the
/// process's memory watch or by `stopped`: undecided.
pub(crate) fn holds_ill_typed(
    store: &StoreService,
    snapshot: &Snapshot,
    stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    let memory = store.memory_stop();
    let certificate = crate::service::Certificate::of(snapshot)?;
    let found = certificate.ill_typed(snapshot, &|| stopped() || memory.exceeded())?;
    Some(found.is_some())
}

/// The literal `tx` leaves, starting from its base's witness. The gate's stop can leave it undecided.
pub(crate) fn find_ill_typed_after(
    tx: &Transaction<'_>,
    stopped: &dyn Fn() -> bool,
    memory: &crate::service::MemoryStop,
) -> crate::service::IllTyped {
    #[cfg(test)]
    crate::service::hooks::run(&crate::service::hooks::BEFORE_ILL_TYPED_SEARCH);
    let stop = || stopped() || memory.exceeded();
    let base = crate::service::Certificate::of(tx.base())?.ill_typed(tx.base(), &stop)?;
    super::query::ill_typed_after(tx, base, &stop)
}

fn anonymous_report(ontology: &ReadView) -> Option<String> {
    ontology
        .diagnostics
        .iter()
        .find(|d| {
            matches!(d, nrese_owl::Diagnostic::AnonymousIndividual { axioms, .. } if axioms.iter().any(Option::is_some))
        })
        .map(|d| d.describe(&super::consistency::nameless))
}

type Rebuilt = (
    Result<Upper, GaveUp>,
    Option<Arc<Kinds>>,
    Option<Option<String>>,
    Option<Arc<Off>>,
);

/// U1 compiled and evaluated afresh over `snapshot`, with why the store is off the RL route
/// (or, with the kinds it was decided on, the RL route's place).
fn afresh(store: &StoreService, snapshot: &Snapshot) -> Rebuilt {
    let replica = store.dl().replica();
    // U1's names are system vocabulary: the bounds keep them for every later read, so they
    // take shared ids (dictionary lifecycle V1), never a request's private ones.
    let refused = |what| {
        (
            Err(GaveUp::refused(source::refused(what))),
            None,
            None,
            None,
        )
    };
    if !replica && source::intern_system_vocabulary(store.engine()).is_err() {
        return refused("the vocabulary");
    }
    let latest = store.engine().snapshot();
    let deadline = Deadline::after(store.config().dl.timeout);
    let memory = store.memory_stop();
    // Whether the memory watch stopped U1: then it is refused, never kept (REAS-3, C17).
    let memory_hit = std::sync::atomic::AtomicBool::new(false);
    let hit = &memory_hit;
    let stops = |deadline: &Deadline| {
        deadline.passed()
            || (memory.exceeded() && {
                hit.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            })
    };
    // What the reader left out (recorded for the route), the route, its signature and the
    // normalisation polled on the read's deadline and the memory watch, as U1's build is
    // ([`nrese_exec::POLL_UNITS`]'s rule): stopped, nothing is recorded.
    let early = || stops(&deadline);
    let Ok(read) = source::fold_snapshot(snapshot, &store.config().dl.treatments, None, &early)
    else {
        let stopped = GaveUp::new("the upper bound's preparation was stopped");
        return (Err(stopped.by_memory(&memory_hit)), None, None, None);
    };
    let ontology = read.ontology;
    let anonymous = Some(anonymous_report(&ontology));
    let prepared = (|| -> Result<_, nrese_exec::Stop> {
        let mut poll = nrese_owl::Poll::new(&early)?;
        let nameless = &super::consistency::nameless;
        let left_out = super::query::left_out_within(&ontology, nameless, &mut poll)?;
        PublicationBasis::record_left_out(snapshot, left_out);
        let lists_left_out = || store.lists_left_out(snapshot);
        let Some(off) = off_route_within(&ontology, lists_left_out, &mut poll)? else {
            let lookup =
                |iri: &str| snapshot.lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into());
            return Ok(Err(Kinds::of(&ontology, &lookup, &mut poll)?));
        };
        let options = nrese_owl::Options::default();
        let normalised = nrese_owl::normalise_within(&ontology, options, &mut poll)?;
        Ok(Ok((normalised, off)))
    })();
    let (normalised, off) = match prepared {
        Ok(Ok(ready)) => ready,
        Ok(Err(kinds)) => return (Err(not_compiled()), Some(kinds), anonymous, None),
        Err(_) => {
            let stopped = GaveUp::new("the upper bound's preparation was stopped");
            return (Err(stopped.by_memory(&memory_hit)), None, anonymous, None);
        }
    };
    #[cfg(test)]
    let deadline = if seam::at(&store.dl().bounds, seam::Point::BuildDeadline) {
        Deadline::at(std::time::Instant::now())
    } else {
        deadline
    };
    let stop = || stops(&deadline);
    let engine = store.engine();
    let resolve = |t: nrese_rdf::TermRef<'_>| source::resolve_system(replica, engine, &latest, t);
    #[cfg(test)]
    seam::at(&store.dl().bounds, seam::Point::Build);
    let kept = store.dl().bounds.kept();
    let upper = Upper::build(&ontology, &normalised, snapshot, &resolve, &stop, kept)
        .map_err(|gave_up| gave_up.by_memory(&memory_hit));
    (upper, None, anonymous, Some(Arc::new(off)))
}

/// A taxonomy for a read: kept, with its charge, or (`Err`) one never kept.
type ForRead = Result<KeptTaxonomy, Unkept>;

/// A taxonomy only the reads at hand use, never kept.
enum Unkept {
    /// One its run stopped short ([`Taxonomy::stopped`]): charged once, for its builder and
    /// every read that waited on its build.
    Shared(KeptTaxonomy),
    /// One its run stopped short whose charge the budget couldn't take, or one whose builder
    /// ended without naming an end: nothing to read, and the read's view is refused (SYN-61).
    Stopped,
    /// This read's own, uncharged, its run not stopped: its ontology couldn't be read, or the
    /// budget couldn't take its charge.
    Own(Arc<Taxonomy>),
}

/// The taxonomy a read reads, kept or not (`None`: none to read).
fn of(taxonomy: &ForRead) -> Option<&Taxonomy> {
    match taxonomy {
        Ok(kept) | Err(Unkept::Shared(kept)) => Some(kept.value()),
        Err(Unkept::Own(unkept)) => Some(unkept),
        Err(Unkept::Stopped) => None,
    }
}

/// What a build of the TBox's taxonomy hands the reads waiting on it (`Bounds::taxonomies`).
/// Every build that stopped hands them one, so they never claim a build again.
enum Built {
    /// The taxonomy with its charge: complete ([`End::Kept`]), or stopped short
    /// ([`End::Unkept`]).
    Charged(KeptTaxonomy),
    /// Stopped short, its charge refused: nothing to read.
    Stopped,
}

/// The end a builder names for `built`. Only a build that didn't stop ends with nothing for
/// its waiters (`End::Unkept(None)`): they claim it again.
fn ended(built: &ForRead) -> End<Built> {
    let charged = |charge: &KeptTaxonomy| Arc::new(Built::Charged(Arc::clone(charge)));
    match built {
        Ok(charge) => End::Kept(charged(charge)),
        Err(Unkept::Shared(charge)) => End::Unkept(Some(charged(charge))),
        Err(Unkept::Stopped) => End::Unkept(Some(Arc::new(Built::Stopped))),
        Err(Unkept::Own(_)) => End::Unkept(None),
    }
}

/// What a read that waited on a build reads of its end; `None`, only where the build didn't
/// stop and gave nothing, to claim it again. A builder that ended without naming an end is
/// taken as stopped: nothing to read.
fn waited(end: Ended<Built>) -> Option<ForRead> {
    let built = match end {
        Ended::End(End::Kept(built) | End::Unkept(Some(built))) => built,
        Ended::End(End::Empty | End::Later | End::Unkept(None)) => return None,
        Ended::Abandoned => return Some(Err(Unkept::Stopped)),
    };
    Some(match &*built {
        Built::Charged(charge) if charge.value().stopped => Err(Unkept::Shared(Arc::clone(charge))),
        Built::Charged(charge) => Ok(Arc::clone(charge)),
        Built::Stopped => Err(Unkept::Stopped),
    })
}

/// A taxonomy kept for its compilation, charged to the bounds' budget (SYN-61).
type KeptTaxonomy = Arc<nrese_exec::cell::Kept<Taxonomy>>;

/// The TBox's taxonomy for U1's compilation `compiled` (`kept`: the bounds' own), built
/// once per compilation: a read off the pool waits for the build under way, one on a
/// Rayon worker builds its own (U1-B). Kept only charged to the bounds' budget (SYN-61): one
/// whose ontology couldn't be read, or whose charge that budget can't take, serves this read
/// alone; one whose run stopped short ([`Taxonomy::stopped`]) serves, with its one charge,
/// this read and every read waiting on it, or, where that budget can't take it, none of
/// them (their views refused). Neither is kept, and no read that waited on a build that
/// stopped builds it again.
fn taxonomy(store: &StoreService, snapshot: &Snapshot, published: &Published) -> ForRead {
    if let Some(kept) = lock(&published.taxonomy).clone() {
        return Ok(kept);
    }
    let bounds = &store.dl().bounds;
    let build = || -> ForRead {
        #[cfg(test)]
        seam::at(bounds, seam::Point::Taxonomy);
        let task = store.dl_stop(None);
        let stop = || task.reached();
        // The ontology let go before the taxonomy is charged: where a later revision's read
        // replaced it in the cache, this handle is its last, and its charge goes first.
        let (taxonomy, read) = match super::query::ontology_at(store, snapshot, &stop) {
            Ok(ontology) => (super::lower::tbox_taxonomy(store, ontology.value()), true),
            Err(_) => (refused_taxonomy(store), false),
        };
        let stopped = taxonomy.stopped;
        let taxonomy = Arc::new(taxonomy);
        // One whose TBox couldn't be read, its run not stopped, is this read's alone.
        if !read && !stopped {
            return Err(Unkept::Own(taxonomy));
        }
        let bytes = nrese_dl::memory::taxonomy_bytes(&taxonomy);
        #[cfg(test)]
        seam::at(bounds, seam::Point::TaxonomyCharge);
        let budget = Arc::clone(bounds.kept());
        let charge = nrese_exec::cell::Kept::charge(Arc::clone(&taxonomy), bytes, budget);
        let charge = charge.map(Arc::new);
        #[cfg(test)]
        seam::charged(bounds, charge.as_ref().ok());
        match (charge, stopped) {
            // One its run stopped short is never kept: a read after its waiters builds again.
            (Ok(charge), true) => Err(Unkept::Shared(charge)),
            (Ok(charge), false) => Ok(charge),
            (Err(_), true) => Err(Unkept::Stopped),
            (Err(_), false) => Err(Unkept::Own(taxonomy)),
        }
    };
    loop {
        match bounds
            .taxonomies
            .claim(published.compiled, Kind::Opaque, || {
                let kept = lock(&published.taxonomy).clone();
                kept.map(|charge| Some(Arc::new(Built::Charged(charge))))
            }) {
            Claim::Build(builder) => {
                let built = build();
                if let Ok(charge) = &built {
                    lock(&published.taxonomy).get_or_insert_with(|| Arc::clone(charge));
                }
                builder.end(ended(&built));
                return built;
            }
            // The view build it runs in goes to its end: no deadline, no stop.
            Claim::Wait(flight) => match flight.join(None, &|| false) {
                Joined::Told(end) => {
                    if let Some(read) = waited(end) {
                        return read;
                    }
                }
                Joined::Busy | Joined::Left => return build(),
            },
        }
    }
}

/// The taxonomy of a read whose TBox couldn't be read: no subsumption (L adds nothing, which
/// is sound), its consistency unknown, incomplete.
fn refused_taxonomy(store: &StoreService) -> Taxonomy {
    let mut empty = super::lower::tbox_taxonomy(store, &nrese_owl::Ontology::default());
    let why = source::refused("the TBox");
    empty.classification.consistency = nrese_dl::verdict::Verdict::Unknown(why.clone());
    empty.incomplete.push(why);
    empty
}

/// What a view takes of U1 ([`parts`]), before its lower runs are built ([`assemble`]).
/// Scratch lists are charged to the bounds' budget (SYN-61) and freed once built.
struct Parts {
    /// The view, its lower snapshot still `snapshot` itself and its upper snapshot lazy.
    view: View,
    /// L's memberships from the taxonomy to merge into `view.lower` (`empty` when none).
    lower: ChargedVec<EncodedTriple>,
}

/// The view of `revision` where what it reads or keeps doesn't fit the queries' memory: U1
/// unavailable (answers sound only), not to be kept (SYN-61).
fn refused(snapshot: &Snapshot, revision: u64) -> View {
    View {
        revision,
        lower: snapshot.clone(),
        lower_facts: 0,
        upper: None,
        unavailable: Some(UPPER_VIEW_REFUSED.to_owned()),
        gap_classes: HashSet::new(),
        gap_predicates: HashSet::new(),
        named_gap_classes: HashSet::new(),
        named_gap_predicates: HashSet::new(),
        facts: 0,
        proves_consistency: false,
        rules: false,
    }
}

/// Builds `view.lower`'s derived runs when the taxonomy added memberships beyond the RL closure;
/// the upper snapshot stays lazy inside [`LazyUpper`] until an open query needs it.
fn assemble(snapshot: &Snapshot, parts: Parts, kept: &Arc<nrese_exec::Budget>) -> (View, bool) {
    let Parts { mut view, lower } = parts;
    let revision = view.revision;
    if !lower.is_empty() {
        // Derived from `snapshot` alone, so the view keeps its publication (dictionary 3.0b):
        // one of the method's two allowed callers (the workspace's clippy.toml).
        #[allow(clippy::disallowed_methods)]
        let derived = snapshot.with_inferred_derived_within(&lower, kept);
        match derived {
            Ok(lower) => view.lower = lower,
            Err(_) => return (refused(snapshot, revision), false),
        }
    }
    (view, true)
}

/// What a view of `revision` takes of U1 and of L's memberships `lower` (sorted, each once).
/// When `lower` and `upper.classes()` are empty, the gap signature is read directly from
/// `upper.gap` in O(|gap signature|) with zero stack scans; otherwise one serial pass over the
/// published stack and eligible facts computes the gap signature and expands it by member.
/// The derived upper [`Snapshot`] is never built here; [`LazyUpper`] materialises it on first
/// open-query use.
fn parts(
    snapshot: &Snapshot,
    revision: u64,
    upper: Result<&UpperVersion, &GaveUp>,
    rules: bool,
    lower: ChargedVec<Triple>,
    kept: &Arc<nrese_exec::Budget>,
    #[cfg(test)] bounds: usize,
) -> Option<Parts> {
    let empty = || ChargedVec::new(Arc::clone(kept));
    if rules {
        let view = View {
            revision,
            lower: snapshot.clone(),
            lower_facts: 0,
            upper: None,
            unavailable: None,
            gap_classes: HashSet::new(),
            gap_predicates: HashSet::new(),
            named_gap_classes: HashSet::new(),
            named_gap_predicates: HashSet::new(),
            facts: 0,
            proves_consistency: false,
            rules: true,
        };
        return Some(Parts {
            view,
            lower: empty(),
        });
    }
    let upper = match upper {
        Ok(upper) => upper,
        Err(GaveUp { why, .. }) => {
            let view = View {
                revision,
                lower: snapshot.clone(),
                lower_facts: 0,
                upper: None,
                unavailable: Some(format!("the upper bound isn't available: {why}")),
                gap_classes: HashSet::new(),
                gap_predicates: HashSet::new(),
                named_gap_classes: HashSet::new(),
                named_gap_predicates: HashSet::new(),
                facts: 0,
                proves_consistency: false,
                rules: false,
            };
            return Some(Parts {
                view,
                lower: empty(),
            });
        }
    };
    let encode = |[s, p, o]: Triple| {
        EncodedTriple::new(
            TermId::from_raw(s),
            TermId::from_raw(p),
            TermId::from_raw(o),
        )
    };
    let mut lower_triples = empty();
    for &t in lower.iter() {
        lower_triples.push(encode(t)).ok()?;
    }
    let (incomplete, invented) = (&upper.program.incomplete, nrese_dl::bounds::INVENTED_VALUE);
    let invents_only = (!incomplete.is_empty() || upper.values_unread())
        && incomplete.iter().all(|&(_, w)| w == invented)
        && upper.program.leaves_room;
    let mut view = View {
        revision,
        lower: snapshot.clone(),
        lower_facts: lower.len(),
        upper: None,
        unavailable: {
            let uncovered = (!incomplete.is_empty()).then(|| {
                // An invented data value is named beside whichever gap comes first.
                let also = match incomplete.iter().any(|&(_, why)| why == invented) {
                    true if incomplete[0].1 != invented => format!("; {invented}"),
                    _ => String::new(),
                };
                let (n, first) = (incomplete.len(), incomplete[0].1);
                format!("the upper bound doesn't cover {n} axiom(s) (first: {first}{also})")
            });
            // A compared value U1 can't read may equal another it keeps apart: then it may
            // miss an equality (a key's), and excludes no answer.
            let unread = upper.values_unread().then_some(UNREAD_VALUE);
            match (uncovered, unread) {
                (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                (a, b) => a.or_else(|| b.map(str::to_owned)),
            }
        },
        gap_classes: HashSet::new(),
        gap_predicates: HashSet::new(),
        named_gap_classes: HashSet::new(),
        named_gap_predicates: HashSet::new(),
        facts: upper.stack.len(),
        proves_consistency: upper.proves_consistency(snapshot),
        rules: false,
    };
    let classes = upper.classes();
    if lower.is_empty()
        && classes.is_empty()
        && let Some(gap) = &upper.gap
    {
        #[cfg(test)]
        seam::at_key(bounds, seam::Point::GapSummary);
        for (&class, &(total, named_count)) in gap.classes.iter() {
            if total > 0 {
                view.gap_classes.insert(class);
                if named_count > 0 {
                    view.named_gap_classes.insert(class);
                }
            }
        }
        for (&predicate, &(total, named_count)) in gap.predicates.iter() {
            if total > 0 {
                view.gap_predicates.insert(predicate);
                if named_count > 0 {
                    view.named_gap_predicates.insert(predicate);
                }
            }
        }
    } else {
        #[cfg(test)]
        seam::at_key(bounds, seam::Point::GapScan);
        let eligible = &upper.eligible;
        let rdf_type = upper.program.names.rdf_type;
        let clash = upper.program.names.clash;
        // A fact over a representative stands for its members: named where one of them is.
        let named_classes: HashSet<u64> = classes
            .classes()
            .filter(|(_, members)| members.iter().any(|&m| !upper.is_internal(m)))
            .map(|(representative, _)| representative)
            .collect();
        let named = |t: u64| !upper.is_internal(t) || named_classes.contains(&t);
        for [s, p, o] in upper.stack.scan([None; 3]).chain(eligible.scan([None; 3])) {
            // L's memberships from the taxonomy are certain: no gap.
            if held_by_lower(&lower, classes, [s, p, o]) || p == clash {
                continue;
            }
            // By representative here; by member once every fact is seen ([`by_member`]).
            if p == rdf_type {
                view.gap_classes.insert(o);
                if named(s) {
                    view.named_gap_classes.insert(o);
                }
            } else {
                view.gap_predicates.insert(p);
                if named(s) && named(o) {
                    view.named_gap_predicates.insert(p);
                }
            }
        }
        for signature in [
            &mut view.gap_classes,
            &mut view.gap_predicates,
            &mut view.named_gap_classes,
            &mut view.named_gap_predicates,
        ] {
            *signature = by_member(std::mem::take(signature), classes, |t| upper.is_internal(t));
        }
    }
    view.upper = Some(LazyUpper {
        snapshot: snapshot.clone(),
        upper: upper.clone(),
        invents_only,
        lower,
        kept: Arc::clone(kept),
        builds: BuildCell::default(),
        built: OnceLock::new(),
        equates: OnceLock::new(),
        #[cfg(test)]
        bounds,
    });
    Some(Parts {
        view,
        lower: lower_triples,
    })
}

/// The bounds at the store's latest revision, for reports and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundsReport {
    pub revision: u64,
    /// Why U1 can't bound answers (`None`: it can).
    pub unavailable: Option<String>,
    /// U1's facts beyond L.
    pub upper_facts: usize,
    /// L's memberships beyond the RL closure, from the TBox's taxonomy.
    pub lower_facts: usize,
    /// Classes and other predicates with facts in U1 beyond L.
    pub gap_classes: usize,
    pub gap_predicates: usize,
    /// How U1 got to this revision: `delta`, `rebuilt`, `read` or `kept`.
    pub last: &'static str,
    /// The literals U1 reads by value: those of predicates its rules compare.
    pub literals_by_value: usize,
    /// U1's `owl:sameAs` classes (kept by representatives) and their largest.
    pub equality_classes: usize,
    pub largest_class: usize,
}

/// The bounds at the latest revision (U1 built afresh if it doesn't describe it).
pub(crate) fn report(store: &StoreService) -> BoundsReport {
    let (snapshot, view) = self::view(store);
    let current = PublicationBasis::upper(&snapshot);
    let last = current.as_ref().map_or("read", |s| s.last);
    let upper = current.as_ref().and_then(|s| s.upper.as_ref().ok());
    let literals_by_value = upper.map_or(0, |u| u.literals_by_value);
    let (equality_classes, largest_class) = upper.map_or((0, 0), |u| {
        let sizes = u.classes().classes().map(|(_, members)| members.len());
        sizes.fold((0, 0), |(n, max), size| (n + 1, max.max(size)))
    });
    BoundsReport {
        revision: view.revision,
        unavailable: view.unavailable.clone(),
        upper_facts: view.facts,
        lower_facts: view.lower_facts,
        gap_classes: view.gap_classes.len(),
        gap_predicates: view.gap_predicates.len(),
        last,
        literals_by_value,
        equality_classes,
        largest_class,
    }
}

fn diagnostic_upper(store: &StoreService, afresh: bool) -> Option<UpperVersion> {
    if !afresh {
        let (snapshot, _) = view(store);
        return PublicationBasis::upper(&snapshot)?.upper.ok();
    }
    let snapshot = store.engine().snapshot();
    // Shared ids (dictionary lifecycle V1): a decoder taken after the build reads them.
    let replica = store.dl().replica();
    let engine = store.engine();
    if !replica {
        source::intern_system_vocabulary(engine).ok()?;
    }
    let latest = engine.snapshot();
    let kept = store.dl().bounds.kept();
    let task = store.dl_stop(None);
    let stop = || task.reached();
    let ontology = source::fold_snapshot(&snapshot, &store.config().dl.treatments, None, &stop)
        .ok()?
        .ontology;
    let mut poll = nrese_owl::Poll::new(&stop).ok()?;
    let normalised =
        nrese_owl::normalise_within(&ontology, nrese_owl::Options::default(), &mut poll).ok()?;
    Upper::build(
        &ontology,
        &normalised,
        &snapshot,
        &|t| source::resolve_system(replica, engine, &latest, t),
        &stop,
        kept,
    )
    .ok()
    .map(|upper| upper.version)
}

fn decoded_facts(decoder: &Snapshot, facts: &TripleVersion) -> Vec<[String; 3]> {
    let decode = |t: u64| {
        decoder
            .decode(TermId::from_raw(t))
            .map_or_else(|| format!("#{t}"), |term| term.to_string())
    };
    let mut out: Vec<_> = facts.scan([None; 3]).map(|t| t.map(decode)).collect();
    out.sort();
    out
}

/// U1's stack facts as sorted N-Triples terms, maintained or freshly evaluated.
pub(crate) fn upper_facts(store: &StoreService, afresh: bool) -> Option<Vec<[String; 3]>> {
    let upper = diagnostic_upper(store, afresh)?;
    Some(decoded_facts(&store.engine().snapshot(), &upper.stack))
}

#[cfg(feature = "fault-points")]
pub(crate) fn upper_partitions(
    store: &StoreService,
    afresh: bool,
) -> Option<[Vec<[String; 3]>; 2]> {
    let upper = diagnostic_upper(store, afresh)?;
    let decoder = store.engine().snapshot();
    Some([&upper.stack, &upper.eligible].map(|part| decoded_facts(&decoder, part)))
}
