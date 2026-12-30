//! OWL 2 QL answers through existentials (docs/design/ql-rewriting.md): queries rewritten
//! with the tree witnesses of the QL part of the snapshot's schema, over the closure the
//! store materialised.
//!
//! [`QlRewriting`] is the store's switch and its cache of the compiled schema; the
//! rewriting of a query's basic graph patterns is `native/ql.rs`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nrese_engine::{
    Admission, AssertedIdentity, GraphSelector, OwnState, QuadPattern, ReadModel, SharedState,
    Snapshot, SnapshotIdentity, TermId,
};
use nrese_owl::ql::Tbox;
use nrese_owl::{DisjointReading, Ontology, Statement};
use nrese_rdf::{NamedNodeRef, Term, vocab};

use crate::GraphAccess;
use crate::dataset::ReadableGraphs;

pub use nrese_owl::ql::{Closure, Limits};

/// One kind and form of construct in the whole-store QL rewriting.
pub struct ConstructGroup {
    pub kind: &'static str,
    pub text: &'static str,
    pub terms: Vec<String>,
    pub count: usize,
    pub decided_by: &'static str,
}
pub use print::{PrintForm, Printed, print};
pub use text::{DEEPER, TEXT_DEPTH, reader_text};

mod print;
#[cfg(test)]
mod tests;
mod text;

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";

/// The terms of the mapping's vocabulary ([`nrese_owl::Vocabulary`], by field) the reader
/// doesn't read as schema, each for its reason. It reads every other one: a property in
/// every statement it is the predicate of, a class (capitalised) in the `rdf:type`
/// statements of its members. So a term the mapping knows is never left out unclassified
/// (I24c-2; the test `the_reader_reads_the_mapping_vocabulary` holds the list to it).
const NOT_READ: &[&str] = &[
    // How the rest is read: declarations through `rdf:type`, lists along their cells.
    "rdf_type",
    "first",
    "rest",
    "nil",
    // Entities, not schema vocabulary: their statements are assertions.
    "owl_top_object_property",
    "owl_bottom_object_property",
    "owl_top_data_property",
    "owl_bottom_data_property",
    // Individual-level, possibly large, and none adds a schema axiom: equality is read as
    // present or not ([`has_equality`]); inequality and negative assertions conclude no
    // fact, and the classes' members are data.
    "owl_same_as",
    "owl_different_from",
    "owl_all_different",
    "owl_distinct_members",
    "owl_negative_property_assertion",
    "owl_source_individual",
    "owl_assertion_property",
    "owl_target_individual",
    "owl_target_value",
    "owl_named_individual",
    "owl_thing",
    "owl_nothing",
    // The ontology header and annotations, which the mapping reads past.
    "owl_ontology",
    "owl_imports",
    "owl_axiom",
    "owl_annotation",
    "owl_annotated_source",
    "owl_annotated_property",
    "owl_annotated_target",
];

// What the reader reads, chosen at compile time from the mapping's vocabulary
// (`nrese_owl::Vocabulary::IRIS`, `vocab::DATA_IRIS`): fixed IRIs cost nothing at run time
// (#155's count found a `LazyLock` table's 4.6 KB of peak live
// bytes in every process).

/// Whether `a` and `b` are the same text (in a `const`).
const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Whether vocabulary field `field` is one of [`NOT_READ`].
const fn not_read(field: &str) -> bool {
    let mut i = 0;
    while i < NOT_READ.len() {
        if same(NOT_READ[i], field) {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether an IRI's local name is capitalised: a class, read through its members.
const fn capitalised(iri: &str) -> bool {
    let b = iri.as_bytes();
    let mut i = b.len();
    while i > 0 && b[i - 1] != b'#' && b[i - 1] != b'/' {
        i -= 1;
    }
    i < b.len() && b[i].is_ascii_uppercase()
}

/// Whether `iri` is one of the vocabulary's classes the reader reads.
const fn read_class(iri: &str) -> bool {
    let iris = nrese_owl::Vocabulary::IRIS;
    let mut i = 0;
    while i < iris.len() {
        let (field, term) = iris[i];
        if !not_read(field) && capitalised(term) && same(term, iri) {
            return true;
        }
        i += 1;
    }
    false
}

/// The IRIs the reader reads as classes (`class`) or as schema properties, the first `N`
/// of them, with how many there are. The properties take the data ranges' facets too
/// (`DATA_IRIS`, but `rdfs:Literal`: a datatype there and a class here).
const fn read_iris<const N: usize>(class: bool) -> ([&'static str; N], usize) {
    let iris = nrese_owl::Vocabulary::IRIS;
    let data = nrese_owl::vocab::DATA_IRIS;
    let mut out = [""; N];
    let mut n = 0;
    let mut i = 0;
    while i < iris.len() {
        let (field, iri) = iris[i];
        if !not_read(field) && capitalised(iri) == class {
            if n < N {
                out[n] = iri;
            }
            n += 1;
        }
        i += 1;
    }
    let mut j = 0;
    while !class && j < data.len() {
        if !read_class(data[j]) {
            if n < N {
                out[n] = data[j];
            }
            n += 1;
        }
        j += 1;
    }
    (out, n)
}

/// The schema properties read, in every graph.
const READ_PROPERTIES: [&str; read_iris::<0>(false).1] = read_iris(false).0;
/// The classes whose members' `rdf:type` statements are read.
const READ_CLASSES: [&str; read_iris::<0>(true).1] = read_iris(true).0;

/// The list-valued properties whose lists are read, by the vocabulary's fields.
const LISTS: &[&str] = &[
    "owl_intersection_of",
    "owl_union_of",
    "owl_disjoint_union_of",
    "owl_property_chain_axiom",
    "owl_has_key",
    "owl_one_of",
    "owl_members",
    "owl_on_properties",
    "owl_with_restrictions",
];

/// [`LISTS`]' IRIs; a field the vocabulary lacks fails the build.
const LIST_IRIS: [&str; LISTS.len()] = {
    let mut out = [""; LISTS.len()];
    let mut i = 0;
    while i < LISTS.len() {
        out[i] = nrese_owl::Vocabulary::iri(LISTS[i]);
        i += 1;
    }
    out
};

/// What the QL rewriting did to one query (EXPLAIN, and with every answer).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QlReport<C = crate::Completeness> {
    /// Basic graph patterns rewritten.
    pub patterns: usize,
    /// Whether triples of several patterns that share a blank node were gathered into one first
    /// ([`crate::QueryOptions::gathered`]).
    pub gathered: bool,
    /// Tree witnesses not folded: the data has their tree wherever they would fold, so
    /// they add no answer (design §3).
    pub realised: usize,
    /// Questions asked of the data for that (not those its cache answered).
    pub checks: usize,
    /// Their tree witnesses.
    pub witnesses: usize,
    /// Branches of their unions.
    pub branches: usize,
    /// Triple patterns of their rewritings, alternatives counted.
    pub atoms: usize,
    /// The bounds reached ([`Limits`]): those patterns ran as written.
    pub limits: Vec<&'static str>,
    /// Whether answers through anonymous individuals may be missing (reasons from `ql`).
    pub completeness: C,
}

/// A store's QL rewriting: what its closure applies, the bounds, and the schema compiled
/// for the last snapshots read (one per reader's graph access, design §1).
#[derive(Debug)]
pub struct QlRewriting {
    closure: Closure,
    limits: Limits,
    /// Shared with the rewritings made from this one ([`Self::without_probes`]).
    cached: Arc<Mutex<Vec<Cached>>>,
    /// Whether the data has a witness's tree wherever it folds, per probe, for one
    /// snapshot view (design §3): this rewriting's own.
    realised: Mutex<(Option<SnapshotIdentity>, Probes)>,
    /// The latest commits' changes to memberships of class expressions
    /// ([`Self::note_commit`]), oldest first, at most [`NOTES`]; shared as `cached` is.
    notes: Arc<Mutex<std::collections::VecDeque<Note>>>,
}

/// Schemas compiled for different readers kept at once.
const READERS: usize = 8;

/// Commits whose membership changes are kept ([`QlRewriting::note_commit`]).
const NOTES: usize = 64;

/// Membership changes a commit's note holds at most; past it, every expression is read
/// again.
const TOUCHED: usize = 1024;

/// One change a commit made to a membership of a class expression (`touched_expressions`):
/// the `rdf:type` statement asserted or retracted, its object the expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MembershipChange {
    statement: nrese_owl::Statement,
    added: bool,
}

/// One commit's changes to memberships, from one asserted state to the next (`None`: too
/// many, or unknown: every expression is read again).
#[derive(Debug)]
struct Note {
    from: AssertedIdentity,
    to: AssertedIdentity,
    changes: Option<Vec<MembershipChange>>,
}

/// What a cached schema's memberships were read at: reused only for the same asserted
/// statements by the same ids (equality and canonical mode), notes leading from it.
#[derive(Debug)]
struct Members {
    at: AssertedIdentity,
    equality: Option<TermId>,
    canonical: bool,
    /// Whether each expression has a member ([`member_of`]).
    of: HashMap<u64, bool>,
}

#[derive(Debug)]
struct Cached {
    /// The graphs the schema was read from: every graph (`None`), or a reader's who sees
    /// only the inferences its graphs support.
    access: Option<GraphAccess>,
    /// The exact snapshot view it was read from, including pending changes and masks.
    key: SnapshotIdentity,
    /// The [`Snapshot::shared_bound`] of the snapshot its TBox was last compiled on: in a
    /// store's entry, every dictionary id the TBox holds is below it (a private version's
    /// own entry may also hold its overlay's own ids, at or past it).
    bound: u64,
    /// The schema without its memberships, in the reader's graphs ([`read_core`]): what a
    /// new snapshot's must equal for the entry to stand. Equality is linear in its size, as
    /// hashing was; a hash collision must never select another TBox.
    core: Box<[nrese_owl::Statement]>,
    /// The class expressions `core` makes, sorted.
    expressions: Box<[u64]>,
    /// Compilation also needs the dictionary's id of Thing, even if no schema axiom
    /// mentions it. Ordinary data can introduce that id without changing the schema.
    thing: Option<nrese_owl::Term>,
    /// Whether the snapshot asserts an equality of individuals, in any graph
    /// ([`has_equality`]).
    equality: bool,
    tbox: Arc<Tbox>,
    /// Each expression's membership in the compiled schema, for the next snapshot's read.
    members: Members,
}

impl Cached {
    /// The schema it was compiled from: `core`, with the members.
    #[cfg(test)]
    fn schema(&self, snapshot: &Snapshot) -> Vec<nrese_owl::Statement> {
        with_members(snapshot, &self.core, &self.expressions, |e| {
            self.members.of[&e]
        })
    }
}

impl QlRewriting {
    /// Rewriting over a closure that applies what `closure` says, with the default bounds.
    pub fn new(closure: Closure) -> Self {
        Self {
            closure,
            limits: Limits::default(),
            cached: Arc::default(),
            realised: Mutex::new((None, Probes::default())),
            notes: Arc::default(),
        }
    }

    /// This rewriting with no answers of what the data has (design §3): its compiled schemas
    /// and its notes of commits are shared with `self`, its answers are its own and none yet.
    /// What a store's publication takes where the rewriting starts anew, while publications
    /// made before keep `self` and its answers.
    pub fn without_probes(&self) -> Self {
        Self {
            closure: self.closure,
            limits: self.limits,
            cached: Arc::clone(&self.cached),
            realised: Mutex::new((None, Probes::default())),
            notes: Arc::clone(&self.notes),
        }
    }

    /// Commits `tx` with its note (`Self::note_commit`), which is in before the commit
    /// publishes: no reader sees the new snapshot without it, so none reads every
    /// expression again for it (P2-C1, 8 Nov: noted after publication, 40-48 of about 340
    /// new snapshots a run were read fresh). A commit that fails leaves a note to an
    /// asserted state no snapshot has, which nothing follows.
    pub fn commit(
        &self,
        tx: nrese_engine::Transaction<'_>,
    ) -> nrese_engine::EngineResult<nrese_engine::CommitSummary> {
        self.note_commit(
            tx.base().asserted_identity(),
            tx.asserted_identity_after(),
            touched_expressions(&tx),
        );
        tx.commit()
    }

    /// Notes a commit from asserted state `from` to `to` that made the membership
    /// `changes` (`None`: unknown or too many; [`touched_expressions`]): the next schema
    /// read keeps every membership those changes leave as it was. A write without a note
    /// makes the next read scan every expression.
    ///
    /// It replaces a note from `from`: a single writer commits from a state once, so an
    /// earlier note from it is of a commit that never published.
    fn note_commit(
        &self,
        from: AssertedIdentity,
        to: AssertedIdentity,
        changes: Option<Vec<MembershipChange>>,
    ) {
        if from == to {
            return;
        }
        let mut notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        notes.retain(|n| n.from != from);
        if notes.len() == NOTES {
            notes.pop_front();
        }
        notes.push_back(Note { from, to, changes });
    }

    /// The membership changes between asserted states `from` and `to`, in commit order:
    /// `Some` where notes lead from one to the other, `None` (every expression) otherwise.
    fn changes_between(
        &self,
        from: AssertedIdentity,
        to: AssertedIdentity,
    ) -> Option<Vec<MembershipChange>> {
        let notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        let mut at = from;
        while at != to {
            let note = notes.iter().find(|n| n.from == at)?;
            out.extend(note.changes.as_ref()?.iter().copied());
            at = note.to;
        }
        Some(out)
    }

    /// Whether the data `snapshot` reads, as a query in `mode` reads it, has the tree of
    /// probe `key` wherever it folds, memoised per view, mode and probe (`None`: not asked,
    /// the query's questions spent; `false` then, and nothing kept). Only a published
    /// snapshot's answer is kept by the store (published-only admission); any other's by its own version
    /// alone (dictionary 3.0c). Concurrent misses may compute independently; the query
    /// itself runs outside the lock.
    pub(crate) fn realised(
        &self,
        snapshot: &Snapshot,
        mode: ProbeMode,
        key: &str,
        compute: impl FnOnce() -> Option<bool>,
    ) -> bool {
        let identity = snapshot.identity();
        match snapshot.admission() {
            Admission::Shared(state) => {
                {
                    let cache = self.realised.lock().unwrap_or_else(|p| p.into_inner());
                    if cache.0 == Some(identity)
                        && let Some(known) = cache.1.get(mode, key)
                    {
                        return known;
                    }
                }
                // Computed without the lock: the check is a query of its own.
                let Some(known) = compute() else {
                    return false;
                };
                self.remember(&state, mode, key, known);
                known
            }
            Admission::Own(own) => {
                let mine = own.get_or_insert_with(QlOwn::default);
                {
                    let probes = mine.probes.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(known) = probes.get(&identity).and_then(|p| p.get(mode, key)) {
                        return known;
                    }
                }
                let Some(known) = compute() else {
                    return false;
                };
                let mut probes = mine.probes.lock().unwrap_or_else(|p| p.into_inner());
                probes.entry(identity).or_default().insert(mode, key, known);
                known
            }
        }
    }

    /// Keeps probe `key`'s answer in `mode` for the published snapshot `state` gives,
    /// replacing another view's probes.
    fn remember(&self, state: &SharedState<'_>, mode: ProbeMode, key: &str, known: bool) {
        let identity = state.snapshot().identity();
        let mut cache = self.realised.lock().unwrap_or_else(|p| p.into_inner());
        if cache.0 != Some(identity) {
            *cache = (Some(identity), Probes::default());
        }
        cache.1.insert(mode, key, known);
    }

    /// The same with other bounds (tests make them small).
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// What the closure it rewrites over applies.
    pub fn closure(&self) -> Closure {
        self.closure
    }

    /// What decides its rewritings besides the snapshot's TBox, as numbers for the result
    /// cache's key of an answer: the closure and every bound, read from the fields where
    /// the key is written (no text is made). The key's test builds both field by field, so
    /// a field added to either fails it until it is written here too; a field added to the
    /// rewriting itself doesn't compile here until it is written or named as derived.
    pub(crate) fn fingerprint(&self) -> [u64; 10] {
        // The compiled schemas, probes and commit notes follow from the snapshots read, which
        // a key holds: no part of a key.
        let Self {
            closure,
            limits: l,
            cached: _,
            realised: _,
            notes: _,
        } = self;
        let n = |v: usize| v as u64;
        [
            u64::from(closure.lists),
            n(l.existential_vars),
            n(l.candidates),
            n(l.witnesses),
            n(l.branches),
            n(l.size),
            n(l.work),
            n(l.query_work),
            n(l.checks),
            l.check_rows,
        ]
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The QL part of `snapshot`'s schema, compiled. Read once per snapshot, and compiled
    /// only when the schema or compiler vocabulary changes; other data commits reuse it.
    ///
    /// Graph access (design §1) matches what the reader sees of the RL closure: a reader
    /// who sees only the inferences its graphs support (`inferred = "supported"`) gets the
    /// schema of those graphs only; one who sees every inference (`"visible"`) the whole
    /// schema, as the closure it reads was computed with it.
    ///
    /// Only a published snapshot changes what the store keeps (published-only admission). Any other keeps
    /// what it reads in its own version (dictionary 3.0c), so a pending
    /// snapshot read again reads its schema once, and the store's entries stay as they were.
    pub(crate) fn tbox(&self, snapshot: &Snapshot, access: Option<&GraphAccess>) -> Arc<Tbox> {
        self.tbox_within(snapshot, access, &nrese_exec::Envelope::unlimited())
    }

    /// [`Self::tbox`], the list of a reader's graphs charged to `memory`.
    pub(crate) fn tbox_within(
        &self,
        snapshot: &Snapshot,
        access: Option<&GraphAccess>,
        memory: &nrese_exec::Envelope,
    ) -> Arc<Tbox> {
        let graphs = access.filter(|a| a.inferred_by_support).map(|access| {
            // Without the request's stop: a schema cut short by one would be kept.
            let resources = crate::Resources {
                memory: memory.clone(),
                ..Default::default()
            };
            ReadableGraphs::new(snapshot, access, resources)
        });
        match snapshot.admission() {
            Admission::Shared(state) => self.shared_tbox(&state, graphs.as_ref()),
            Admission::Own(own) => self.own_tbox(&own, graphs.as_ref()),
        }
    }

    /// The constructs of the whole-store TBox, grouped independently of query reach.
    pub fn constructs(&self, snapshot: &Snapshot) -> Vec<ConstructGroup> {
        let tbox = self.tbox(snapshot, None);
        let mut groups = std::collections::BTreeMap::new();
        for hazard in tbox.constructs() {
            let kind = hazard.kind();
            let text = hazard.construct();
            let group = groups
                .entry((kind, text))
                .or_insert_with(|| ConstructGroup {
                    kind,
                    text,
                    terms: Vec::new(),
                    count: 0,
                    decided_by: hazard.decided_by(),
                });
            group.count += 1;
            if hazard.decided_by() != "owl2-dl" {
                group.decided_by = hazard.decided_by();
            }
            if let Some(term) = hazard
                .term()
                .filter(|&id| !is_stand_in(id))
                .and_then(|id| snapshot.decode(TermId::from_raw(id)))
            {
                group.terms.push(match term {
                    Term::NamedNode(iri) => iri.into_string(),
                    term => term.to_string(),
                });
            }
        }
        groups
            .into_values()
            .map(|mut group| {
                group.terms.sort_unstable();
                group.terms.dedup();
                group
            })
            .collect()
    }

    /// [`Self::tbox`] of the published snapshot `state` gives, kept in the store's entries.
    fn shared_tbox(
        &self,
        state: &SharedState<'_>,
        graphs: Option<&ReadableGraphs<'_>>,
    ) -> Arc<Tbox> {
        let access = graphs.map(|graphs| graphs.access);
        let snapshot = state.snapshot();
        let key = snapshot.identity();
        let mut cached = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        let at = cached.iter().position(|c| c.access.as_ref() == access);
        if let Some(c) = at.map(|i| &cached[i]).filter(|c| c.key == key) {
            return Arc::clone(&c.tbox);
        }
        // A snapshot bounds its dictionary reads, so an identity hit above needs no
        // lookup. Across identities, unchanged statements alone are not sufficient.
        let Schema {
            thing,
            core,
            equality,
        } = Schema::of(snapshot, graphs);
        let asserted = snapshot.asserted_identity();
        // An entry of this reader whose core and view mode are this snapshot's, with notes
        // from its memberships' asserted state to this one: its memberships are brought
        // forward by the noted changes, in place (P2-C1 probes, 8 Nov: rebuilding every
        // expression's took 188 us a snapshot, rescanning each touched one 1 us). What the
        // schema keeps of an expression is whether it has a member ([`member_of`]), so the
        // schema holds what a fresh read would.
        if let Some(i) = at {
            let c = &mut cached[i];
            let changes = (c.thing == thing
                && c.equality == equality
                && c.members.equality == key.equality
                && c.members.canonical == key.canonical
                && *c.core == *core)
                .then(|| self.changes_between(c.members.at, asserted))
                .flatten();
            if let Some(changes) = changes {
                return self.bring_forward(state, c, changes, &core, graphs);
            }
        }
        // Otherwise every expression's membership, read afresh.
        let (expressions, members) = fresh_members(snapshot, &core, graphs);
        let schema = Schema {
            thing,
            core,
            equality,
        };
        if let Some(c) = at
            .map(|i| &mut cached[i])
            .filter(|c| schema.reuses(c, &members))
        {
            rekey(state, c, members);
            return Arc::clone(&c.tbox);
        }
        let tbox = self.compile_read(snapshot, &schema, &expressions, &members);
        admit(
            state,
            &mut cached,
            at,
            schema.entry(
                access,
                key,
                snapshot.shared_bound(),
                expressions,
                members,
                Arc::clone(&tbox),
            ),
        );
        tbox
    }

    /// [`Self::tbox`] of the unpublished snapshot `own` gives, kept in its version alone.
    /// An entry is this rewriting's (its closure), its reader's and its view's: views of one
    /// version in other equality modes share the slot, never an entry. A first read reuses
    /// a TBox its schema matches, the version's or the store's (read only), or compiles. A
    /// private snapshot reads only the store's entries compiled at or below its overlay's
    /// start ([`Snapshot::shared_bound`]): above it, a publication after the overlay opened
    /// gives its new terms the overlay's own numbers.
    ///
    /// The version's entries are locked only to look up and to install: the schema is read
    /// and compiled outside the lock (DICT2, 9 Nov), and a read of the same view installed
    /// meanwhile stands.
    fn own_tbox(&self, own: &OwnState<'_>, graphs: Option<&ReadableGraphs<'_>>) -> Arc<Tbox> {
        let access = graphs.map(|graphs| graphs.access);
        let snapshot = own.snapshot();
        let key = snapshot.identity();
        let mine = own.get_or_insert_with(QlOwn::default);
        let ours = |(closure, c): &&(Closure, Cached)| {
            *closure == self.closure && c.access.as_ref() == access
        };
        let exact = |entries: &[(Closure, Cached)]| {
            entries
                .iter()
                .filter(ours)
                .find(|(_, c)| c.key == key)
                .map(|(_, c)| Arc::clone(&c.tbox))
        };
        if let Some(tbox) = exact(&mine.entries.lock().unwrap_or_else(|p| p.into_inner())) {
            return tbox;
        }
        let schema = Schema::of(snapshot, graphs);
        let (expressions, members) = fresh_members(snapshot, &schema.core, graphs);
        let kept = mine
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(ours)
            .map(|(_, c)| c)
            .find(|c| schema.reuses(c, &members))
            .map(|c| Arc::clone(&c.tbox));
        let reused = kept.or_else(|| {
            let shared = self.cached.lock().unwrap_or_else(|p| p.into_inner());
            shared
                .iter()
                .filter(|c| c.access.as_ref() == access)
                .filter(|c| !snapshot.is_private() || c.bound <= snapshot.shared_bound())
                .find(|c| schema.reuses(c, &members))
                .map(|c| Arc::clone(&c.tbox))
        });
        let tbox =
            reused.unwrap_or_else(|| self.compile_read(snapshot, &schema, &expressions, &members));
        let mut entries = mine.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(installed) = exact(&entries) {
            return installed;
        }
        if entries.len() == READERS {
            entries.remove(0);
        }
        let bound = snapshot.shared_bound();
        let entry = schema.entry(access, key, bound, expressions, members, Arc::clone(&tbox));
        entries.push((self.closure, entry));
        tbox
    }

    /// The TBox of a schema read afresh: `schema`'s core with `members`.
    fn compile_read(
        &self,
        snapshot: &Snapshot,
        schema: &Schema,
        expressions: &[u64],
        members: &Members,
    ) -> Arc<Tbox> {
        #[cfg(test)]
        building();
        let statements = with_members(snapshot, &schema.core, expressions, |e| members.of[&e]);
        Arc::new(compile(
            snapshot,
            &statements,
            self.closure,
            schema.thing,
            schema.equality,
        ))
    }

    /// Brings entry `c`'s memberships forward to the published snapshot `state` gives, by
    /// the noted `changes`, in commit order: each change to an expression is replayed on
    /// whether the entry holds it present ([`replay`]), and an expression a member is
    /// removed from is read again, once, as a fresh read reads it ([`member_of`]). The TBox
    /// is compiled again where an expression's presence changed (design §7). Its `thing`,
    /// equality flag and `core` are the snapshot's.
    fn bring_forward(
        &self,
        state: &SharedState<'_>,
        c: &mut Cached,
        changes: Vec<MembershipChange>,
        core: &[nrese_owl::Statement],
        graphs: Option<&ReadableGraphs<'_>>,
    ) -> Arc<Tbox> {
        let snapshot = state.snapshot();
        // By the grant: the list has no graph the changes emptied.
        let keep = |graph: u64| {
            let graph = TermId::from_raw(graph);
            graphs.is_none_or(|own| own.access.patterns.allows_id(snapshot, graph))
        };
        // Each expression of the core the changes touch, with whether a fresh read finds it
        // present after them, `None` where only a scan says; a change to any other node is
        // nothing the schema reads.
        let mut replayed: HashMap<u64, Option<bool>> = HashMap::new();
        for change in &changes {
            let node = change.statement.triple[2];
            let Some(&held) = c.members.of.get(&node) else {
                continue;
            };
            #[cfg(any(test, all(feature = "witness", debug_assertions)))]
            count(&EXPRESSIONS_WALKED, 1);
            let next = match replayed.get(&node) {
                Some(None) => continue,
                Some(&Some(now)) => replay(now, change, &keep),
                None => replay(held, change, &keep),
            };
            replayed.insert(node, next);
        }
        // Read and compiled first, then written: a read that fails on the way (a panic the
        // server isolates) leaves the entry as it found it, never keyed to a TBox of other
        // memberships.
        let read: HashMap<u64, bool> = replayed
            .into_iter()
            .map(|(node, next)| {
                (
                    node,
                    next.unwrap_or_else(|| member_of(snapshot, node, graphs)),
                )
            })
            .collect();
        let changed = read.iter().any(|(node, next)| c.members.of[node] != *next);
        let tbox = changed.then(|| {
            let statements = with_members(snapshot, core, &c.expressions, |e| {
                *read.get(&e).unwrap_or(&c.members.of[&e])
            });
            Arc::new(compile(
                snapshot,
                &statements,
                self.closure,
                c.thing,
                c.equality,
            ))
        });
        c.members.of.extend(read);
        c.key = snapshot.identity();
        c.members.at = snapshot.asserted_identity();
        if let Some(tbox) = tbox {
            c.tbox = tbox;
            c.bound = snapshot.shared_bound();
        }
        Arc::clone(&c.tbox)
    }
}

/// What an unpublished version keeps of the QL rewriting for its own readers (dictionary
/// 3.0c), dropped with the version: the schema entries of every rewriting
/// (by its closure) that read it, at most [`READERS`], and each view's probes.
#[derive(Debug, Default)]
struct QlOwn {
    entries: Mutex<Vec<(Closure, Cached)>>,
    probes: Mutex<HashMap<SnapshotIdentity, Probes>>,
}

/// What, besides the view and its text, decides a probe's answer: the query options that
/// change what an ASK means. Neither the view's identity nor the
/// probe's text says them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ProbeMode {
    union_default_graph: bool,
    geosparql_stated_only: bool,
    equality_canonical: bool,
}

impl ProbeMode {
    /// The mode of a probe asked with `options`. Every option is named: one added to
    /// [`crate::QueryOptions`] doesn't compile here until it is sorted into the mode or
    /// out of it.
    pub(crate) fn of(options: &crate::QueryOptions) -> Self {
        let crate::QueryOptions {
            // What the default graph is, and whether relations are computed: an ASK's
            // answer.
            union_default_graph,
            geosparql_stated_only,
            // A term the probe names stands for its identity class.
            equality_canonical,
            // Fixed for every probe by the rewriting's applicability (`ql_rewriting`) and
            // its data check: no dataset, the materialised statements, no pre-bound
            // variables, no access restriction, no rewriting of the probe itself.
            dataset: _,
            read_model: _,
            pre_bound: _,
            access: _,
            ql: _,
            // The same answers, by other means or bounds.
            resources: _,
            as_written: _,
            equality_closed: _,
            equality_early_expansion: _,
            cross_chunk_rows: _,
            stream_rows: _,
            index_joins: _,
            gathered: _,
            // Nothing a probe's triple patterns read: federation, search, the result cache.
            services: _,
            search_scope: _,
            result_cache: _,
            pin: _,
        } = options;
        Self {
            union_default_graph: *union_default_graph,
            geosparql_stated_only: *geosparql_stated_only,
            equality_canonical: *equality_canonical,
        }
    }
}

/// One view's probe answers, by mode ([`ProbeMode`]), then by probe.
/// And the bytes they take, each counted as its key's length and [`PROBE_ENTRY`] bytes: at
/// most [`PROBE_BYTES`], past which they are all dropped; an answer past it alone is never
/// kept (docs/design/ql-rewriting.md §2).
#[derive(Debug, Default)]
pub(crate) struct Probes(HashMap<ProbeMode, HashMap<String, bool>>, usize);

const PROBE_BYTES: usize = 4 << 20;
const PROBE_ENTRY: usize = 48;

/// [`Probes::all`]: each probe's answer, with its mode and its query, sorted.
#[cfg(test)]
pub(crate) type ProbeAnswers = Vec<((ProbeMode, String), bool)>;

impl Probes {
    fn get(&self, mode: ProbeMode, key: &str) -> Option<bool> {
        self.0.get(&mode)?.get(key).copied()
    }

    fn insert(&mut self, mode: ProbeMode, key: &str, known: bool) {
        let bytes = key.len() + PROBE_ENTRY;
        if bytes > PROBE_BYTES {
            // Past the cap alone: not kept, so asked again when next needed.
            return;
        }
        if self.1 + bytes > PROBE_BYTES {
            // A dropped answer is asked again when next needed, never guessed.
            *self = Self::default();
        }
        let kept = self.0.entry(mode).or_default();
        if kept.insert(key.to_owned(), known).is_none() {
            self.1 += bytes;
        }
    }

    /// Every answer, with its mode.
    #[cfg(test)]
    pub(crate) fn all(&self) -> ProbeAnswers {
        let mut out: Vec<_> = self
            .0
            .iter()
            .flat_map(|(&mode, probes)| probes.iter().map(move |(k, &v)| ((mode, k.clone()), v)))
            .collect();
        out.sort();
        out
    }
}

/// What decides a snapshot's compiled TBox besides its memberships ([`Cached`]'s checks).
struct Schema {
    thing: Option<nrese_owl::Term>,
    core: Vec<nrese_owl::Statement>,
    equality: bool,
}

impl Schema {
    fn of(snapshot: &Snapshot, graphs: Option<&ReadableGraphs<'_>>) -> Self {
        Self {
            thing: snapshot
                .lookup(nrese_rdf::vocab::owl::THING.into())
                .map(TermId::raw),
            core: read_core(snapshot, graphs),
            equality: has_equality(snapshot, graphs),
        }
    }

    /// Whether entry `c`'s TBox is this schema's with `members`: what the TBox reads of
    /// them is which expressions have one (design §7, [`with_members`]).
    fn reuses(&self, c: &Cached, members: &Members) -> bool {
        c.thing == self.thing
            && c.equality == self.equality
            && *c.core == *self.core
            && c.members.of == members.of
    }

    fn entry(
        self,
        access: Option<&GraphAccess>,
        key: SnapshotIdentity,
        bound: u64,
        expressions: Vec<u64>,
        members: Members,
        tbox: Arc<Tbox>,
    ) -> Cached {
        Cached {
            access: access.cloned(),
            key,
            bound,
            core: self.core.into_boxed_slice(),
            expressions: expressions.into_boxed_slice(),
            thing: self.thing,
            equality: self.equality,
            tbox,
            members,
        }
    }
}

/// The class expressions of `core` and each one's membership in `snapshot`, read afresh,
/// in a reader's `graphs` (`None`: every graph).
fn fresh_members(
    snapshot: &Snapshot,
    core: &[nrese_owl::Statement],
    graphs: Option<&ReadableGraphs<'_>>,
) -> (Vec<u64>, Members) {
    #[cfg(test)]
    building();
    let expressions = expressions_of(snapshot, core);
    #[cfg(any(test, all(feature = "witness", debug_assertions)))]
    count(&EXPRESSIONS_WALKED, expressions.len());
    let of = expressions
        .iter()
        .map(|&node| (node, member_of(snapshot, node, graphs)))
        .collect();
    let key = snapshot.identity();
    let members = Members {
        at: snapshot.asserted_identity(),
        equality: key.equality,
        canonical: key.canonical,
        of,
    };
    (expressions, members)
}

/// Entry `c` stands for the published snapshot `state` gives, with its `members`: what
/// the TBox reads of them is unchanged.
fn rekey(state: &SharedState<'_>, c: &mut Cached, members: Members) {
    c.key = state.snapshot().identity();
    c.members = members;
}

/// Keeps `entry` for the published snapshot `state` gives, in place of its reader's entry
/// at `at`, evicting the oldest past [`READERS`].
fn admit(state: &SharedState<'_>, cached: &mut Vec<Cached>, at: Option<usize>, entry: Cached) {
    if let Some(i) = at {
        cached.remove(i);
    }
    if cached.len() == READERS {
        cached.remove(0);
    }
    cached.push(Cached {
        key: state.snapshot().identity(),
        ..entry
    });
}

/// Whether the schema's graphs assert an equality of individuals (`owl:sameAs`).
fn has_equality(snapshot: &Snapshot, graphs: Option<&ReadableGraphs<'_>>) -> bool {
    iri(snapshot, OWL, "sameAs").is_some_and(|same_as| {
        let mut stated = QuadPattern::all();
        stated.predicate = Some(same_as);
        match graphs {
            None => (snapshot.quads_for_pattern_in(ReadModel::Asserted, &stated))
                .next()
                .is_some(),
            Some(own) => own.asserts(&stated),
        }
    })
}

/// The membership changes `tx` makes: the `rdf:type` statements with a blank object it
/// asserts or retracts (`None` past [`TOUCHED`], or where `rdf:type` is new to it), for
/// [`QlRewriting::note_commit`]. Costs the transaction's changes.
fn touched_expressions(tx: &nrese_engine::Transaction<'_>) -> Option<Vec<MembershipChange>> {
    let Some(rdf_type) = iri(tx.base(), RDF, "type") else {
        // No `rdf:type` term before it: every statement it adds may be one.
        return tx.inserted().next().is_none().then(Vec::new);
    };
    let mut out: Vec<MembershipChange> = Vec::new();
    let changes = tx
        .inserted()
        .map(|q| (q, true))
        .chain(tx.deleted().map(|q| (q, false)));
    for (quad, added) in changes {
        if quad.predicate == rdf_type && quad.object.kind() == nrese_engine::TermKind::BlankNode {
            out.push(MembershipChange {
                statement: nrese_owl::Statement {
                    triple: [quad.subject.raw(), quad.predicate.raw(), quad.object.raw()],
                    graph: quad.graph.raw(),
                },
                added,
            });
            if out.len() > TOUCHED {
                return None;
            }
        }
    }
    // Removals first; the order changes no presence, since a removal in a graph the reader
    // reads has the expression read again whatever follows ([`replay`]).
    out.sort_by_key(|c| c.added);
    Some(out)
}

fn iri(snapshot: &Snapshot, namespace: &str, local: &str) -> Option<TermId> {
    named(snapshot, &format!("{namespace}{local}"))
}

fn named(snapshot: &Snapshot, iri: &str) -> Option<TermId> {
    snapshot.lookup(NamedNodeRef::new_unchecked(iri).into())
}

/// The asserted statements of the schema, in every graph, sorted: the schema properties',
/// the declarations', the cells of the lists they name, and per class expression with a
/// member, a stand-in's membership ([`with_members`]).
fn schema_statements(snapshot: &Snapshot) -> Vec<nrese_owl::Statement> {
    let core = read_core(snapshot, None);
    let expressions = expressions_of(snapshot, &core);
    with_members(snapshot, &core, &expressions, |e| {
        member_of(snapshot, e, None)
    })
}

#[cfg(any(test, all(feature = "witness", debug_assertions)))]
thread_local! {
    /// What schema reads did on this thread (the reuse tests count it): memberships
    /// scanned and the rows those scans visited, expressions walked, membership statements
    /// written into a schema, TBoxes compiled.
    static MEMBER_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MEMBER_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXPRESSIONS_WALKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MEMBERS_WRITTEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, all(feature = "witness", debug_assertions)))]
fn count(cell: &'static std::thread::LocalKey<std::cell::Cell<usize>>, n: usize) {
    cell.set(cell.get() + n);
}

/// What schema reads did on this thread since this was last asked, then nothing: expressions
/// walked and TBoxes compiled (other crates' tests, debug builds only).
#[cfg(any(test, all(feature = "witness", debug_assertions)))]
pub fn take_schema_work() -> (usize, usize) {
    (EXPRESSIONS_WALKED.take(), COMPILES.take())
}

#[cfg(test)]
thread_local! {
    /// Called on this thread as a schema read starts its membership build or its compile
    /// (the lock tests look at which locks are held then).
    static BUILDING: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Called on this thread as a TBox compile starts (a test makes the compile fail).
    static COMPILING: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn building() {
    BUILDING.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
}

/// Whether a fresh read finds an expression present ([`member_of`]) after `change`, from
/// `now`, whether it was before; `None` where only a scan says: a member removed. A member
/// in a graph `keep` leaves out changes nothing; an added one makes it present.
fn replay(now: bool, change: &MembershipChange, keep: &dyn Fn(u64) -> bool) -> Option<bool> {
    match (keep(change.statement.graph), change.added) {
        (false, _) => Some(now),
        (true, true) => Some(true),
        (true, false) => None,
    }
}

/// The schema without its memberships, sorted, in a reader's `graphs` (`None`:
/// every graph): the schema properties', the declarations', and the cells of the lists
/// they name, along every `rdf:rest` of each cell.
fn read_core(
    snapshot: &Snapshot,
    graphs: Option<&ReadableGraphs<'_>>,
) -> Vec<nrese_owl::Statement> {
    let mut out = Vec::new();
    let scan = |pattern: QuadPattern, out: &mut Vec<nrese_owl::Statement>| {
        let statement = |q: nrese_engine::EncodedQuad| nrese_owl::Statement {
            triple: [q.subject.raw(), q.predicate.raw(), q.object.raw()],
            graph: q.graph.raw(),
        };
        let every = || snapshot.quads_for_pattern_in(ReadModel::Asserted, &pattern);
        match graphs {
            None => out.extend(every().map(statement)),
            Some(own) => out.extend(own.stated(pattern).map(statement)),
        }
    };
    let pattern = |predicate: TermId, object: Option<TermId>| QuadPattern {
        subject: None,
        predicate: Some(predicate),
        object,
        graph: GraphSelector::Any,
    };
    for p in READ_PROPERTIES.iter().filter_map(|p| named(snapshot, p)) {
        scan(pattern(p, None), &mut out);
    }
    let lookup = |term: NamedNodeRef<'_>| snapshot.lookup(term.into());
    if let Some(rdf_type) = lookup(vocab::rdf::TYPE) {
        for class in READ_CLASSES.iter().filter_map(|c| named(snapshot, c)) {
            scan(pattern(rdf_type, Some(class)), &mut out);
        }
    }
    // The lists: from each head, `rdf:first` and every `rdf:rest` along the cells, so the
    // mapping reads one set of statements whatever the cells' ids. Whichever of the two has
    // an id: a graph the reader can't read may be all that gives the other one.
    let (first, rest) = (lookup(vocab::rdf::FIRST), lookup(vocab::rdf::REST));
    if first.is_some() || rest.is_some() {
        let mut cells: Vec<u64> = LIST_IRIS
            .iter()
            .filter_map(|p| named(snapshot, p))
            .flat_map(|p| {
                out.iter()
                    .filter(move |s| s.triple[1] == p.raw())
                    .map(|s| s.triple[2])
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        while let Some(cell) = cells.pop() {
            if TermId::from_raw(cell).kind() != nrese_engine::TermKind::BlankNode
                || !seen.insert(cell)
            {
                continue;
            }
            for predicate in [first, rest].into_iter().flatten() {
                let before = out.len();
                scan(
                    QuadPattern {
                        subject: Some(TermId::from_raw(cell)),
                        ..pattern(predicate, None)
                    },
                    &mut out,
                );
                if Some(predicate) == rest {
                    cells.extend(out[before..].iter().map(|s| s.triple[2]));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The class expressions `core` makes ([`read_core`]): blank subjects of a restriction's
/// or a set operator's property, sorted. Read from the core, never from data: an entry
/// whose core is unchanged keeps its list. `core` is sorted, so each subject's statements
/// are adjacent, and each subject is taken once, in order.
fn expressions_of(snapshot: &Snapshot, core: &[nrese_owl::Statement]) -> Vec<u64> {
    debug_assert!(core.is_sorted());
    // The mapping's own markers, those it can't read included (an n-ary or a malformed
    // restriction), so the memberships of every node it would read as a class expression
    // reach it, and it reports what it can't read.
    let id_of = |iri: &str| named(snapshot, iri).map(TermId::raw);
    let markers = nrese_owl::mapping::ClassExpressionMarkers::lookup(&id_of);
    let operators = markers.properties();
    let types: Vec<u64> = markers.types.into_iter().flatten().collect();
    let rdf_type = id_of(const { nrese_owl::Vocabulary::iri("rdf_type") });
    // A restriction has both a marker type and a marker property: matched statement by
    // statement, each was found twice, then sorted and deduplicated (i24c2-attrib3-da692156).
    core.chunk_by(|a, b| a.triple[0] == b.triple[0])
        .filter(|of| {
            TermId::from_raw(of[0].triple[0]).kind() == nrese_engine::TermKind::BlankNode
                && of.iter().any(|s| {
                    operators.contains(&s.triple[1])
                        || (Some(s.triple[1]) == rdf_type && types.contains(&s.triple[2]))
                })
        })
        .map(|of| of[0].triple[0])
        .collect()
}

/// Whether class expression `node` has a member the schema reads (design §7: individuals
/// asserted to be in it have anonymous individuals of their own): an `rdf:type` statement
/// in a reader's `graphs` (`None`: any), the scan stopping at the first.
fn member_of(snapshot: &Snapshot, node: u64, graphs: Option<&ReadableGraphs<'_>>) -> bool {
    #[cfg(any(test, all(feature = "witness", debug_assertions)))]
    count(&MEMBER_SCANS, 1);
    let Some(rdf_type) = iri(snapshot, RDF, "type") else {
        return false;
    };
    let pattern = QuadPattern {
        subject: None,
        predicate: Some(rdf_type),
        object: Some(TermId::from_raw(node)),
        graph: GraphSelector::Any,
    };
    if let Some(own) = graphs {
        return own.asserts(&pattern);
    }
    snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &pattern)
        .inspect(|_| {
            #[cfg(any(test, all(feature = "witness", debug_assertions)))]
            count(&MEMBER_ROWS, 1);
        })
        .next()
        .is_some()
}

/// The last blank node id.
const BLANK_TOP: u64 = TermId::kind_range(nrese_engine::TermKind::BlankNode)
    .1
    .raw();

/// Below the stand-in individuals' ids, the `i`-th expression's `STAND_IN + 1 + i`, the
/// top 2^32 of the blank node ids. None is a stored term's: a blank node's id holds its
/// index in the dictionary, or in a private snapshot's own terms, which count up from the
/// dictionary's length, so reaching them takes 2^60 - 2^32 terms.
const STAND_IN: u64 = BLANK_TOP - (1 << 32);

/// Whether `id` is a stand-in individual's ([`with_members`]), which no store holds: its
/// text is a blank node's, [`nrese_owl::BLANK_NODE`], never decoded.
pub(crate) fn is_stand_in(id: u64) -> bool {
    id > STAND_IN && id <= BLANK_TOP
}

/// How a reason names term `t` of `snapshot` ([`reader_text`]), a stand-in individual
/// ([`is_stand_in`]) included.
pub(crate) fn name(snapshot: &Snapshot, t: u64) -> String {
    match is_stand_in(t) {
        true => nrese_owl::BLANK_NODE.to_owned(),
        false => (snapshot.decode(TermId::from_raw(t))).map_or_else(
            || nrese_owl::UNREADABLE.to_owned(),
            |t| reader_text(t.as_ref()),
        ),
    }
}

/// `core` with a membership of each of `expressions` that is `present`, sorted: the schema
/// the TBox is compiled from. The membership is a stand-in's, one individual per expression
/// ([`is_stand_in`]), not a member's: the TBox reads only that the expression has one, the
/// same whichever members it has and in whatever order their ids are.
fn with_members(
    snapshot: &Snapshot,
    core: &[nrese_owl::Statement],
    expressions: &[u64],
    present: impl Fn(u64) -> bool,
) -> Vec<nrese_owl::Statement> {
    let mut out = core.to_vec();
    let before = out.len();
    if let Some(rdf_type) = iri(snapshot, RDF, "type") {
        let had = expressions.iter().enumerate().filter(|&(_, &e)| present(e));
        out.extend(had.map(|(i, &e)| {
            // Past 2^32 expressions an id would leave the blank nodes' range.
            let i = u32::try_from(i).expect("at most 2^32 class expressions");
            nrese_owl::Statement {
                triple: [STAND_IN + 1 + u64::from(i), rdf_type.raw(), e],
                graph: TermId::DEFAULT_GRAPH.raw(),
            }
        }));
    }
    #[cfg(any(test, all(feature = "witness", debug_assertions)))]
    count(&MEMBERS_WRITTEN, out.len() - before);
    #[cfg(not(any(test, all(feature = "witness", debug_assertions))))]
    let _ = before;
    out.sort();
    out.dedup();
    out
}

/// The snapshot's terms, as the mapping reads them.
struct SnapshotTerms<'a>(&'a Snapshot);

impl SnapshotTerms<'_> {
    /// The term `term` is; nothing for a stand-in individual, a blank node no store holds.
    fn decode(&self, term: nrese_owl::Term) -> Option<Term> {
        (!is_stand_in(term)).then(|| self.0.decode(TermId::from_raw(term)))?
    }
}

impl nrese_owl::Terms for SnapshotTerms<'_> {
    fn kind(&self, term: nrese_owl::Term) -> nrese_owl::TermKind {
        match TermId::from_raw(term).kind() {
            nrese_engine::TermKind::Iri => nrese_owl::TermKind::Iri,
            nrese_engine::TermKind::BlankNode => nrese_owl::TermKind::Blank,
            _ => nrese_owl::TermKind::Literal,
        }
    }

    fn lexical(&self, term: nrese_owl::Term) -> Option<String> {
        match self.decode(term)? {
            Term::Literal(l) => Some(l.value().to_owned()),
            _ => None,
        }
    }

    fn iri(&self, iri: &str) -> Option<nrese_owl::Term> {
        self.0
            .lookup(NamedNodeRef::new_unchecked(iri).into())
            .map(TermId::raw)
    }

    fn datatype(&self, term: nrese_owl::Term) -> Option<String> {
        match self.decode(term)? {
            Term::Literal(l) => Some(l.datatype().as_str().to_owned()),
            _ => None,
        }
    }

    fn iri_text(&self, term: nrese_owl::Term) -> Option<String> {
        match self.decode(term)? {
            Term::NamedNode(n) => Some(n.into_string()),
            _ => None,
        }
    }
}

impl nrese_owl::QlTerms for SnapshotTerms<'_> {
    fn text(&self, term: nrese_owl::Term) -> Option<String> {
        if is_stand_in(term) {
            return Some(nrese_owl::BLANK_NODE.to_owned());
        }
        Some(text::reader_text(self.decode(term)?.as_ref()))
    }
}

fn read_schema(snapshot: &Snapshot, statements: &[Statement], closure: Closure) -> Ontology {
    let reading = if closure.lists {
        DisjointReading::RdfBased
    } else {
        DisjointReading::Canonical
    };
    nrese_owl::read_with_disjoint_reading(statements, &[], &SnapshotTerms(snapshot), reading)
}

fn compile(
    snapshot: &Snapshot,
    statements: &[nrese_owl::Statement],
    closure: Closure,
    thing: Option<nrese_owl::Term>,
    equality: bool,
) -> Tbox {
    #[cfg(any(test, all(feature = "witness", debug_assertions)))]
    count(&COMPILES, 1);
    #[cfg(test)]
    COMPILING.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
    let ontology = read_schema(snapshot, statements, closure);
    let tbox = Tbox::compile(&ontology, closure, thing);
    match equality {
        true => tbox.with_equality(closure),
        false => tbox,
    }
}
