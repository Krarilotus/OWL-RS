//! Read-only, point-in-time view of the dataset.

use std::ops::Range;
use std::sync::Arc;

use nrese_rdf::{Quad, QuadRef, Term, TermRef};

use super::equality::{
    Classes as EqualityClasses, Expand, Merged, Metering, OnMeter, Plain, Unmetered,
    Visibility as CopyVisibility,
};
use super::statistics::Statistics;
use super::{ReadModel, Stack, Version, VersionData, Watch, WatchedRef};
use crate::error::{EngineError, EngineResult};
use crate::index::keys::{BLOCK, Column};
use crate::index::{IndexVersion, QuadScan};
use crate::quad::{AccessPlan, EncodedQuad, GraphSelector, Permutation, QuadPattern};
use crate::term::resolve::Vocabulary;
use crate::term::{Dictionary, TermId};
use crate::visit::Account;
use nrese_exec::PartStop;

/// A pattern's heavy groups as the engine keeps them ([`Snapshot::heavy_groups_in`]): values
/// with their match counts, in id order, charged for as long as any holder keeps them.
pub type HeavyGroups = Arc<nrese_exec::ChargedVec<(TermId, u64)>>;

mod cursor;
pub use cursor::{ProbeCursor, Seek};

mod own_state;
pub(crate) use own_state::OwnSlots;
pub use own_state::{Admission, OwnState};

mod reader_search;
pub use reader_search::TextScope;
pub(crate) use reader_search::{CorpusAdmission, Documents};

mod counted;
pub use counted::CountedSnapshot;

/// A consistent view of one committed revision. Cheap to clone; holding it keeps that
/// revision's runs alive but never blocks writers or compaction.
///
/// Reads without a model argument use [`ReadModel::Materialised`] (asserted and inferred
/// statements); the `*_in` variants take the model explicitly.
///
/// Term lookups are bounded by the dictionary size at the snapshot's revision, so terms
/// interned later (even by an open transaction) are reported as unknown, which keeps term
/// identity stable for the lifetime of a query.
///
/// With equality by representatives on (a version's reading), reads of the
/// default graph with inferred statements expand the stored closure to every identity of
/// its terms (`super::equality`); [`Self::stored`] reads the statements as stored.
#[derive(Clone)]
pub struct Snapshot {
    version: Arc<Version>,
    /// What its ids mean: the engine's dictionary, bounded by `version.dictionary_len`, or a
    /// private transaction's overlay view. Every snapshot made from this one keeps it.
    vocabulary: Vocabulary,
    /// Whether its statements are a published version's, or a restriction of them: what
    /// [`Self::shared_state`] grants. Set at construction, copied by the constructors that
    /// only restrict or reinterpret (3.0's matrix), cleared by those that add
    /// unpublished statements, never set on an existing snapshot.
    published: bool,
    statistics: Arc<Statistics>,
    /// `owl:sameAs`, when reads expand equality classes.
    equality: Option<TermId>,
    /// Reads give each class's statements once, over its representative (stage C,
    /// [`Self::with_canonical_equality`]), instead of expanding them.
    canonical: bool,
    /// What canonical reads in a model with inferred statements read: the version with
    /// its named graphs over representatives (`equality::canonical_version`), where that
    /// differs from `version`. The canonical model's view, never `version` itself, which
    /// the asserted model and [`Self::stored`] read as stored ([`Self::data`]).
    canonical_data: Option<super::equality::View>,
    /// What the canonical views versions keep are charged to, beside the readers' own
    /// budgets ([`crate::Engine::set_canonical_view_budget`]).
    views: Arc<nrese_exec::Budget>,
    /// The reader's budget, where it brought one ([`Self::reading_within`]).
    reads: Option<ReadBudget>,
    /// What a restricted inferred view keeps is charged to ([`Self::with_inferred_mask`],
    /// [`Self::with_inferred_only`]), shared with the masks it came from and the snapshots
    /// made from it. Last: released after everything else the snapshot holds is freed.
    held: Held,
}

/// A reader's budget for what its reads hold while they run, and the first charge it
/// refused ([`Snapshot::reading_within`]).
#[derive(Debug)]
pub(crate) struct Reads {
    budget: Arc<nrese_exec::Budget>,
    refused: std::sync::OnceLock<nrese_exec::BudgetExceeded>,
}

impl Reads {
    /// Charges `bytes`; false, the refusal kept, where the budget has no room.
    pub(crate) fn charge(&self, bytes: usize) -> bool {
        match self.budget.charge(bytes) {
            Ok(()) => true,
            Err(refused) => {
                let _ = self.refused.set(refused);
                false
            }
        }
    }

    pub(crate) fn release(&self, bytes: usize) {
        self.budget.release(bytes);
    }
}

/// A handle on one reader's [`Reads`], shared by its snapshots and their scans. The state's
/// own allocation is charged to the reader's budget before it is made, and released once
/// the last handle has freed it.
#[derive(Debug)]
pub(crate) struct ReadBudget(Option<Arc<Reads>>);

impl ReadBudget {
    /// The bytes of the shared state: the Arc's two counts and [`Reads`].
    const BYTES: usize = 2 * size_of::<usize>() + size_of::<Reads>();

    fn new(budget: Arc<nrese_exec::Budget>) -> Result<Self, nrese_exec::BudgetExceeded> {
        budget.charge(Self::BYTES)?;
        Ok(Self(Some(Arc::new(Reads {
            budget,
            refused: std::sync::OnceLock::new(),
        }))))
    }
}

impl Clone for ReadBudget {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl std::ops::Deref for ReadBudget {
    type Target = Reads;

    fn deref(&self) -> &Reads {
        self.0.as_ref().expect("a live handle")
    }
}

impl Drop for ReadBudget {
    /// The last handle frees the state, then releases its charge.
    fn drop(&mut self) {
        if let Some(Reads { budget, .. }) = self.0.take().and_then(Arc::into_inner) {
            budget.release(Self::BYTES);
        }
    }
}

/// The canonical view of `version` under `same_as` ([`Snapshot::canonical_data`]): made on
/// `views` and kept, else on `fallback` for this reader ([`super::equality::CanonicalCache`]);
/// `None` where it is `version` itself.
fn canonical_data(
    version: &Arc<Version>,
    same_as: Option<TermId>,
    views: &Arc<nrese_exec::Budget>,
    fallback: &Arc<nrese_exec::Budget>,
) -> Result<Option<super::equality::View>, nrese_exec::BudgetExceeded> {
    match same_as {
        Some(same_as) => super::equality::CanonicalCache::view(version, same_as, views, fallback),
        None => Ok(None),
    }
}

/// An unlimited budget, where a reader brings none: one for the process.
fn unlimited() -> &'static Arc<nrese_exec::Budget> {
    static UNLIMITED: std::sync::OnceLock<Arc<nrese_exec::Budget>> = std::sync::OnceLock::new();
    UNLIMITED.get_or_init(|| Arc::new(nrese_exec::Budget::unlimited()))
}

/// Inferred statements hidden from a reader, as runs stacked over the inferred stack
/// ([`Snapshot::with_inferred_mask`]): a first run of tombstones, then one per change,
/// tombstones for statements hidden since and inserts for those shown again (visible
/// now, or gone from the stack). A change costs O(c log c) for its c statements, not a
/// new run of everything hidden. Each run, and each mask's lists, is charged before it is
/// made, to a reservation the masks and views over it share: released once the last of
/// them lets go.
#[derive(Debug, Default)]
pub struct InferredMask {
    runs: Vec<Arc<crate::index::run::Run>>,
    /// Whether it ever showed a statement the stack it was made over didn't hold, so that
    /// a view through it adds statements never published ([`Snapshot::with_inferred_mask`]).
    /// Kept by every mask changed from it: an addition stays one.
    adds: bool,
    /// The charge of its runs and its list, the earlier masks' among its parts. After
    /// `runs`: released once they are freed.
    held: Held,
}

/// The bytes an `Arc` of a `size`-byte value allocates: the value and its two counts.
fn boxed(size: usize) -> usize {
    size + 2 * std::mem::size_of::<usize>()
}

/// Whether [`Snapshot::pending_within`] takes the reference path whatever the room: only a
/// test's, on its own thread, to measure what the reference needs (`pending_bound_tests`).
mod reference {
    #[cfg(test)]
    thread_local! {
        pub(super) static ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(test)]
    pub(super) fn only() -> bool {
        ONLY.get()
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(super) fn only() -> bool {
        false
    }
}

#[cfg(test)]
mod column_stop_tests;
#[cfg(test)]
mod pending_bound_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod point_stop_tests;
#[cfg(test)]
mod point_tests;
#[cfg(test)]
mod upper_bound_tests;

/// A charge for memory masks and views keep, shared by every holder of it. The last holder
/// takes the charge out of its box (freeing the box), drops its parts (the charges of what
/// it keeps besides: the masks its runs come from, the snapshot it was made from), and
/// releases it last, so that nothing it covers is still there when it goes. It covers its
/// own box and its list of parts too.
#[derive(Debug, Clone, Default)]
pub(crate) struct Held(Option<Arc<HeldData>>);

#[derive(Debug)]
struct HeldData {
    parts: Vec<Held>,
    /// Last: released after the parts and their list are freed.
    own: nrese_exec::Reservation,
}

impl Held {
    /// `own` with `parts`. `own` holds the charge of what it covers and of this holder's
    /// box and list ([`Self::overhead`]), taken in its first charge, before anything it
    /// covers is made: nothing is charged once the payload exists, so a refusal can't
    /// release a charge while its payload is still the caller's.
    fn new(parts: Vec<Held>, own: nrese_exec::Reservation) -> Self {
        Self(Some(Arc::new(HeldData { parts, own })))
    }

    /// What a charge with a list of `parts` parts allocates for itself.
    fn overhead(parts: usize) -> usize {
        boxed(std::mem::size_of::<HeldData>()) + parts * std::mem::size_of::<Held>()
    }

    /// The parts of a charge made beside this one ([`Self::with`]): one if this is one.
    fn count(&self) -> usize {
        usize::from(self.0.is_some())
    }

    /// The parts list of a charge made beside this one: this one, if it is any, with room
    /// for `more` parts.
    fn with(&self, more: usize) -> Vec<Held> {
        let mut parts = Vec::with_capacity(self.count() + more);
        parts.extend(self.0.is_some().then(|| self.clone()));
        parts
    }

    /// The bytes charged, its parts' included (a part shared by two charges counts for
    /// each).
    fn bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |data| {
            data.own.bytes() + data.parts.iter().map(Held::bytes).sum::<usize>()
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // The last holder: its box freed by `into_inner`, then the parts, then the charge.
        if let Some(data) = self.0.take().and_then(Arc::into_inner) {
            drop(data);
        }
    }
}

impl InferredMask {
    /// A mask hiding `hidden` (inferred statements `snapshot` holds, each once), charged to
    /// `budget` first.
    pub fn hiding(
        snapshot: &Snapshot,
        hidden: &[EncodedQuad],
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<Self, nrese_exec::BudgetExceeded> {
        Self::default().changed(snapshot, hidden, &[], budget)
    }

    /// This mask, made for an earlier revision, over `snapshot`: `hide` are statements
    /// `snapshot`'s stack holds that it didn't hide, `show` statements it hid that are
    /// to be seen again or that `snapshot`'s stack no longer holds. Each once, the two
    /// disjoint. Its lists and its new run charged to `budget` before they are made; a
    /// refusal leaves nothing made.
    pub fn changed(
        &self,
        snapshot: &Snapshot,
        hide: &[EncodedQuad],
        show: &[EncodedQuad],
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<Self, nrese_exec::BudgetExceeded> {
        use std::mem::size_of;
        let mut held = nrese_exec::Reservation::new(Arc::clone(budget));
        let new_run = !(hide.is_empty() && show.is_empty());
        let runs_len = self.runs.len() + usize::from(new_run);
        held.charge(
            runs_len * size_of::<Arc<crate::index::run::Run>>()
                + usize::from(new_run) * boxed(size_of::<crate::index::run::Run>())
                + Held::overhead(self.held.count()),
        )?;
        // After `held`: dropped first, so a refusal below frees the runs before it releases.
        let mut runs = Vec::with_capacity(runs_len);
        runs.extend(self.runs.iter().cloned());
        if new_run {
            let layout = snapshot.version.inferred.layout();
            let run = crate::index::run::Run::from_delta_within(layout, show, hide, &mut held)?;
            runs.push(Arc::new(run));
        }
        // A statement shown that the stack doesn't hold, visible through the mask: the
        // view adds it (the store's support views show facts asserted out of a reader's
        // reach). One sign sum per shown statement, over the stack's runs and the mask's,
        // as the view will read it; nothing allocated.
        let stack = &snapshot.version.inferred;
        let visible = |quad: &EncodedQuad| {
            let sign: i64 = (stack.runs().iter().chain(&runs))
                .map(|run| run.sign_of(quad))
                .sum();
            sign > 0
        };
        let adds = self.adds
            || show
                .iter()
                .any(|quad| !stack.contains(quad) && visible(quad));
        Ok(Self {
            runs,
            adds,
            held: Held::new(self.held.with(0), held),
        })
    }

    /// The runs it stacks; past a few, a new mask is cheaper to read.
    pub fn runs(&self) -> usize {
        self.runs.len()
    }

    /// The bytes charged for it, its runs' included (shared with the masks it was made
    /// from, counted for each).
    pub fn charged(&self) -> usize {
        self.held.bytes()
    }
}

/// What a snapshot reads ([`Snapshot::identity`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotIdentity {
    pub revision: u64,
    /// Its version's statements.
    pub content: super::Content,
    /// `owl:sameAs`, when reads expand equality classes.
    pub equality: Option<TermId>,
    /// Whether reads give equality classes canonically.
    pub canonical: bool,
}

/// How many quads a count found ([`Snapshot::count_in`]): all of them, or, where equality
/// expansion stands for more than a `u64` holds, at least this many. Planning and existence
/// take [`Self::at_least`]; an answer that must be exact takes [`Self::exact`] and says so
/// where there is none (PR #70: a capped count was published as an exact
/// SPARQL `COUNT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Count {
    Exact(u64),
    AtLeast(u64),
}

impl Count {
    /// The count, where it is exact.
    pub fn exact(self) -> Option<u64> {
        match self {
            Count::Exact(n) => Some(n),
            Count::AtLeast(_) => None,
        }
    }

    /// A lower bound: the count where it is exact.
    pub fn at_least(self) -> u64 {
        match self {
            Count::Exact(n) | Count::AtLeast(n) => n,
        }
    }
}

/// The inferred statements a restricted snapshot keeps ([`Snapshot::with_inferred_subset`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InferredSubset {
    /// All but these.
    Without(Vec<EncodedQuad>),
    /// These alone.
    Only(Vec<EncodedQuad>),
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("revision", &self.revision())
            .field("asserted", &self.len_in(ReadModel::Asserted))
            .field("inferred", &self.len_in(ReadModel::Inferred))
            .finish()
    }
}

impl Snapshot {
    /// A snapshot of `version`, not published: no [`SharedState`]. The bulk path's checkpoint
    /// image is made so, of a version that is never installed (one made from it is). Never of
    /// an installed version: its own slots ([`OwnState`]) would be that version's.
    pub(super) fn new(
        version: Arc<Version>,
        dictionary: Arc<Dictionary>,
        statistics: Arc<Statistics>,
        equality: Option<TermId>,
        views: Arc<nrese_exec::Budget>,
    ) -> Self {
        Self {
            version,
            vocabulary: Vocabulary::Shared(dictionary),
            published: false,
            statistics,
            equality,
            canonical: false,
            canonical_data: None,
            views,
            reads: None,
            held: Held::default(),
        }
    }

    /// [`Self::new`] of a version the engine has installed or recovered: published, so it
    /// grants a [`SharedState`], read as installed (its [`VersionData::reading`]). Only the
    /// engine's own snapshot acquisition calls it.
    pub(super) fn published(
        version: Arc<Version>,
        dictionary: Arc<Dictionary>,
        statistics: Arc<Statistics>,
        views: Arc<nrese_exec::Budget>,
    ) -> Self {
        let equality = version.reading;
        Self {
            published: true,
            ..Self::new(version, dictionary, statistics, equality, views)
        }
    }

    /// Where what this snapshot derives may be kept (published-only admission): in state
    /// other operations reach for a published snapshot ([`SharedState`]), in its own
    /// version's slots for a pending, private, staged or added-to one ([`OwnState`]).
    pub fn admission(&self) -> Admission<'_> {
        match self.published {
            true => Admission::Shared(SharedState { snapshot: self }),
            false => Admission::Own(OwnState::new(self)),
        }
    }

    /// Charges shared by the prepared version and any of its derived snapshots.
    pub(super) fn keep_preparation(&mut self, reservation: nrese_exec::Reservation) {
        self.held = Held::new(Vec::new(), reservation);
    }

    pub(super) fn preparation_charge(&self) -> Held {
        self.held.clone()
    }

    pub(super) fn preparation_charge_overhead() -> usize {
        Held::overhead(0)
    }

    /// The capability to admit into state other operations reach, for a published snapshot
    /// alone ([`Self::admission`]'s `Shared`); `None` for a pending, private, staged or
    /// added-to one, which computes for its request or keeps it in its own version instead.
    /// Reading entries made from published snapshots needs none.
    pub fn shared_state(&self) -> Option<SharedState<'_>> {
        match self.admission() {
            Admission::Shared(state) => Some(state),
            Admission::Own(_) => None,
        }
    }

    /// Whether it is a view of a version, with inferred statements of its own (a reader's, a
    /// dataset's, the OWL 2 DL bounds'), or a private transaction's state: not a version itself.
    pub fn is_view(&self) -> bool {
        self.statistics.view
    }

    /// This snapshot reading the default graph expanded over the `owl:sameAs` classes of
    /// its inferred stack (each identity other than its class's representative stored as
    /// `identity sameAs representative`), as snapshots read with equality by
    /// representatives on (a version's reading): for a stack kept so beside
    /// the store's own, as the OWL 2 DL upper bound is (`nrese-store`'s `dl` module).
    /// `None` reads the statements as stored ([`Self::stored`]).
    pub fn with_equality(&self, same_as: Option<TermId>) -> Snapshot {
        Snapshot {
            equality: same_as,
            canonical: false,
            canonical_data: None,
            ..self.clone()
        }
    }

    /// This snapshot charging what its reads hold while they run to `budget` (a query's): the
    /// copies an equality expansion holds until they are in order (`Expand`). A read the
    /// budget has no room for stops, and the refusal is kept: [`Self::read_refused`] tells the
    /// reader, which must not use what it read then. Without one, reads charge nothing. The
    /// reader's shared state is charged to `budget` too: refused where it has no room for it.
    pub fn reading_within(
        &self,
        budget: Arc<nrese_exec::Budget>,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        Ok(Snapshot {
            reads: Some(ReadBudget::new(budget)?),
            ..self.clone()
        })
    }

    /// The first charge a read refused since [`Self::reading_within`]: what was read since
    /// may be incomplete.
    pub fn read_refused(&self) -> Option<nrese_exec::BudgetExceeded> {
        self.reads.as_ref()?.refused.get().copied()
    }

    /// This snapshot reading the statements as stored: no equality expansion.
    pub fn stored(&self) -> Snapshot {
        Snapshot {
            equality: None,
            canonical: false,
            canonical_data: None,
            ..self.clone()
        }
    }

    /// This snapshot reading equality classes canonically (work package W4, stage C):
    /// each statement of the default graph once, over its terms' representatives, the
    /// pattern's constants in place; no copies for the other identities. Named graphs are
    /// read over representatives too (`equality::canonical_version`), so that every id a
    /// read gives in a model with inferred statements is a representative. Answers over it
    /// name one identity per class (`equality.answers = "canonical"`), and a query engine
    /// joins over it and expands the classes after the joins ([`Self::expand_late`]).
    /// Without equality classes it reads as this snapshot.
    pub fn with_canonical_equality(&self) -> Snapshot {
        self.with_canonical_equality_within(unlimited())
            .unwrap_or_else(|_| unreachable!("an unlimited budget refuses nothing"))
    }

    /// [`Self::with_canonical_equality`], its view made on `fallback`, the reader's own
    /// budget (a query's envelope), where the view budget refuses it: then the view is this
    /// snapshot's alone, and holds its charge to `fallback` until the snapshot goes. An
    /// error where `fallback` refuses it too, before anything is made.
    pub fn with_canonical_equality_within(
        &self,
        fallback: &Arc<nrese_exec::Budget>,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        Ok(Snapshot {
            canonical: true,
            canonical_data: canonical_data(&self.version, self.equality, &self.views, fallback)?,
            ..self.clone()
        })
    }

    /// Whether a triple term this snapshot's statements hold names, at any depth, another
    /// identity of a class than its representative. In the quotient that term and its
    /// representatives' are one, which no stored id stands for: canonical answers can't
    /// answer over such a snapshot (`nrese_sparql` refuses it). Triple terms are objects
    /// only and their ids one range: a seek in the object-first index, then each distinct
    /// triple term once; made once per version.
    pub fn triple_terms_name_aliases(&self) -> bool {
        let Some(same_as) = self.equality else {
            return false;
        };
        let classes = self.version.equality.classes(&self.version, same_as);
        self.version.canonical.triple_terms(same_as, || {
            let classes = &*classes;
            {
                let (low, high) = TermId::kind_range(crate::TermKind::Triple);
                let plan = AccessPlan {
                    permutation: Permutation::Ospg,
                    low: [low.raw(), 0, 0, 0],
                    high: [high.raw(), u64::MAX, u64::MAX, u64::MAX],
                    exclude_default_graph: false,
                };
                let mut seen = std::collections::HashSet::new();
                let data = self.data(ReadModel::Materialised);
                Stack::ALL.into_iter().any(|stack| {
                    let index = data.stack(stack);
                    let objects: Box<dyn Iterator<Item = EncodedQuad>> =
                        match index.layout().supports(Permutation::Ospg) {
                            true => Box::new(index.scan_plan(&plan)),
                            false => Box::new(index.scan(&QuadPattern::all())),
                        };
                    objects
                        .map(|quad| quad.object)
                        .filter(|object| object.kind() == crate::TermKind::Triple)
                        .any(|object| self.names_alias(object, classes, &mut seen))
                })
            }
        })
    }

    /// Whether the triple term `id` names an alias in a part, at any depth (`seen`: the
    /// triple terms already found not to).
    fn names_alias(
        &self,
        id: TermId,
        classes: &EqualityClasses,
        seen: &mut std::collections::HashSet<TermId>,
    ) -> bool {
        if !seen.insert(id) {
            return false;
        }
        let parts = match self.components(id) {
            Some(parts) => parts.to_vec(),
            // Keyed by its text (the first RDF 1.2 version): its parts by lookup.
            None => match self.decode(id) {
                Some(Term::Triple(t)) => [
                    Term::from(t.subject.clone()),
                    t.predicate.clone().into(),
                    t.object.clone(),
                ]
                .iter()
                .filter_map(|part| self.lookup(part.as_ref()))
                .collect(),
                _ => Vec::new(),
            },
        };
        parts.into_iter().any(|part| {
            classes.is_alias(part.raw())
                || (part.kind() == crate::TermKind::Triple && self.names_alias(part, classes, seen))
        })
    }

    /// The canonical view of `version` this snapshot's reads take, if it reads canonically.
    fn canonical_view(&self, version: &Arc<Version>) -> Option<super::equality::View> {
        match self.canonical {
            true => canonical_data(version, self.equality, &self.views, unlimited())
                .unwrap_or_else(|_| unreachable!("an unlimited budget refuses nothing")),
            false => None,
        }
    }

    /// The version reads in `model` read: the canonical view for canonical reads in a
    /// model with inferred statements, else the snapshot's own.
    pub(crate) fn data(&self, model: ReadModel) -> &Arc<Version> {
        match &self.canonical_data {
            Some(view) if model != ReadModel::Asserted => view.version(),
            _ => &self.version,
        }
    }

    /// Whether this snapshot reads equality classes canonically.
    pub fn reads_canonically(&self) -> bool {
        self.canonical
    }

    /// The equality classes by which reads in `model` name terms canonically: `Some` when
    /// this snapshot reads canonically, the model has inferred statements and some class
    /// exists. Under it a term stands for its class, shown by
    /// [`EqualityClasses::representative`]. That is the one mapping of canonical answers
    /// (research-designs §1, "Canonical answers"): every id such a read gives, from any
    /// graph, is a representative; a constant of a pattern, in every graph (the graph's
    /// name included), is normalised by it; every other id that meets those reads (a
    /// query's constants, a
    /// computed IRI, a federated row, an id an index keyed by stored ids gives, such as
    /// the spatial or text index) must be mapped by it too. A value leaving those reads
    /// for something that names terms as stored (a remote endpoint) goes as every
    /// identity of its class ([`EqualityClasses::members_of`]). The asserted model, and
    /// the snapshot read as stored ([`Self::stored`]), read the statements as stored.
    pub fn canonical_classes(&self, model: ReadModel) -> Option<Arc<EqualityClasses>> {
        if !self.canonical {
            return None;
        }
        self.expanding(model, &QuadPattern::in_graph(TermId::DEFAULT_GRAPH))?;
        self.equality_classes()
    }

    /// `id` as reads of the default graph in `model` name it ([`Self::canonical_classes`]):
    /// its class's representative under canonical reads, else `id`. For one-off lookups; a
    /// loop takes the classes once.
    pub fn canonical_id(&self, model: ReadModel, id: TermId) -> TermId {
        self.canonical_classes(model)
            .map_or(id, |classes| classes.representative(id))
    }

    /// The classes to expand after joins over [`Self::with_canonical_equality`], if reads
    /// in `model` may be done so: equality classes exist, the model shows every copy of a
    /// statement (the materialised one), and no named graph can hold a copy that should be
    /// hidden (the asserted stack keeps no named graphs). Joins over the canonical reads,
    /// expanded, then give the joins over the expanded reads (work package W4, stage C).
    pub fn expand_late(&self, model: ReadModel) -> Option<Arc<EqualityClasses>> {
        if self.canonical || model != ReadModel::Materialised {
            return None;
        }
        if self.version.asserted.layout() == crate::index::Layout::Quads {
            return None;
        }
        self.equality_classes()
            .filter(|classes| !classes.is_empty())
    }

    /// This snapshot with only a subset of its inferred statements, for a reader who may
    /// see no more (inferences under graph access): every read, counts and sorted scans
    /// included, sees the subset alone. `subset` names inferred statements this snapshot
    /// holds, each once.
    ///
    /// O(k log k) for k named statements: the smaller side of the split is named, as
    /// tombstones over the stack ([`InferredSubset::Without`]) or as a stack of its own
    /// ([`InferredSubset::Only`]). The result has statistics and equality classes of its
    /// own, so nothing it reads is cached for, or taken from, the whole snapshot.
    pub fn with_inferred_subset(&self, subset: InferredSubset) -> Snapshot {
        let (inferred, of) = match subset {
            InferredSubset::Without(hidden) => (
                self.version.inferred.with_delta(&[], &hidden),
                ViewOf::Restriction,
            ),
            InferredSubset::Only(kept) => {
                let of = self.kept_among_inferred(&kept);
                let layout = self.version.inferred.layout();
                (crate::index::IndexVersion::from_quads(layout, kept), of)
            }
        };
        self.restricted(inferred, self.held.clone(), of)
    }

    /// What a view keeping only `kept` of its inferred statements is to this snapshot: a
    /// restriction if they are all among them, an addition otherwise. The store's support
    /// views merge facts asserted out of a reader's reach into their lists, so this is
    /// checked in every build. It costs about as much as building the view: 24.5 against
    /// 21.2 ms for 100 k of 1 M statements (sizing probe `dictlc-p30-probe-d6cf4e5a`), once
    /// per view built.
    fn kept_among_inferred(&self, kept: &[EncodedQuad]) -> ViewOf {
        match kept.iter().all(|quad| self.version.inferred.contains(quad)) {
            true => ViewOf::Restriction,
            false => ViewOf::Addition,
        }
    }

    /// [`Self::with_inferred_subset`] of [`InferredSubset::Only`] `kept` (sorted, each
    /// once), everything it makes charged to `budget` before it is made and held by the
    /// view until its last reader lets it go. O(k log k) for its k statements, on one
    /// thread. A refusal leaves nothing made. Not `vouched`, a restriction is withheld.
    pub fn with_inferred_only(
        &self,
        kept: &[EncodedQuad],
        vouched: bool,
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        let of = match self.kept_among_inferred(kept) {
            ViewOf::Restriction if !vouched => ViewOf::Withheld,
            of => of,
        };
        let layout = self.version.inferred.layout();
        let empty = crate::index::IndexVersion::empty(layout);
        let mut held = nrese_exec::Reservation::new(Arc::clone(budget));
        held.charge(
            Self::restricted_bytes()
                + empty.runs_bytes(1)
                + boxed(std::mem::size_of::<crate::index::run::Run>())
                + Held::overhead(self.held.count()),
        )?;
        let run = crate::index::run::Run::from_delta_within(layout, kept, &[], &mut held)?;
        let held = Held::new(self.held.with(0), held);
        let inferred = empty.with_run(run);
        Ok(self.restricted(inferred, held, of))
    }

    /// This snapshot with `added` statements in its inferred stack, for a reader of facts
    /// the store keeps apart from its stacks (the `owl2-dl` mode's upper bound): never
    /// published, so no other reader sees them. Like [`Self::with_inferred_subset`] it has
    /// statistics and equality classes of its own. O(k log k) for k statements, as one
    /// more run.
    pub fn with_inferred_added(&self, added: &[EncodedQuad]) -> Snapshot {
        // Other statements than this snapshot's, at its revision.
        self.restricted(
            self.version.inferred.with_delta(added, &[]),
            self.held.clone(),
            ViewOf::Addition,
        )
    }

    /// [`Self::with_inferred_added`] for `added` in the default graph, everything the view
    /// makes charged to `budget` before it is made and held by the view until its last
    /// reader lets it go: its run (each permutation's arrays), the stack's list of runs, its
    /// version, statistics and equality classes. Past the run builder's threshold the
    /// permutations are built in parallel on the caller's pool, each charging its own
    /// arrays first. A refusal leaves nothing made. O(k log k) for k statements.
    pub fn with_inferred_added_within(
        &self,
        added: &[crate::quad::EncodedTriple],
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        self.inferred_added_within(added, budget, ViewOf::Addition)
    }

    /// [`Self::with_inferred_added_within`] for statements this snapshot's own DL bounds
    /// derive from it alone: the view keeps this snapshot's publication (a published
    /// snapshot's gets a token, an unpublished one's none). F2's contract revision for the
    /// store's DL bounds (8 Nov): they are its only caller. The workspace's
    /// `clippy.toml` disallows it everywhere else, a source policy, not a capability.
    pub fn with_inferred_derived_within(
        &self,
        derived: &[crate::quad::EncodedTriple],
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        self.inferred_added_within(derived, budget, ViewOf::Derived)
    }

    fn inferred_added_within(
        &self,
        added: &[crate::quad::EncodedTriple],
        budget: &Arc<nrese_exec::Budget>,
        of: ViewOf,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        use std::mem::size_of;
        let stack = &self.version.inferred;
        let mut held = nrese_exec::Reservation::new(Arc::clone(budget));
        held.charge(
            Self::restricted_bytes()
                + stack.runs_bytes(1)
                + boxed(size_of::<crate::index::run::Run>())
                + Held::overhead(self.held.count()),
        )?;
        // The statements as quads, while the run is built from them.
        let mut scratch = nrese_exec::Reservation::new(Arc::clone(budget));
        scratch.charge(added.len() * size_of::<EncodedQuad>())?;
        let quads: Vec<EncodedQuad> = added.iter().map(|t| t.in_default_graph()).collect();
        let built = stack.with_delta_within(&quads, budget);
        drop(quads);
        drop(scratch);
        let (inferred, run) = built?;
        let held =
            nrese_exec::Reservation::adopt(Arc::clone(budget), held.transfer() + run.transfer());
        Ok(self.restricted(inferred, Held::new(self.held.with(0), held), of))
    }

    /// This snapshot with the inferred statements `mask` hides removed, as
    /// [`Self::with_inferred_subset`] does, by stacking its runs: O(r) for its r runs.
    /// `Ok(None)` if the mask was built for another layout of the stack. What the view
    /// makes is charged to `budget` first; it holds the mask's charges besides. Not
    /// `vouched`, a restriction is withheld.
    pub fn with_inferred_mask(
        &self,
        mask: &InferredMask,
        vouched: bool,
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<Option<Snapshot>, nrese_exec::BudgetExceeded> {
        let stack = &self.version.inferred;
        if mask.runs.iter().any(|run| run.layout() != stack.layout()) {
            return Ok(None);
        }
        let mut held = nrese_exec::Reservation::new(Arc::clone(budget));
        held.charge(
            Self::restricted_bytes()
                + stack.runs_bytes(mask.runs.len())
                + Held::overhead(self.held.count() + 1),
        )?;
        let mut parts = self.held.with(1);
        parts.push(mask.held.clone());
        let held = Held::new(parts, held);
        let inferred = stack.with_runs(&mask.runs);
        let of = match (mask.adds, vouched) {
            (true, _) => ViewOf::Addition,
            (false, true) => ViewOf::Restriction,
            (false, false) => ViewOf::Withheld,
        };
        Ok(Some(self.restricted(inferred, held, of)))
    }

    /// What [`Self::restricted`] allocates for a view: its version, equality cell and
    /// statistics.
    fn restricted_bytes() -> usize {
        use std::mem::size_of;
        boxed(size_of::<Version>())
            + boxed(size_of::<super::equality::EqualityCell>())
            + boxed(size_of::<Statistics>())
    }

    /// This snapshot with `inferred` as its inferred stack, holding `held`: a version of
    /// its own (new statements at its revision), with statistics and equality classes of
    /// its own. Published as its source is if `inferred` only restricts the source's
    /// inferred statements; never if it adds any ([`ViewOf`]).
    fn restricted(&self, inferred: crate::index::IndexVersion, held: Held, of: ViewOf) -> Snapshot {
        let data = VersionData {
            content: super::Content::fresh(),
            // A masked or restricted view: the same asserted stack.
            asserted_content: self.version.asserted_content,
            asserted: self.version.asserted.clone(),
            inferred,
            revision: self.version.revision,
            committed_micros: self.version.committed_micros,
            dictionary_len: self.version.dictionary_len,
            equality: Default::default(),
            reading: self.version.reading,
            canonical: Default::default(),
            own: Default::default(),
            // A restriction or a derivation: the source's, as it is published as its source
            // is. An addition: statements no one vouched for. Withheld: the source's, kept
            // for its rows only.
            certificate: match of {
                ViewOf::Restriction | ViewOf::Derived => self.version.certificate.clone(),
                ViewOf::Addition => None,
                ViewOf::Withheld => self
                    .certificate_for_rows()
                    .map(|c| Arc::new(Withheld(Arc::clone(c))) as super::Certificate),
            },
        };
        let watch = match of {
            ViewOf::Restriction | ViewOf::Derived => Watch::Keep(&self.version),
            ViewOf::Addition | ViewOf::Withheld => Watch::unwatched(),
        };
        let version = Arc::new(Version::new(watch, data));
        let canonical_data = self.canonical_view(&version);
        Snapshot {
            canonical_data,
            views: Arc::clone(&self.views),
            reads: self.reads.clone(),
            version,
            vocabulary: self.vocabulary.clone(),
            published: match of {
                ViewOf::Restriction | ViewOf::Derived => self.published,
                ViewOf::Addition | ViewOf::Withheld => false,
            },
            statistics: Arc::new(self.statistics.for_view()),
            equality: self.equality,
            canonical: self.canonical,
            held,
        }
    }

    /// The `owl:sameAs` classes reads expand, if equality by representatives is on.
    pub fn equality_classes(&self) -> Option<Arc<EqualityClasses>> {
        let same_as = self.equality?;
        Some(self.version.equality.classes(&self.version, same_as))
    }

    /// Whether both snapshots read without equality, or share their reading, answer
    /// mode and version equality cell.
    pub fn shares_equality(&self, other: &Self) -> bool {
        self.equality == other.equality
            && (self.equality.is_none()
                || self.canonical == other.canonical
                    && Arc::ptr_eq(&self.version.equality, &other.version.equality))
    }

    /// [`Self::equality_classes`], counting a cold build on the reader's visitor.
    pub fn equality_classes_visiting(
        &self,
        visit: crate::Visitor<'_>,
    ) -> Result<Option<Arc<EqualityClasses>>, crate::Stopped> {
        let Some(same_as) = self.equality else {
            return Ok(None);
        };
        self.version
            .equality
            .classes_with(&self.version, same_as, visit)
            .map(Some)
            .ok_or(crate::Stopped)
    }

    /// `pattern` as a read in `model` takes it: under canonical reads, in a model with
    /// inferred statements, its constants (the graph's name included) by their
    /// representatives, in every graph, as those reads give representatives from every
    /// graph ([`Self::with_canonical_equality`]); else as given.
    pub(crate) fn read_pattern<'p>(
        &self,
        model: ReadModel,
        pattern: &'p QuadPattern,
    ) -> std::borrow::Cow<'p, QuadPattern> {
        use std::borrow::Cow;
        if !self.canonical || model == ReadModel::Asserted {
            return Cow::Borrowed(pattern);
        }
        match self.equality {
            Some(same_as) => Cow::Owned(
                self.version
                    .equality
                    .canonical(&self.version, same_as)
                    .normalised_everywhere(pattern),
            ),
            None => Cow::Borrowed(pattern),
        }
    }

    /// [`Self::expanding`], a build of the classes counted on `meter`: `Err` where it stopped
    /// (REAS-3, sweep SW012). A canonical snapshot's alias view is made as `expanding` makes
    /// it, unmetered: a counted bound of a canonical read never comes here
    /// (`canonical_bound`), and a counted count of one reads through that view.
    fn expanding_with<M: super::equality::Metering>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        meter: M,
    ) -> Result<Option<Arc<EqualityClasses>>, crate::visit::Stopped> {
        let default_graph = match pattern.graph {
            GraphSelector::Any => true,
            GraphSelector::AnyNamed => false,
            GraphSelector::Exact(graph) => graph.is_default_graph(),
        };
        if model == ReadModel::Asserted || !default_graph {
            return Ok(None);
        }
        let Some(same_as) = self.equality else {
            return Ok(None);
        };
        let classes = match self.canonical {
            true => self.version.equality.canonical(&self.version, same_as),
            false => self
                .version
                .equality
                .classes_with(&self.version, same_as, meter)
                .ok_or(crate::visit::Stopped)?,
        };
        Ok((!classes.is_empty()).then_some(classes))
    }

    /// Whether a read of `pattern` in `model` expands equality classes ([`Self::expanding`]
    /// of its read pattern): then a range scan reads nothing of it, and the characteristic
    /// sets build none (`Statistics::set_size`).
    pub(crate) fn reads_expanded(&self, model: ReadModel, pattern: &QuadPattern) -> bool {
        let pattern = self.read_pattern(model, pattern);
        self.expanding(model, &pattern).is_some()
    }

    /// The classes a read of `pattern` in `model` expands: equality is on, some class
    /// exists, the model has inferred statements and the pattern can match the default
    /// graph.
    fn expanding(&self, model: ReadModel, pattern: &QuadPattern) -> Option<Arc<EqualityClasses>> {
        let default_graph = match pattern.graph {
            GraphSelector::Any => true,
            GraphSelector::AnyNamed => false,
            GraphSelector::Exact(graph) => graph.is_default_graph(),
        };
        if model == ReadModel::Asserted || !default_graph {
            return None;
        }
        let same_as = self.equality?;
        let classes = match self.canonical {
            // The classes without their members: aliases still normalise constants and
            // mark the statements a representative's copy stands for; nothing expands.
            true => self.version.equality.canonical(&self.version, same_as),
            false => self.version.equality.classes(&self.version, same_as),
        };
        (!classes.is_empty()).then_some(classes)
    }

    /// The expanded matches of `pattern` in `model`, sorted by `permutation` (module docs
    /// of [`super::equality`]). `None` if `permutation` can't answer the pattern or a stack
    /// doesn't keep it.
    fn expanded_sorted<'a>(
        &'a self,
        classes: Arc<EqualityClasses>,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
    ) -> Option<impl Iterator<Item = EncodedQuad> + use<'a>> {
        let data = self.data(model);
        let normalised = classes.normalised(pattern);
        let plan = AccessPlan::in_permutation(&normalised, permutation)?;
        let supported = Stack::ALL
            .into_iter()
            .all(|stack| data.stack(stack).layout().supports(permutation));
        if !supported {
            return None;
        }
        // Named graphs are read as stored, with the pattern's own constants: from this
        // scan when the representatives are those constants, else from one of their own.
        // A canonical snapshot's named graphs are over representatives: from this scan.
        let named = model == ReadModel::Materialised && pattern.graph == GraphSelector::Any;
        let renamed = normalised != *pattern && !self.canonical;
        let named_plan = match named && renamed {
            true => Some(AccessPlan::in_permutation(pattern, permutation)?),
            false => None,
        };
        let stored = Merged::new(
            Plain(data.asserted.scan_plan(&plan)),
            Plain(data.inferred.scan_plan(&plan)),
            permutation,
        );
        let expanded = Expand::new(
            stored,
            classes,
            *pattern,
            permutation,
            named && !renamed,
            model,
            data,
        )
        .charging(self.reads.clone());
        let named = named_plan
            .into_iter()
            .flat_map(move |plan| data.asserted.scan_plan(&plan))
            .filter(|quad| !quad.graph.is_default_graph());
        Some(Merged::new(Plain(expanded), Plain(named), permutation))
    }

    /// The expanded matches of `pattern` in `model`, in the order of its access plan,
    /// merged as they are read: nothing is collected. Every layout keeps the permutation a
    /// pattern's access plan reads (`Layout::supports`, tested over every pattern shape).
    /// Out of line: only reads under equality build one ([`Self::quads_for_pattern_in`]).
    #[inline(never)]
    fn expanded<'a>(
        &'a self,
        classes: Arc<EqualityClasses>,
        model: ReadModel,
        pattern: &QuadPattern,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        let permutation = AccessPlan::for_pattern(&classes.normalised(pattern)).permutation;
        self.expanded_sorted(classes, model, pattern, permutation)
            .expect("every layout keeps the permutation of a pattern's access plan")
    }

    /// The number of quads matching `pattern` in `model`, expanded, counted up to `limit`:
    /// the stored matches over representatives weighted by how many quads each stands for,
    /// without making the copies. With `limit` 1, whether a read finds one (PR #70).
    /// [`Count::AtLeast`] where it stopped at `limit`, or where the copies pass what a `u64`
    /// holds (its maximum then; PR #70). A counted count ([`Metering`]) counts
    /// each stored position its scans pass, deleted ones included,
    /// each copy it expands and each visibility probe; `None` once its meter has
    /// stopped, nothing more read ([`Self::count_in_visiting`]). [`Self::count_in`]'s is
    /// unmetered: the plain scans and probes (REAS-3).
    fn expanded_count<M: Metering>(
        &self,
        classes: &EqualityClasses,
        model: ReadModel,
        pattern: &QuadPattern,
        limit: u64,
        meter: M,
    ) -> Option<Count> {
        let data = self.data(model);
        let normalised = classes.normalised(pattern);
        let visibility = CopyVisibility::new(data, model);
        let mut count: u64 = 0;
        // One account for the count's scans, copies and visibility probes, so at most
        // `POLL_UNITS` units of them follow any yes (with an account each, a scan's
        // ledger, the copies' credit and each probe's own allowed one each).
        let mut account = OnMeter::new(meter);
        for stack in Stack::ALL {
            let mut scan = data
                .stack(stack)
                .scan_plan_with(&AccessPlan::for_pattern(&normalised), &mut account)
                .ok()?;
            loop {
                if count >= limit {
                    return Some(Count::AtLeast(count));
                }
                let Some(quad) = scan.step_with(&mut account).ok()? else {
                    break;
                };
                if !quad.graph.is_default_graph() {
                    count += u64::from(
                        model == ReadModel::Materialised
                            && (normalised == *pattern || self.canonical),
                    );
                    continue;
                }
                if !classes.is_canonical(&quad) {
                    continue;
                }
                let touching = classes.touches(&quad);
                let copies = match visibility.shows_all(touching) {
                    true => classes.multiplicity(&quad, pattern),
                    false => {
                        let (mut copies, wanted) = (0, limit - count);
                        let mut stopped = false;
                        classes.expand(&quad, pattern, &mut |copy| {
                            // Its probe, counting its own work, then the copy, a unit counted
                            // before it is counted in.
                            let shown = visibility
                                .shows_with(&copy, touching, &mut account)
                                .and_then(|shown| {
                                    account
                                        .take(1)
                                        .then_some(shown)
                                        .ok_or(crate::visit::Stopped)
                                });
                            let Ok(shown) = shown else {
                                stopped = true;
                                return std::ops::ControlFlow::Break(());
                            };
                            copies += u64::from(shown);
                            match copies >= wanted {
                                true => std::ops::ControlFlow::Break(()),
                                false => std::ops::ControlFlow::Continue(()),
                            }
                        });
                        if stopped {
                            return None;
                        }
                        Some(copies)
                    }
                };
                match copies.and_then(|copies| count.checked_add(copies)) {
                    Some(sum) => count = sum,
                    None => return Some(Count::AtLeast(u64::MAX)),
                }
            }
        }
        if count < limit
            && model == ReadModel::Materialised
            && pattern.graph == GraphSelector::Any
            && normalised != *pattern
            && !self.canonical
        {
            let mut scan = data
                .asserted
                .scan_plan_with(&AccessPlan::for_pattern(pattern), &mut account)
                .ok()?;
            while count < limit {
                let Some(quad) = scan.step_with(&mut account).ok()? else {
                    break;
                };
                count += u64::from(!quad.graph.is_default_graph());
            }
        }
        Some(match count >= limit {
            true => Count::AtLeast(count),
            false => Count::Exact(count),
        })
    }

    /// An estimate of [`count_in`](Self::count_in) for planning, O(r log n): with
    /// equality classes, the stored matches without weighing the classes. Zero only if
    /// nothing matches.
    pub fn estimate_in(&self, model: ReadModel, pattern: &QuadPattern) -> u64 {
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        let Some(classes) = self.expanding(model, pattern) else {
            return self.count_in(model, pattern).at_least();
        };
        let stored = Snapshot {
            version: Arc::clone(self.data(model)),
            ..self.stored()
        };
        let normalised = classes.normalised(pattern);
        let mut estimate = stored
            .count_in(ReadModel::Materialised, &normalised)
            .at_least();
        // Named graphs are read with the pattern's own constants (a canonical snapshot's,
        // over representatives, with the normalised ones).
        if normalised != *pattern && pattern.graph == GraphSelector::Any && !self.canonical {
            estimate += stored.count_in(ReadModel::Asserted, pattern).at_least();
        }
        estimate
    }

    /// An upper bound on [`count_in`](Self::count_in) for planning, unmetered: zero only
    /// where nothing matches, never an exact count (`CountedSnapshot::upper_bound`).
    pub fn upper_bound_in(&self, model: ReadModel, pattern: &QuadPattern) -> u64 {
        self.upper_bound_with(model, pattern, u64::MAX, Unmetered)
            .expect("never stopped")
    }

    /// An upper bound on the quads matching `pattern` in `model`, for a planner: what an
    /// estimate must be (zero only where nothing matches), never an exact count, so it makes
    /// no copy and asks no copy whether it is shown, which can only count more. Under
    /// expansion, the stored matches of the read's pattern over representatives, each
    /// weighed by the copies it stands for (its free positions' class sizes; a bound one
    /// stands for itself), from every stack as the exact count reads them; and where named
    /// graphs are read with the pattern's own constants, their range. Past [`BOUND_WORK`]
    /// units of the stored scan's work (its searches and every position it passes, deleted
    /// ones too), the stored matches are bounded by their runs' range lengths instead, each
    /// weighed by the largest class to the power of the free positions: O(r log n) more.
    /// Saturating at `u64::MAX`. At or past `limit` it may answer with what it has: at least
    /// `limit`, never more than the whole bound. Without expansion, the held count. Every
    /// search and position counted on `meter`; `None` once it has stopped.
    pub(crate) fn upper_bound_with<M: Metering>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        limit: u64,
        meter: M,
    ) -> Option<u64> {
        if meter.stopped() {
            return None;
        }
        if self.canonical && model != ReadModel::Asserted && self.equality.is_some() {
            return self.canonical_bound(model, meter);
        }
        let read = self.read_pattern(model, pattern);
        let read = &*read;
        let Some(classes) = self.expanding_with(model, read, meter).ok()? else {
            return self
                .count_with(model, read, u64::MAX, meter)
                .map(|count| count.at_least());
        };
        let data = self.data(model);
        let normalised = classes.normalised(read);
        let plan = AccessPlan::for_pattern(&normalised);
        // Named graphs in the stored scan, as the exact count reads them.
        let named_here =
            model == ReadModel::Materialised && (normalised == *read || self.canonical);
        let mut account = OnMeter::new(meter);
        let mut bound: u64 = 0;
        let mut capped = false;
        {
            let mut work = Capped {
                account: &mut account,
                left: BOUND_WORK,
                over: false,
            };
            'stacks: for stack in Stack::ALL {
                let mut scan = match data.stack(stack).scan_plan_with(&plan, &mut work) {
                    Ok(scan) => scan,
                    Err(_) if work.over => {
                        capped = true;
                        break 'stacks;
                    }
                    Err(_) => return None,
                };
                loop {
                    if bound >= limit {
                        return Some(bound);
                    }
                    let quad = match scan.step_with(&mut work) {
                        Ok(Some(quad)) => quad,
                        Ok(None) => break,
                        Err(_) if work.over => {
                            capped = true;
                            break 'stacks;
                        }
                        Err(_) => return None,
                    };
                    let copies = match quad.graph.is_default_graph() {
                        false => u64::from(named_here),
                        true if classes.is_canonical(&quad) => {
                            classes.multiplicity(&quad, read).unwrap_or(u64::MAX)
                        }
                        // Its copy over representatives stands for it.
                        true => 0,
                    };
                    bound = bound.saturating_add(copies);
                }
            }
        }
        if capped {
            let free = [read.subject, read.predicate, read.object]
                .into_iter()
                .filter(Option::is_none)
                .count();
            let weight = classes.largest().saturating_pow(free as u32);
            let mut stored: u64 = 0;
            for stack in Stack::ALL {
                let len = data.stack(stack).range_len_with(&plan, &mut account).ok()?;
                stored = stored.saturating_add(len);
            }
            bound = stored.saturating_mul(weight);
        }
        if bound < limit
            && model == ReadModel::Materialised
            && read.graph == GraphSelector::Any
            && normalised != *read
            && !self.canonical
        {
            let plan = AccessPlan::for_pattern(read);
            let named = data.asserted.range_len_with(&plan, &mut account).ok()?;
            bound = bound.saturating_add(named);
        }
        Some(bound)
    }

    /// [`Self::upper_bound_with`] for a canonical read in a model with inferred statements:
    /// every stored statement its view holds, whatever the pattern. The pattern isn't read
    /// through the alias view: normalising its constants needs that view, a copy of every
    /// alias made on a cache miss (a derived snapshot's cell starts cold). Nothing expands in
    /// a canonical read, so each stored statement is read at most once and their range bounds
    /// any pattern's count. The range of the pattern's own constants would not: an alias's
    /// statements are its representative's, under another id. Looser, still a bound (zero
    /// only where nothing is stored); no in-tree caller bounds a canonical read.
    fn canonical_bound<M: Metering>(&self, model: ReadModel, meter: M) -> Option<u64> {
        let data = self.data(model);
        let plan = AccessPlan::for_pattern(&QuadPattern::all());
        let mut account = OnMeter::new(meter);
        let mut bound: u64 = 0;
        for stack in Stack::ALL {
            let len = data.stack(stack).range_len_with(&plan, &mut account).ok()?;
            bound = bound.saturating_add(len);
        }
        Some(bound)
    }

    /// Whether `other` shows the same version of the same engine (a cache key).
    pub fn same_version(&self, other: &Snapshot) -> bool {
        Arc::ptr_eq(&self.version, &other.version)
    }

    /// A snapshot of `version` over this one's vocabulary and statistics: a transaction's
    /// pending state, never published, whatever this one is.
    /// A pending version over this snapshot's (DUR-6): its asserted stack with the `asserted`
    /// inserts and deletes and its inferred stack with the `inferred` ones, each as one more
    /// run (the asserted base read in the quad layout where they need it, its runs' forms
    /// shared and counted in `forms`, the store's index memory, not charged here), in the
    /// version `make` builds of the two. What it makes is charged to `budget` before it is
    /// made and held by the result until its last holder lets it go: its version, its runs,
    /// their lists, the charge's own box and parts. A refusal leaves nothing made.
    ///
    /// One reservation (DUR-6 slice 2): charged once, before anything is made, with the
    /// fixed part and each delta's bound ([`crate::index::IndexVersion::change_bound`]: the
    /// build engine-v2's uncharged path runs, its working memory included), where every delta
    /// is below the parallel threshold; a pair with a delta at or above it is built with exact
    /// charges throughout. Once built, the bound's rest is released at once, and the
    /// reservation is the snapshot's.
    ///
    /// The bounds only where the budget's room, read once before anything is charged, covers
    /// them with the fixed part (CR #237's rule, `IndexVersion::group_counts`); otherwise the
    /// fixed part alone, and every delta charged exactly as it is built, the reference. So,
    /// against a budget no one else draws from meanwhile, a build is refused only where the
    /// reference would be, and no refusal is recorded ([`nrese_exec::Budget::refused`]) where
    /// it answers (F1 of the dictionary's charged-build review: a bound charged up front
    /// refused builds exact charging answers). A concurrent draw between the read and the
    /// charge refuses the bounds: the reference then, that refusal recorded.
    pub(super) fn pending_within(
        &self,
        asserted: [&[EncodedQuad]; 2],
        inferred: [&[EncodedQuad]; 2],
        forms: &crate::index::Forms,
        budget: &Arc<nrese_exec::Budget>,
        make: impl FnOnce(crate::index::IndexVersion, crate::index::IndexVersion) -> Version,
    ) -> Result<Snapshot, nrese_exec::BudgetExceeded> {
        use std::mem::size_of;
        let version = &self.version;
        let fixed = boxed(size_of::<Version>())
            + version.asserted.runs_bytes(1)
            + version.inferred.runs_bytes(1)
            + 2 * boxed(size_of::<crate::index::run::Run>())
            + Held::overhead(self.held.count());
        let bounds = [
            version.asserted.change_bound(asserted[0], asserted[1]),
            version.inferred.change_bound(inferred[0], inferred[1]),
        ];
        let mut held = nrese_exec::Reservation::new(Arc::clone(budget));
        // Bounded only where every delta has a bound: one at or above the parallel threshold
        // charges exactly as it builds, beside the other's bound, a peak the room read doesn't
        // cover. Such a pair is built exactly throughout.
        let (bounded, bounds) = match bounds {
            [Some(a), Some(i)]
                if a + i > 0
                    && !reference::only()
                    && budget.remaining() >= fixed + a + i
                    && held.charge(fixed + a + i).is_ok() =>
            {
                (true, [a, i])
            }
            _ => {
                held.charge(fixed)?;
                (false, [0, 0])
            }
        };
        let (asserted, asserted_kept) = version.asserted.with_change_within(
            asserted[0],
            asserted[1],
            forms,
            budget,
            &mut held,
            bounded,
        )?;
        let (inferred, inferred_kept) = match version.inferred.with_change_within(
            inferred[0],
            inferred[1],
            forms,
            budget,
            &mut held,
            bounded,
        ) {
            Ok(built) => built,
            Err(refused) => {
                // The asserted stack made is freed before its charge goes.
                drop(asserted);
                drop(held);
                return Err(refused);
            }
        };
        // What the builds held beside what their runs keep: their working memory, freed now.
        // Sound because a run never keeps more than its bound: `Run::delta_bound` is derived as
        // an upper bound of what `Run::from_delta` allocates (`with_change_within` asserts it in
        // debug builds only). The subtraction saturates, but that doesn't make an underestimated
        // bound safe: the part kept beyond it would go uncharged.
        held.release(
            bounds[0].saturating_sub(asserted_kept) + bounds[1].saturating_sub(inferred_kept),
        );
        let held = Held::new(self.held.with(0), held);
        let mut snapshot = self.with_version(make(asserted, inferred));
        snapshot.held = held;
        Ok(snapshot)
    }

    pub(super) fn with_version(&self, version: Version) -> Snapshot {
        let version = Arc::new(version);
        let canonical_data = self.canonical_view(&version);
        Snapshot {
            canonical_data,
            views: Arc::clone(&self.views),
            reads: self.reads.clone(),
            version,
            vocabulary: self.vocabulary.clone(),
            published: false,
            statistics: Arc::clone(&self.statistics),
            equality: self.equality,
            canonical: self.canonical,
            held: self.held.clone(),
        }
    }

    /// This snapshot with `view` as its vocabulary: a private transaction's pending state
    /// ([`super::PrivateTransaction`]). Every snapshot made from it keeps the view. Its
    /// statistics are its own, as a restricted view's are: nothing built from its statements,
    /// whose own ids mean nothing to the engine, is kept for published snapshots.
    pub(super) fn private(mut self, view: crate::term::overlay::OverlayView) -> Snapshot {
        self.vocabulary = Vocabulary::Private(view);
        self.published = false;
        self.statistics = Arc::new(self.statistics.for_view());
        self
    }

    pub(crate) fn version(&self) -> &Version {
        &self.version
    }

    /// The published dictionary, for readers of published state (the checkpoint, the
    /// statistics' saved sets): `None` for a private snapshot, whose ids past its start mean
    /// terms the dictionary doesn't have. Those readers refuse or skip it.
    pub(crate) fn shared_dictionary(&self) -> Option<&Arc<Dictionary>> {
        self.vocabulary.dictionary()
    }

    /// How deep the triple term `id` nests, counted by reading at most `limit + 1` keys
    /// ([`Dictionary::triple_depth_within`]); 0 for a term that isn't a triple term. A private
    /// snapshot walks its own entries' keys the same way.
    pub fn triple_depth_within(&self, id: TermId, limit: usize) -> EngineResult<usize> {
        match &self.vocabulary {
            Vocabulary::Private(view) => view.triple_depth_within(id, limit),
            Vocabulary::Shared(dictionary) if id.payload() < self.version.dictionary_len => {
                dictionary.triple_depth_within(id, limit)
            }
            _ if id.kind() != crate::TermKind::Triple => Ok(0),
            _ => Err(EngineError::UnknownTerm(id.raw())),
        }
    }

    /// The dictionary under this snapshot's vocabulary, private or not, for what reads its
    /// shared state only (planning, sizes, search's indexes). Never a decoder of this
    /// snapshot's ids: a private snapshot's own ids aren't in it.
    fn underlying(&self) -> &Dictionary {
        self.vocabulary.underlying()
    }

    /// Whether dictionary IDs denote the same terms in both snapshots. This is distinct
    /// from content identity: derived views can share a dictionary while reading different
    /// statements. It says nothing about query-local computed IDs. Two private snapshots
    /// share one only if they are views of the same transaction's vocabulary; a private one
    /// never shares one with a published one.
    pub fn shares_dictionary_with(&self, other: &Self) -> bool {
        self.vocabulary.same_as(&other.vocabulary)
    }

    /// Whether this snapshot's ids include a private transaction's own terms.
    pub fn is_private(&self) -> bool {
        self.vocabulary.is_private()
    }

    /// The shared bound: a published or shared snapshot's
    /// dictionary end, a private one's overlay start. Every id below it means the same term
    /// in every snapshot of this engine whose bound is it or more.
    pub fn shared_bound(&self) -> u64 {
        self.vocabulary.shared_bound(self.version.dictionary_len)
    }

    /// Dictionary entries visible to this snapshot.
    pub(crate) fn dictionary_len(&self) -> u64 {
        self.version.dictionary_len
    }

    pub fn revision(&self) -> u64 {
        self.version.revision
    }

    /// The observation cell for the asserted graph watched by this published snapshot.
    pub fn watched(&self) -> Option<WatchedRef<'_>> {
        self.version.watched()
    }

    /// What was vouched for its version ([`super::Certificate`]). A pending or private
    /// snapshot carries its base's: it is unpublished ([`Self::shared_state`]).
    pub fn certificate(&self) -> Option<&super::Certificate> {
        self.version.certificate.as_ref()
    }

    /// The certificate its rows are produced under (the QL rewriting, the equality closure):
    /// [`Self::certificate`], or the source's a withheld view keeps without vouching for it.
    /// What may be said of an answer and how its rows are produced are two facts.
    pub fn certificate_for_rows(&self) -> Option<&super::Certificate> {
        let c = self.version.certificate.as_ref()?;
        Some(c.downcast_ref::<Withheld>().map_or(c, |w| &w.0))
    }

    /// What its asserted statements are ([`super::AssertedIdentity`]): shared across the
    /// views of one asserted stack, so a cache keyed by it must not depend on the view's
    /// scope or equality mode; a transaction's pending state has its own.
    pub fn asserted_identity(&self) -> super::AssertedIdentity {
        self.version.asserted_content
    }

    /// What this snapshot reads, for caches of results computed on it: two snapshots with
    /// the same identity answer every read alike. A transaction's pending state or a
    /// masked view has an identity of its own, though it keeps its base's revision.
    pub fn identity(&self) -> SnapshotIdentity {
        SnapshotIdentity {
            revision: self.version.revision,
            content: self.version.content,
            equality: self.equality,
            canonical: self.canonical,
        }
    }

    /// Number of asserted and inferred quads the stacks hold ([`Self::len_in`]). O(1).
    pub fn len(&self) -> u64 {
        self.len_in(ReadModel::Materialised)
    }

    /// Number of quads `model`'s stacks hold. O(1); exact because the stacks are disjoint.
    /// It is the number visible in `model` where reads take the stacks as they are. Under
    /// equality (a version's reading) they don't: reads skip the default graph's
    /// statements that name an alias (the inferred `alias sameAs representative` among
    /// them) and expand what representatives hold to every identity, so the visible number
    /// may be lower or higher; over [`Self::with_canonical_equality`], which expands
    /// nothing, it is at most this one. [`Self::count_in`] counts what reads see.
    pub fn len_in(&self, model: ReadModel) -> u64 {
        Stack::ALL
            .into_iter()
            .filter(|&stack| model.includes(stack))
            .map(|stack| self.data(model).stack(stack).len())
            .sum()
    }

    /// Whether reads see no quad. O(1) where reads take the stacks as they are; under
    /// equality, which can hide every quad the stacks hold, whether a read finds a first one
    /// ([`Self::exists_in`]: a scan up to it, making no copies) (PR #70).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
            || (self.equality.is_some()
                && !self.exists_in(ReadModel::Materialised, &QuadPattern::all()))
    }

    pub fn contains(&self, quad: &EncodedQuad) -> bool {
        self.contains_in(ReadModel::Materialised, quad)
    }

    /// O(r log n) per included stack.
    pub fn contains_in(&self, model: ReadModel, quad: &EncodedQuad) -> bool {
        let named = self
            .read_pattern(
                model,
                &QuadPattern {
                    subject: Some(quad.subject),
                    predicate: Some(quad.predicate),
                    object: Some(quad.object),
                    graph: GraphSelector::Exact(quad.graph),
                },
            )
            .into_owned();
        let GraphSelector::Exact(graph) = named.graph else {
            unreachable!("an exact graph stays exact")
        };
        let quad = &EncodedQuad::new(
            named.subject.unwrap_or(quad.subject),
            named.predicate.unwrap_or(quad.predicate),
            named.object.unwrap_or(quad.object),
            graph,
        );
        if quad.graph.is_default_graph()
            && let Some(classes) =
                self.expanding(model, &QuadPattern::in_graph(TermId::DEFAULT_GRAPH))
        {
            // Held iff its copy over representatives is stored (and, for the inferred
            // model, it isn't asserted).
            let canonical = EncodedQuad::new(
                classes.representative(quad.subject),
                classes.representative(quad.predicate),
                classes.representative(quad.object),
                quad.graph,
            );
            let stored = Stack::ALL
                .into_iter()
                .any(|stack| self.data(model).stack(stack).contains(&canonical));
            return stored
                && CopyVisibility::new(self.data(model), model)
                    .shows(quad, classes.touches(&canonical));
        }
        Stack::ALL
            .into_iter()
            .any(|stack| model.includes(stack) && self.data(model).stack(stack).contains(quad))
    }

    pub(crate) fn stack_contains(&self, stack: Stack, quad: &EncodedQuad) -> bool {
        self.version.stack(stack).contains(quad)
    }

    /// All asserted and inferred quads matching `pattern`.
    pub fn quads_for_pattern<'a>(
        &'a self,
        pattern: &QuadPattern,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        self.quads_for_pattern_in(ReadModel::Materialised, pattern)
    }

    /// All quads matching `pattern` in `model`: asserted matches first, then inferred ones,
    /// each part in the order of its access permutation. O(r log n + k·r) for k results over
    /// r runs. The iterator borrows only the snapshot, not `pattern`.
    ///
    /// Kept small enough to inline where it is called: a caller probing once per binding (a
    /// text search's object test, a path's step, SHACL's value reads) pays for a call and a
    /// moved iterator otherwise (docs-prefix-w12 against main, 11 Nov). So the read with no
    /// equality to apply (the asserted model, or no `owl:sameAs` closure and no canonical
    /// view) takes the pattern as given from this snapshot's version, and the rest is out of
    /// line (`Self::equality_read`, `Self::expanded`).
    #[inline]
    pub fn quads_for_pattern_in<'a>(
        &'a self,
        model: ReadModel,
        pattern: &QuadPattern,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        let plain = model == ReadModel::Asserted
            || (self.equality.is_none() && self.canonical_data.is_none());
        let (classes, pattern, data) = if plain {
            (None, *pattern, &self.version)
        } else {
            self.equality_read(model, pattern)
        };
        if let Some(classes) = classes {
            return Either::Left(self.expanded(classes, model, &pattern));
        }
        Either::Right(StackScans::new(data, model, pattern))
    }

    /// [`Self::quads_for_pattern_in`]'s setup where equality may apply: the classes the read
    /// expands by, if any, the pattern as the read takes it ([`Self::read_pattern`]), and the
    /// version it reads ([`Self::data`]).
    #[inline(never)]
    fn equality_read(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
    ) -> (Option<Arc<EqualityClasses>>, QuadPattern, &Arc<Version>) {
        let pattern = *self.read_pattern(model, pattern);
        (self.expanding(model, &pattern), pattern, self.data(model))
    }

    /// Number of quads matching `pattern`, asserted and inferred ([`Self::count_in`]).
    pub fn count(&self, pattern: &QuadPattern) -> Count {
        self.count_in(ReadModel::Materialised, pattern)
    }

    /// Number of quads matching `pattern` in `model`, without producing them: O(r log n)
    /// per stack when the matching runs hold no tombstones in range (see
    /// `IndexVersion::count_plan`). The stacks are disjoint, so their counts add up. Exact,
    /// except under equality where the copies pass what a `u64` holds: [`Count::AtLeast`].
    pub fn count_in(&self, model: ReadModel, pattern: &QuadPattern) -> Count {
        self.count_with(model, pattern, u64::MAX, Unmetered)
            .expect("never stopped")
    }

    /// [`Self::count_in`], calling `visit(n)` before the work it counts, `n` at most
    /// `nrese_exec::POLL_UNITS`: each stored position a scan passes, deleted ones included,
    /// and each copy it expands (1 each); each run's range search a held count makes (1),
    /// and its tombstone words, a run of at most `POLL_UNITS` at a time as they are read.
    /// `None` as soon as `visit` returns false, nothing more read: the count is abandoned,
    /// nothing is cached. A reader whose stop must see a long count counts with it (the count lives in the
    /// reader).
    pub fn count_in_visiting(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        visit: &mut dyn FnMut(u64) -> bool,
    ) -> Option<Count> {
        // The counted reads share one visitor among their producers ([`crate::visit`]): this
        // one, called from one place at a time, is shared through a cell, and latched as the
        // contract has it: once it says stop it is not asked again, and `visit(0)` (whether
        // it has stopped) is answered here, never passed on.
        let visit = std::cell::RefCell::new(visit);
        let stopped = std::cell::Cell::new(false);
        self.count_visited(model, pattern, &|n| {
            if stopped.get() {
                return false;
            }
            if n == 0 {
                return true;
            }
            let go = (visit.borrow_mut())(n);
            stopped.set(!go);
            go
        })
    }

    /// [`Self::count_in_visiting`] on a counted read's visitor ([`crate::visit`]), the
    /// equality classes it needs built counted too (REAS-3, sweep SW012).
    pub(crate) fn count_visited(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        visit: crate::visit::Visitor<'_>,
    ) -> Option<Count> {
        self.count_with(model, pattern, u64::MAX, visit)
    }

    /// [`Self::count_in`]'s work on `meter`: unmetered, the plain reads; on a visitor,
    /// counted. An expanded count stops at `limit` ([`Self::expanded_count`]); a held count
    /// answers exactly whatever it is.
    fn count_with<M: Metering>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        limit: u64,
        meter: M,
    ) -> Option<Count> {
        // Asked once whatever the count does (a layout that holds nothing of it does no
        // work): a stopped visitor always gets `None`.
        if meter.stopped() {
            return None;
        }
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        if let Some(classes) = self.expanding_with(model, pattern, meter).ok()? {
            return self.expanded_count(&classes, model, pattern, limit, meter);
        }
        if pattern.graph == GraphSelector::AnyNamed {
            // Every graph minus the default graph: two range counts instead of a scan, both
            // as held. Named graphs are read as held, never expanded, so neither count is an
            // expanded one, which can read as `u64::MAX` (PR #70).
            let every = QuadPattern {
                graph: GraphSelector::Any,
                ..*pattern
            };
            let default = QuadPattern {
                graph: GraphSelector::Exact(TermId::DEFAULT_GRAPH),
                ..*pattern
            };
            let every = self.held_count(model, &every, meter)?;
            let default = self.held_count(model, &default, meter)?;
            return Some(Count::Exact(every - default));
        }
        self.held_count(model, pattern, meter).map(Count::Exact)
    }

    /// The quads `model`'s stacks hold that match `pattern`: range counts, no expansion,
    /// each run's work counted on `meter` (`IndexVersion::count_plan_visiting`).
    fn held_count<M: Metering>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        meter: M,
    ) -> Option<u64> {
        let plan = AccessPlan::for_pattern(pattern);
        let mut sum = 0;
        for stack in Stack::ALL {
            if model.includes(stack) {
                sum += meter.count_plan(self.data(model).stack(stack), &plan)?;
            }
        }
        Some(sum)
    }

    /// True if some quad matches `pattern` in `model`; cheaper than
    /// [`count_in`](Self::count_in)` > 0`.
    pub fn exists_in(&self, model: ReadModel, pattern: &QuadPattern) -> bool {
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        if let Some(classes) = self.expanding(model, pattern) {
            return self
                .expanded_count(&classes, model, pattern, 1, Unmetered)
                .expect("never stopped")
                .at_least()
                > 0;
        }
        if pattern.graph == GraphSelector::AnyNamed {
            return self.count_in(model, pattern).at_least() > 0;
        }
        let plan = AccessPlan::for_pattern(pattern);
        Stack::ALL
            .into_iter()
            .any(|stack| model.includes(stack) && self.data(model).stack(stack).any_plan(&plan))
    }

    /// Quads matching `pattern` in `model`, sorted by `permutation`'s key order, or `None` if
    /// the pattern's bound components aren't a prefix of that order (see
    /// [`Permutation::order`]). Executors use this to get scans in the order a merge join
    /// needs. Asserted and inferred matches are merged into one sorted stream; the stacks are
    /// disjoint, so no quad appears twice.
    pub fn scan_sorted_in<'a>(
        &'a self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
    ) -> Option<impl Iterator<Item = EncodedQuad> + use<'a>> {
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        if let Some(classes) = self.expanding(model, pattern) {
            return self
                .expanded_sorted(classes, model, pattern, permutation)
                .map(Either::Left);
        }
        let plan = AccessPlan::in_permutation(pattern, permutation)?;
        let supported = Stack::ALL.into_iter().all(|stack| {
            !model.includes(stack) || self.data(model).stack(stack).layout().supports(permutation)
        });
        if !supported {
            return None;
        }
        Some(Either::Right(self.sorted_stacks(model, &plan, permutation)))
    }

    /// `plan`'s matches in `model`'s stacks, in `permutation`'s key order. Two stacks with
    /// visible quads are merged; otherwise the one that has them (or none) is read alone,
    /// with no merge: a stack the model leaves out, or one with no visible quad (`len`
    /// counts what reads see, deltas and masks included), would add nothing to it,
    /// and a merge costs a store without inferences about 40 instructions per quad.
    fn sorted_stacks<'a>(
        &'a self,
        model: ReadModel,
        plan: &AccessPlan,
        permutation: Permutation,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        let data = self.data(model);
        let holds = |stack: Stack| model.includes(stack) && data.stack(stack).len() > 0;
        let scan = |stack: Stack| {
            holds(stack)
                .then(|| data.stack(stack).scan_plan(plan))
                .into_iter()
                .flatten()
        };
        match (holds(Stack::Asserted), holds(Stack::Inferred)) {
            (true, true) => Either::Right(Merged::new(
                Plain(scan(Stack::Asserted)),
                Plain(scan(Stack::Inferred)),
                permutation,
            )),
            (false, true) => Either::Left(scan(Stack::Inferred)),
            (_, false) => Either::Left(scan(Stack::Asserted)),
        }
    }

    /// Like [`scan_sorted_in`](Self::scan_sorted_in), with the first unbound component of the
    /// permutation's order restricted to `low..=high` (FILTER ranges over ordered ids, such
    /// as inline integers and dates, and whole kinds via [`TermId::kind_range`]).
    pub fn scan_range_in<'a>(
        &'a self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        low: TermId,
        high: TermId,
    ) -> Option<impl Iterator<Item = EncodedQuad> + use<'a>> {
        let plan = self.range_plan(model, pattern, permutation, low, high)?;
        Some(self.sorted_stacks(model, &plan, permutation))
    }

    /// [`Self::scan_range_in`] as columns of `components`, decoded a block and a column at
    /// a time ([`Self::scan_columns_in`]) into the room that `room` lends of the caller's own
    /// columns, one of `components` each, for the rows it is told. `false`, and nothing
    /// written, where that can't answer.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_range_columns_into<'r>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        low: TermId,
        high: TermId,
        components: &[usize],
        room: impl FnOnce(usize) -> Result<Vec<nrese_exec::Room<'r, u64>>, nrese_exec::BudgetExceeded>,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<bool, PartStop> {
        let Some(plan) = self.range_plan(model, pattern, permutation, low, high) else {
            return Ok(false);
        };
        let rows = 0..usize::MAX;
        let written =
            self.columns_of_stacks(model, &plan, permutation, components, rows, room, stop)?;
        Ok(written.is_some())
    }

    /// Whether a statement read in `model` in a graph `graph` admits has a triple term (RDF
    /// 1.2): triple terms are objects only and their ids one range, so this is one seek in
    /// the object-first index, and a walk over the triple terms of the graphs it doesn't admit.
    pub fn holds_triple_terms(
        &self,
        model: ReadModel,
        mut graph: impl FnMut(TermId) -> bool,
    ) -> bool {
        let (low, high) = TermId::kind_range(crate::TermKind::Triple);
        self.scan_range_in(
            model,
            &QuadPattern::all(),
            crate::quad::Permutation::Ospg,
            low,
            high,
        )
        .is_some_and(|mut quads| quads.any(|quad| graph(quad.graph)))
    }

    /// Whether a statement read in `model` with `predicate` (any, where `None`) has an object
    /// literal other than a plain or language-tagged string: an inline number, boolean, date
    /// or dateTime, or one in the dictionary (any other datatype, and every non-canonical
    /// spelling). Those kinds' ids are three ranges, so this is up to three seeks in the
    /// predicate-first index (object-first without a predicate); `true` where the index can't
    /// answer by range. Canonical numbers count though each has one spelling: an integer `7`
    /// and a decimal `7.0` are one value with two ids, so no finer test (non-canonical
    /// spellings only) would do.
    pub fn holds_typed_literals(&self, model: ReadModel, predicate: Option<TermId>) -> bool {
        use crate::TermKind::{DateTime, DerivedInteger, Integer, TypedLiteral};
        let mut pattern = QuadPattern::all();
        pattern.predicate = predicate;
        let index = predicate.map_or(Permutation::Ospg, |_| Permutation::Posg);
        [
            (Integer, DateTime),
            (TypedLiteral, TypedLiteral),
            (DerivedInteger, DerivedInteger),
        ]
        .into_iter()
        .any(|(first, last)| {
            let (low, high) = (TermId::kind_range(first).0, TermId::kind_range(last).1);
            let quads = self.scan_range_in(model, &pattern, index, low, high);
            quads.is_none_or(|mut quads| quads.next().is_some())
        })
    }

    /// The objects of asserted statements that are a literal RDF doesn't have, or a triple term
    /// that holds one: `"x"^^rdf:langString` and `"x"^^rdf:dirLangString`, without the language
    /// tag their datatypes need, which an earlier version stored. Each once, found as the walk
    /// goes: over the statements in object order, those with a typed literal or a triple term as
    /// their object only. For a published snapshot.
    pub fn untagged_language_strings(&self) -> impl Iterator<Item = TermId> + use<'_> {
        let (mut judge, mut last) = (self.underlying().untagged_judge(), None);
        [crate::TermKind::TypedLiteral, crate::TermKind::Triple]
            .into_iter()
            .filter_map(move |kind| {
                let ((low, high), all) = (TermId::kind_range(kind), QuadPattern::all());
                self.scan_range_in(ReadModel::Asserted, &all, Permutation::Ospg, low, high)
            })
            .flatten()
            .map(|quad| quad.object)
            .filter(move |&object| last.replace(object) != Some(object) && judge(object))
    }

    /// Exact number of quads [`scan_range_in`](Self::scan_range_in) yields.
    pub fn count_range_in(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        low: TermId,
        high: TermId,
    ) -> Option<u64> {
        let plan = self.range_plan(model, pattern, permutation, low, high)?;
        Some(
            Stack::ALL
                .into_iter()
                .filter(|&stack| model.includes(stack))
                .map(|stack| self.data(model).stack(stack).count_plan(&plan))
                .sum(),
        )
    }

    fn range_plan(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        low: TermId,
        high: TermId,
    ) -> Option<AccessPlan> {
        if self.reads_expanded(model, pattern) {
            return None;
        }
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        let mut plan = AccessPlan::in_permutation(pattern, permutation)?;
        let bound = plan
            .low
            .iter()
            .zip(&plan.high)
            .take_while(|(l, h)| l == h)
            .count();
        let supported = Stack::ALL.into_iter().all(|stack| {
            !model.includes(stack) || self.version.stack(stack).layout().supports(permutation)
        });
        if bound >= 4 || plan.exclude_default_graph || !supported {
            return None;
        }
        // Within the pattern's own range there: `AnyNamed` starts past the default graph.
        plan.low[bound] = plan.low[bound].max(low.raw());
        plan.high[bound] = plan.high[bound].min(high.raw());
        Some(plan)
    }

    /// For each distinct value of the first unbound component of `pattern` in `permutation`'s
    /// order, the number of matching quads in `model`, in id order. `None` if the pattern's
    /// bound components aren't a prefix of that order, or an included stack can't answer it.
    ///
    /// This answers `GROUP BY ?x` with `COUNT(*)` over one triple pattern without reading its
    /// matches: a walk over the groups of each run (see `IndexVersion::group_counts`).
    ///
    /// The groups are charged to `budget` as they are found, one charge a growth, before
    /// they are allocated, and the result holds exactly their charge: a walk over many
    /// groups can't outgrow its budget (D16-039 F7). Refused, nothing is held.
    ///
    /// The walk's large runs go in parallel parts only where the budget's room, read once,
    /// covers the whole walk's peak over every included stack; otherwise every run is walked
    /// serially. Against a budget no one else draws from during the walk, a walk is refused
    /// only where the fully serial walk would be. A concurrent consumer can take room after
    /// the check: the walk is then refused, typed, never answered short.
    pub fn group_counts_in<'b>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        budget: &'b nrese_exec::Budget,
    ) -> Result<Option<GroupCounts<'b>>, nrese_exec::BudgetExceeded> {
        self.group_counts_on(model, pattern, permutation, None, budget, None)
    }

    /// [`Self::group_counts_in`] of the matches whose first unbound component, in
    /// `permutation`'s order, lies in `low..=high` (id order, as
    /// [`Self::count_range_in`]): per distinct value in that range, the number of matching
    /// quads in `model`, in id order. The walk reads only the range's keys, never the
    /// pattern's others. Empty where `low > high`.
    ///
    /// Charged as `group_counts_in`: the groups to `budget` as they are found, the result
    /// holding exactly their charge; refused, nothing is held. `None` where
    /// `group_counts_in` would be.
    pub fn group_counts_in_range<'b>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        low: TermId,
        high: TermId,
        budget: &'b nrese_exec::Budget,
    ) -> Result<Option<GroupCounts<'b>>, nrese_exec::BudgetExceeded> {
        self.group_counts_on(model, pattern, permutation, Some((low, high)), budget, None)
    }

    /// [`Self::group_counts_in`], within `range` where one is given (see
    /// [`Self::group_counts_in_range`]), on the path `in_parts` chose for the whole walk, or,
    /// where `None`, on the path its budget's room allows.
    fn group_counts_on<'b>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        range: Option<(TermId, TermId)>,
        budget: &'b nrese_exec::Budget,
        in_parts: Option<bool>,
    ) -> Result<Option<GroupCounts<'b>>, nrese_exec::BudgetExceeded> {
        let pattern = self.read_pattern(model, pattern);
        let Some((mut plan, bound)) = self.group_plan(model, &pattern, permutation) else {
            return Ok(None);
        };
        if let Some((low, high)) = range {
            plan.low[bound] = plan.low[bound].max(low.raw());
            plan.high[bound] = plan.high[bound].min(high.raw());
            if plan.low[bound] > plan.high[bound] {
                let (_, held) =
                    nrese_exec::ChargedVec::<(TermId, u64), _>::new(budget).into_parts();
                return Ok(Some(GroupCounts {
                    counts: Vec::new(),
                    held,
                }));
            }
        }
        let in_parts = in_parts.unwrap_or_else(|| {
            let (keys, parts) = self.group_walk_size(model, &plan, bound);
            crate::index::walks_in_parts(budget, keys, parts, || {
                self.parted_groups(model, &plan, bound)
            })
        });
        let mut counts = nrese_exec::ChargedVec::new(budget);
        let mut sources = 0;
        for stack in Stack::ALL {
            if model.includes(stack) {
                let before = counts.len();
                self.data(model).stack(stack).group_counts_on(
                    &plan,
                    bound,
                    &mut counts,
                    budget,
                    in_parts,
                )?;
                sources += usize::from(counts.len() > before);
            }
        }
        let (mut counts, mut held) = counts.into_parts();
        // One run of one stack yields each value once, in order; otherwise merge (in place).
        if sources > 1 || !counts.is_sorted_by(|a, b| a.0 < b.0) {
            counts.sort_unstable_by_key(|&(value, _)| value);
            counts.dedup_by(|later, kept| {
                let same = later.0 == kept.0;
                if same {
                    kept.1 += later.1;
                }
                same
            });
        }
        // In place: the pairs keep their layout, so the collection reuses their buffer.
        let counts: Vec<(TermId, u64)> = counts
            .into_iter()
            .filter(|&(_, count)| count > 0)
            .map(|(value, count)| (TermId::from_raw(value), count as u64))
            .collect();
        if let Err(refused) = held.resize(counts.capacity() * size_of::<(TermId, u64)>()) {
            drop(counts);
            return Err(refused);
        }
        Ok(Some(GroupCounts { counts, held }))
    }

    /// The keys [`Self::group_counts_in`]'s walk of `plan` reads over every included stack,
    /// and the parallel parts of its large runs: what bounds its charge
    /// ([`crate::index::group_walk_peak`]).
    fn group_walk_size(&self, model: ReadModel, plan: &AccessPlan, bound: usize) -> (usize, usize) {
        Stack::ALL
            .into_iter()
            .filter(|&stack| model.includes(stack))
            .map(|stack| self.data(model).stack(stack).group_walk_size(plan, bound))
            .fold((0, 0), |(keys, parts), (k, p)| (keys + k, parts + p))
    }

    /// The groups [`Self::group_counts_in`]'s walk of `plan` finds in its large runs over
    /// every included stack, estimated ([`crate::index::IndexVersion::parted_groups`]).
    fn parted_groups(&self, model: ReadModel, plan: &AccessPlan, bound: usize) -> usize {
        Stack::ALL
            .into_iter()
            .filter(|&stack| model.includes(stack))
            .map(|stack| self.data(model).stack(stack).parted_groups(plan, bound))
            .fold(0, usize::saturating_add)
    }

    /// The plan the group walks of `pattern` (as read) take in `permutation`, and its bound
    /// prefix's length: `None` where a walk can't answer it (equality classes expanded, a
    /// bound graph after the prefix, a range excluding the default graph, an included
    /// stack without the permutation).
    fn group_plan(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
    ) -> Option<(AccessPlan, usize)> {
        if self.expanding(model, pattern).is_some() {
            return None;
        }
        let plan = AccessPlan::in_permutation(pattern, permutation)?;
        if plan.exclude_default_graph {
            return None;
        }
        let bound = plan
            .low
            .iter()
            .zip(&plan.high)
            .take_while(|(l, h)| l == h)
            .count();
        if bound >= 4 {
            return None;
        }
        let supported = Stack::ALL.into_iter().all(|stack| {
            !model.includes(stack) || self.data(model).stack(stack).layout().supports(permutation)
        });
        supported.then_some((plan, bound))
    }

    /// The groups of [`Self::group_counts_in`] that more than `min` quads match, in id
    /// order: exact, and kept for this version once walked, so that a planner asking for
    /// them per query walks the index once (a counted forest's message budgets,
    /// `nrese-sparql`'s `wcoj`). Charged to the engine's statistics budget
    /// ([`crate::Engine::charge_statistics_to`]) for as long as any holder keeps them.
    /// `None` where `group_counts_in` can't walk them, or the budget can't take them.
    pub fn heavy_groups_in(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        min: u64,
    ) -> Option<HeavyGroups> {
        let read = *self.read_pattern(model, pattern);
        // Which reads the walk answers is decided before the list kept: a stored read of
        // this version keeps one under the same key.
        let (plan, bound) = self.group_plan(model, &read, permutation)?;
        let reader = self.reads.as_ref().map(|reads| Arc::clone(&reads.budget));
        self.statistics
            .heavy_groups(self, model, (read, permutation, min), reader, |budget| {
                self.heavy_groups_walked(model, &plan, bound, min, budget)
            })
    }

    /// The groups past `min` of `plan` grouped at `bound`, charged to `budget` as they are
    /// found: the candidates of each run past `min / r` for `r` runs in all (a value past
    /// `min` in all of them is one), each counted again in all of them unless one run
    /// holds the range. No light group is held.
    fn heavy_groups_walked(
        &self,
        model: ReadModel,
        plan: &AccessPlan,
        bound: usize,
        min: u64,
        budget: &Arc<nrese_exec::Budget>,
    ) -> Result<nrese_exec::ChargedVec<(TermId, u64)>, nrese_exec::BudgetExceeded> {
        let stacks = || {
            Stack::ALL
                .into_iter()
                .filter(move |&stack| model.includes(stack))
        };
        let runs: usize = stacks()
            .map(|stack| self.data(model).stack(stack).runs().len())
            .sum();
        let above = (min / runs.max(1) as u64) as i64;
        let mut candidates = nrese_exec::ChargedVec::new(Arc::clone(budget));
        for stack in stacks() {
            self.data(model)
                .stack(stack)
                .group_candidates(plan, bound, above, &mut candidates)?;
        }
        let mut heavy = nrese_exec::ChargedVec::new(Arc::clone(budget));
        if runs <= 1 {
            // One run: its counts are the values' own.
            for &(value, count) in candidates.iter() {
                if count > min as i64 {
                    heavy.push((TermId::from_raw(value), count as u64))?;
                }
            }
            return Ok(heavy);
        }
        candidates.sort_unstable_by_key(|&(value, _)| value);
        let mut last = None;
        for &(value, _) in candidates.iter() {
            // Each value once, though several runs may hold it past `above`.
            if last.replace(value) == Some(value) {
                continue;
            }
            let mut exact = *plan;
            exact.low[bound] = value;
            exact.high[bound] = value;
            let count: u64 = stacks()
                .map(|stack| self.data(model).stack(stack).count_plan(&exact))
                .sum();
            if count > min {
                heavy.push((TermId::from_raw(value), count))?;
            }
        }
        Ok(heavy)
    }

    /// The values of `components` (subject 0, predicate 1, object 2, graph 3) of the quads
    /// matching `pattern` in `model`, as columns in `permutation`'s order: what
    /// [`scan_sorted_in`](Self::scan_sorted_in) yields, decoded a block and a column at a
    /// time instead of a quad at a time. `None` where that can't answer: the matches lie
    /// in several runs or have deletions among them, and must be merged quad by quad, or in
    /// both stacks with columns that can't order them (`Self::columns_of_stacks`); or the
    /// plan needs a post-filter. Decided before anything is decoded.
    ///
    /// Of these quads only `rows`, counted in that order and clipped to the end: fewer than asked
    /// for are the last. A quad's number holds in this snapshot alone. A part is also `None` where
    /// both stacks have matches: `0..usize::MAX` may still answer there.
    ///
    /// The columns are charged to `budget` before they are decoded (each stack's rows are
    /// known from its index first), and the result holds exactly their charge: a query's
    /// scan can't decode past its budget (D16-039 F1, F2). Refused, nothing is decoded
    /// beyond what was charged, and the budget is as it was. The same where `stop` turns true:
    /// [`PartStop::Cancelled`], never the columns read so far.
    #[allow(clippy::too_many_arguments, reason = "the read, its part, its limits")]
    pub fn scan_columns_in<'b>(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        components: &[usize],
        rows: Range<usize>,
        budget: &'b nrese_exec::Budget,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<ScanColumns<'b>>, PartStop> {
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        if self.expanding(model, pattern).is_some() {
            return Ok(None);
        }
        let Some(plan) = AccessPlan::in_permutation(pattern, permutation) else {
            return Ok(None);
        };
        if plan.exclude_default_graph {
            return Ok(None);
        }
        if Stack::ALL.into_iter().any(|stack| {
            model.includes(stack) && !self.data(model).stack(stack).layout().supports(permutation)
        }) {
            return Ok(None);
        }
        let width = components.len();
        // Declared before the columns: they are freed before their charge is released.
        let mut held = nrese_exec::Reservation::new(budget);
        let room = |rows: usize| -> Result<Vec<Vec<u64>>, nrese_exec::BudgetExceeded> {
            let bytes = rows.saturating_mul(width).saturating_mul(size_of::<u64>());
            held.charge(bytes)?;
            Ok((0..width).map(|_| Vec::with_capacity(rows)).collect())
        };
        let columns =
            self.columns_of_stacks(model, &plan, permutation, components, rows, room, stop)?;
        Ok(columns.map(|columns| {
            debug_assert_eq!(held.bytes(), columns_bytes(&columns));
            ScanColumns { columns, held }
        }))
    }

    /// The columns `components` of the quads matching `plan` in each stack of `model`, each
    /// decoded a block and a column at a time, and merged in `permutation`'s order where
    /// both stacks have matches (they hold no quad twice): asserted and inferred
    /// statements of one pattern, as reasoning gives them. `None` where a stack can't be
    /// decoded so (runs to merge), or where both have matches and the columns
    /// can't order them: rows compare on the columns alone, so every column the plan lets
    /// vary must be among them up to the last of them in `permutation`'s order.
    ///
    /// `room` gives the columns, with room for the rows it is told, before anything is decoded
    /// (each stack's are its index range's). Nothing beside them holds a row for longer than a
    /// block of the index ([`merge_columns`]).
    #[allow(clippy::too_many_arguments, reason = "the read, its part, its limits")]
    fn columns_of_stacks<C: Column>(
        &self,
        model: ReadModel,
        plan: &AccessPlan,
        permutation: Permutation,
        components: &[usize],
        part: Range<usize>,
        room: impl FnOnce(usize) -> Result<Vec<C>, nrese_exec::BudgetExceeded>,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<Vec<C>>, PartStop> {
        if stop() {
            return Err(PartStop::Cancelled);
        }
        // A stack without matches scans no row; one whose matches are all deleted declines, as
        // any with a deletion does.
        let mut scans = Vec::with_capacity(Stack::ALL.len());
        for stack in Stack::ALL {
            if !model.includes(stack) {
                continue;
            }
            match self.data(model).stack(stack).column_scan(plan, components) {
                Some(scan) if scan.rows() == 0 => {}
                Some(scan) => scans.push(scan),
                None => return Ok(None),
            }
        }
        let order = permutation.order();
        let projected = |position: usize| components.contains(&order[position]);
        let last = (0..4).rev().find(|&position| projected(position));
        let ordered = last.is_none_or(|last| {
            (0..last)
                .all(|position| plan.low[position] == plan.high[position] || projected(position))
        });
        if scans.len() > 1 && !ordered {
            return Ok(None);
        }
        // A part of the rows: only of one stack's, whose places are known before they are read.
        match &mut scans[..] {
            [scan] => scan.narrow(part),
            [_, _] if part != (0..usize::MAX) => return Ok(None),
            _ => {}
        }
        let rows = scans
            .iter()
            .map(crate::index::ColumnScan::rows)
            .fold(0, usize::saturating_add);
        let mut out = room(rows)?;
        match &scans[..] {
            [left, right] => {
                merge_columns([left, right], permutation, components, &mut out, stop)?;
            }
            scans => {
                for scan in scans {
                    scan.decode(0, &mut out, stop)?;
                }
            }
        }
        Ok(Some(out))
    }

    /// The number of distinct terms used as subject or object in `graphs` (one graph, or
    /// every graph) in `model`: what zero-length property paths start from. Exact; kept
    /// for this version once computed. The two walks (subjects, objects) run at once, each in
    /// parallel parts, where the budget's room covers both their peaks; otherwise both
    /// serially, one after the other ([`Self::group_counts_in`]).
    /// `None` where [`Self::group_counts_in`] can't walk the graphs.
    ///
    /// The two walks' lists are charged to `budget` as they grow, before they are allocated
    /// (D16-039 F4): the reader that counts first holds them while it counts, and the count
    /// is kept, not the lists. Refused, nothing is kept and nothing is held.
    pub fn node_count_in(
        &self,
        model: ReadModel,
        graphs: GraphSelector,
        budget: &nrese_exec::Budget,
    ) -> Result<Option<u64>, nrese_exec::BudgetExceeded> {
        let pattern = self
            .read_pattern(
                model,
                &QuadPattern {
                    graph: graphs,
                    ..QuadPattern::all()
                },
            )
            .into_owned();
        let graphs = pattern.graph;
        if self.expanding(model, &pattern).is_some()
            || (self.canonical_data.is_some() && model != ReadModel::Asserted)
        {
            return Ok(None);
        }
        // A refusal is the caller's error, never a count kept for the version.
        let refused = std::sync::Mutex::new(None);
        let count = self.statistics.node_count(self, model, graphs, || {
            let (pattern, by_subject, by_object) = match graphs {
                GraphSelector::Exact(graph) => (
                    QuadPattern::in_graph(graph),
                    Permutation::Gspo,
                    Permutation::Gosp,
                ),
                _ => (QuadPattern::all(), Permutation::Spog, Permutation::Ospg),
            };
            // The groups as the walk charged them, read in place: no list copied out.
            let distinct = |permutation, in_parts| match self.group_counts_on(
                model,
                &pattern,
                permutation,
                None,
                budget,
                Some(in_parts),
            ) {
                Ok(groups) => groups,
                Err(error) => {
                    refused
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_or_insert(error);
                    None
                }
            };
            // One decision for both walks: at once, each in
            // parts, where the room, read once, covers both whole walks' peaks; otherwise
            // both serially, one after the other, the reference. Against a budget no one
            // else draws from meanwhile, a count is refused only where that would be.
            let peak = |permutation| {
                let pattern = self.read_pattern(model, &pattern);
                self.group_plan(model, &pattern, permutation)
                    .map_or(0, |(plan, bound)| {
                        let (keys, parts) = self.group_walk_size(model, &plan, bound);
                        crate::index::group_walk_peak(keys, parts)
                    })
            };
            let peaks = peak(by_subject).saturating_add(peak(by_object));
            // At once, the two walks are the two parts of one [`nrese_exec::Parts`]: refused
            // only where they are, walked one after the other, each in parts.
            let walks = nrese_exec::Parts::new(2, budget, nrese_exec::NEVER_CANCELLED);
            let (subjects, objects) = if budget.remaining() >= peaks {
                let walked = walks.run(|walk| {
                    let permutation = [by_subject, by_object][walk.index()];
                    let groups = self.group_counts_on(
                        model,
                        &pattern,
                        permutation,
                        None,
                        walk.budget(),
                        Some(true),
                    );
                    groups.map_err(nrese_exec::PartStop::<std::convert::Infallible>::Refused)
                });
                let mut both = match walked {
                    Ok(both) => both,
                    Err(stop) => {
                        let error = match stop {
                            nrese_exec::PartStop::Refused(error) => error,
                            nrese_exec::PartStop::Cancelled => unreachable!("never cancelled"),
                            nrese_exec::PartStop::Other(never) => match never {},
                        };
                        refused
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(error);
                        return None;
                    }
                };
                let objects = both.pop().expect("two walks");
                (both.pop().expect("two walks")?, objects?)
            } else {
                let subjects = distinct(by_subject, false)?;
                (subjects, distinct(by_object, false)?)
            };
            // |S ∪ O| by a merge of the two sorted lists.
            let (mut i, mut j, mut both) = (0, 0, 0u64);
            while i < subjects.len() && j < objects.len() {
                match subjects[i].0.cmp(&objects[j].0) {
                    std::cmp::Ordering::Less => i += 1,
                    std::cmp::Ordering::Greater => j += 1,
                    std::cmp::Ordering::Equal => {
                        both += 1;
                        i += 1;
                        j += 1;
                    }
                }
            }
            Some(subjects.len() as u64 + objects.len() as u64 - both)
        });
        match refused.into_inner().unwrap_or_else(|p| p.into_inner()) {
            Some(error) => Err(error),
            None => Ok(count),
        }
    }

    /// The number of distinct values of the first unbound component of `pattern` in
    /// `permutation`'s order, among its matches in `model`: the runs' group walks merged in
    /// key order, counting the value changes, with no list of the values (a head and one
    /// block's column per run). Exact unless deleted quads still shadow values in unmerged
    /// runs (then an upper bound). `Ok(None)` if the pattern's bound components aren't a
    /// prefix of that order, or an included stack can't answer it. Its work is counted on
    /// `visit` ([`crate::visit`]): [`Stopped`](crate::visit::Stopped) once it has stopped.
    /// Planners should call the cached [`distinct_estimate_in`](Self::distinct_estimate_in)
    /// instead.
    pub fn distinct_in(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        visit: crate::visit::Visitor<'_>,
    ) -> Result<Option<u64>, crate::visit::Stopped> {
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        if self.expanding_with(model, pattern, visit)?.is_some() {
            return Ok(None);
        }
        let Some(plan) = AccessPlan::in_permutation(pattern, permutation) else {
            return Ok(None);
        };
        if plan.exclude_default_graph {
            return Ok(None);
        }
        let bound = plan
            .low
            .iter()
            .zip(&plan.high)
            .take_while(|(l, h)| l == h)
            .count();
        let supported = Stack::ALL.into_iter().all(|stack| {
            !model.includes(stack) || self.data(model).stack(stack).layout().supports(permutation)
        });
        if bound >= 4 || !supported {
            return Ok(None);
        }
        let mut walks = Vec::new();
        for stack in Stack::ALL {
            if model.includes(stack) {
                self.data(model)
                    .stack(stack)
                    .distinct_walks(&plan, bound, visit, &mut walks)?;
            }
        }
        crate::index::count_distinct(walks, visit).map(Some)
    }

    /// [`distinct_in`](Self::distinct_in), cached by the engine across revisions until the
    /// pattern's match count drifts by more than a quarter (a published snapshot of the
    /// engine's keeps it; a view keeps nothing). For cost estimates only: the value may be
    /// slightly stale. The count that gates it and the walk are counted on `visit`:
    /// [`Stopped`](crate::visit::Stopped) once it has stopped.
    pub fn distinct_estimate_in(
        &self,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        visit: crate::visit::Visitor<'_>,
    ) -> Result<Option<u64>, crate::visit::Stopped> {
        let pattern = self.read_pattern(model, pattern);
        let pattern = &*pattern;
        self.statistics
            .distinct(self, model, pattern, permutation, visit)
    }

    /// The statistics this snapshot plans with (a view's own): what the tests read.
    #[cfg(test)]
    pub(crate) fn statistics(&self) -> &super::statistics::Statistics {
        &self.statistics
    }

    /// The characteristic sets of the default graph in `model`, for estimates of star
    /// joins ([`super::characteristic`]): kept (drifted ones while one rebuild replaces
    /// them), read, or built before this returns, the first time (a caller that arrives
    /// during that build helps with it and waits for it, on a Rayon worker too); `None`
    /// also where the graph's subjects have too many, or the build failed.
    pub fn characteristic_sets_in(
        &self,
        model: ReadModel,
    ) -> Option<Arc<super::characteristic::CharacteristicSets>> {
        self.statistics.characteristic_sets(self, model)
    }

    pub(crate) fn stack_quads<'a>(
        &'a self,
        stack: Stack,
        pattern: &QuadPattern,
    ) -> impl Iterator<Item = EncodedQuad> + use<'a> {
        self.version.stack(stack).scan(pattern)
    }

    /// True if the named graph `graph` contains at least one quad. O(r log n).
    pub fn contains_named_graph(&self, graph: TermId) -> bool {
        !graph.is_default_graph()
            && self
                .quads_for_pattern(&QuadPattern::in_graph(graph))
                .next()
                .is_some()
    }

    /// Ids of all named graphs that contain at least one quad, in id order. Inferences live
    /// in the default graph, so this reads the asserted stack only.
    pub fn named_graphs(&self) -> impl Iterator<Item = TermId> + '_ {
        self.named_graphs_in(ReadModel::Asserted)
    }

    /// [`Self::named_graphs`] as reads in `model` name them (canonical reads: by their
    /// representatives).
    pub fn named_graphs_in(&self, model: ReadModel) -> impl Iterator<Item = TermId> + '_ {
        let index = &self.data(model).asserted;
        std::iter::successors(index.next_named_graph(None), |&graph| {
            index.next_named_graph(Some(graph))
        })
    }

    /// Id of `term` as of this snapshot; `None` if the term is unknown (so no quad uses it).
    /// [`Self::lookup`], what it allocates charged first through `charge`, which is called
    /// with no lock of the dictionary held ([`Dictionary::lookup_charged`]: at the larger of
    /// a plain and a compressed base's bounds, since a checkpoint may change the base before
    /// the lookup).
    pub fn lookup_charged<E>(
        &self,
        term: TermRef<'_>,
        charge: impl FnOnce(usize) -> Result<(), E>,
    ) -> Result<Option<TermId>, E> {
        self.vocabulary
            .lookup_charged(term, self.version.dictionary_len, charge)
    }

    /// The most bytes a read of this snapshot in `model` holds while it runs
    /// ([`Self::quads_for_pattern_in`] without equality expansion): each stack's merge,
    /// its cursors and a decoded block per run. What a charged reader reserves first. The
    /// runs are this snapshot's own, which no checkpoint changes. An expansion holds its
    /// pending copies besides.
    pub fn scan_bytes(&self, model: ReadModel) -> usize {
        let data = self.data(model);
        Stack::ALL
            .into_iter()
            .filter(|&stack| model.includes(stack))
            .map(|stack| data.stack(stack).scan_bytes())
            .sum()
    }

    pub fn lookup(&self, term: TermRef<'_>) -> Option<TermId> {
        self.vocabulary.lookup(term, self.version.dictionary_len)
    }

    pub fn lookup_quad(&self, quad: QuadRef<'_>) -> Option<EncodedQuad> {
        self.vocabulary
            .lookup_quad(quad, self.version.dictionary_len)
    }

    /// The triple term `<<( subject predicate object )>>` of these ids as of this snapshot:
    /// one hash probe, nothing decoded. `None` if the snapshot has no such triple term (so
    /// no statement uses it).
    pub fn triple_term(
        &self,
        subject: TermId,
        predicate: TermId,
        object: TermId,
    ) -> Option<TermId> {
        self.vocabulary
            .triple_term([subject, predicate, object], self.version.dictionary_len)
    }

    /// The subject, predicate and object ids of the triple term `id`, nothing decoded.
    /// `None` for another kind of term, one this snapshot doesn't know, and a triple term
    /// the first RDF 1.2 version keyed by its text ([`crate::Dictionary::components`]).
    pub fn components(&self, id: TermId) -> Option<[TermId; 3]> {
        self.vocabulary.components(id, self.version.dictionary_len)
    }

    pub fn decode(&self, id: TermId) -> Option<Term> {
        self.vocabulary.decode(id)
    }

    /// [`Self::decode`] of `id`, what it allocates charged first through `charge`, for every
    /// kind of term: inline, the dictionary's, a private snapshot's own, and a triple term
    /// with its components. `Ok(None)` for an id that isn't a term this snapshot knows.
    ///
    /// `charge` is called with no lock of the dictionary held, once, or again where a
    /// checkpoint's rebase came between the bound and the decode
    /// ([`Dictionary::decode_charged`]): each call charges an increment, and what the decode
    /// holds is covered by their sum. A refusal ends it, nothing decoded; what was charged
    /// before stays the caller's to release.
    pub fn decode_charged<E>(
        &self,
        id: TermId,
        charge: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<Term>, E> {
        self.vocabulary
            .decode_charged(id, self.version.dictionary_len, charge)
    }

    /// An upper bound of the bytes [`Self::decode`] allocates for `id`, for the dictionary
    /// as stored now: a checkpoint may store the term compressed after, so a charge for a
    /// decode goes through [`Self::decode_charged`]. `None` for ids this snapshot doesn't
    /// know.
    pub fn decode_bound(&self, id: TermId) -> Option<usize> {
        self.vocabulary
            .decode_bound(id, self.version.dictionary_len)
    }

    /// Calls `f` with a borrowed view of the dictionary term `id` (see
    /// [`Dictionary::with_view`](crate::Dictionary::with_view)); `None` for inline ids and
    /// ids this snapshot doesn't know.
    pub fn with_view<R>(&self, id: TermId, f: impl FnOnce(crate::TermView<'_>) -> R) -> Option<R> {
        self.vocabulary
            .with_view(id, self.version.dictionary_len, f)
    }

    /// Calls `f` with a lookup of the views of this snapshot's dictionary terms, under one
    /// read lock ([`Self::with_view`] for many terms). `f` runs under that lock: it may decode,
    /// but not intern, search or take any other lock (the dictionary's lock order).
    pub fn with_views<R>(
        &self,
        f: impl for<'v> FnOnce(&'v dyn Fn(TermId) -> Option<crate::TermView<'v>>) -> R,
    ) -> R {
        self.vocabulary.with_views(self.version.dictionary_len, f)
    }

    /// Calls `f` with lookups of this snapshot's dictionary views and triple-term component ids,
    /// under one read lock ([`Self::with_views`] and [`Self::components`] for many terms
    /// without re-locking per term). `f` runs under that lock, as [`Self::with_views`]' does.
    pub fn with_views_and_components<R>(
        &self,
        f: impl for<'v> FnOnce(
            &'v dyn Fn(TermId) -> Option<crate::TermView<'v>>,
            &'v dyn Fn(TermId) -> Option<[TermId; 3]>,
        ) -> R,
    ) -> R {
        self.vocabulary
            .with_views_and_components(self.version.dictionary_len, f)
    }

    pub fn decode_quad(&self, quad: EncodedQuad) -> Option<Quad> {
        self.vocabulary.decode_quad(quad)
    }

    /// The dictionary terms this snapshot knows whose text passes `test`, sorted (whether
    /// statements still use them is the caller's to check). One pass over the dictionary:
    /// worth it where a pattern has many more rows than the dictionary has bytes per row
    /// of a random read.
    pub fn matching_strings(&self, test: &crate::StringTest<'_>) -> Vec<TermId> {
        self.vocabulary
            .matching_strings(test, self.version.dictionary_len)
    }

    /// [`Self::matching_strings`], and what its scan did ([`crate::StringScan`]).
    pub fn matching_strings_scan(
        &self,
        test: &crate::StringTest<'_>,
    ) -> (Vec<TermId>, crate::StringScan) {
        self.vocabulary
            .matching_strings_scan(test, self.version.dictionary_len)
    }

    /// Whether a prefix test ([`crate::Placement::Start`]) is answered from the text order
    /// by binary search, rather than by a pass over the dictionary.
    pub fn text_order_ready(&self) -> bool {
        self.underlying().text_order_ready()
    }

    /// [`Self::decode`] of an object [`Self::untagged_language_strings`] found, a triple term an
    /// early version keyed by its text included. One nested deeper than any triple term can be
    /// written ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]) is refused.
    pub fn decode_as_written(&self, id: TermId) -> EngineResult<Option<Term>> {
        self.underlying().decode_as_written(id)
    }

    /// The size of this snapshot's dictionary text in bytes (the arena: what
    /// [`matching_strings`](Self::matching_strings) reads).
    pub fn dictionary_bytes(&self) -> u64 {
        self.underlying().stats().arena_bytes
    }

    /// The string literals this snapshot's dictionary holds that match `query`, best first
    /// (whether statements still use them is the caller's to check). A private snapshot's
    /// shared indexes don't cover its own terms, and extending them would change state every
    /// snapshot shares: it searches what it can see instead, as a reader of every graph in the
    /// materialised model ([`Self::text_search_in`]; V3).
    pub fn text_search(
        &self,
        query: &crate::TextQuery,
    ) -> Result<Vec<crate::TextMatch>, SearchRefused> {
        if self.is_private() {
            return self.text_search_in(ReadModel::Materialised, &TextScope::EVERY, query, None);
        }
        let known = self.version.dictionary_len;
        let mut matches = self.underlying().text_search(query);
        matches.retain(|m| TermId::from_raw(m.id).payload() < known);
        Ok(matches)
    }

    /// The vector literals this snapshot's dictionary holds that are nearest to
    /// `query.vector`, among those `accept` takes, nearest first, with how the search went
    /// (whether statements still use them is the caller's to check, in `accept`). What the
    /// search holds, the hits included, is charged to `budget` before it is allocated: a
    /// search the budget has no room for is refused, with nothing left charged. A private
    /// snapshot searches what it can see, as [`Self::text_search`] does
    /// ([`Self::vector_search_in`]): run within what `budget` has left, held on it meanwhile.
    pub fn vector_search<'b>(
        &self,
        query: &crate::VectorQuery,
        accept: &(dyn Fn(TermId) -> bool + Sync),
        budget: &'b nrese_exec::Budget,
    ) -> Result<VectorHits<'b>, SearchRefused> {
        if self.is_private() {
            // A snapshot reading within this very budget (a query's envelope): the reader
            // path charges it through its own `Arc`, as its reads do (a
            // bridge holding the budget's room would refuse those reads).
            let reading = self.reads.as_ref().and_then(|reads| reads.0.as_ref());
            if let Some(reads) = reading.filter(|reads| std::ptr::eq(&*reads.budget, budget)) {
                let (hits, report) = self.vector_search_in(
                    ReadModel::Materialised,
                    &TextScope::EVERY,
                    query,
                    accept,
                    &reads.budget,
                )?;
                // Handed over on `budget`: charged there before they are copied.
                let found =
                    nrese_exec::ChargedVec::collect(budget, hits.len(), hits.iter().copied());
                drop(hits);
                return Ok((found?, report));
            }
            // Otherwise an `Arc`'d budget of what `budget` has left, that room held on
            // `budget` until the search is done, then the hits charged there. The snapshot's
            // reads, where it has any, charge their own budget, not this one. (A reader's
            // budget beside `budget` under one parent would find the parent's room held:
            // no caller passes one; SPARQL passes the reader's, the others unbounded ones.)
            let (inner, held) = match budget.is_bounded() {
                true => {
                    let room = budget.remaining();
                    let mut held = nrese_exec::Reservation::new(budget);
                    held.charge(room)?;
                    (nrese_exec::Budget::new(room), Some(held))
                }
                false => (nrese_exec::Budget::unlimited(), None),
            };
            let inner = Arc::new(inner);
            let (hits, report) = self.vector_search_in(
                ReadModel::Materialised,
                &TextScope::EVERY,
                query,
                accept,
                &inner,
            )?;
            // Of the held room, what the copy takes is let go for it, the rest held until the
            // inner hits are freed (no gap where neither is counted).
            let held = held.map(|mut held| {
                held.release(hits.len() * std::mem::size_of::<(TermId, f32)>());
                held
            });
            let found = nrese_exec::ChargedVec::collect(budget, hits.len(), hits.iter().copied());
            drop(hits);
            drop(held);
            return Ok((found?, report));
        }
        let (hits, report) =
            self.underlying()
                .vector_search(query, self.version.dictionary_len, accept, budget)?;
        let len = hits.len();
        let (hits, held) = hits.into_parts();
        let found = nrese_exec::ChargedVec::collect(
            budget,
            len,
            hits.into_iter()
                .map(|hit| (TermId::from_raw(hit.id), hit.distance)),
        );
        drop(held);
        Ok((found?, report))
    }

    /// Builds the graph searches like `query` use, covering every vector of its
    /// dimension, before returning: a warm-up (searches build it themselves, a large one
    /// on a thread of its own while they scan exactly). Nothing for a private snapshot,
    /// whose searches scan exactly: a build is shared state.
    pub fn prepare_vector_graph(&self, query: &crate::VectorQuery) {
        if !self.is_private() {
            self.underlying().prepare_vector_graph(query);
        }
    }

    /// The IRIs this snapshot's dictionary holds whose local names match `query`, best
    /// first (whether statements still use them is the caller's to check). A private
    /// snapshot searches what it can see, as [`Self::text_search`] does.
    pub fn iri_search(
        &self,
        query: &crate::TextQuery,
    ) -> Result<Vec<crate::TextMatch>, SearchRefused> {
        if self.is_private() {
            return self.iri_search_in(ReadModel::Materialised, &TextScope::EVERY, query, None);
        }
        let known = self.version.dictionary_len;
        let mut matches = self.underlying().iri_search(query);
        matches.retain(|m| TermId::from_raw(m.id).payload() < known);
        Ok(matches)
    }
}

/// The capability to admit into state other operations reach (published-only admission):
/// held only for a published snapshot ([`Snapshot::shared_state`]), and carrying it, so an
/// owner that takes one works on its snapshot and no other. Proves eligibility only: it
/// replaces none of a cache's key dimensions or reader filters.
///
/// ```
/// let engine = nrese_engine::Engine::new(Default::default()).unwrap();
/// let snapshot = engine.snapshot();
/// let state = snapshot.shared_state().expect("a published snapshot");
/// assert!(std::ptr::eq(state.snapshot(), &snapshot));
/// let budget = std::sync::Arc::new(nrese_exec::Budget::unlimited());
/// let pending = engine.speculative(budget).pending_snapshot().unwrap();
/// assert!(pending.shared_state().is_none());
/// ```
///
/// No code outside the engine can make one:
///
/// ```compile_fail
/// fn forge(snapshot: &nrese_engine::Snapshot) -> nrese_engine::SharedState<'_> {
///     nrese_engine::SharedState { snapshot }
/// }
/// ```
#[derive(Clone, Copy)]
pub struct SharedState<'s> {
    snapshot: &'s Snapshot,
}

impl<'s> SharedState<'s> {
    /// The published snapshot it was taken from.
    pub fn snapshot(&self) -> &'s Snapshot {
        self.snapshot
    }
}

/// What a restricted view's inferred stack is to its source's ([`Snapshot::restricted`]):
/// a restriction or a derivation keeps the source's publication, an addition never has one.
#[derive(Clone, Copy)]
enum ViewOf {
    /// Fewer of the source's inferred statements: a subset, `Only` or a mask.
    Restriction,
    /// Statements the source doesn't have, never published.
    Addition,
    /// Statements the source's own DL bounds derive from it alone
    /// ([`Snapshot::with_inferred_derived_within`]).
    Derived,
    /// A restriction its maker doesn't vouch for, never published.
    Withheld,
}

/// A withheld view's certificate: its source's, which no one vouches for here (the store
/// reads it as none); its rows are produced under it ([`Snapshot::certificate_for_rows`]).
struct Withheld(super::Certificate);

/// Why a [`Snapshot`]'s search gave no answer: a refusal, never an empty answer.
#[derive(Debug, Clone, Copy)]
pub enum SearchRefused {
    /// The search's budget had no room ([`nrese_exec::BudgetExceeded`]).
    Memory(nrese_exec::BudgetExceeded),
    /// Not returned since V3: a private snapshot ([`Snapshot::is_private`]) searches what it
    /// can see. Kept while callers still match it (`nrese-sparql`'s results).
    Private,
}

impl From<nrese_exec::BudgetExceeded> for SearchRefused {
    fn from(exceeded: nrese_exec::BudgetExceeded) -> Self {
        Self::Memory(exceeded)
    }
}

impl std::fmt::Display for SearchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory(exceeded) => exceeded.fmt(f),
            Self::Private => f.write_str("a private snapshot can't be searched"),
        }
    }
}

impl std::error::Error for SearchRefused {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Memory(exceeded) => Some(exceeded),
            Self::Private => None,
        }
    }
}

/// The columns of a scan ([`Snapshot::scan_columns_in`]) and the charge of exactly their
/// capacity, together: neither is dropped or handed on without the other. Dropped, the
/// columns are freed, then their charge released; [`Self::into_parts`] hands both to a
/// table that counts them, never released and charged again.
#[derive(Debug)]
pub struct ScanColumns<'b> {
    /// Before `held`: fields drop in order, the columns first.
    columns: Vec<Vec<u64>>,
    held: nrese_exec::Reservation<&'b nrese_exec::Budget>,
}

impl<'b> ScanColumns<'b> {
    pub fn columns(&self) -> &[Vec<u64>] {
        &self.columns
    }

    /// The columns, and the charge of their capacity, for a holder that keeps it until
    /// they are freed or hands it on with them.
    pub fn into_parts(
        self,
    ) -> (
        Vec<Vec<u64>>,
        nrese_exec::Reservation<&'b nrese_exec::Budget>,
    ) {
        let Self { columns, held } = self;
        (columns, held)
    }
}

/// The groups of a walk ([`Snapshot::group_counts_in`]), each value with its number of
/// matching quads in id order, and the charge of exactly their capacity, together. Dropped,
/// the groups are freed, then their charge released.
#[derive(Debug)]
pub struct GroupCounts<'b> {
    /// Before `held`: fields drop in order, the groups first.
    counts: Vec<(TermId, u64)>,
    held: nrese_exec::Reservation<&'b nrese_exec::Budget>,
}

impl std::ops::Deref for GroupCounts<'_> {
    type Target = [(TermId, u64)];

    fn deref(&self) -> &Self::Target {
        &self.counts
    }
}

impl<'b> GroupCounts<'b> {
    /// The groups, and the charge of their capacity, for a holder that keeps it until they
    /// are freed or hands it on with them.
    pub fn into_parts(
        self,
    ) -> (
        Vec<(TermId, u64)>,
        nrese_exec::Reservation<&'b nrese_exec::Budget>,
    ) {
        let Self { counts, held } = self;
        (counts, held)
    }
}

/// The bytes `columns` hold, by capacity: what a table of them counts.
fn columns_bytes(columns: &[Vec<u64>]) -> usize {
    columns
        .iter()
        .map(|column| column.capacity() * size_of::<u64>())
        .sum()
}

/// One stack's rows as [`merge_columns`] takes them, a block of the index decoded at a time.
struct Side<'a> {
    scan: &'a crate::index::ColumnScan<'a>,
    /// Its rows decoded so far, those of `piece` included.
    decoded: usize,
    /// A column a component.
    piece: Vec<Vec<u64>>,
    /// The next row of `piece`.
    at: usize,
}

impl<'a> Side<'a> {
    fn new(scan: &'a crate::index::ColumnScan<'a>, width: usize) -> Self {
        let rows = scan.rows().min(BLOCK);
        Self {
            scan,
            decoded: 0,
            piece: (0..width).map(|_| Vec::with_capacity(rows)).collect(),
            at: 0,
        }
    }

    /// Whether a row is left, the next ones decoded where the piece is used up.
    fn has_row(&mut self) -> bool {
        if self.at == self.piece[0].len() {
            self.piece.iter_mut().for_each(Vec::clear);
            self.decoded += self.scan.decode_block(self.decoded, &mut self.piece);
            self.at = 0;
        }
        self.at < self.piece[0].len()
    }
}

/// The rows of two stacks (`components` of quads), each sorted in `permutation`'s order,
/// appended to `out` in that order: rows compared on the components by their place in the
/// order. Merged as they are decoded, so that nothing but `out` and a block of each holds
/// them. A block at a time: first which side each row comes from, then column by column its
/// values. What is left of one side alone is decoded into `out`. `stop` is asked at least once
/// in `POLL_UNITS` rows.
fn merge_columns(
    scans: [&crate::index::ColumnScan<'_>; 2],
    permutation: Permutation,
    components: &[usize],
    out: &mut [impl Column],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<(), PartStop> {
    let order = permutation.order();
    let mut keys: Vec<usize> = (0..components.len()).collect();
    keys.sort_by_key(|&c| order.iter().position(|&o| o == components[c]));
    let Some((&first, rest)) = keys.split_first() else {
        return Ok(());
    };
    let [mut left, mut right] = scans.map(|scan| Side::new(scan, components.len()));
    let mut sides = [false; 2 * BLOCK];
    while left.has_row() && right.has_row() {
        if stop() {
            return Err(PartStop::Cancelled);
        }
        let (left_first, right_first) = (&left.piece[first][..], &right.piece[first][..]);
        // Most rows differ in the first component of the order.
        let less = |a: usize, b: usize| match left_first[a].cmp(&right_first[b]) {
            std::cmp::Ordering::Equal => rest
                .iter()
                .map(|&k| left.piece[k][a].cmp(&right.piece[k][b]))
                .find(|ordering| ordering.is_ne())
                .is_some_and(std::cmp::Ordering::is_lt),
            ordering => ordering.is_lt(),
        };
        let (mut i, mut j) = (left.at, right.at);
        for side in &mut sides {
            if i == left_first.len() || j == right_first.len() {
                break;
            }
            *side = less(i, j);
            i += usize::from(*side);
            j += usize::from(!*side);
        }
        let sides = &sides[..(i - left.at) + (j - right.at)];
        for ((column, values), others) in out.iter_mut().zip(&left.piece).zip(&right.piece) {
            let (values, others) = (&values[..], &others[..]);
            let (mut a, mut b) = (left.at, right.at);
            column.append(sides.iter().map(|&from_left| {
                let value = if from_left { values[a] } else { others[b] };
                a += usize::from(from_left);
                b += usize::from(!from_left);
                value
            }));
        }
        #[cfg(any(test, all(feature = "witness", debug_assertions)))]
        crate::witness::add(crate::witness::Site::ColumnRows, sides.len() as u64);
        (left.at, right.at) = (i, j);
    }
    for side in [&left, &right] {
        for (column, piece) in out.iter_mut().zip(&side.piece) {
            column.append(piece[side.at..].iter().copied());
        }
        side.scan.decode(side.decoded, out, stop)?;
    }
    Ok(())
}

/// The stored scan's work an upper bound reads before it bounds the stored matches by their
/// runs' range lengths ([`Snapshot::upper_bound_with`]): a planner's estimate costs at most
/// this much more than its O(r log n) searches. In the engine's own tests 64, so that their
/// small stores are bounded both ways.
const BOUND_WORK: u64 = if cfg!(test) { 64 } else { 1 << 16 };

/// An account that refuses past `left` units, saying so (`over`), before its own is asked:
/// a capped read tells where its cap ended it from where its stop did.
struct Capped<'a, A: Account> {
    account: &'a mut A,
    left: u64,
    over: bool,
}

impl<A: Account> Account for Capped<'_, A> {
    fn take(&mut self, n: u64) -> bool {
        if n > self.left {
            self.over = true;
            return false;
        }
        self.left -= n;
        self.account.take(n)
    }
}

/// [`Snapshot::quads_for_pattern_in`]'s plain read: the matches in a model's stacks, asserted
/// first, one stack's scan held at a time. A `flat_map` over the stacks held two scans and
/// the stacks' iterator, all made and moved on every lookup.
struct StackScans<'a> {
    scan: QuadScan<'a>,
    /// The stack still to read once `scan` ends, with the pattern.
    then: Option<(&'a IndexVersion, QuadPattern)>,
}

impl<'a> StackScans<'a> {
    #[inline]
    fn new(data: &'a Version, model: ReadModel, pattern: QuadPattern) -> Self {
        let mut stacks = Stack::ALL
            .into_iter()
            .filter(|&stack| model.includes(stack))
            .map(|stack| data.stack(stack));
        let scan = stacks
            .next()
            .expect("every model reads a stack")
            .scan(&pattern);
        let then = stacks.next().map(|stack| (stack, pattern));
        Self { scan, then }
    }
}

impl Iterator for StackScans<'_> {
    type Item = EncodedQuad;

    #[inline]
    fn next(&mut self) -> Option<EncodedQuad> {
        loop {
            if let Some(quad) = self.scan.next() {
                return Some(quad);
            }
            let (stack, pattern) = self.then.take()?;
            self.scan = stack.scan(&pattern);
        }
    }
}

/// One of two iterators.
enum Either<L, R> {
    Left(L),
    Right(R),
}

impl<L, R> Iterator for Either<L, R>
where
    L: Iterator<Item = EncodedQuad>,
    R: Iterator<Item = EncodedQuad>,
{
    type Item = EncodedQuad;

    #[inline]
    fn next(&mut self) -> Option<EncodedQuad> {
        match self {
            Either::Left(left) => left.next(),
            Either::Right(right) => right.next(),
        }
    }
}

/// A vector search's hits, nearest first, charged to the budget it was given, and how the
/// search went ([`Snapshot::vector_search`]).
pub type VectorHits<'b> = (
    nrese_exec::ChargedVec<(TermId, f32), &'b nrese_exec::Budget>,
    crate::VectorSearchReport,
);

#[cfg(test)]
mod canonical_lifetime_tests {
    use super::*;
    use nrese_rdf::{GraphName, NamedNode};

    /// A canonical view lives no longer than its version, and is charged to the view
    /// budget while kept: once the engine and every snapshot are gone, nothing holds
    /// either and the charge is released (the view's cache once held its own version,
    /// through the equality cell the versions pass on). A view the budget refuses is made
    /// for its reader alone, which reads canonically through it.
    #[test]
    fn canonical_views_die_with_their_version() {
        let ex = |local: &str| NamedNode::new_unchecked(format!("http://example.com/{local}"));
        for (named, limit) in [(false, None), (true, None), (true, Some(1))] {
            let engine = crate::Engine::new(crate::EngineConfig::default()).unwrap();
            let views =
                Arc::new(limit.map_or_else(nrese_exec::Budget::unlimited, nrese_exec::Budget::new));
            engine.set_canonical_view_budget(Arc::clone(&views));
            let mut tx = engine.transaction();
            let rep = tx.intern(ex("Rep").as_ref().into());
            let alias = tx.intern(ex("Alias").as_ref().into());
            let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
            let same_as = tx.intern(same_as.as_ref().into());
            tx.insert(Quad::new(ex("Rep"), ex("p"), ex("o"), GraphName::DefaultGraph).as_ref());
            if named {
                tx.insert(Quad::new(ex("Alias"), ex("in"), ex("z"), ex("g")).as_ref());
            }
            tx.insert_inferred(crate::EncodedTriple {
                subject: alias,
                predicate: same_as,
                object: rep,
            });
            tx.commit().unwrap();
            engine.transaction().install(Some(same_as), None);
            let snapshot = engine.snapshot();
            let canonical = snapshot.with_canonical_equality();
            assert!(!canonical.triple_terms_name_aliases());
            let version = Arc::downgrade(&canonical.version);
            let view = canonical
                .canonical_data
                .as_ref()
                .map(|view| Arc::downgrade(view.version()));
            assert_eq!(view.is_some(), named);
            let kept = named && limit.is_none();
            assert_eq!(views.used() > 0, kept, "{named} {limit:?}");
            if named {
                let g = canonical.lookup(ex("g").as_ref().into()).unwrap();
                let pattern = QuadPattern::in_graph(g);
                let read: Vec<_> = canonical
                    .quads_for_pattern_in(ReadModel::Materialised, &pattern)
                    .collect();
                assert!(
                    read.iter().all(|q| q.subject == rep) && !read.is_empty(),
                    "{read:?}"
                );
            }
            drop((canonical, snapshot, engine));
            assert_eq!(version.strong_count(), 0, "named graphs: {named}");
            assert!(view.is_none_or(|view| view.strong_count() == 0));
            assert_eq!(
                views.used(),
                0,
                "the view's charge is released with its version"
            );
        }
    }
}

#[cfg(test)]
mod count_visiting_tests {
    use super::*;
    use crate::witness::{self, Site};
    use nrese_rdf::{GraphName, NamedNode};

    /// REAS-2, compact counts. Spec (`Snapshot::count_in_visiting`'s
    /// contract): `visit` is called before the work it counts, and nothing more is read once
    /// it returns false; a count's work is every stored position its scan passes, deleted
    /// ones included. Under equality (one class, `a sameAs b`, unrelated to the data), 4 ×
    /// `POLL_UNITS` statements `s_i p o`, then a commit deleting them, the runs kept apart:
    /// counting `? p ?` scans a long run of deleted positions. A visitor that answers "stop"
    /// at its first call: the count answers nothing, and the scan took at most `POLL_UNITS`
    /// plus one run of steps in all. Counted per position handed on, the visitor was never
    /// asked while the scan drained them.
    #[test]
    fn a_compact_count_tells_its_visitor_of_the_deleted_positions_it_passes() {
        let interval = u64::from(nrese_exec::POLL_UNITS);
        let n = 4 * interval;
        let ex = |local: &str| NamedNode::new_unchecked(format!("http://example.com/{local}"));
        // No window ever merges (an older run of any size is more than 0 times a newer
        // one): the commit after each one compacts in place without a worker, and would
        // cancel the deletions against their inserts.
        let engine = crate::Engine::new(crate::EngineConfig {
            background_maintenance: false,
            compaction: crate::CompactionPolicy {
                fanout: 0,
                inline_entry_limit: 0,
            },
            ..crate::EngineConfig::default()
        })
        .unwrap();
        let statement = |i: u64| {
            Quad::new(
                ex(&format!("s{i}")),
                ex("p"),
                ex("o"),
                GraphName::DefaultGraph,
            )
        };
        let mut tx = engine.transaction();
        let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
        let same_as = tx.intern(same_as.as_ref().into());
        let (a, b) = (
            tx.intern(ex("a").as_ref().into()),
            tx.intern(ex("b").as_ref().into()),
        );
        tx.insert_inferred(crate::EncodedTriple {
            subject: a,
            predicate: same_as,
            object: b,
        });
        for i in 0..n {
            tx.insert(statement(i).as_ref());
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for i in 0..n {
            tx.remove(statement(i).as_ref());
        }
        tx.commit().unwrap();
        engine.transaction().install(Some(same_as), None);
        let snapshot = engine.snapshot();
        let p = snapshot.lookup(ex("p").as_ref().into()).unwrap();
        let pattern = QuadPattern {
            predicate: Some(p),
            ..QuadPattern::all()
        };
        assert!(
            snapshot
                .expanding(ReadModel::Materialised, &pattern)
                .is_some(),
            "the count expands"
        );
        let before = witness::get(Site::ScanSteps);
        let counted = snapshot.count_in_visiting(ReadModel::Materialised, &pattern, &mut |_| false);
        let steps = witness::get(Site::ScanSteps) - before;
        assert!(
            steps <= 2 * interval,
            "{steps} scan steps after the visitor was first due: more than {interval} plus one \
             run of {interval}"
        );
        assert_eq!(counted, None, "a count its visitor stopped answers nothing");
    }
}

#[cfg(test)]
mod range_visiting_tests {
    use super::*;
    use crate::visit::Stopped;
    use crate::witness::{self, Site};
    use nrese_rdf::{GraphName, NamedNode};

    /// REAS-3, counted range reads. Spec (`CountedSnapshot::scan_range`'s contract, as
    /// `quads`'): with a visitor that never stops it answers what `Snapshot::scan_range_in`
    /// answers; with one that answers "stop" at its first call it answers `Stopped` and
    /// nothing else, after at most `POLL_UNITS` plus one run of steps, though the range holds
    /// 4 × `POLL_UNITS` deleted positions before its one survivor (runs kept apart).
    #[test]
    fn a_counted_range_read_stops_where_its_visitor_does() {
        let interval = u64::from(nrese_exec::POLL_UNITS);
        let n = 4 * interval;
        let ex = |local: &str| NamedNode::new_unchecked(format!("http://example.com/{local}"));
        let engine = crate::Engine::new(crate::EngineConfig {
            background_maintenance: false,
            compaction: crate::CompactionPolicy {
                fanout: 0,
                inline_entry_limit: 0,
            },
            ..crate::EngineConfig::default()
        })
        .unwrap();
        let statement = |i: u64| {
            Quad::new(
                ex("s"),
                ex("p"),
                ex(&format!("o{i:06}")),
                GraphName::DefaultGraph,
            )
        };
        let mut tx = engine.transaction();
        for i in 0..=n {
            tx.insert(statement(i).as_ref());
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for i in 0..n {
            tx.remove(statement(i).as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let p = snapshot.lookup(ex("p").as_ref().into()).unwrap();
        let pattern = QuadPattern {
            predicate: Some(p),
            ..QuadPattern::all()
        };
        let (low, high) = (
            TermId::kind_range(crate::TermKind::Iri).0,
            TermId::kind_range(crate::TermKind::BlankNode).1,
        );
        let range = (ReadModel::Asserted, Permutation::Posg);
        let plain: Vec<_> = (snapshot.scan_range_in(range.0, &pattern, range.1, low, high))
            .unwrap()
            .collect();
        let counted = snapshot.counted();
        let all: Vec<_> = (counted.scan_range(range.0, &pattern, range.1, [low, high], &|_| true))
            .unwrap()
            .collect();
        assert_eq!(all, plain.into_iter().map(Ok).collect::<Vec<_>>());
        assert_eq!(all.len(), 1, "the survivor alone");
        let before = witness::get(Site::ScanSteps);
        let stopped: Vec<_> =
            (counted.scan_range(range.0, &pattern, range.1, [low, high], &|_| false))
                .unwrap()
                .collect();
        let steps = witness::get(Site::ScanSteps) - before;
        assert_eq!(
            stopped,
            vec![Err(Stopped)],
            "a stopped read answers nothing else"
        );
        assert!(
            steps <= 2 * interval,
            "{steps} scan steps after the visitor was first due: more than {interval} plus one \
             run of {interval}"
        );
    }
}

#[cfg(test)]
mod node_count_tests {
    use super::*;
    use nrese_rdf::NamedNode;

    /// A node count is refused only where both walks, serially and one after the other, would
    /// be. Two runs of one predicate in the default graph under
    /// 6,291,584 bytes: the first, 131,072 statements of 65,538 subjects (two parts of 32,769
    /// disjoint groups) and two objects; the second, 131,075 fresh subjects and one of those
    /// objects. The subject walk's first run fits its parts' peak; walked in parts, its merge
    /// leaves the subjects' list where the second run's serial growth is refused by 16 bytes.
    /// Serially it peaks 128 bytes under the limit, and the objects' two groups fit beside
    /// its list. Answered, 196,615 nodes, no refusal recorded, nothing held after.
    #[test]
    fn a_node_count_the_serial_walks_fit_is_answered() {
        let part = crate::index::GROUP_PART as u64;
        let ex = |local: String| NamedNode::new_unchecked(format!("http://example.com/{local}"));
        // The runs kept apart: no window ever merges, and nothing is held inline.
        let engine = crate::Engine::new(crate::EngineConfig {
            background_maintenance: false,
            compaction: crate::CompactionPolicy {
                fanout: 0,
                inline_entry_limit: 0,
            },
            ..crate::EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        // Interned in order, so the ids order the subjects as their numbers do.
        let (first, second, p, objects) = {
            let id = |local: String| tx.intern(ex(local).as_ref().into());
            let first: Vec<TermId> = (0..65_538).map(|j| id(format!("s{j}"))).collect();
            let second: Vec<TermId> = (0..2 * part + 3).map(|i| id(format!("t{i}"))).collect();
            (
                first,
                second,
                id("p".into()),
                [id("o0".into()), id("o1".into())],
            )
        };
        let statement = |s, o| EncodedQuad::new(s, p, o, TermId::DEFAULT_GRAPH);
        for i in 0..2 * part {
            let subject = first[(i * 32_769 / part) as usize];
            tx.insert_encoded(statement(subject, objects[(i % 2) as usize]));
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for &subject in &second {
            tx.insert_encoded(statement(subject, objects[0]));
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let budget = nrese_exec::Budget::new(6_291_584);
        let count = snapshot.node_count_in(ReadModel::Asserted, GraphSelector::Any, &budget);
        assert_eq!(count, Ok(Some(196_615)));
        assert!(!budget.refused(), "no refusal recorded on the budget");
        assert_eq!(budget.used(), 0);
    }
}
