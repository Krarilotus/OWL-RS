//! Append-only term dictionary.
//!
//! All dictionary-backed terms are stored once in a byte arena (`bytes` + `ends`) and
//! indexed by a SwissTable (`hashbrown::HashTable`) that stores only the arena index.
//! Memory per term is the key length plus 8 bytes (end offset) plus ~9 bytes of table
//! slot, with no per-term heap allocation.
//!
//! A dictionary restored from a checkpoint keeps the checkpoint's entries where they are:
//! the [`Base`], the arena, end offsets and an open-addressing hash table of a mapped file
//! ([`crate::mapped`]). Only the entries interned since are on the heap. Lookups probe the
//! base's table, then the heap's. Both hash keys with the fixed [`key_hash`], which the
//! checkpoint's table was built with.
//!
//! Concurrency: writers intern under an exclusive lock; readers look up and decode under a
//! shared lock. Ids are dense and assigned in insertion order, which is what the
//! write-ahead log relies on to replay dictionary growth deterministically. Bulk loads
//! intern from many threads without the exclusive lock
//! ([`intern_quads_pending`](Dictionary::intern_quads_pending)): a batch is encoded,
//! hashed and deduplicated on its own, its known keys found under the shared lock, its
//! new ones put in tables of their own ([`super::pending`]); at the end they are numbered
//! in the order they first occur in the input and become a segment of entries whose text
//! stays where it was interned ([`Dictionary::adopt_pending`]).
//!
//! Lock order: a thread takes the dictionary's locks only in this order, and never two of one
//! level: one index's (`text`, `iri_text`, `vectors` or `vector_builder`), then `inner`, then
//! `order`, then the derived files' bookkeeping. With the fair `RwLock`, a read behind a
//! queued writer waits, so even two readers taking two locks in opposite orders close a
//! cycle with an interner (B-103: `stats` took `inner`, then the indexes, while extensions
//! take their index, then `inner`). The dictionary's locks come after every lock of the
//! engine, and no dictionary lock is held while code the dictionary doesn't own runs, except
//! [`Dictionary::with_views`]', [`Dictionary::with_views_and_components`]' and
//! [`Dictionary::for_each_key`]'s callbacks, which take no lock but `inner`'s recursive read,
//! and [`Dictionary::intern_all`]'s iterator, run under
//! `inner`'s write lock, which must not use the dictionary at all. A vector search's `accept`
//! runs with none ([`super::vectors::SearchInput`]). Parallel work under these locks goes through
//! [`nrese_exec::slices`], never Rayon.

use std::cell::OnceCell;

use hashbrown::HashTable;
use nrese_exec::{Budget, BudgetExceeded, ChargedVec, Reservation};
use nrese_rdf::{
    BaseDirection, BlankNode, GraphName, GraphNameRef, Literal, NamedNode, NamedOrBlankNode, Quad,
    QuadRef, Term, TermRef,
};
use parking_lot::RwLock;

use super::hash::key_hash;
use super::inline::inline_bound;
use super::offsets::{Ends, Offsets};
use super::order::Key;
use super::pending::{Adopted, NEW, Pending};
use super::pieces::{BLOCK, Block, Heap, Inner, Segment, View};
use super::suffix::{PrepareError, Prepared, Suffix};
use super::vocabulary::{Codec, Sample};
use super::{TermId, TermKind, inline_to_literal, try_inline_literal};
use crate::error::{EngineError, EngineResult};
use crate::mapped::Mapped;
use crate::quad::EncodedQuad;

/// Dictionary entries handed to the full-text index per batch while it is built.
const TEXT_BATCH: u64 = 1 << 20;

const TAG_IRI: u8 = b'I';
const TAG_BNODE: u8 = b'B';
const TAG_STRING: u8 = b'S';
const TAG_LANG: u8 = b'L';
const TAG_TYPED: u8 = b'T';
/// A language-tagged string with a base direction (RDF 1.2): tag, direction, value.
const TAG_DIR_LANG: u8 = b'D';
/// A triple term (RDF 1.2) keyed by its N-Triples text: written by the first RDF 1.2
/// version (step 5 of the migration), still read.
const TAG_TRIPLE: u8 = b'R';
/// A triple term (RDF 1.2) keyed by its components' ids (roadmap R7): the tag, then the
/// subject, predicate and object ids, 8 bytes each, big-endian. Fixed 25 bytes whatever the
/// terms' lengths; equal triple terms share an id however they are written. The components
/// are interned first, so their ids are lower: the log and checkpoints replay keys in id
/// order and find them.
const TAG_TRIPLE_IDS: u8 = b'Q';
pub(super) const TRIPLE_KEY_LEN: usize = 25;
const SEP: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DictionaryStats {
    pub terms: u64,
    /// The terms' keys, one after another (mapped and on the heap).
    pub arena_bytes: u64,
    /// What finds them on the heap: the end offsets and the hash table, as allocated.
    pub index_bytes: u64,
    /// Bytes used in place from a mapped checkpoint: keys, end offsets and hash table.
    pub mapped_bytes: u64,
    /// The vector index: the vectors and their graphs ([`super::vectors`]).
    pub vector_bytes: u64,
    /// Derived indexes read from their files since start (`super::derived`).
    pub derived_loaded: u64,
    /// Terms the full-text indexes cover, of literals and of IRIs' local names (none
    /// until a query searches text: [`super::text`]).
    pub text_covered: u64,
}

/// Dictionary entries `0..len` in a mapped checkpoint: their keys one after another, the
/// end offsets, and a hash table of them.
pub(crate) struct Base {
    pub(crate) len: u64,
    pub(crate) arena: Mapped<u8>,
    /// Where each key ends ([`super::offsets`]).
    pub(crate) offsets: Offsets,
    /// Open addressing with linear probing by [`key_hash`]: entry index + 1, or 0 for an
    /// empty slot; a power of two long, with at least one empty slot.
    pub(crate) slots: Mapped<u32>,
    /// The entries with a text, sorted by it ([`super::order`]); `None` in checkpoints
    /// written before format 7.
    pub(crate) order: Option<Mapped<u32>>,
    /// The symbol tables of keys stored compressed ([`super::vocabulary`]); `None`: plain.
    pub(crate) codec: Option<Codec>,
}

impl Base {
    /// Entry `index`'s key as stored (compressed with a codec); empty where a damaged
    /// file's offsets point nowhere.
    pub(crate) fn key(&self, index: u64) -> &[u8] {
        let i = index as usize;
        self.arena
            .get(self.offsets.start(i)..self.offsets.end(i))
            .unwrap_or_default()
    }

    /// Entry `index`'s plain key: in place, or decoded.
    pub(crate) fn plain(&self, index: u64) -> Key<'_> {
        let stored = self.key(index);
        match &self.codec {
            None => Key::Borrowed(stored),
            Some(codec) => {
                let mut key = Vec::with_capacity(stored.len() * 3);
                codec.decompress(stored, &mut key);
                Key::Owned(key)
            }
        }
    }

    /// The most bytes entry `index`'s key holds while [`Self::plain`] decompresses it and
    /// its text is copied out of it: the buffer it starts in and the one it moves to (a
    /// code is at most a symbol of 8 bytes), then that one and the text.
    pub(super) fn decode_bound(&self, index: u64) -> usize {
        let stored = self.key(index).len();
        match &self.codec {
            None => stored,
            Some(_) => {
                let moved = 8 * stored + 9;
                (3 * stored + moved).max(2 * moved)
            }
        }
    }

    /// The index of the plain `key`, whose hash is `hash`, if it is an entry.
    pub(super) fn find(&self, hash: u64, key: &[u8]) -> Option<u64> {
        match &self.codec {
            None => self.find_stored(hash, key),
            Some(codec) => {
                let mut stored = Vec::with_capacity(key.len());
                codec.compress(key, &mut stored);
                self.find_stored(hash, &stored)
            }
        }
    }

    /// [`Self::find`] for `key` as stored.
    fn find_stored(&self, hash: u64, key: &[u8]) -> Option<u64> {
        let mask = self.slots.len() - 1;
        let mut slot = hash as usize & mask;
        // At most one round (a damaged, full table must not loop forever).
        for _ in 0..self.slots.len() {
            let entry = u64::from(self.slots[slot]);
            if entry == 0 {
                return None;
            }
            if entry <= self.len && self.key(entry - 1) == key {
                return Some(entry - 1);
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    fn bytes(&self) -> u64 {
        let order = self.order.as_ref().map_or(0, |order| order.len() * 4);
        let codec = self
            .codec
            .as_ref()
            .map_or(0, |_| super::vocabulary::CODEC_BYTES);
        (self.arena.len() + self.offsets.bytes() + self.slots.len() * 4 + order + codec) as u64
    }

    /// Checks every key and that the hash table finds each entry: reads all of the base.
    pub(crate) fn verify(&self) -> Result<(), String> {
        match &self.offsets {
            Offsets::Ends(ends) if !ends.is_sorted() => {
                return Err("dictionary end offsets are out of order".into());
            }
            Offsets::Ends(_) => {}
            Offsets::Blocks(blocks) => blocks.verify(self.arena.len())?,
        }
        for index in 0..self.len {
            let key = self.plain(index);
            validate_key(&key).map_err(|error| format!("dictionary entry {index}: {error}"))?;
            if self.find(key_hash(&key), &key) != Some(index) {
                return Err(format!("the dictionary's hash table misses entry {index}"));
            }
        }
        if let Some(order) = &self.order {
            let text = |index: u32| {
                (u64::from(index) < self.len)
                    .then(|| {
                        super::order::text_of(&self.plain(u64::from(index))).map(<[u8]>::to_vec)
                    })
                    .flatten()
            };
            for pair in order.windows(2) {
                match (text(pair[0]), text(pair[1])) {
                    (Some(a), Some(b)) if (&a, pair[0]) < (&b, pair[1]) => {}
                    _ => return Err("the dictionary's text order is out of order".into()),
                }
            }
        }
        Ok(())
    }
}

/// The number of slots of a base's hash table for `len` entries: a power of two, at most
/// three quarters full.
pub(crate) fn base_slots(len: u64) -> u64 {
    (len + len / 3 + 1).next_power_of_two()
}

/// Keys decoded while views of them are lent out ([`Dictionary::with_views`]): each stays
/// where it is until the arena is dropped, after the views.
///
/// The keys are kept as raw allocations, not as `Box`es: moving a `Box` (into the list, or
/// when the list grows) asserts unique ownership again and would invalidate the views
/// already lent out (Stacked Borrows); a raw pointer from `Box::into_raw` stays valid until
/// the allocation is freed in `drop`.
#[derive(Default)]
struct Decoded(std::cell::RefCell<Vec<*mut [u8]>>);

impl Decoded {
    fn keep(&self, key: Vec<u8>) -> &[u8] {
        let kept: *mut [u8] = Box::into_raw(key.into_boxed_slice());
        self.0.borrow_mut().push(kept);
        // SAFETY: the allocation belongs to the arena, is never written or moved, and is
        // freed only in `drop`, after every borrow of `self` (and so every view) has ended.
        unsafe { &*kept }
    }
}

impl Drop for Decoded {
    fn drop(&mut self) {
        for kept in self.0.get_mut().drain(..) {
            // SAFETY: each pointer came from `Box::into_raw` in `keep` and is freed once.
            drop(unsafe { Box::from_raw(kept) });
        }
    }
}

/// Entries `first..last` of a compressed base searched by `matcher`: decoded, then
/// searched as a plain arena (see [`super::strings::Matcher::slice`]).
fn decoded_slice(
    base: &Base,
    matcher: &super::strings::Matcher<'_>,
    test: &super::StringTest<'_>,
    (first, last): (usize, usize),
    out: &mut Vec<TermId>,
) -> u64 {
    let codec = base.codec.as_ref().expect("a compressed base");
    // The tag byte is stored plain: keys of kinds the test doesn't read aren't decoded
    // (their tag alone stays, which the test rejects).
    let wanted = |tag: u8| match test.language {
        Some(_) => matches!(tag, b'L' | b'D'),
        None => match tag {
            b'I' => test.iris,
            b'S' => test.strings,
            b'L' | b'D' => test.lang_strings,
            b'T' => test.typed,
            _ => false,
        },
    };
    let mut bytes = Vec::with_capacity(64 * (last - first));
    let mut ends = Vec::with_capacity(last - first);
    for index in first..last {
        let stored = base.key(index as u64);
        match stored.first() {
            Some(&tag) if wanted(tag) => codec.decompress(stored, &mut bytes),
            Some(&tag) => bytes.push(tag),
            None => {}
        }
        ends.push(bytes.len() as u64);
    }
    matcher.slice(&bytes, &ends[..], (0, last - first), first as u64, out)
}

/// A slice of the dictionary for a string scan: entries `.1` of one arena.
enum Part<'i> {
    Base(&'i Base, (usize, usize)),
    /// A heap's sealed block, its first id `.1`.
    Keys(&'i Block, u64, (usize, usize)),
    /// A heap's tail keys `.2`, each its own `Arc`, the first's id `.1`: searched in place.
    Tail(&'i [std::sync::Arc<[u8]>], u64, (usize, usize)),
    /// Shard `.1` of a bulk load's terms.
    Shard(&'i Adopted, usize, (usize, usize)),
}

#[cfg(test)]
thread_local! {
    /// Test hook: runs once, in the next prefix search on this thread, between its view of the
    /// keys and its order's installation.
    static BETWEEN_VIEW_AND_INSTALL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn between_view_and_install() {
    if let Some(hook) = BETWEEN_VIEW_AND_INSTALL.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

/// Test support: a view of the keys held across other work (a rebase).
#[cfg(test)]
pub(crate) struct HeldView(View);

#[cfg(test)]
impl HeldView {
    pub(crate) fn key(&self, index: u64) -> Vec<u8> {
        self.0.pieces().key(index).into_owned()
    }

    /// Whether the view alone holds its heap's sealed blocks: the dictionary let go of them.
    pub(crate) fn sole_owner_of_its_heap(&self) -> bool {
        let blocks = &self.0.pieces().heap.blocks;
        !blocks.is_empty()
            && blocks
                .iter()
                .all(|block| std::sync::Arc::strong_count(block) == 1)
    }
}

#[derive(Default)]
pub struct Dictionary {
    inner: RwLock<Inner>,
    /// Built at the first search, extended at later ones ([`super::text`]).
    text: RwLock<super::text::TextIndex>,
    /// IRIs by the words of their local names ([`super::text::local_name_text`]), built at
    /// the first autocompletion and extended at later ones.
    iri_text: RwLock<super::text::TextIndex>,
    /// The vector literals, built at the first vector search and extended at later ones
    /// ([`super::vectors`]).
    vectors: std::sync::Arc<RwLock<super::vectors::VectorIndex>>,
    /// Runs the vector graph builds searches start in the background; unset, each gets a
    /// thread of its own.
    vector_builder: RwLock<Option<super::vectors::VectorBuilder>>,
    /// The text order of the entries the mapped base doesn't order ([`super::order`]).
    order: RwLock<super::order::TextOrder>,
    /// Integer-derived literals (`xsd:int`, ...) are dictionary entries, not inline
    /// ([`TermKind::DerivedInteger`]): stores created before that kind keep them so.
    integers_in_dictionary: std::sync::atomic::AtomicBool,
    /// Where the derived indexes are kept, and what of them was loaded and saved
    /// ([`super::derived`]).
    derived: Derived,
    /// The deepest a triple term interned from now on may nest ([`Self::triple_depth_limit`]).
    depth_limit: DepthLimit,
    /// Per-dictionary index-build observation probe (tests only).
    #[cfg(test)]
    build_probe: parking_lot::Mutex<Option<std::sync::Arc<super::text::test_support::BuildProbe>>>,
}

/// [`Dictionary::triple_depth_limit`]: [`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`] until the engine
/// lowers it.
struct DepthLimit(std::sync::atomic::AtomicUsize);

impl Default for DepthLimit {
    fn default() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(
            nrese_rdf::MAX_TRIPLE_TERM_DEPTH,
        ))
    }
}

/// The derived indexes' files.
#[derive(Default)]
struct Derived {
    /// `derived/` of a durable store's directory; none in memory.
    dir: RwLock<Option<std::path::PathBuf>>,
    /// Per index ([`TEXT`], [`IRI_TEXT`], [`VECTORS`]): whether its file was looked for.
    looked: [std::sync::atomic::AtomicBool; 3],
    /// Per index: the entries the last file written covered, and for the vectors the
    /// vectors their graphs covered.
    saved: parking_lot::Mutex<[u64; 3]>,
    saved_graphs: parking_lot::Mutex<usize>,
    /// Indexes read from their files.
    loads: std::sync::atomic::AtomicU64,
}

/// The derived indexes, by position in [`Derived`] and by file name.
const TEXT: usize = 0;
const IRI_TEXT: usize = 1;
const VECTORS: usize = 2;
const DERIVED_NAMES: [&str; 3] = ["text", "iri-text", "vectors"];

impl std::fmt::Debug for Dictionary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dictionary")
            .field("stats", &self.stats())
            .finish()
    }
}

impl Dictionary {
    /// The deepest a triple term interned from now on may nest: at most
    /// [`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]. Entries already held (a store written before
    /// the bound, a replica's image) are kept as they are.
    pub fn triple_depth_limit(&self) -> usize {
        self.depth_limit
            .0
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Lowers [`Self::triple_depth_limit`] to `limit` (never above the ceiling).
    pub(crate) fn set_triple_depth_limit(&self, limit: usize) {
        self.depth_limit.0.store(
            limit.min(nrese_rdf::MAX_TRIPLE_TERM_DEPTH),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Whether `term` may be interned, or the refusal, before anything of it is: as
    /// [`check_held`] decides, against [`Self::triple_depth_limit`] and this dictionary's
    /// entries.
    pub fn check_term(&self, term: TermRef<'_>) -> Result<(), nrese_rdf::TermTooDeep> {
        check_held(term, self.triple_depth_limit(), || {
            self.lookup(term).is_some()
        })
    }

    /// [`Self::check_term`] for the infallible interning functions: a term past the limit is
    /// their caller's error (callers hand in terms within the bound; a request's terms go
    /// through the fallible routes), a panic before any lock is taken or anything interned.
    pub(crate) fn assert_within_bound(&self, term: TermRef<'_>) {
        if let Err(refusal) = self.check_term(term) {
            panic!(
                "{refusal}: the infallible interning functions take terms within the bound; a \
                 request's terms go through the fallible routes"
            );
        }
    }

    /// Keeps the derived indexes in `dir` (a durable store's `derived/`): they are read
    /// from there at their first use and written there by [`Self::save_derived`].
    pub(crate) fn set_derived_dir(&self, dir: std::path::PathBuf) {
        *self.derived.dir.write() = Some(dir);
    }

    /// A fingerprint of entries `0..covered`: their count and the hashes of the keys of
    /// the first, the middle and the last. `None` if the dictionary holds fewer.
    pub(crate) fn fingerprint(&self, covered: u64) -> Option<u64> {
        let inner = self.inner.read();
        if covered > inner.len() {
            return None;
        }
        let mut fingerprint = key_hash(&covered.to_le_bytes());
        if covered > 0 {
            for index in [0, covered / 2, covered - 1] {
                fingerprint = key_hash(
                    &[
                        fingerprint.to_le_bytes(),
                        key_hash(&inner.key(index)).to_le_bytes(),
                    ]
                    .concat(),
                );
            }
        }
        Some(fingerprint)
    }

    /// The text index `which` from its file, before its first use after a start (if the
    /// file is there and fits this dictionary).
    fn load_text(&self, which: usize, slot: &RwLock<super::text::TextIndex>) {
        use std::sync::atomic::Ordering;
        if self.derived.looked[which].swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(dir) = self.derived.dir.read().clone() else {
            return;
        };
        let started = std::time::Instant::now();
        let Some((covered, loaded)) = super::derived::load(&dir, DERIVED_NAMES[which], |covered| {
            self.fingerprint(covered)
        }) else {
            return;
        };
        let Some(index) = super::text::TextIndex::read(&mut loaded.reader())
            .filter(|index| index.covered() == covered)
        else {
            tracing::warn!(
                index = DERIVED_NAMES[which],
                "derived index unreadable; built anew"
            );
            return;
        };
        let mut slot = slot.write();
        if slot.covered() < covered {
            *slot = index;
            self.derived.saved.lock()[which] = covered;
            self.derived
                .loads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                index = DERIVED_NAMES[which],
                covered,
                ms = started.elapsed().as_millis() as u64,
                "derived index loaded"
            );
        }
    }

    /// The vector index from its file, before its first use after a start.
    fn load_vectors(&self) {
        use std::sync::atomic::Ordering;
        if self.derived.looked[VECTORS].swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(dir) = self.derived.dir.read().clone() else {
            return;
        };
        let started = std::time::Instant::now();
        let Some((covered, loaded)) =
            super::derived::load(&dir, DERIVED_NAMES[VECTORS], |covered| {
                self.fingerprint(covered)
            })
        else {
            return;
        };
        let Some(index) = super::vectors::VectorIndex::read(&mut loaded.reader())
            .filter(|index| index.covered() == covered)
        else {
            tracing::warn!("vector index unreadable; built anew");
            return;
        };
        // Not in place of an index a search started a build in meanwhile (a search that
        // didn't wait for this load; PR #79).
        let graphs = index.graph_coverage();
        if self.vectors.write().adopt(index) {
            *self.derived.saved_graphs.lock() = graphs;
            self.derived.saved.lock()[VECTORS] = covered;
            self.derived
                .loads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                covered,
                ms = started.elapsed().as_millis() as u64,
                "vector index loaded"
            );
        }
    }

    /// Writes the derived indexes that cover more entries than their files do (a durable
    /// store, after a checkpoint). Errors are logged: the indexes are built anew if the
    /// files are missing.
    pub(crate) fn save_derived(&self) {
        let Some(dir) = self.derived.dir.read().clone() else {
            return;
        };
        for (which, slot) in [(TEXT, &self.text), (IRI_TEXT, &self.iri_text)] {
            let index = slot.read();
            let covered = index.covered();
            if covered == 0 || covered <= self.derived.saved.lock()[which] {
                continue;
            }
            let Some(fingerprint) = self.fingerprint(covered) else {
                continue;
            };
            let started = std::time::Instant::now();
            match super::derived::save(&dir, DERIVED_NAMES[which], covered, fingerprint, |out| {
                index.write(out)
            }) {
                Ok(()) => {
                    self.derived.saved.lock()[which] = covered;
                    tracing::info!(
                        index = DERIVED_NAMES[which],
                        covered,
                        ms = started.elapsed().as_millis() as u64,
                        "derived index written"
                    );
                }
                Err(error) => {
                    tracing::warn!(index = DERIVED_NAMES[which], %error, "derived index not written");
                }
            }
        }
        // The vectors: when they or their graphs cover more than the file does.
        let index = self.vectors.read();
        let covered = index.covered();
        let graphs = index.graph_coverage();
        let newer = covered > self.derived.saved.lock()[VECTORS]
            || graphs > *self.derived.saved_graphs.lock();
        if covered == 0 || !newer || index.is_empty() {
            return;
        }
        let Some(fingerprint) = self.fingerprint(covered) else {
            return;
        };
        let started = std::time::Instant::now();
        match super::derived::save(&dir, DERIVED_NAMES[VECTORS], covered, fingerprint, |out| {
            index.write(out)
        }) {
            Ok(()) => {
                self.derived.saved.lock()[VECTORS] = covered;
                *self.derived.saved_graphs.lock() = graphs;
                tracing::info!(
                    covered,
                    ms = started.elapsed().as_millis() as u64,
                    "vector index written"
                );
            }
            Err(error) => tracing::warn!(%error, "vector index not written"),
        }
    }

    /// The keys as they are now, held with no lock ([`View`]): for parallel work over them.
    fn view(&self) -> View {
        self.inner.read().view()
    }

    /// [`Self::view`], what it allocates charged to `budget` first, under the same guard. The
    /// reservation comes first: bound in that order, it is released after the view is freed.
    fn view_within<'b>(
        &self,
        budget: &'b Budget,
    ) -> Result<(Reservation<&'b Budget>, View), BudgetExceeded> {
        let inner = self.inner.read();
        let mut held = Reservation::new(budget);
        held.charge(inner.view_bytes())?;
        Ok((held, inner.view()))
    }

    /// Test support: whether no thread holds the dictionary's key lock now, read or write
    /// (taken and let go, never waited for).
    #[cfg(test)]
    pub(crate) fn unlocked(&self) -> bool {
        self.inner.try_write().is_some()
    }

    /// Test support: [`Self::view`], held ([`HeldView`]).
    #[cfg(test)]
    pub(crate) fn held_view(&self) -> HeldView {
        HeldView(self.view())
    }

    /// Test support: the entries a prepared install has room promised for.
    #[cfg(test)]
    pub(crate) fn promised(&self) -> usize {
        self.inner.read().promised()
    }

    /// Test support: whether a rebase on this thread finds no room for a prepared install's
    /// promise, as an allocator out of it would.
    #[cfg(test)]
    pub(crate) fn refuse_promised_room(refuse: bool) {
        super::pieces::REFUSE_PROMISED_ROOM.with(|cell| cell.set(refuse));
    }

    /// Test support: the keys in the heap's tail, unsealed.
    #[cfg(test)]
    pub(crate) fn tail_len(&self) -> usize {
        self.inner.read().heap.tail.len()
    }

    /// Test support: whether a writer holds the entries' lock or is queued for it, so that a
    /// plain (not recursive) read waits behind it: such a read then fails to start.
    #[cfg(test)]
    pub(crate) fn writer_waiting(&self) -> bool {
        self.inner.try_read().is_none()
    }

    /// Number of dictionary entries (inline terms are not counted).
    pub fn len(&self) -> u64 {
        self.inner.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether integer-derived literals are dictionary entries (a store created before
    /// [`TermKind::DerivedInteger`]); else they are inline.
    pub fn integers_in_dictionary(&self) -> bool {
        self.integers_in_dictionary
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets how integer-derived literals are encoded: when a store is opened, before any
    /// term is interned or looked up.
    pub(crate) fn set_integers_in_dictionary(&self, yes: bool) {
        self.integers_in_dictionary
            .store(yes, std::sync::atomic::Ordering::Relaxed);
    }

    /// The inline id of `term`, if it has one in this dictionary's encoding.
    pub(super) fn inline_id(&self, term: TermRef<'_>) -> Option<TermId> {
        match term {
            TermRef::Literal(literal) => {
                try_inline_literal(literal, !self.integers_in_dictionary())
            }
            _ => None,
        }
    }

    pub fn stats(&self) -> DictionaryStats {
        // Each index's figures under its own lock, let go before `inner` (the lock order).
        let vector_bytes = self.vectors.read().memory_bytes() as u64;
        let text_covered = self.text.read().covered();
        let iri_text_covered = self.iri_text.read().covered();
        let inner = self.inner.read();
        let base = inner.base.as_ref();
        DictionaryStats {
            vector_bytes,
            text_covered: text_covered + iri_text_covered,
            derived_loaded: self
                .derived
                .loads
                .load(std::sync::atomic::Ordering::Relaxed),
            terms: inner.len(),
            arena_bytes: inner.heap_bytes().0 + base.map_or(0, |b| b.arena.len() as u64),
            // A slot is the stored index plus one control byte.
            index_bytes: inner.heap_bytes().1,
            mapped_bytes: base.map_or(0, |base| base.bytes()),
        }
    }

    /// Looks a term up without interning it. O(len(term)).
    pub fn lookup(&self, term: TermRef<'_>) -> Option<TermId> {
        self.lookup_bounded(term, u64::MAX)
    }

    /// Like [`lookup`](Self::lookup) but treats entries with index `>= limit` as absent.
    /// Snapshots use this so that terms interned after the snapshot was taken are never
    /// observed, which keeps term identity stable for the lifetime of a query.
    /// [`Self::lookup_bounded`], what it allocates charged first through `charge`: its key
    /// (from 64 bytes, grown to the term's encoded length by doubling, the old buffer beside
    /// the new while it grows), and where the base's keys are compressed the compressor's
    /// output (twice the key) and the stored key it is copied into, grown past the key's
    /// length; a triple term's, its components' looked up one after another and then its key
    /// of ids. `charge` is called with no lock of the dictionary held, so at the larger of a
    /// plain and a compressed base's bounds: a checkpoint may publish a compressed base
    /// before the lookup's guard is taken (as `super::overlay::OverlayView::lookup_charged`).
    pub fn lookup_charged<E>(
        &self,
        term: TermRef<'_>,
        limit: u64,
        charge: impl FnOnce(usize) -> Result<(), E>,
    ) -> Result<Option<TermId>, E> {
        charge(lookup_bytes(term, false).max(lookup_bytes(term, true)))?;
        Ok(self.lookup_in(&self.inner.read_recursive(), term, limit))
    }

    pub fn lookup_bounded(&self, term: TermRef<'_>, limit: u64) -> Option<TermId> {
        self.lookup_in(&self.inner.read_recursive(), term, limit)
    }

    /// [`Self::lookup_bounded`] of a key already made: `key` as [`encode_key`] (or, for a
    /// triple term, [`triple_key`]) makes it, its [`key_hash`], and the kind of term it is.
    /// For a caller that probes the same key elsewhere too (a private vocabulary's own
    /// entries), so it is encoded and hashed once. The lookup's own body.
    pub(crate) fn lookup_key_bounded(
        &self,
        key: &[u8],
        hash: u64,
        kind: TermKind,
        limit: u64,
    ) -> Option<TermId> {
        // Recursive: callers may hold a read lock already (`with_views`).
        Self::find_key(&self.inner.read_recursive(), key, hash, kind, limit)
    }

    /// [`Self::lookup_key_bounded`], what its probe allocates charged first through `charge`:
    /// nothing where the base's keys are plain (the key is probed as it is), and where they are
    /// compressed, [`key_lookup_bytes`]'s bound for a key of its length (the compressor's
    /// output and the stored key it is copied into). The bound and the probe read one state of
    /// the dictionary, under one read guard: a checkpoint can't publish a compressed base
    /// between them (a compressed base's bound charged on a plain one refused
    /// interns the parent made).
    pub(crate) fn lookup_key_charged<E>(
        &self,
        key: &[u8],
        hash: u64,
        kind: TermKind,
        limit: u64,
        charge: impl FnOnce(usize) -> Result<(), E>,
    ) -> Result<Option<TermId>, E> {
        // Recursive: callers may hold a read lock already (`with_views`).
        let inner = self.inner.read_recursive();
        let compressed = inner.base.as_ref().is_some_and(|base| base.codec.is_some());
        charge(match compressed {
            true => key_lookup_bytes(key.len(), true),
            false => 0,
        })?;
        Ok(Self::find_key(&inner, key, hash, kind, limit))
    }

    /// `key`'s entry in `inner`, if it is below `limit`, as a `kind` id.
    fn find_key(
        inner: &Inner,
        key: &[u8],
        hash: u64,
        kind: TermKind,
        limit: u64,
    ) -> Option<TermId> {
        inner
            .find(hash, key)
            .filter(|&index| index < limit)
            .map(|index| TermId::new(kind, index))
    }

    /// [`Self::lookup_bounded`] in `inner`, a state of the dictionary read under a guard the
    /// caller holds.
    fn lookup_in(&self, inner: &Inner, term: TermRef<'_>, limit: u64) -> Option<TermId> {
        if let Some(id) = self.inline_id(term) {
            return Some(id);
        }
        if let TermRef::Triple(triple) = term {
            let ids = [
                self.lookup_in(inner, triple.subject.as_ref().into(), limit)?,
                self.lookup_in(inner, triple.predicate.as_ref().into(), limit)?,
                self.lookup_in(inner, triple.object.as_ref(), limit)?,
            ];
            let mut key = Vec::with_capacity(TRIPLE_KEY_LEN);
            triple_key(ids, &mut key);
            return Self::find_key(inner, &key, key_hash(&key), TermKind::Triple, limit);
        }
        let mut key = Vec::with_capacity(64);
        let kind = encode_key(term, &mut key);
        Self::find_key(inner, &key, key_hash(&key), kind, limit)
    }

    /// Returns the id of `term`, adding it to the dictionary if needed. O(len(term)) amortised.
    ///
    /// Invariant: `term` nests within [`Self::triple_depth_limit`]; past it is the caller's
    /// error, a panic before anything is held or interned ([`Self::assert_within_bound`]).
    pub fn intern(&self, term: TermRef<'_>) -> TermId {
        if let Some(id) = self.inline_id(term) {
            return id; // no lock needed
        }
        self.assert_within_bound(term);
        self.intern_locked(&mut self.inner.write(), &mut Vec::with_capacity(64), term)
    }

    /// Interns a batch of terms under one lock acquisition. `terms` is consumed before the
    /// write lock is taken, each checked as [`Self::intern`] checks its term: past the limit
    /// is the caller's error, a panic with nothing of the batch interned.
    pub fn intern_all<'a>(&self, terms: impl IntoIterator<Item = TermRef<'a>>) -> Vec<TermId> {
        let terms: Vec<TermRef<'a>> = terms.into_iter().collect();
        for &term in &terms {
            self.assert_within_bound(term);
        }
        let mut key = Vec::with_capacity(64);
        let mut inner = self.inner.write();
        terms
            .into_iter()
            .map(|term| self.intern_locked(&mut inner, &mut key, term))
            .collect()
    }

    /// The one interning path: inline value, or arena entry (reusing `key` as scratch).
    fn intern_locked(&self, inner: &mut Inner, key: &mut Vec<u8>, term: TermRef<'_>) -> TermId {
        if let Some(id) = self.inline_id(term) {
            return id;
        }
        if let TermRef::Triple(triple) = term {
            // The components first: their ids are part of the key, and lower than its own.
            let ids = [
                self.intern_locked(inner, key, triple.subject.as_ref().into()),
                self.intern_locked(inner, key, triple.predicate.as_ref().into()),
                self.intern_locked(inner, key, triple.object.as_ref()),
            ];
            key.clear();
            triple_key(ids, key);
            return TermId::new(TermKind::Triple, self.intern_key_locked(inner, key));
        }
        key.clear();
        let kind = encode_key(term, key);
        TermId::new(kind, self.intern_key_locked(inner, key))
    }

    /// The triple term with these component ids among the entries below `limit` (a
    /// snapshot's dictionary length): one hash probe with the key the ids make, nothing
    /// decoded. `None` if no such triple term was interned (a triple term written by the
    /// first RDF 1.2 version is keyed by its text, and found by [`Self::lookup`] only).
    pub fn triple_term_bounded(&self, components: [TermId; 3], limit: u64) -> Option<TermId> {
        let mut key = Vec::with_capacity(TRIPLE_KEY_LEN);
        triple_key(components, &mut key);
        self.lookup_key_bounded(&key, key_hash(&key), TermKind::Triple, limit)
    }

    /// The subject, predicate and object ids of the triple term `id`, read from its key:
    /// nothing decoded. `None` for another kind of term, an id the dictionary doesn't
    /// have, and a triple term keyed by its text (the first RDF 1.2 version's; decode it).
    pub fn components(&self, id: TermId) -> Option<[TermId; 3]> {
        if id.kind() != TermKind::Triple {
            return None;
        }
        #[cfg(any(test, all(feature = "witness", debug_assertions)))]
        crate::witness::add(crate::witness::Site::DictionaryComponents, 1);
        let inner = self.inner.read_recursive();
        if id.payload() >= inner.len() {
            return None;
        }
        triple_ids(&inner.key(id.payload()))
    }

    fn intern_key_locked(&self, inner: &mut Inner, key: &[u8]) -> u64 {
        self.intern_hashed_locked(inner, key, key_hash(key))
    }

    /// Interns `key` whose hash ([`key_hash`]) is `hash`.
    fn intern_hashed_locked(&self, inner: &mut Inner, key: &[u8], hash: u64) -> u64 {
        match inner.find(hash, key) {
            Some(index) => index,
            None => inner.push(key, hash),
        }
    }

    /// The text index of the string literals (with `iris`, of the IRIs' local names): from
    /// its file at the first use, then taking in the terms interned since, and with the
    /// stems of `stem` prepared. Takes and lets go of the index's write lock, so the
    /// caller holds none of the dictionary's. Its parallel work runs through
    /// [`nrese_exec::slices`] because the caller holds the dictionary's locks.
    pub(crate) fn prepare_text(&self, iris: bool, stem: Option<&str>) {
        let (which, slot) = match iris {
            false => (TEXT, &self.text),
            true => (IRI_TEXT, &self.iri_text),
        };
        self.load_text(which, slot);
        if slot.read().covered() < self.len() {
            let mut text = slot.write();
            let inner = self.inner.read();
            #[cfg(test)]
            let probe = self.build_probe.lock().clone();
            #[cfg(test)]
            let _guard_span = probe.as_ref().and_then(|p| p.enter_guards());
            let end = inner.len();
            #[cfg(not(test))]
            let batch = TEXT_BATCH;
            #[cfg(test)]
            let batch = probe
                .as_ref()
                .and_then(|p| p.batch_size())
                .unwrap_or(TEXT_BATCH);
            // In batches, each tokenised and filled on every core (TextIndex::tokenize / fill).
            let mut start = text.covered();
            while start < end {
                let stop = (start + batch).min(end);
                match iris {
                    false => {
                        let keys: Vec<(u64, Key<'_>)> = (start..stop)
                            .map(|index| (index, inner.key(index)))
                            .collect();
                        let documents: Vec<(u64, &str)> =
                            keys.iter()
                                .filter_map(|(index, key)| match view_key(key) {
                                    TermView::String(value)
                                    | TermView::LangString { value, .. } => Some((*index, value)),
                                    _ => None,
                                })
                                .collect();
                        let parts = text.tokenize(
                            &documents,
                            #[cfg(test)]
                            probe.as_deref(),
                        );
                        drop(documents);
                        drop(keys);
                        if let Some(mut parts) = parts {
                            text.fill(
                                &mut parts,
                                #[cfg(test)]
                                probe.as_deref(),
                            );
                            drop(parts);
                        }
                    }
                    true => {
                        // The local names on scoped lanes beside the caller: string work per IRI
                        // (25 M in DBpedia).
                        const IRI_NAME_CHUNK: u64 = 4_096;
                        let inner_ref: &Inner = &inner;
                        #[cfg(test)]
                        let probe_ref = probe.as_deref();
                        let mut ranges =
                            Vec::with_capacity(((stop - start) / IRI_NAME_CHUNK) as usize + 1);
                        let mut chunk_start = start;
                        while chunk_start < stop {
                            let chunk_end = (chunk_start + IRI_NAME_CHUNK).min(stop);
                            ranges.push((chunk_start, chunk_end));
                            chunk_start = chunk_end;
                        }
                        let lanes = nrese_exec::slices::lanes_for((stop - start) as usize, 1 << 14);
                        let chunks: Vec<Vec<(u64, String)>> =
                            nrese_exec::slices::map(&ranges, lanes, |_, &(from, to)| {
                                #[cfg(test)]
                                if let Some(probe) = probe_ref {
                                    probe.on_item(super::text::test_support::Site::IriNames);
                                }
                                // Grown as names are found, so non-IRI keys in the range reserve
                                // no capacity.
                                let mut out = Vec::new();
                                for index in from..to {
                                    if let TermView::Iri(iri) = view_key(&inner_ref.key(index))
                                        && let Some(words) = super::text::local_name_text(iri)
                                    {
                                        out.push((index, words));
                                    }
                                }
                                out
                            });
                        // The documents borrow the chunks in place, in index order.
                        let mut documents: Vec<(u64, &str)> =
                            Vec::with_capacity(chunks.iter().map(Vec::len).sum());
                        documents.extend(
                            chunks
                                .iter()
                                .flatten()
                                .map(|(index, words)| (*index, words.as_str())),
                        );
                        let parts = text.tokenize(
                            &documents,
                            #[cfg(test)]
                            probe.as_deref(),
                        );
                        drop(documents);
                        drop(chunks);
                        if let Some(mut parts) = parts {
                            text.fill(
                                &mut parts,
                                #[cfg(test)]
                                probe.as_deref(),
                            );
                            drop(parts);
                        }
                    }
                }
                start = stop;
            }
            text.cover(end);
        }
        if let Some(language) = stem {
            // The read lock goes before the write lock is taken.
            let ready = slot.read().stems_ready(language);
            if !ready {
                slot.write().prepare_stems(language);
            }
        }
    }

    /// The string literals matching `query`, best first; the text index first takes in the
    /// terms interned since the last search.
    pub fn text_search(&self, query: &super::TextQuery) -> Vec<super::TextMatch> {
        self.text_search_in(query, None)
    }

    /// [`Self::text_search`], ranked among `corpus`'s documents alone where one is given
    /// (`SearchScope::Reader`), else among every indexed one.
    pub(crate) fn text_search_in(
        &self,
        query: &super::TextQuery,
        corpus: Option<&super::text::Corpus>,
    ) -> Vec<super::TextMatch> {
        self.prepare_text(false, query.stem.as_deref());
        // The index's lock before `inner`'s (the lock order).
        let text = self.text.read();
        let inner = self.inner.read();
        let text_of = |index: u64| match view_key(&inner.key(index)) {
            TermView::String(value) | TermView::LangString { value, .. } => Some(value.to_owned()),
            _ => None,
        };
        // Matches are entry numbers: as ids, by the entry's kind.
        let mut matches = match corpus {
            None => text.search(query, &text_of),
            Some(corpus) => text.search_over(query, &text_of, corpus),
        };
        for found in &mut matches {
            let kind = match view_key(&inner.key(found.id)) {
                TermView::LangString { .. } => TermKind::LangString,
                _ => TermKind::String,
            };
            found.id = TermId::new(kind, found.id).raw();
        }
        matches
    }

    /// The vector literals nearest to `query.vector` among the first `known` entries that
    /// `accept` takes (by id), nearest first; the index first takes in the vector literals
    /// interned since the last search, and builds or extends the graph the search uses.
    pub fn vector_search<'b>(
        &self,
        query: &super::VectorQuery,
        known: u64,
        accept: &(dyn Fn(TermId) -> bool + Sync),
        budget: &'b nrese_exec::Budget,
    ) -> Result<
        (
            nrese_exec::ChargedVec<nrese_vector::Hit, &'b nrese_exec::Budget>,
            super::VectorSearchReport,
        ),
        nrese_exec::BudgetExceeded,
    > {
        self.cover_vectors();
        if self.vectors.read().may_need_work(query) {
            let work = self.vectors.write().work_for(query);
            match work {
                super::vectors::Work::None => {}
                super::vectors::Work::Now => super::vectors::build(&self.vectors, query, None),
                super::vectors::Work::Background(reservation) => {
                    let builder = self.vector_builder.read().clone();
                    super::vectors::build_in_background(
                        std::sync::Arc::clone(&self.vectors),
                        query.clone(),
                        reservation,
                        builder.as_ref(),
                    );
                }
            }
        }
        let accept = |raw: u64| {
            let id = TermId::from_raw(raw);
            id.payload() < known && accept(id)
        };
        // What the search reads, taken under the lock; the search and `accept` run without
        // it (`accept` may intern and search again; the scans are parallel).
        let input = self.vectors.read().search_input(query);
        super::vectors::search(input, query, &accept, budget)
    }

    /// Builds the graph a search like `query` uses, covering every vector, before
    /// returning (a warm-up; searches build it themselves, large ones in the background).
    pub fn prepare_vector_graph(&self, query: &super::VectorQuery) {
        self.cover_vectors();
        let strategy = super::VectorStrategy::Approximate;
        let query = super::VectorQuery {
            strategy,
            ..query.clone()
        };
        if self.vectors.read().may_need_work(&query) {
            // A warm-up holds no reservation, and ends none a background build holds.
            super::vectors::build(&self.vectors, &query, None);
        }
    }

    /// Runs the vector graph builds searches start from now on through `builder`.
    pub(crate) fn set_vector_builder(&self, builder: super::vectors::VectorBuilder) {
        *self.vector_builder.write() = Some(builder);
    }

    /// The vector index, from its file at the first use, then with the vector literals
    /// interned since.
    fn cover_vectors(&self) {
        self.load_vectors();
        if self.vectors.read().covered() < self.len() {
            let mut vectors = self.vectors.write();
            let inner = self.inner.read();
            let end = inner.len();
            let mut start = vectors.covered();
            while start < end {
                let stop = (start + TEXT_BATCH).min(end);
                let keys: Vec<(u64, Key<'_>)> = (start..stop)
                    .map(|index| (index, inner.key(index)))
                    .collect();
                let literals: Vec<(u64, &str)> = keys
                    .iter()
                    .filter_map(|(index, key)| match view_key(key) {
                        TermView::Typed { value, datatype }
                            if datatype == nrese_vector::DATATYPE =>
                        {
                            Some((TermId::new(TermKind::TypedLiteral, *index).raw(), value))
                        }
                        _ => None,
                    })
                    .collect();
                vectors.extend(&literals, stop);
                start = stop;
            }
        }
    }

    /// Bytes of the vector index.
    pub fn vector_index_bytes(&self) -> usize {
        self.vectors.read().memory_bytes()
    }

    /// The IRIs whose local name's words match `query`, best first; the index first takes
    /// in the IRIs interned since the last search.
    pub fn iri_search(&self, query: &super::TextQuery) -> Vec<super::TextMatch> {
        self.iri_search_in(query, None)
    }

    /// [`Self::iri_search`], ranked among `corpus`'s documents alone where one is given
    /// (`SearchScope::Reader`), else among every indexed one.
    pub(crate) fn iri_search_in(
        &self,
        query: &super::TextQuery,
        corpus: Option<&super::text::Corpus>,
    ) -> Vec<super::TextMatch> {
        self.prepare_text(true, query.stem.as_deref());
        // The index's lock before `inner`'s (the lock order).
        let text = self.iri_text.read();
        let inner = self.inner.read();
        let text_of = |index: u64| match view_key(&inner.key(index)) {
            TermView::Iri(iri) => super::text::local_name_text(iri),
            _ => None,
        };
        let mut matches = match corpus {
            None => text.search(query, &text_of),
            Some(corpus) => text.search_over(query, &text_of, corpus),
        };
        for found in &mut matches {
            found.id = TermId::new(TermKind::Iri, found.id).raw();
        }
        matches
    }

    /// A private snapshot's search ([`super::text::Private`]):
    /// literals (`iris` false) or IRI names matching `query` among `corpus`'s documents, the
    /// shared ones below `start` through this dictionary's index (first taking in the terms
    /// interned since the last search, as [`Self::text_search_in`] does), the overlay's own
    /// through `local`. Matches are ids, by each document's kind.
    pub(crate) fn private_search(
        &self,
        iris: bool,
        query: &super::TextQuery,
        corpus: &super::text::Corpus,
        start: u64,
        local: &super::text::Local,
    ) -> Vec<super::TextMatch> {
        self.prepare_text(iris, query.stem.as_deref());
        // The index's lock before `inner`'s (the lock order).
        let text = match iris {
            true => self.iri_text.read(),
            false => self.text.read(),
        };
        let inner = self.inner.read();
        let text_of = |document: u64| match document < start {
            false => local.text(document).map(str::to_owned),
            true => match (iris, view_key(&inner.key(document))) {
                (true, TermView::Iri(iri)) => super::text::local_name_text(iri),
                (false, TermView::String(value) | TermView::LangString { value, .. }) => {
                    Some(value.to_owned())
                }
                _ => None,
            },
        };
        let source = super::text::Private::new(&text, corpus, start, local, query.stem.as_deref());
        let mut matches = super::text::search_with(query, &text_of, &source);
        for found in &mut matches {
            let kind = match (found.id < start, iris) {
                (false, _) => local.kind(found.id).unwrap_or(TermKind::String),
                (true, true) => TermKind::Iri,
                (true, false) => match view_key(&inner.key(found.id)) {
                    TermView::LangString { .. } => TermKind::LangString,
                    _ => TermKind::String,
                },
            };
            found.id = TermId::new(kind, found.id).raw();
        }
        matches
    }

    /// The ids of the entries `0..limit` whose text passes `test`, sorted: one parallel
    /// substring search over the arenas (`super::strings`).
    pub fn matching_strings(&self, test: &super::StringTest<'_>, limit: u64) -> Vec<TermId> {
        self.matching_strings_scan(test, limit).0
    }

    /// [`Self::matching_strings`], and what its scan did: every arena's slices (a bulk
    /// load's 256 shards' too) in one parallel loop, with searchers built once.
    pub fn matching_strings_scan(
        &self,
        test: &super::StringTest<'_>,
        limit: u64,
    ) -> (Vec<TermId>, super::StringScan) {
        // A prefix: a range of the text order, where it is at hand.
        if matches!(
            test.placement,
            super::Placement::Start | super::Placement::Whole
        ) && !test.needle.is_empty()
            && !test.ascii_case_insensitive
            && self.text_order_ready()
        {
            return self.prefix_matches(test, limit);
        }
        // The keys as they are now, held with no lock: the parallel loop runs on the caller's
        // pool, and no job it takes on there can wait for a lock this scan holds.
        let view = self.view();
        let inner = view.pieces();
        let below = |start: u64, count: usize| (limit.saturating_sub(start) as usize).min(count);
        let heaps: Vec<&Heap> = inner
            .segments
            .iter()
            .filter_map(|segment| match &**segment {
                Segment::Heap(heap) => Some(heap),
                Segment::Adopted(_) => None,
            })
            .chain([&inner.heap])
            .collect();
        let mut arenas = 0;
        let mut parts: Vec<Part<'_>> = Vec::new();
        if let Some(base) = &inner.base {
            arenas += 1;
            let entries = below(0, base.len as usize);
            parts.extend(super::strings::slices(entries).map(|s| Part::Base(base, s)));
        }
        for heap in &heaps {
            arenas += 1;
            for (b, block) in heap.blocks.iter().enumerate() {
                let start = heap.start + (b * BLOCK) as u64;
                let entries = below(start, block.len());
                parts.extend(super::strings::slices(entries).map(|s| Part::Keys(block, start, s)));
            }
            // The tail's keys where they are: nothing copied, none at or past the limit.
            let start = heap.start + (heap.blocks.len() * BLOCK) as u64;
            let entries = below(start, heap.tail.len());
            parts.extend(super::strings::slices(entries).map(|s| Part::Tail(&heap.tail, start, s)));
        }
        // A bulk load's terms: each shard's arena, its entries numbered to their ids
        // (an entry that existed already shows under its own id too: deduplicated).
        for segment in &inner.segments {
            let Segment::Adopted(adopted) = &**segment else {
                continue;
            };
            if limit <= adopted.start {
                continue;
            }
            for (s, shard) in adopted.shards.iter().enumerate() {
                arenas += 1;
                parts.extend(
                    super::strings::slices(shard.len()).map(|slice| Part::Shard(adopted, s, slice)),
                );
            }
        }
        let matcher = super::strings::Matcher::new(test);
        super::strings::scan(&matcher, arenas, &parts, |part, out| match *part {
            Part::Base(base, slice) if base.codec.is_some() => {
                decoded_slice(base, &matcher, test, slice, out)
            }
            Part::Base(base, slice) => matcher.slice(&base.arena, &base.offsets, slice, 0, out),
            Part::Keys(block, start, slice) => {
                matcher.slice(&block.bytes, &block.ends[..], slice, start, out)
            }
            // Each key an arena of one entry: the search never runs into the next key.
            Part::Tail(keys, start, (first, last)) => (first..last)
                .map(|i| {
                    let key = &keys[i];
                    let ends = [key.len() as u64];
                    matcher.slice(key, &ends[..], (0, 1), start + i as u64, out)
                })
                .sum(),
            Part::Shard(adopted, s, slice) => {
                let shard = &adopted.shards[s];
                let from = out.len();
                let tested = matcher.slice(adopted.text_of(s), &shard.ends[..], slice, 0, out);
                let mut kept = from;
                for i in from..out.len() {
                    let found = out[i];
                    let id = adopted.id_of(s, found.payload() as usize);
                    if id < limit {
                        out[kept] = TermId::new(found.kind(), id);
                        kept += 1;
                    }
                }
                out.truncate(kept);
                tested
            }
        })
    }

    /// Whether a prefix search is a few binary searches: the entries are in text order
    /// (the mapped base's, and the others' in memory), or few enough to sort on the way.
    pub fn text_order_ready(&self) -> bool {
        const SORTED_ON_THE_WAY: u64 = 1 << 20;
        let inner = self.inner.read();
        let first = match &inner.base {
            Some(base) if base.order.is_some() => base.len,
            Some(_) => 0,
            None => 0,
        };
        let order = self.order.read();
        let covered = if order.first == first {
            order.covered
        } else {
            first
        };
        inner.len().saturating_sub(covered) <= SORTED_ON_THE_WAY
    }

    /// The entries below `limit` that pass `test`, a prefix test, from the text order.
    ///
    /// The kept order is cloned first, then the keys are viewed: the view holds every entry
    /// the order does. Where the order doesn't cover the view, it is extended from the view
    /// with no lock held, the answer read from the extension; the extension is installed only
    /// if the kept order is still the one it extended, in the generation the view read.
    fn prefix_matches(
        &self,
        test: &super::StringTest<'_>,
        limit: u64,
    ) -> (Vec<TermId>, super::StringScan) {
        let kept = self.order.read().clone();
        let view = self.view();
        #[cfg(test)]
        between_view_and_install();
        let inner = view.pieces();
        let key = |index: u64| inner.key(index);
        let needle = test.needle.as_bytes();
        let mut candidates: Vec<u64> = Vec::new();
        let first = match inner.base.as_ref().and_then(|base| base.order.as_ref()) {
            Some(order) => {
                let (start, end) = super::order::prefix_range(order, &key, needle);
                candidates.extend(order[start..end].iter().map(|&i| u64::from(i)));
                inner.base_len()
            }
            None => 0,
        };
        let order = if kept.covers(first, inner.len()) {
            kept
        } else {
            let mut extended = kept.clone();
            extended.extend(first, inner.len(), &key);
            if kept.generation == view.generation() {
                let mut current = self.order.write();
                if current.same(&kept) {
                    *current = extended.clone();
                }
            }
            extended
        };
        let (start, end) = super::order::prefix_range(&order.order, &key, needle);
        candidates.extend_from_slice(&order.order[start..end]);
        candidates.retain(|&index| index < limit);
        let scan = super::StringScan {
            keys_tested: candidates.len() as u64,
            ..super::StringScan::default()
        };
        let mut ids: Vec<TermId> = candidates
            .into_iter()
            .filter_map(|index| super::strings::passes(&key(index), index, None, test))
            .collect();
        ids.sort_unstable();
        (ids, scan)
    }

    /// The text order of the entries `0..len` as checkpoint indices: the mapped base's
    /// order merged with that of the others, from the in-memory order where it covers them,
    /// else sorted here (and not kept: the checkpoint's base takes them over). What it
    /// allocates for them is charged to `budget` first ([`super::order::sorted_within`]),
    /// the order with its capacity; refused, it fails with [`EngineError::MemoryLimit`],
    /// having freed what it made before releasing its charge.
    pub(crate) fn text_order<'b>(
        &self,
        len: u64,
        budget: &'b Budget,
    ) -> EngineResult<ChargedVec<u32, &'b Budget>> {
        // The kept order cloned, then the keys viewed (holding every entry the order does):
        // the sort runs with no lock held ([`prefix_matches`](Self::prefix_matches)).
        let order = self.order.read().clone();
        let (_view_held, view) = self.view_within(budget)?;
        let inner = view.pieces();
        debug_assert!(
            len <= inner.len(),
            "a checkpoint of entries the dictionary holds"
        );
        let key = |index: u64| inner.key(index);
        let text = |index: u64| super::order::text_in(key(index));
        let (base, first): (&[u32], u64) =
            match inner.base.as_ref().and_then(|base| base.order.as_ref()) {
                Some(order) => (order, inner.base_len()),
                None => (&[], 0),
            };
        // The others: the kept order where it covers them, else sorted. Declared before
        // the sorted order, its reservation is released after it is freed.
        let _sorted_held: Reservation<&Budget>;
        let sorted: Vec<u32>;
        let kept: &[u64];
        if order.covers(first, len.max(first)) {
            (kept, sorted, _sorted_held) = (&order.order, Vec::new(), Reservation::new(budget));
        } else {
            kept = &[];
            (sorted, _sorted_held) =
                super::order::sorted_within(first.min(len)..len, &key, budget)?;
        }
        let rest = kept
            .iter()
            .copied()
            .filter(|&i| i < len)
            .chain(sorted.iter().map(|&i| u64::from(i)));
        // Merged straight from both orders: no copies of them.
        let capacity = base.len() + len.saturating_sub(first) as usize;
        let mut base = base
            .iter()
            .map(|&i| u64::from(i))
            .filter(|&i| i < len)
            .peekable();
        let mut rest = rest.peekable();
        // The base's next entry, decoded once where its keys are compressed, into room
        // charged first. The others' keys are in place: they follow the base (`first` is
        // its length), and a base without an order is never compressed (format < 7).
        let mut decoded = ChargedVec::new(budget);
        let mut merged = ChargedVec::with_capacity(budget, capacity)?;
        merged.fill(capacity, |room| -> Result<(), BudgetExceeded> {
            // Compared while both have entries; then the rest of either follows unread.
            while let (Some(&b), Some(_)) = (base.peek(), rest.peek()) {
                let b_text = super::order::text_of(inner.key_within(b, &mut decoded)?);
                let b_text = b_text.unwrap_or_default();
                // The others before it; equal texts: the base's (lower) index first.
                while let Some(&r) = rest.peek() {
                    if (b_text, b) <= (&*text(r), r) {
                        break;
                    }
                    room.push(r as u32);
                    rest.next();
                }
                room.push(b as u32);
                base.next();
            }
            base.for_each(|b| room.push(b as u32));
            rest.for_each(|r| room.push(r as u32));
            Ok(())
        })??;
        drop(decoded);
        Ok(merged)
    }

    /// Decodes an id back into a term. Returns `None` for ids that do not belong to this
    /// dictionary (or the default-graph marker).
    pub fn decode(&self, id: TermId) -> Option<Term> {
        self.terms(None).decode(id)
    }

    /// [`Self::decode`] of `id`, what it allocates charged first through `charge`, for the
    /// whole term: an inline literal's text, a dictionary term's text and for a key stored
    /// compressed the buffers it is decompressed through, a triple term's components so and
    /// its boxes. `Ok(None)` for an id that isn't a term of the dictionary (charged first if
    /// only its decode tells, as for a triple term whose predicate isn't an IRI).
    ///
    /// `charge` is called with no lock of the dictionary held, once, or again where a rebase
    /// came between the bound and the decode: each call charges an increment, and what the
    /// decode holds is covered by their sum. A refusal ends it, nothing decoded; what was
    /// charged before stays the caller's to release.
    pub fn decode_charged<E>(
        &self,
        id: TermId,
        charge: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<Term>, E> {
        self.decode_charged_in(None, id, charge)
    }

    /// [`Self::decode_charged`]'s bound for `id`, as the dictionary stores it now; `None` for
    /// an id that isn't a term of the dictionary.
    pub fn decode_bound(&self, id: TermId) -> Option<usize> {
        self.terms(None).bound(id)
    }

    /// The one way to decode a term of the dictionary, and of a private view of it with `own`
    /// entries ([`Terms`]).
    pub(super) fn terms<'a>(&'a self, own: Option<&'a dyn OwnKeys>) -> Terms<'a> {
        Terms {
            dictionary: self,
            inner: OnceCell::new(),
            own,
        }
    }

    /// Calls `f` with a borrowed view of the dictionary term `id`, without allocating: the
    /// view points into the arena under the read lock, so `f` must be short. `None` for
    /// inline ids (which carry their value, see [`TermId`]) and unknown ids.
    pub fn with_view<R>(&self, id: TermId, f: impl FnOnce(TermView<'_>) -> R) -> Option<R> {
        if !id.kind().is_dictionary() {
            return None;
        }
        let inner = self.inner.read();
        if id.payload() >= inner.len() {
            return None;
        }
        Some(f(view_key(&inner.key(id.payload()))))
    }

    /// Calls `f` with a lookup of entry views below `limit`, all under one read lock: for
    /// writing many terms (result serialisation) without a lock per term. `f` may decode
    /// ([`Self::decode`] reads recursively) but not intern, search or take any other lock
    /// (the lock order in the module docs).
    pub fn with_views<R>(
        &self,
        limit: u64,
        f: impl for<'v> FnOnce(&'v dyn Fn(TermId) -> Option<TermView<'v>>) -> R,
    ) -> R {
        self.with_views_and_components(limit, |view, _| f(view))
    }

    /// Calls `f` with a lookup of entry views and a lookup of triple-term component ids below
    /// `limit`, both under one read lock: for compiled filters that read strings and triple-term
    /// parts over many rows without re-locking per row. `f` obeys the same rules as
    /// [`Self::with_views`]: it may decode, not intern, search or take any other lock.
    pub fn with_views_and_components<R>(
        &self,
        limit: u64,
        f: impl for<'v> FnOnce(
            &'v dyn Fn(TermId) -> Option<TermView<'v>>,
            &'v dyn Fn(TermId) -> Option<[TermId; 3]>,
        ) -> R,
    ) -> R {
        let inner = self.inner.read();
        let len = inner.len().min(limit);
        // Keys decoded from a compressed base stay here while their views are out.
        let decoded = Decoded::default();
        let view = |id: TermId| {
            (id.kind().is_dictionary() && id.payload() < len).then(|| {
                // Inlined here alone: a caller's loop over many views keeps the decode in
                // line (package 2b's B17 count); every other caller gets `view_key`'s.
                decode_view(match inner.key(id.payload()) {
                    Key::Borrowed(key) => key,
                    Key::Owned(key) => decoded.keep(key),
                })
            })
        };
        let components = |id: TermId| {
            if id.kind() != TermKind::Triple || id.payload() >= len {
                return None;
            }
            stored_triple_ids(&inner, id.payload())
        };
        f(&view, &components)
    }

    /// Interns all four components of `quad`. Only the engine's writer calls this.
    ///
    /// Invariant: its object nests within [`Self::triple_depth_limit`] (the only place a
    /// quad holds a triple term); past it is the caller's error, a panic before the lock.
    /// [`Self::check_term`] refuses it instead.
    pub(crate) fn intern_quad(&self, quad: QuadRef<'_>) -> EncodedQuad {
        self.assert_within_bound(quad.object);
        let mut inner = self.inner.write();
        let mut key = Vec::with_capacity(64);
        let mut intern = |term| self.intern_locked(&mut inner, &mut key, term);
        let subject = intern(quad.subject.into());
        let predicate = intern(quad.predicate.into());
        let object = intern(quad.object);
        let graph = match graph_term(quad.graph_name) {
            Some(term) => intern(term),
            None => TermId::DEFAULT_GRAPH,
        };
        EncodedQuad::new(subject, predicate, object, graph)
    }

    /// Interns every term of a batch of quads. Safe to call from many threads at once: the
    /// keys are encoded, hashed and deduplicated per batch without the lock, which is then
    /// held once, for the distinct keys only. Ids depend on the interleaving of concurrent
    /// batches, which is fine: they are logged by key, never recomputed.
    pub(crate) fn intern_quads_pending(
        &self,
        quads: &[Quad],
        pending: &Pending,
        (chunk, batch): (u32, u32),
        scratch: &mut BatchScratch,
    ) -> Vec<EncodedQuad> {
        let BatchScratch {
            keys,
            slots,
            indexes,
            by_shard,
        } = scratch;
        keys.clear();
        keys.slots(self, quads, slots);
        // Known keys under the shared lock; the others go to `pending`, each shard locked
        // once, at their positions in the input.
        indexes.clear();
        {
            let inner = self.inner.read();
            indexes.extend(keys.keys.iter().map(|key| {
                inner
                    .find(key.hash, &keys.arena[key.start..key.end])
                    .unwrap_or(NEW)
            }));
        }
        pending.intern((chunk, batch), indexes, by_shard, |i| {
            let key = &keys.keys[i];
            (&keys.arena[key.start..key.end], key.hash)
        });
        keys.resolve(slots, indexes)
    }

    /// Numbers a bulk load's `pending` terms after the entries there are (in the order of
    /// their first occurrence in the input: [`super::pending`]), adds them as a segment
    /// (their text moved into one arena), then calls `remap` with them so the load's
    /// quads take their ids. Readers go on meanwhile; writers wait for the adoption.
    ///
    /// The texts move into the arena before the adoption guard is taken
    /// ([`Pending::gather`]). The guard is held across the numbering only, whose parallel
    /// parts run on threads of no pool and take no lock
    /// ([`super::pending::Gathered::number`]): every one ends, whatever waits for the
    /// dictionary. `remap` runs after the guard is let go, with any parallel work it likes:
    /// the ids it reads are published, and the terms are entries before any quad refers to
    /// them (as an aborted transaction's are).
    pub(crate) fn adopt_pending(&self, pending: Pending, remap: impl FnOnce(&Adopted)) {
        if pending.is_empty() {
            remap(&Adopted::empty(self.len()));
            return;
        }
        let gathered = pending.gather();
        let segment = {
            let inner = self.inner.upgradable_read();
            let held: &Inner = &inner;
            // A load into an empty dictionary finds none of its terms there: no hashing.
            let empty = held.len() == 0;
            let adopted = gathered.number(held.len(), |key| match empty {
                true => None,
                false => held.find(key_hash(key), key),
            });
            let mut inner = parking_lot::RwLockUpgradableReadGuard::upgrade(inner);
            inner.adopt(adopted)
        };
        let Segment::Adopted(adopted) = &*segment else {
            unreachable!("an adoption's segment");
        };
        remap(adopted);
    }

    /// Encodes `quad` without interning; `None` if any term is unknown (below `limit`).
    pub(crate) fn lookup_quad_bounded(&self, quad: QuadRef<'_>, limit: u64) -> Option<EncodedQuad> {
        let graph = match graph_term(quad.graph_name) {
            Some(term) => self.lookup_bounded(term, limit)?,
            None => TermId::DEFAULT_GRAPH,
        };
        Some(EncodedQuad::new(
            self.lookup_bounded(quad.subject.into(), limit)?,
            self.lookup_bounded(quad.predicate.into(), limit)?,
            self.lookup_bounded(quad.object, limit)?,
            graph,
        ))
    }

    /// Decodes an encoded quad; `None` if an id is unknown or in an impossible position.
    pub fn decode_quad(&self, quad: EncodedQuad) -> Option<Quad> {
        let graph_name = if quad.graph.is_default_graph() {
            GraphName::DefaultGraph
        } else {
            NamedOrBlankNode::try_from(self.decode(quad.graph)?)
                .ok()?
                .into()
        };
        let Term::NamedNode(predicate) = self.decode(quad.predicate)? else {
            return None;
        };
        Some(Quad::new(
            NamedOrBlankNode::try_from(self.decode(quad.subject)?).ok()?,
            predicate,
            self.decode(quad.object)?,
            graph_name,
        ))
    }

    /// The plain keys of a sample of the entries `0..len`, spread over them, each charged to
    /// `budget` before it is copied (or decoded): what a checkpoint's symbol tables are
    /// trained on ([`super::vocabulary`]).
    pub(crate) fn sample_within<'b>(
        &self,
        len: u64,
        budget: &'b Budget,
    ) -> Result<Sample<'b>, BudgetExceeded> {
        let inner = self.inner.read();
        let (mut sample, mut decoded) = (Sample::new(budget), ChargedVec::new(budget));
        for index in Codec::sample_indexes(len.min(inner.len())) {
            sample.push(inner.key_within(index, &mut decoded)?)?;
        }
        Ok(sample)
    }

    /// Raw key bytes of entries `[from, to)`, in id order. Used by the WAL and checkpoints.
    pub(crate) fn export_keys(&self, from: u64, to: u64) -> Vec<Vec<u8>> {
        let inner = self.inner.read();
        (from..to.min(inner.len()))
            .map(|index| inner.key(index).into_owned())
            .collect()
    }

    /// Calls `f` with the key of each entry in `from..to`, in id order, holding the read
    /// lock for the range, until `f` fails: checkpoints read the dictionary in chunks with
    /// this. A key of a compressed base is decoded into `decoded`, its room charged first.
    pub(crate) fn for_each_key<B, E>(
        &self,
        from: u64,
        to: u64,
        decoded: &mut ChargedVec<u8, B>,
        mut f: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        B: std::ops::Deref<Target = Budget>,
        E: From<BudgetExceeded>,
    {
        let inner = self.inner.read();
        for index in from..to.min(inner.len()) {
            f(inner.key_within(index, decoded)?)?;
        }
        Ok(())
    }

    /// Restores a checkpoint's mapped entries into this empty dictionary.
    pub(crate) fn restore_base(&self, base: Base) -> EngineResult<()> {
        let mut inner = self.inner.write();
        if inner.len() != 0 {
            return Err(EngineError::Corruption(
                "checkpoint dictionary restored into a non-empty dictionary".to_owned(),
            ));
        }
        *inner = Inner::with_base(base, inner.generation);
        Ok(())
    }

    /// Reserves room for `suffix`'s entries, the next ids, so that installing them after the
    /// publisher's durable step allocates nothing and can't fail ([`Prepared::install`]).
    /// Under the writer slot, which `slot` proves: no one else adds entries until the install.
    /// The room outlives a rebase meanwhile ([`Self::rebase`]). Refused, the entries and the
    /// promise are unchanged; room already grown may stay, as slack.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "publications prepare with it in package 9 (activation)"
        )
    )]
    pub(crate) fn prepare<'s>(
        &'s self,
        slot: &'s super::slot::WriterGuard<'s>,
        suffix: &'s Suffix,
    ) -> Result<Prepared<'s>, PrepareError> {
        let end = suffix.start().checked_add(suffix.len());
        if end.is_none_or(|end| end > super::pending::PROVISIONAL) {
            return Err(PrepareError::Full);
        }
        // What waiting for a lock allocates on this thread, made now: the install waits for
        // readers on this thread (`Prepared` can't leave it), after the durable step.
        super::slot::warm_parking();
        let mut inner = self.inner.write();
        if inner.len() != suffix.start() {
            return Err(PrepareError::Diverged {
                start: suffix.start(),
                len: inner.len(),
            });
        }
        let more = usize::try_from(suffix.len()).map_err(|_| PrepareError::NoRoom)?;
        inner.promise(more).map_err(|_| PrepareError::NoRoom)?;
        Ok(Prepared {
            dictionary: self,
            suffix,
            installed: false,
            _slot: slot,
            _here: std::marker::PhantomData,
        })
    }

    /// [`Prepared::install`]: `suffix`'s keys, the next ids, into the room promised.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "publications install with it in package 9 (activation)"
        )
    )]
    pub(super) fn install_suffix(&self, suffix: &Suffix) {
        let mut inner = self.inner.write();
        debug_assert_eq!(inner.len(), suffix.start(), "prepared at this length");
        debug_assert!(inner.promised() as u64 >= suffix.len(), "room promised");
        inner.install(suffix.keys());
    }

    /// A prepared install given up (dropped): the room stays as slack.
    pub(super) fn unpromise(&self) {
        self.inner.write().unpromise();
    }

    /// Seals installed keys into blocks (the tail an install leaves unsealed), copying them
    /// once. Ids and keys stay as they were. Under the writer slot, after the publication.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "publications seal after their install in package 9"
        )
    )]
    pub(crate) fn seal(&self, _slot: &super::slot::WriterGuard<'_>) {
        self.inner.write().seal();
    }

    /// Serves the entries `0..base.len` from `base`, a checkpoint of them that this engine
    /// has written, instead of from memory or an older checkpoint; later entries stay in
    /// memory. `false` (and nothing changes) if the dictionary already uses a longer base.
    pub(crate) fn rebase(&self, base: Base) -> EngineResult<bool> {
        let mut inner = self.inner.write();
        let len = base.len;
        if len <= inner.base_len() {
            return Ok(false);
        }
        if len > inner.len() || *base.plain(len - 1) != *inner.key(len - 1) {
            return Err(EngineError::Corruption(
                "a checkpoint's dictionary doesn't match the dictionary".to_owned(),
            ));
        }
        // A new generation: a text order built for the old one is never installed. Views taken
        // before keep the old pieces, and read every key they held.
        let generation = inner.generation + 1;
        let mut next = Inner::with_base(base, generation);
        for index in len..inner.len() {
            let key = inner.key(index);
            next.push(&key, key_hash(&key));
        }
        // A prepared install's room, reserved in the new state too, past the entries it holds
        // now, or the rebase gives up and nothing changes: the install allocates nothing
        // either way ([`Self::prepare`]).
        if next.keep_promise(&inner).is_err() {
            return Err(EngineError::Io(std::io::Error::from(
                std::io::ErrorKind::OutOfMemory,
            )));
        }
        *inner = next;
        // The in-memory text order covered entries the base orders now.
        *self.order.write() = super::order::TextOrder::at(generation);
        Ok(true)
    }

    /// Restores a checkpoint's dictionary into this empty one: `keys` in id order. Keys are
    /// validated and hashed in parallel, appended to the arena at once and indexed in a
    /// table sized up front; a duplicate key is corruption.
    pub(crate) fn restore_keys(&self, keys: &[&[u8]]) -> EngineResult<()> {
        use rayon::prelude::*;
        let hashes: Vec<u64> = keys
            .par_iter()
            .map(|key| validate_key(key).map(|()| key_hash(key)))
            .collect::<EngineResult<_>>()?;
        let mut inner = self.inner.write();
        if inner.len() != 0 {
            return Err(EngineError::Corruption(
                "checkpoint dictionary restored into a non-empty dictionary".to_owned(),
            ));
        }
        inner.heap = Heap::of_keys(0, keys, hashes).map_err(|index| {
            EngineError::Corruption(format!("duplicate dictionary key at {index}"))
        })?;
        Ok(())
    }

    /// Re-adds a raw key during recovery. The key must land exactly at `expected_index`.
    pub(crate) fn restore_key(&self, expected_index: u64, key: &[u8]) -> EngineResult<()> {
        validate_key(key)?;
        let hash = key_hash(key);
        let mut inner = self.inner.write();
        let len = inner.len();
        if let Restore::Append = restored(&inner, len, expected_index, key, hash)? {
            inner.push(key, hash);
        }
        Ok(())
    }

    /// Restores `keys` at `start..` under one write lock, all or none: checked alone first
    /// ([`check_logged_keys`]), then each checked as [`Self::restore_key`] takes one (under
    /// this lock: another interner may have added entries before it), then the ones past the
    /// dictionary's end appended in order.
    pub(crate) fn restore_keys_checked(&self, start: u64, keys: &[&[u8]]) -> EngineResult<()> {
        check_logged_keys(start, keys)?;
        let mut inner = self.inner.write();
        let hashes = check_restore(&inner, start, keys)?;
        let len = inner.len();
        // Every new triple term of the batch within the limit, before the first key is pushed:
        // resolved against the entries held and the batch's own earlier keys.
        let limit = self.triple_depth_limit();
        let key_at = |index: u64| match index.checked_sub(start) {
            Some(offset) if index >= len => keys.get(offset as usize).map(|k| Key::from(*k)),
            _ => (index < len).then(|| inner.key(index)),
        };
        for (offset, key) in keys.iter().enumerate() {
            let index = start + offset as u64;
            if index >= len {
                key_depth_within(&key_at, index, Key::from(*key), limit)?;
            }
        }
        for (offset, (key, hash)) in keys.iter().zip(hashes).enumerate() {
            if start + offset as u64 >= len {
                inner.push(key, hash);
            }
        }
        Ok(())
    }
}

/// Whether `term` may be interned, or the refusal, its depth counted along its objects
/// without recursion. Past the ceiling ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`]) never, refused
/// before `held` is asked, so nothing past it is looked up. Past `limit` (the configured one,
/// at most the ceiling) only where `held` finds it already interned: lowering the limit
/// refuses only new deeper terms.
pub(crate) fn check_held(
    term: TermRef<'_>,
    limit: usize,
    held: impl FnOnce() -> bool,
) -> Result<(), nrese_rdf::TermTooDeep> {
    let depth = nrese_rdf::triple_depth(term);
    nrese_rdf::check_triple_depth(depth, nrese_rdf::MAX_TRIPLE_TERM_DEPTH)?;
    match nrese_rdf::check_triple_depth(depth, limit) {
        Err(refused) if !held() => Err(refused),
        _ => Ok(()),
    }
}

/// How deep the term keyed `key` at `index` nests, counted along its objects by reading at
/// most `limit + 1` keys through `key_at` (none for a key that isn't a triple term's), or the
/// refusal ([`EngineError::TermTooDeep`], its depth counted to one past `limit`). Each step
/// checks the reference it follows: an object's id is below its triple's own, and its key is a
/// triple term's where its kind says so; a bad one is corruption.
fn key_depth_within<'k>(
    key_at: &dyn Fn(u64) -> Option<Key<'k>>,
    index: u64,
    key: Key<'k>,
    limit: usize,
) -> EngineResult<usize> {
    let (mut index, mut key, mut depth) = (index, key, 0usize);
    loop {
        if key.first() == Some(&TAG_TRIPLE) {
            // A text-keyed triple term (the first RDF 1.2 version's): its text read without
            // recursion, as its decode reads it.
            let text = std::str::from_utf8(&key[1..]).unwrap_or_default();
            depth = depth.saturating_add(super::text_triple::depth(text));
            nrese_rdf::check_triple_depth(depth, limit)?;
            return Ok(depth);
        }
        let Some(ids) = triple_ids(&key) else {
            return Ok(depth);
        };
        let next = triple_references(index, ids)?;
        depth += 1;
        nrese_rdf::check_triple_depth(depth, limit)?;
        let Some(next) = next else {
            return Ok(depth);
        };
        let Some(found) = key_at(next) else {
            return Err(EngineError::Corruption(format!(
                "triple term {index} names object {next}, which isn't held"
            )));
        };
        if triple_ids(&found).is_none() && found.first() != Some(&TAG_TRIPLE) {
            return Err(EngineError::Corruption(format!(
                "triple term {index} names object {next}, whose key isn't a triple term's"
            )));
        }
        (index, key) = (next, found);
    }
}

/// The references of the triple term with component `ids` at entry `index`, as an entry's
/// own: its subject an IRI or a blank node and its predicate an IRI, each an earlier entry
/// where it is one (a triple term there would make its decode recurse without bound), and its
/// object, where it is a triple term, an earlier entry: returned. A bad one is corruption.
fn triple_references(
    index: u64,
    [subject, predicate, object]: [TermId; 3],
) -> EngineResult<Option<u64>> {
    let earlier = |id: TermId| !id.kind().is_dictionary() || id.payload() < index;
    let subject_ok = matches!(subject.kind(), TermKind::Iri | TermKind::BlankNode);
    if !(subject_ok && predicate.kind() == TermKind::Iri)
        || !earlier(subject)
        || !earlier(predicate)
    {
        return Err(EngineError::Corruption(format!(
            "triple term {index} names a subject or predicate that isn't an earlier IRI or \
             blank node"
        )));
    }
    if object.kind() != TermKind::Triple {
        return Ok(None);
    }
    let next = object.payload();
    if next >= index {
        return Err(EngineError::Corruption(format!(
            "triple term {index} names object {next}, not an earlier entry"
        )));
    }
    Ok(Some(next))
}

/// A replicated batch's `keys` at `start..`, checked alone, as a log writes them: every
/// check of a key that doesn't depend on the dictionary it goes into. Each a valid key with
/// the separators its kind has, none twice, each triple term's references an entry's own
/// ([`triple_references`]) and earlier than it, each that the batch holds of the kind its id
/// says, and no triple term nesting past the ceiling ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`])
/// along the objects the batch holds. Anything else is corruption: the batch isn't what a
/// log holds. Whether the keys continue a dictionary, and the depth along the entries it
/// holds, is [`Dictionary::restore_keys_checked`]'s to check. `start + keys.len()` is
/// within u64.
pub(crate) fn check_logged_keys(start: u64, keys: &[&[u8]]) -> EngineResult<()> {
    let mut seen: HashTable<usize> = HashTable::with_capacity(keys.len());
    // Each key's depth along the objects the batch holds (an entry held counts as none).
    let mut depths: Vec<usize> = Vec::with_capacity(keys.len());
    for (offset, key) in keys.iter().enumerate() {
        validate_key(key)?;
        let index = start + offset as u64;
        // A language tag, a direction or a datatype ends at a separator.
        let separators = match key[0] {
            TAG_LANG | TAG_TYPED => 1,
            TAG_DIR_LANG => 2,
            _ => 0,
        };
        if key[1..].iter().filter(|&&byte| byte == SEP).count() < separators {
            return Err(EngineError::Corruption(format!(
                "dictionary key {index} lacks a separator its kind has"
            )));
        }
        let hash = key_hash(key);
        if let Some(&already) = seen.find(hash, |&other| keys[other] == *key) {
            return Err(EngineError::Corruption(format!(
                "duplicate dictionary key logged at {index} (already {})",
                start + already as u64
            )));
        }
        seen.insert_unique(hash, offset, |&other| key_hash(keys[other]));
        let depth = if key[0] == TAG_TRIPLE {
            // A text-keyed triple term: its depth read from its text, as its decode reads it.
            super::text_triple::depth(std::str::from_utf8(&key[1..]).unwrap_or_default())
        } else if let Some(ids) = triple_ids(key) {
            triple_references(index, ids)?;
            for id in ids.into_iter().filter(|id| id.kind().is_dictionary()) {
                let entry = id.payload();
                if entry >= index {
                    return Err(EngineError::Corruption(format!(
                        "triple term {index} names entry {entry}, not an earlier one"
                    )));
                }
                if let Some(at) = entry.checked_sub(start)
                    && logged_kind(keys[at as usize]) != id.kind()
                {
                    return Err(EngineError::Corruption(format!(
                        "triple term {index} names entry {entry} as {:?}, whose key is \
                         another kind's",
                        id.kind()
                    )));
                }
            }
            // One deeper than its object, where that is a triple term the batch holds.
            let object = ids[2];
            let below = match object.kind() {
                TermKind::Triple => object
                    .payload()
                    .checked_sub(start)
                    .map_or(0, |at| depths[at as usize]),
                _ => 0,
            };
            below.saturating_add(1)
        } else {
            0
        };
        if depth > nrese_rdf::MAX_TRIPLE_TERM_DEPTH {
            return Err(EngineError::Corruption(format!(
                "triple term {index} nests deeper than {} levels",
                nrese_rdf::MAX_TRIPLE_TERM_DEPTH
            )));
        }
        depths.push(depth);
    }
    Ok(())
}

/// The kind of the term a valid dictionary key holds.
fn logged_kind(key: &[u8]) -> TermKind {
    match key[0] {
        TAG_IRI => TermKind::Iri,
        TAG_BNODE => TermKind::BlankNode,
        TAG_STRING => TermKind::String,
        TAG_LANG | TAG_DIR_LANG => TermKind::LangString,
        TAG_TRIPLE | TAG_TRIPLE_IDS => TermKind::Triple,
        _ => TermKind::TypedLiteral,
    }
}

impl Dictionary {
    /// How deep the triple term `id` nests, counted along its objects by reading at most
    /// `limit + 1` keys, nothing decoded, or the refusal ([`EngineError::TermTooDeep`]); 0 for
    /// a term that isn't a triple term. A bad reference on the way is corruption. For a triple
    /// term made from ids: its depth is one more than its object's.
    pub fn triple_depth_within(&self, id: TermId, limit: usize) -> EngineResult<usize> {
        if id.kind() != TermKind::Triple {
            return Ok(0);
        }
        let inner = self.inner.read_recursive();
        let len = inner.len();
        let index = id.payload();
        if index >= len {
            return Err(EngineError::UnknownTerm(id.raw()));
        }
        let key_at = |at: u64| (at < len).then(|| inner.key(at));
        key_depth_within(&key_at, index, inner.key(index), limit)
    }
}

/// What restoring a logged key does to a dictionary of `len` entries.
enum Restore {
    /// Entry `index` is already this key.
    Present,
    /// The key goes at the end, `index == len`.
    Append,
}

/// The one rule of restoring a logged key at `index` into `inner`, as if it had `len`
/// entries (the keys of a batch being checked count as appended): an index below `len`
/// must hold the same key, `len` takes a key that is nowhere else, and anything past it is
/// a gap.
fn restored(inner: &Inner, len: u64, index: u64, key: &[u8], hash: u64) -> EngineResult<Restore> {
    if index < len {
        return match index < inner.len() && inner.key(index) == key {
            true => Ok(Restore::Present),
            false => Err(EngineError::Corruption(format!(
                "dictionary entry {index} differs from the logged key"
            ))),
        };
    }
    if index != len {
        return Err(EngineError::Corruption(format!(
            "dictionary gap: expected entry {index}, dictionary has {len}"
        )));
    }
    if let Some(already) = inner.find(hash, key) {
        return Err(EngineError::Corruption(format!(
            "duplicate dictionary key logged at {index} (already {already})"
        )));
    }
    Ok(Restore::Append)
}

/// [`restored`] for `keys` at `start..` (consecutive indexes), keys that passed
/// [`check_logged_keys`] (valid, none twice): the ones past `inner`'s end count as appended
/// in order. Returns each key's hash ([`key_hash`]), computed once.
fn check_restore(inner: &Inner, start: u64, keys: &[&[u8]]) -> EngineResult<Vec<u64>> {
    let mut len = inner.len();
    // The range's start, whether or not it holds keys: past the end is a gap.
    if start > len {
        return Err(EngineError::Corruption(format!(
            "dictionary gap: expected entry {start}, dictionary has {len}"
        )));
    }
    let mut hashes = Vec::with_capacity(keys.len());
    for (offset, key) in keys.iter().enumerate() {
        let index = start + offset as u64;
        let hash = key_hash(key);
        if let Restore::Append = restored(inner, len, index, key, hash)? {
            len += 1;
        }
        hashes.push(hash);
    }
    Ok(hashes)
}

/// The graph name as a term; `None` for the default graph.
/// A term position in a batch being interned: an id known up front (inline values, the
/// default graph) or an index into the batch's distinct keys.
#[derive(Clone, Copy)]
enum Slot {
    Id(TermId),
    Key(u32),
}

struct PreparedKey {
    start: usize,
    end: usize,
    hash: u64,
    kind: TermKind,
}

/// What interning a bulk load's batch works in, kept for its next batches (one per thread
/// at a time, [`crate::engine::BulkLoad`]): allocated afresh for each batch, on every thread
/// at once, these arrays made the allocator hold far more than the load's data at its peak
/// (18 Oct 2026).
#[derive(Default)]
pub(crate) struct BatchScratch {
    keys: KeyBatch,
    slots: Vec<[Slot; 4]>,
    indexes: Vec<u64>,
    by_shard: Vec<(u16, u32)>,
}

/// The distinct keys of one batch, encoded into one arena, with their hashes.
#[derive(Default)]
struct KeyBatch {
    arena: Vec<u8>,
    keys: Vec<PreparedKey>,
    /// Indexes into `keys`, for deduplication within the batch.
    table: HashTable<u32>,
}

impl KeyBatch {
    /// Each quad's terms as slots, its keys added to the batch.
    /// Keys are added in the order the terms come (subject, predicate, object, graph): a
    /// bulk load's new terms are numbered in this order ([`super::pending`]).
    fn slots(&mut self, dictionary: &Dictionary, quads: &[Quad], slots: &mut Vec<[Slot; 4]>) {
        slots.clear();
        slots.extend(quads.iter().map(|quad| {
            let quad = quad.as_ref();
            let subject = self.slot(dictionary, quad.subject.into());
            let predicate = self.slot(dictionary, quad.predicate.into());
            let object = self.slot(dictionary, quad.object);
            let graph = match graph_term(quad.graph_name) {
                Some(term) => self.slot(dictionary, term),
                None => Slot::Id(TermId::DEFAULT_GRAPH),
            };
            [subject, predicate, object, graph]
        }));
    }

    /// The quads of `slots`, each key taking its index in `indexes`.
    fn resolve(&self, slots: &[[Slot; 4]], indexes: &[u64]) -> Vec<EncodedQuad> {
        let resolve = |slot: Slot| match slot {
            Slot::Id(id) => id,
            Slot::Key(key) => {
                let key = key as usize;
                TermId::new(self.keys[key].kind, indexes[key])
            }
        };
        // A new array of the quads' size: `collect` from `slots` would keep its allocation,
        // 64 bytes per quad for 32 (twice the memory of every batch a bulk load holds).
        let mut quads = Vec::with_capacity(slots.len());
        quads.extend(
            slots.iter().map(|&[s, p, o, g]| {
                EncodedQuad::new(resolve(s), resolve(p), resolve(o), resolve(g))
            }),
        );
        quads
    }

    /// Empty, its capacity kept.
    fn clear(&mut self) {
        self.arena.clear();
        self.keys.clear();
        self.table.clear();
    }

    fn slot(&mut self, dictionary: &Dictionary, term: TermRef<'_>) -> Slot {
        if let Some(id) = dictionary.inline_id(term) {
            return Slot::Id(id);
        }
        // Rare, and its key needs its components' ids: interned at once, under the lock.
        if let TermRef::Triple(_) = term {
            return Slot::Id(dictionary.intern(term));
        }
        let start = self.arena.len();
        let kind = encode_key(term, &mut self.arena);
        let hash = key_hash(&self.arena[start..]);
        let Self { arena, keys, table } = self;
        let key = &arena[start..];
        if let Some(&index) = table.find(hash, |&i| {
            let other = &keys[i as usize];
            &arena[other.start..other.end] == key
        }) {
            arena.truncate(start);
            return Slot::Key(index);
        }
        let index = u32::try_from(keys.len()).expect("batch has fewer than 2^32 distinct terms");
        keys.push(PreparedKey {
            start,
            end: arena.len(),
            hash,
            kind,
        });
        table.insert_unique(hash, index, |&i| keys[i as usize].hash);
        Slot::Key(index)
    }
}

pub(super) fn graph_term(graph: GraphNameRef<'_>) -> Option<TermRef<'_>> {
    match graph {
        GraphNameRef::NamedNode(node) => Some(node.into()),
        GraphNameRef::BlankNode(node) => Some(node.into()),
        GraphNameRef::DefaultGraph => None,
    }
}

/// The most bytes a lookup of `term` allocates ([`Dictionary::lookup_charged`]), in a
/// dictionary whose base's keys are `compressed` or not.
fn lookup_bytes(term: TermRef<'_>, compressed: bool) -> usize {
    if let TermRef::Triple(triple) = term {
        let parts = [
            lookup_bytes(triple.subject.as_ref().into(), compressed),
            lookup_bytes(triple.predicate.as_ref().into(), compressed),
            lookup_bytes(triple.object.as_ref(), compressed),
        ];
        return parts.into_iter().max().unwrap_or(0).max(TRIPLE_KEY_LEN);
    }
    key_lookup_bytes(encoded_len(term), compressed)
}

/// The most bytes a lookup of a key of `encoded` bytes allocates ([`lookup_bytes`] of a term
/// that isn't a triple term): its key, grown by doubling from 64 bytes, and where the base's keys
/// are `compressed` the compressor's output and the stored key it is copied into.
pub(super) fn key_lookup_bytes(encoded: usize, compressed: bool) -> usize {
    let key = encoded.max(64);
    match compressed {
        false => 3 * key,
        true => 2 * key + 5 * encoded + 16,
    }
}

/// The length of `term`'s key ([`encode_key`]), but a triple term's.
pub(super) fn encoded_len(term: TermRef<'_>) -> usize {
    match term {
        TermRef::NamedNode(node) => 1 + node.as_str().len(),
        TermRef::BlankNode(node) => 1 + node.as_str().len(),
        TermRef::Literal(literal) => {
            let head = match literal.language() {
                Some(language) => {
                    let direction = literal.direction().map_or(0, |d| d.as_str().len() + 1);
                    1 + language.len() + direction + 1
                }
                None if literal.datatype() == nrese_rdf::vocab::xsd::STRING => 1,
                None => 1 + literal.datatype().as_str().len() + 1,
            };
            head + literal.value().len()
        }
        TermRef::Triple(_) => TRIPLE_KEY_LEN,
    }
}

pub(super) fn encode_key(term: TermRef<'_>, out: &mut Vec<u8>) -> TermKind {
    match term {
        TermRef::NamedNode(node) => {
            out.push(TAG_IRI);
            out.extend_from_slice(node.as_str().as_bytes());
            TermKind::Iri
        }
        TermRef::BlankNode(node) => {
            out.push(TAG_BNODE);
            out.extend_from_slice(node.as_str().as_bytes());
            TermKind::BlankNode
        }
        TermRef::Literal(literal) => {
            let kind = if let Some(language) = literal.language() {
                match literal.direction() {
                    Some(direction) => {
                        out.push(TAG_DIR_LANG);
                        out.extend_from_slice(language.as_bytes());
                        out.push(SEP);
                        out.extend_from_slice(direction.as_str().as_bytes());
                    }
                    None => {
                        out.push(TAG_LANG);
                        out.extend_from_slice(language.as_bytes());
                    }
                }
                out.push(SEP);
                TermKind::LangString
            } else if literal.datatype() == nrese_rdf::vocab::xsd::STRING {
                out.push(TAG_STRING);
                TermKind::String
            } else {
                out.push(TAG_TYPED);
                out.extend_from_slice(literal.datatype().as_str().as_bytes());
                out.push(SEP);
                TermKind::TypedLiteral
            };
            out.extend_from_slice(literal.value().as_bytes());
            kind
        }
        TermRef::Triple(_) => {
            out.push(TAG_TRIPLE);
            out.extend_from_slice(term.to_string().as_bytes());
            TermKind::Triple
        }
    }
}

fn split_sep(rest: &[u8]) -> (&str, &str) {
    let pos = rest.iter().position(|&b| b == SEP).unwrap_or(rest.len());
    let head = std::str::from_utf8(&rest[..pos]).unwrap_or_default();
    let tail = std::str::from_utf8(rest.get(pos + 1..).unwrap_or_default()).unwrap_or_default();
    (head, tail)
}

/// Keys are only produced by `encode_key` or checked by `validate_key`, so the
/// unchecked constructors are sound here.
/// A dictionary term's text, borrowed from the arena (see [`Dictionary::with_view`]).
/// Executors read strings, language tags and datatypes through it without building terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermView<'a> {
    Iri(&'a str),
    BlankNode(&'a str),
    /// A simple literal (`xsd:string`).
    String(&'a str),
    LangString {
        value: &'a str,
        language: &'a str,
        /// The base direction (RDF 1.2), if the string has one.
        direction: Option<BaseDirection>,
    },
    Typed {
        value: &'a str,
        datatype: &'a str,
    },
    /// A triple term (RDF 1.2): decode it ([`Dictionary::decode`]) for its parts.
    Triple,
}

impl<'a> TermView<'a> {
    /// The lexical form of a literal, or the IRI string: what SPARQL `STR` returns (`None`
    /// for blank nodes).
    pub fn str(self) -> Option<&'a str> {
        match self {
            Self::Iri(s) | Self::String(s) => Some(s),
            Self::LangString { value, .. } | Self::Typed { value, .. } => Some(value),
            Self::BlankNode(_) | Self::Triple => None,
        }
    }
}

pub(crate) fn view_key(key: &[u8]) -> TermView<'_> {
    decode_view(key)
}

/// [`view_key`]'s body, always inlined: for [`Dictionary::with_views`]'s lookup, whose callers
/// loop over many views.
#[inline(always)]
fn decode_view(key: &[u8]) -> TermView<'_> {
    let rest = &key[1..];
    let text = || std::str::from_utf8(rest).unwrap_or_default();
    match key[0] {
        TAG_IRI => TermView::Iri(text()),
        TAG_BNODE => TermView::BlankNode(text()),
        TAG_STRING => TermView::String(text()),
        TAG_LANG => {
            let (language, value) = split_sep(rest);
            TermView::LangString {
                value,
                language,
                direction: None,
            }
        }
        TAG_DIR_LANG => {
            let (language, rest) = split_sep(rest);
            let (direction, value) = split_sep(rest.as_bytes());
            TermView::LangString {
                value,
                language,
                direction: direction.parse().ok(),
            }
        }
        TAG_TRIPLE | TAG_TRIPLE_IDS => TermView::Triple,
        _ => {
            let (datatype, value) = split_sep(rest);
            TermView::Typed { value, datatype }
        }
    }
}

pub(super) fn decode_key(key: &[u8]) -> Term {
    let rest = &key[1..];
    let text = || std::str::from_utf8(rest).unwrap_or_default().to_owned();
    match key[0] {
        TAG_IRI => NamedNode::new_unchecked(text()).into(),
        TAG_BNODE => BlankNode::new_unchecked(text()).into(),
        TAG_STRING => Literal::new_simple_literal(text()).into(),
        TAG_LANG => {
            let (language, lexical) = split_sep(rest);
            Literal::new_language_tagged_literal_unchecked(lexical, language).into()
        }
        TAG_DIR_LANG => {
            let (language, rest) = split_sep(rest);
            let (direction, lexical) = split_sep(rest.as_bytes());
            let direction = direction.parse().unwrap_or(BaseDirection::Ltr);
            Literal::new_directional_language_tagged_literal_unchecked(lexical, language, direction)
                .into()
        }
        TAG_TRIPLE => super::text_triple::decode(std::str::from_utf8(rest).unwrap_or_default()),
        _ => {
            let (datatype, lexical) = split_sep(rest);
            #[allow(clippy::disallowed_methods)] // a stored literal comes back as it was stored
            let datatype = nrese_rdf::Datatype::stored(NamedNode::new_unchecked(datatype));
            Literal::new_typed_literal(lexical, datatype).into()
        }
    }
}

/// The key of a triple term with these component ids.
pub(crate) fn triple_key(ids: [TermId; 3], out: &mut Vec<u8>) {
    out.push(TAG_TRIPLE_IDS);
    for id in ids {
        out.extend_from_slice(&id.raw().to_be_bytes());
    }
}

/// The component ids of a triple term's key, if `key` is one.
pub(super) fn triple_ids(key: &[u8]) -> Option<[TermId; 3]> {
    if key.len() != TRIPLE_KEY_LEN || key[0] != TAG_TRIPLE_IDS {
        return None;
    }
    let id = |i: usize| {
        let bytes: [u8; 8] = key[1 + 8 * i..9 + 8 * i].try_into().unwrap_or_default();
        TermId::from_raw(u64::from_be_bytes(bytes))
    };
    Some([id(0), id(1), id(2)])
}

/// A private view's own entries ([`super::overlay::OverlayView`]), which [`Terms`] reads
/// before the dictionary's.
pub(super) trait OwnKeys {
    /// Whether `id` is the view's own: a dictionary kind at or past its start.
    fn is_own(&self, id: TermId) -> bool;
    /// The own entry `id`'s key, plain; `None` for one the view doesn't have.
    fn own_key(&self, id: TermId) -> Option<&[u8]>;
}

/// Terms read for one decode or its bound: the dictionary's entries in one state of it, its
/// read guard taken at the first such entry and held to the end, and a private view's own
/// entries first where there is one. Every kind of term is answered by [`Self::entry`], which
/// [`Self::decode`] and [`Self::bound`] share, so a charged decode covers every kind the plain
/// one decodes.
pub(super) struct Terms<'a> {
    dictionary: &'a Dictionary,
    /// Recursive: callers may hold a read lock already (`with_views`), and a plain read would
    /// queue behind a waiting writer, which waits for them.
    inner: OnceCell<parking_lot::RwLockReadGuard<'a, Inner>>,
    own: Option<&'a dyn OwnKeys>,
}

/// What a term's decode reads.
enum Entry<'k> {
    /// An inline literal: its id carries its value.
    Inline(TermId),
    /// A triple term keyed by its components' ids.
    Triple([TermId; 3]),
    /// A dictionary entry: its key, by index, decoded.
    Shared(u64),
    /// A private view's own entry: its key, plain, decoded.
    Own(&'k [u8]),
}

/// A triple term's key copied out of a compressed base is decompressed into this much room on
/// the stack: FSST's bound for the most a 25-byte key stores (its tag and each of 24 bytes an
/// escape, 49 bytes), 401 ([`Codec::decompress_in`]), with room to spare. A longer stored key
/// isn't a triple term's by ids.
const TRIPLE_KEY_ROOM: usize = 512;

impl Terms<'_> {
    fn inner(&self) -> &Inner {
        self.inner
            .get_or_init(|| self.dictionary.inner.read_recursive())
    }

    fn entry(&self, id: TermId) -> Option<Entry<'_>> {
        match id.kind() {
            TermKind::Integer
            | TermKind::Boolean
            | TermKind::Decimal
            | TermKind::Date
            | TermKind::DateTime
            | TermKind::DerivedInteger => Some(Entry::Inline(id)),
            TermKind::DefaultGraph => None,
            TermKind::Iri
            | TermKind::BlankNode
            | TermKind::String
            | TermKind::LangString
            | TermKind::TypedLiteral
            | TermKind::Triple => {
                if let Some(own) = self.own.filter(|own| own.is_own(id)) {
                    let key = own.own_key(id)?;
                    return Some(triple_ids(key).map_or(Entry::Own(key), Entry::Triple));
                }
                let inner = self.inner();
                let index = id.payload();
                if index >= inner.len() {
                    return None;
                }
                if id.kind() == TermKind::Triple
                    && let Some(ids) = stored_triple_ids(inner, index)
                {
                    return Some(Entry::Triple(ids));
                }
                Some(Entry::Shared(index))
            }
        }
    }

    pub(super) fn decode(&self, id: TermId) -> Option<Term> {
        match self.entry(id)? {
            Entry::Inline(id) => inline_to_literal(id).map(Term::from),
            Entry::Own(key) => Some(decode_key(key)),
            Entry::Shared(index) => Some(decode_key(&self.inner().key(index))),
            Entry::Triple([s, p, o]) => {
                let Term::NamedNode(predicate) = self.decode(p)? else {
                    return None;
                };
                Some(
                    nrese_rdf::Triple::new(
                        NamedOrBlankNode::try_from(self.decode(s)?).ok()?,
                        predicate,
                        self.decode(o)?,
                    )
                    .into(),
                )
            }
        }
    }

    /// The most bytes [`Self::decode`] of `id` holds at once, allocating nothing; `None`
    /// where it decodes nothing, as an unknown id or component.
    pub(super) fn bound(&self, id: TermId) -> Option<usize> {
        // A triple term's key not of its components' ids is its text, read back: the key's
        // bound (its plain length at least), and what reading a text of that length holds.
        let key_bound = |bound: usize| match id.kind() {
            TermKind::Triple => bound.saturating_add(super::text_triple::bound(bound)),
            _ => bound,
        };
        Some(match self.entry(id)? {
            Entry::Inline(id) => inline_bound(id)?,
            Entry::Own(key) => key_bound(key.len()),
            Entry::Shared(index) => key_bound(self.inner().decode_bound(index)),
            Entry::Triple([s, p, o]) => std::mem::size_of::<nrese_rdf::Triple>()
                .saturating_add(self.bound(s)?)
                .saturating_add(self.bound(p)?)
                .saturating_add(self.bound(o)?),
        })
    }

    /// The generation of the dictionary state these reads hold, if they read one: `None`
    /// while no shared entry was read (a private view's own, or an inline literal).
    fn generation(&self) -> Option<u64> {
        self.inner.get().map(|inner| inner.generation)
    }
}

impl Dictionary {
    /// [`Terms::decode`] of `id`, [`Terms::bound`] charged first through `charge`, which is
    /// called with no lock of the dictionary held: the bound is read under the read guard,
    /// the guard let go, the bound charged, and the term decoded under a new guard. A rebase
    /// between them (the one change of a key's storage, [`Self::rebase`]) may store the
    /// term's keys compressed, with a larger bound: the decode then reads the bound again under
    /// its guard, decodes under that guard if what was charged covers it, and else charges
    /// only the difference, again with no lock held. Ids never change meaning, so only the
    /// bound can differ.
    pub(super) fn decode_charged_in<E>(
        &self,
        own: Option<&dyn OwnKeys>,
        id: TermId,
        mut charge: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<Term>, E> {
        let mut charged = 0;
        // The state the charge was made for, once made: its generation, `None` where its bound
        // read no shared entry (a decode that read none reads none later: own entries are
        // frozen).
        let mut charged_for: Option<Option<u64>> = None;
        loop {
            let terms = self.terms(own);
            if let Some(generation) = charged_for
                && generation.is_none_or(|generation| terms.inner().generation == generation)
            {
                return Ok(terms.decode(id));
            }
            let Some(bound) = terms.bound(id) else {
                return Ok(None);
            };
            if bound <= charged {
                return Ok(terms.decode(id));
            }
            let generation = terms.generation();
            drop(terms);
            charge(bound - charged)?;
            charged = bound;
            charged_for = Some(generation);
        }
    }
}

/// The component ids of the dictionary entry `index` if it is a triple term keyed by them,
/// read in place or, from a compressed base, decompressed on the stack: nothing allocated.
fn stored_triple_ids(inner: &Inner, index: u64) -> Option<[TermId; 3]> {
    if index >= inner.base_len() {
        return triple_ids(inner.added_key(index));
    }
    let base = inner.base.as_ref()?;
    let stored = base.key(index);
    match &base.codec {
        None => triple_ids(stored),
        Some(codec) => {
            let mut room = [std::mem::MaybeUninit::<u8>::uninit(); TRIPLE_KEY_ROOM];
            triple_ids(codec.decompress_in(stored, &mut room)?)
        }
    }
}

fn validate_key(key: &[u8]) -> EngineResult<()> {
    let ok = !key.is_empty()
        && matches!(
            key[0],
            TAG_IRI | TAG_BNODE | TAG_STRING | TAG_LANG | TAG_TYPED | TAG_DIR_LANG | TAG_TRIPLE
        )
        && std::str::from_utf8(&key[1..]).is_ok()
        || (key.len() == TRIPLE_KEY_LEN && key[0] == TAG_TRIPLE_IDS);
    if ok {
        Ok(())
    } else {
        Err(EngineError::Corruption(
            "malformed dictionary key".to_owned(),
        ))
    }
}

mod reader_search;
mod untagged;

#[cfg(test)]
#[path = "dictionary_lock_tests.rs"]
mod lock_order_tests;

#[cfg(test)]
#[path = "dictionary_index_build_tests.rs"]
mod index_build_tests;

#[cfg(test)]
/// A budget that refuses nothing, for vector searches whose memory a test doesn't check.
pub(crate) fn unlimited() -> &'static nrese_exec::Budget {
    static UNLIMITED: std::sync::OnceLock<nrese_exec::Budget> = std::sync::OnceLock::new();
    UNLIMITED.get_or_init(nrese_exec::Budget::unlimited)
}

#[cfg(test)]
mod tests {
    use nrese_rdf::vocab::xsd;
    use nrese_rdf::{BlankNodeRef, LiteralRef, NamedNodeRef};

    use super::*;

    /// Rounds of each lock-span guard: on the parent tree the shape shows as a race (the
    /// holder's thread must take a fed job while it waits), so a guard tries several times.
    const ROUNDS: usize = 4;

    /// Whether the dictionary's lock is free now (taken and let go, never waited for).
    fn free(dictionary: &std::sync::Arc<Dictionary>) -> impl Fn() -> bool + Send + Sync + 'static {
        let dictionary = std::sync::Arc::clone(dictionary);
        move || dictionary.inner.try_write().is_some() && dictionary.order.try_write().is_some()
    }

    /// A dictionary of `n` simple literals, each holding a `w`: enough entries for several
    /// scan slices and a parallel text order.
    fn literals(n: usize) -> std::sync::Arc<Dictionary> {
        let dictionary = Dictionary::default();
        for i in 0..n {
            let text = format!("w{:07}", (i * 7_919) % n);
            dictionary.intern(LiteralRef::new_simple_literal(&text).into());
        }
        std::sync::Arc::new(dictionary)
    }

    fn containing<'a>(
        needle: &'a str,
        placement: super::super::Placement,
    ) -> super::super::StringTest<'a> {
        super::super::StringTest {
            needle,
            placement,
            iris: false,
            strings: true,
            lang_strings: false,
            typed: false,
            language: None,
            ascii_case_insensitive: false,
        }
    }

    /// Span 1 (P2-01). A bulk load's numbering and renumbering under the adoption guard never
    /// have the holder's thread run a pool job while the guard is held: a job that wanted the
    /// dictionary (to intern, or to read behind a queued writer) would wait there with the
    /// numbering under it, and the numbering would wait for it. On engine-v2 b6e83d83 they
    /// ran as Rayon work on the caller's pool, which the holder's thread helps with.
    #[test]
    fn a_loads_numbering_takes_on_no_job_under_the_adoption_guard() {
        let dictionary = std::sync::Arc::new(Dictionary::default());
        let mut every_time = true;
        for round in 0..ROUNDS {
            let pending = Pending::default();
            let mut provisional: Vec<u64> = Vec::new();
            for b in 0..200u32 {
                let keys: Vec<Vec<u8>> = (0..500)
                    .map(|k| format!("Iurn:t-{round}-{b}-{k}").into_bytes())
                    .collect();
                let mut indexes = vec![NEW; keys.len()];
                pending.intern((1, b), &mut indexes, &mut Vec::new(), |k| {
                    (&keys[k][..], key_hash(&keys[k]))
                });
                provisional.extend_from_slice(&indexes);
            }
            let id = |payload: u64| TermId::new(TermKind::Iri, payload);
            let mut quads: Vec<EncodedQuad> = provisional
                .as_chunks::<4>()
                .0
                .iter()
                .map(|q| EncodedQuad::new(id(q[0]), id(q[1]), id(q[2]), id(q[3])))
                .collect();
            every_time &= nrese_exec::workers::contended(
                || dictionary.adopt_pending(pending, |adopted| adopted.renumber(&mut quads)),
                free(&dictionary),
            );
            // Renumbered to the ids the dictionary holds now.
            let start = (round * 200 * 500) as u64;
            assert_eq!(quads[0].subject, id(start));
            assert_eq!(quads.last().unwrap().graph, id(start + 200 * 500 - 1));
        }
        assert!(
            every_time,
            "a job ran on the numbering's thread under the adoption guard"
        );
        assert_eq!(dictionary.len(), (ROUNDS * 200 * 500) as u64);
    }

    /// Span 2 (P2-01). A substring scan of the arenas takes on no pool job under the
    /// dictionary's read guard (the hazard of span 1, behind a queued writer).
    #[test]
    fn a_substring_scan_takes_on_no_job_under_the_read_guard() {
        let n = 300_000;
        let dictionary = literals(n);
        let test = containing("w", super::super::Placement::Anywhere);
        let mut every_time = true;
        for _ in 0..ROUNDS {
            let found = std::sync::Arc::new(std::sync::Mutex::new(0));
            let scan = {
                let (dictionary, found) = (std::sync::Arc::clone(&dictionary), found.clone());
                move || {
                    *found.lock().unwrap() = dictionary.matching_strings(&test, n as u64).len();
                }
            };
            every_time &= nrese_exec::workers::contended(scan, free(&dictionary));
            assert_eq!(*found.lock().unwrap(), n);
        }
        assert!(
            every_time,
            "a job ran on the scan's thread under the read guard"
        );
    }

    /// Span 3 (P2-01). A checkpoint's text order, sorted for entries no kept order covers,
    /// takes on no pool job under the dictionary's guards.
    #[test]
    fn a_checkpoints_text_order_takes_on_no_job_under_the_guards() {
        let n = 300_000;
        let dictionary = literals(n);
        let mut every_time = true;
        for _ in 0..ROUNDS {
            let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let build = {
                let (dictionary, order) = (std::sync::Arc::clone(&dictionary), order.clone());
                move || {
                    let budget = Budget::unlimited();
                    *order.lock().unwrap() =
                        dictionary.text_order(n as u64, &budget).unwrap().to_vec();
                }
            };
            every_time &= nrese_exec::workers::contended(build, free(&dictionary));
            let order = order.lock().unwrap();
            assert_eq!(order.len(), n);
            let text = |i: u32| dictionary.inner.read().key(u64::from(i)).into_owned();
            assert!(order.windows(2).all(|w| text(w[0]) < text(w[1])));
        }
        assert!(
            every_time,
            "a job ran on the text order's thread under the guards"
        );
    }

    /// Span 4 (P2-01). A prefix search that first takes the entries interned since into the
    /// kept text order takes on no pool job under the guards (`order` written, `inner` read).
    #[test]
    fn a_prefix_search_extending_the_order_takes_on_no_job_under_the_guards() {
        let n = 300_000;
        let mut every_time = true;
        for _ in 0..ROUNDS {
            // Afresh each round: the order is extended once, by the first search.
            let dictionary = literals(n);
            let found = std::sync::Arc::new(std::sync::Mutex::new(0));
            let search = {
                let (dictionary, found) = (std::sync::Arc::clone(&dictionary), found.clone());
                move || {
                    let test = containing("w0000", super::super::Placement::Start);
                    *found.lock().unwrap() = dictionary.matching_strings(&test, n as u64).len();
                }
            };
            every_time &= nrese_exec::workers::contended(search, free(&dictionary));
            // `w0000` and three digits: the values 0..1000 (`literals` holds each of 0..n once).
            assert_eq!(*found.lock().unwrap(), 1_000);
            assert_eq!(dictionary.order.read().covered, n as u64);
        }
        assert!(
            every_time,
            "a job ran on the prefix search's thread under the guards"
        );
    }

    /// Sets the hook a prefix search runs between its view and its installation.
    fn set_between_view_and_install(hook: impl FnOnce() + 'static) {
        BETWEEN_VIEW_AND_INSTALL.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    /// P2-01 A2. A key interned between a prefix search's view and its order's installation
    /// keeps one id. The search answers from its view (without the key), the order it installs
    /// covers the view, and the next search finds the key.
    #[test]
    fn a_key_interned_between_a_view_and_its_order_is_found_by_the_next_search() {
        let n = 20_000u64;
        let dictionary = literals(n as usize);
        let late = LiteralRef::new_simple_literal("w0000777 late");
        let interned = std::sync::Arc::new(std::sync::Mutex::new(None));
        {
            let (dictionary, interned) = (dictionary.clone(), interned.clone());
            set_between_view_and_install(move || {
                *interned.lock().unwrap() = Some(dictionary.intern(late.into()));
            });
        }
        let prefix = containing("w0000", super::super::Placement::Start);
        // `w0000` and three digits: the values 0..1000.
        assert_eq!(dictionary.matching_strings(&prefix, u64::MAX).len(), 1_000);
        let late_id = interned.lock().unwrap().expect("the hook ran");
        assert_eq!(dictionary.lookup(late.into()), Some(late_id));
        assert_eq!(dictionary.order.read().covered, n);
        let found = dictionary.matching_strings(&prefix, u64::MAX);
        assert_eq!(found.len(), 1_001);
        assert!(found.contains(&late_id));
        assert_eq!(dictionary.order.read().covered, n + 1);
    }

    /// P2-01 A6. An order extended in one generation is not installed after the dictionary
    /// moved to another (here advanced by hand between the view and the installation, as a
    /// rebase does); the search still answers from its own extension.
    #[test]
    fn an_order_extended_in_an_older_generation_is_not_installed() {
        let dictionary = literals(20_000);
        {
            let dictionary = dictionary.clone();
            set_between_view_and_install(move || {
                let mut inner = dictionary.inner.write();
                inner.generation += 1;
                *dictionary.order.write() = super::super::order::TextOrder::at(inner.generation);
            });
        }
        let prefix = containing("w0000", super::super::Placement::Start);
        assert_eq!(dictionary.matching_strings(&prefix, u64::MAX).len(), 1_000);
        let order = dictionary.order.read();
        assert_eq!((order.covered, order.generation), (0, 1));
    }

    /// P2-01 A7. Of two prefix searches extending the order at once (one runs inside the
    /// other's window), both answer, and the installed order is the text order of every entry.
    #[test]
    fn of_two_extensions_at_once_the_order_stays_the_text_order() {
        let n = 20_000u64;
        let dictionary = literals(n as usize);
        let inner_found = std::sync::Arc::new(std::sync::Mutex::new(0));
        {
            let (dictionary, inner_found) = (dictionary.clone(), inner_found.clone());
            set_between_view_and_install(move || {
                let prefix = containing("w0001", super::super::Placement::Start);
                *inner_found.lock().unwrap() = dictionary.matching_strings(&prefix, u64::MAX).len();
            });
        }
        let prefix = containing("w0000", super::super::Placement::Start);
        assert_eq!(dictionary.matching_strings(&prefix, u64::MAX).len(), 1_000);
        assert_eq!(*inner_found.lock().unwrap(), 1_000);
        let order = dictionary.order.read().clone();
        assert_eq!(order.covered, n);
        let text = |i: u64| dictionary.inner.read().key(i).into_owned();
        assert!(
            order
                .order
                .windows(2)
                .all(|w| (text(w[0]), w[0]) < (text(w[1]), w[1]))
        );
    }

    /// P2-01 A5. A view copies no key bytes: a 64 MiB literal in the heap's tail is the very
    /// allocation the view holds.
    #[test]
    fn a_view_shares_the_tails_keys() {
        let dictionary = Dictionary::default();
        let long = "x".repeat(64 << 20);
        let id = dictionary.intern(LiteralRef::new_simple_literal(&long).into());
        let view = dictionary.view();
        let inner = dictionary.inner.read();
        let local = id.payload() as usize;
        assert!(std::sync::Arc::ptr_eq(
            &inner.heap.tail[local],
            &view.pieces().heap.tail[local]
        ));
    }

    /// P2-01 A8. The heap seals its tail into a block at every BLOCK-th key: keys keep their
    /// ids across a seal, every block holds BLOCK keys, and the tail the rest.
    #[test]
    fn keys_keep_their_ids_across_a_seal() {
        let key = |i: usize| format!("k{i}");
        for n in [BLOCK - 1, BLOCK, BLOCK + 1, 2 * BLOCK + 3] {
            let dictionary = Dictionary::default();
            let ids: Vec<TermId> = (0..n)
                .map(|i| dictionary.intern(LiteralRef::new_simple_literal(&key(i)).into()))
                .collect();
            {
                let inner = dictionary.inner.read();
                assert_eq!(
                    (inner.heap.blocks.len(), inner.heap.tail.len()),
                    (n / BLOCK, n % BLOCK)
                );
                assert!(inner.heap.blocks.iter().all(|block| block.len() == BLOCK));
            }
            for (i, &id) in ids.iter().enumerate() {
                let text = key(i);
                let literal = LiteralRef::new_simple_literal(&text);
                assert_eq!(dictionary.lookup(literal.into()), Some(id));
                assert_eq!(
                    dictionary.decode(id),
                    Some(Term::from(literal.into_owned()))
                );
            }
        }
    }

    /// P2-01, the inline lengths and first ids (an optimisation: its oracle). Across every
    /// kind of piece (frozen heaps, one with a sealed block, adopted bulk segments, the live
    /// heap), every id's key read through the dictionary and through a view is the key it was
    /// given, and every key is found at its id.
    #[test]
    fn every_id_reads_its_own_key_across_the_pieces() {
        let dictionary = Dictionary::default();
        let mut expected: Vec<Vec<u8>> = Vec::new();
        let intern = |expected: &mut Vec<Vec<u8>>, text: String| {
            let id = dictionary.intern(LiteralRef::new_simple_literal(&text).into());
            assert_eq!(id.payload(), expected.len() as u64);
            expected.push([&b"S"[..], text.as_bytes()].concat());
        };
        let adopt = |expected: &mut Vec<Vec<u8>>, round: usize| {
            let pending = Pending::default();
            let keys: Vec<Vec<u8>> = (0..3)
                .map(|k| format!("Iurn:bulk-{round}-{k}").into_bytes())
                .collect();
            let mut indexes = vec![NEW; keys.len()];
            pending.intern((1, 0), &mut indexes, &mut Vec::new(), |k| {
                (&keys[k][..], key_hash(&keys[k]))
            });
            dictionary.adopt_pending(pending, |_| {});
            expected.extend(keys);
        };
        for i in 0..BLOCK + 10 {
            intern(&mut expected, format!("first {i}"));
        }
        adopt(&mut expected, 0);
        for i in 0..100 {
            intern(&mut expected, format!("second {i}"));
        }
        adopt(&mut expected, 1);
        for i in 0..50 {
            intern(&mut expected, format!("live {i}"));
        }
        assert_eq!(dictionary.inner.read().segments.len(), 4);
        let view = dictionary.view();
        let inner = dictionary.inner.read();
        for (id, key) in expected.iter().enumerate() {
            let id = id as u64;
            assert_eq!(&*inner.key(id), &key[..], "entry {id}");
            assert_eq!(
                &*view.pieces().key(id),
                &key[..],
                "entry {id} through a view"
            );
            assert_eq!(inner.find(key_hash(key), key), Some(id), "entry {id} found");
        }
    }

    /// A scan copies no key of a heap's tail, a frozen heap's included: its
    /// peak stays below half the tail's bytes, where any copy of the tail holds all of them.
    /// Here 64 keys of 256 KiB in a heap frozen by a bulk load, and a needle matching none.
    #[test]
    fn a_scan_copies_no_tail_keys() {
        if !nrese_exec::measure::alone() {
            return;
        }
        let dictionary = Dictionary::default();
        let long = 256 << 10;
        let padding = "x".repeat(long);
        for i in 0..64 {
            let text = format!("{i:04}{padding}");
            dictionary.intern(LiteralRef::new_simple_literal(&text).into());
        }
        let pending = Pending::default();
        let key = b"Iurn:freezes-the-heap".to_vec();
        let mut indexes = vec![NEW];
        pending.intern((1, 0), &mut indexes, &mut Vec::new(), |_| {
            (&key[..], key_hash(&key))
        });
        dictionary.adopt_pending(pending, |_| {});
        assert!(matches!(
            &*dictionary.inner.read().segments[0],
            Segment::Heap(heap) if heap.tail.len() == 64
        ));
        let test = containing("no such text", super::super::Placement::Anywhere);
        let (found, peak) =
            nrese_exec::measure::measure(|| dictionary.matching_strings(&test, u64::MAX));
        assert!(found.is_empty());
        assert!(
            peak < 64 * long / 2,
            "the scan held {peak} bytes over tails of {} bytes",
            64 * long
        );
    }

    /// Views of decoded keys stay valid while the arena keeps more (its list grows and
    /// moves): the case Miri's Stacked Borrows checks (the audit of 2 October).
    #[test]
    fn decoded_keys_stay_put_while_the_arena_grows() {
        let arena = Decoded::default();
        let first = arena.keep(b"first key".to_vec());
        let views: Vec<&[u8]> = (0..1000u32)
            .map(|i| arena.keep(i.to_le_bytes().repeat(3)))
            .collect();
        assert_eq!(first, b"first key");
        for (i, view) in views.iter().enumerate() {
            assert_eq!(*view, (i as u32).to_le_bytes().repeat(3).as_slice());
        }
    }

    #[test]
    fn bulk_restore_matches_interning() {
        let source = Dictionary::default();
        let terms: Vec<NamedNode> = (0..5000)
            .map(|i| NamedNode::new_unchecked(format!("http://example.com/{i}")))
            .collect();
        let ids: Vec<TermId> = terms
            .iter()
            .map(|t| source.intern(t.as_ref().into()))
            .collect();
        let keys = source.export_keys(0, source.len());
        let slices: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let restored = Dictionary::default();
        restored.restore_keys(&slices).unwrap();
        for (term, id) in terms.iter().zip(&ids) {
            assert_eq!(restored.lookup(term.as_ref().into()), Some(*id));
            assert_eq!(restored.decode(*id), Some(term.clone().into()));
        }
        let mut duplicated = slices.clone();
        duplicated.push(slices[42]);
        assert!(Dictionary::default().restore_keys(&duplicated).is_err());
        assert!(
            restored.restore_keys(&slices).is_err(),
            "only into an empty dictionary"
        );
    }

    fn roundtrip(term: TermRef<'_>) {
        let dict = Dictionary::default();
        let id = dict.intern(term);
        assert_eq!(dict.intern(term), id, "interning is idempotent");
        assert_eq!(dict.lookup(term), Some(id));
        assert_eq!(dict.decode(id).as_ref().map(Term::as_ref), Some(term));
    }

    /// Every shape round-trips, and shapes of one text are distinct terms.
    #[test]
    fn all_term_shapes_roundtrip() {
        roundtrip(NamedNodeRef::new_unchecked("http://example.com/a").into());
        roundtrip(BlankNodeRef::new_unchecked("b0").into());
        roundtrip(LiteralRef::new_simple_literal("plain").into());
        roundtrip(LiteralRef::new_language_tagged_literal_unchecked("Haus", "de").into());
        roundtrip(LiteralRef::new_typed_literal("1450-01-01", xsd::DATE).into());
        roundtrip(LiteralRef::new_typed_literal("01", xsd::INTEGER).into());
        roundtrip(LiteralRef::new_typed_literal("7", xsd::INTEGER).into());
        let dict = Dictionary::default();
        let ids = dict.intern_all([
            NamedNodeRef::new_unchecked("x:a").into(),
            LiteralRef::new_simple_literal("x:a").into(),
            BlankNodeRef::new_unchecked("a").into(),
            LiteralRef::new_typed_literal("01", xsd::INTEGER).into(),
            LiteralRef::new_typed_literal("1", xsd::INTEGER).into(),
        ]);
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn rdf_1_2_terms_round_trip() {
        let dict = Dictionary::default();
        let directional = Term::from(Literal::new_directional_language_tagged_literal_unchecked(
            "x",
            "en",
            BaseDirection::Ltr,
        ));
        let plain = Term::from(Literal::new_language_tagged_literal_unchecked("x", "en"));
        let triple: Term = nrese_rdf::Triple::new(
            BlankNode::new_unchecked("b"),
            NamedNode::new_unchecked("http://e/p"),
            nrese_rdf::Triple::new(
                NamedNode::new_unchecked("http://e/s"),
                NamedNode::new_unchecked("http://e/q"),
                directional.clone(),
            ),
        )
        .into();
        let ids: Vec<TermId> = [&directional, &plain, &triple]
            .into_iter()
            .map(|t| dict.intern(t.as_ref()))
            .collect();
        // The direction makes a term of its own.
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[2].kind(), TermKind::Triple);
        for (id, term) in ids.iter().zip([&directional, &plain, &triple]) {
            assert_eq!(dict.decode(*id).as_ref(), Some(term));
        }
        // Taken apart and found again by ids alone, the nested one included.
        let id = |iri: &str| {
            dict.lookup(NamedNodeRef::new_unchecked(iri).into())
                .unwrap()
        };
        let [s, p, o] = dict.components(ids[2]).unwrap();
        assert_eq!(dict.decode(s), Some(BlankNode::new_unchecked("b").into()));
        assert_eq!(p, id("http://e/p"));
        assert_eq!(o.kind(), TermKind::Triple);
        assert_eq!(dict.components(o).unwrap()[2], ids[0]);
        assert_eq!(dict.triple_term_bounded([s, p, o], u64::MAX), Some(ids[2]));
        // Not a triple term the dictionary holds, or not below the limit.
        assert_eq!(
            dict.triple_term_bounded([s, id("http://e/q"), o], u64::MAX),
            None
        );
        assert_eq!(dict.triple_term_bounded([s, p, o], ids[2].payload()), None);
        assert_eq!(dict.components(ids[0]), None);
        assert_eq!(
            dict.with_view(ids[2], |v| format!("{v:?}")).unwrap(),
            "Triple"
        );
    }

    #[test]
    fn views_expose_text_kind_language_and_datatype() {
        let dict = Dictionary::default();
        let view = |term: TermRef<'_>| {
            let id = dict.intern(term);
            dict.with_view(id, |v| format!("{v:?}"))
        };
        assert_eq!(
            view(NamedNodeRef::new_unchecked("http://e/a").into()).unwrap(),
            "Iri(\"http://e/a\")"
        );
        assert_eq!(
            view(BlankNodeRef::new_unchecked("b0").into()).unwrap(),
            "BlankNode(\"b0\")"
        );
        assert_eq!(
            view(LiteralRef::new_simple_literal("plain").into()).unwrap(),
            "String(\"plain\")"
        );
        assert_eq!(
            view(LiteralRef::new_language_tagged_literal_unchecked("Haus", "de").into()).unwrap(),
            "LangString { value: \"Haus\", language: \"de\", direction: None }"
        );
        assert_eq!(
            view(
                LiteralRef::new_directional_language_tagged_literal_unchecked(
                    "Haus",
                    "de",
                    nrese_rdf::BaseDirection::Rtl
                )
                .into()
            )
            .unwrap(),
            "LangString { value: \"Haus\", language: \"de\", direction: Some(Rtl) }"
        );
        assert_eq!(
            view(LiteralRef::new_typed_literal("01", xsd::INTEGER).into()).unwrap(),
            "Typed { value: \"01\", datatype: \"http://www.w3.org/2001/XMLSchema#integer\" }"
        );
        // Inline ids carry their value; there is no dictionary text to view.
        assert_eq!(
            view(LiteralRef::new_typed_literal("7", xsd::INTEGER).into()),
            None
        );
        let id =
            dict.intern(LiteralRef::new_language_tagged_literal_unchecked("Haus", "de").into());
        assert_eq!(
            dict.with_view(id, |v| v.str().map(str::to_owned))
                .flatten()
                .as_deref(),
            Some("Haus")
        );
    }

    #[test]
    fn bounded_lookup_hides_newer_entries() {
        let dict = Dictionary::default();
        let limit = dict.len();
        let term: TermRef<'_> = NamedNodeRef::new_unchecked("http://example.com/late").into();
        dict.intern(term);
        assert!(dict.lookup_bounded(term, limit).is_none());
        assert!(dict.lookup(term).is_some());
    }

    #[test]
    fn restore_keys_replays_in_order_and_detects_divergence() {
        let source = Dictionary::default();
        source.intern(NamedNodeRef::new_unchecked("http://example.com/a").into());
        source.intern(LiteralRef::new_simple_literal("b").into());
        let keys = source.export_keys(0, source.len());

        let target = Dictionary::default();
        for (index, key) in keys.iter().enumerate() {
            target.restore_key(index as u64, key).unwrap();
        }
        target.restore_key(0, &keys[0]).unwrap(); // idempotent overlap
        assert!(target.restore_key(0, &keys[1]).is_err());
        assert!(target.restore_key(5, &keys[0]).is_err());
        assert_eq!(target.len(), 2);
    }

    /// A batch of logged keys (a replicated answer's) is checked as `restore_key` would take
    /// each in turn, and restored all or none: a valid overlap and append, a divergent
    /// overlap, a gap, a key that already has another entry, a key twice in the batch.
    /// `restore_keys_checked` refuses as `restore_key` does and then leaves the dictionary as
    /// it was. Every row is checked.
    #[test]
    fn a_batch_of_logged_keys_is_checked_as_restore_key_takes_them() {
        let source = Dictionary::default();
        for text in ["a", "b", "c"] {
            source.intern(LiteralRef::new_simple_literal(text).into());
        }
        let keys = source.export_keys(0, source.len());
        let k = |i: usize| keys[i].as_slice();
        // The target holds the first two entries.
        let target = || {
            let target = Dictionary::default();
            target.restore_key(0, k(0)).unwrap();
            target.restore_key(1, k(1)).unwrap();
            target
        };
        let rows: [(&str, u64, Vec<&[u8]>, bool); 6] = [
            ("overlap then append", 1, vec![k(1), k(2)], true),
            ("append only", 2, vec![k(2)], true),
            ("divergent overlap", 1, vec![k(0), k(2)], false),
            ("gap", 3, vec![k(2)], false),
            ("key with another entry", 2, vec![k(0)], false),
            ("a key twice in the batch", 2, vec![k(2), k(2)], false),
        ];
        let mut wrong = Vec::new();
        for (row, start, batch, takes) in rows {
            // restore_key, one at a time, on a copy: its verdict.
            let one_by_one = target();
            let verdict = batch
                .iter()
                .enumerate()
                .all(|(i, key)| one_by_one.restore_key(start + i as u64, key).is_ok());
            if verdict != takes {
                wrong.push(format!("{row}: restore_key took it: {verdict}"));
            }
            let restored = target();
            let result = restored.restore_keys_checked(start, &batch);
            let len = match takes {
                true => start + batch.len() as u64,
                false => 2,
            };
            if result.is_ok() != takes || restored.len() != len.max(2) {
                wrong.push(format!(
                    "{row}: restore_keys_checked {result:?}, {} entries",
                    restored.len()
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Loading the vector index from its file takes no background build's reservation
    /// (PR #79).
    /// The file covers M entries: a build was refused, then the vectors were saved. The
    /// dictionary reopens with the first N. Two first searches race: the one that looks for
    /// the file waits before its fingerprint (the derived dir is locked), the other covers
    /// N and starts build A. Then the M-prefix's other vectors are interned again (aborted
    /// interns), and the load goes on. Whether A is still queued or has installed its graph
    /// (and lives on), no second build runs beside the first, and A's end ends no later
    /// build's reservation.
    #[test]
    fn a_load_takes_no_build_s_reservation() {
        use super::super::VectorQuery;
        use super::super::vectors::{SYNC_BUILD, VectorBuild};
        let n = SYNC_BUILD;
        // A tenth more: the smallest extension of a graph covering N that is built.
        let m = n + n / 10 + 1;
        let lexicals: Vec<String> = (0..m).map(|i| nrese_vector::lexical(&[i as f32])).collect();
        let intern = |dictionary: &Dictionary, range: std::ops::Range<usize>| {
            for lexical in &lexicals[range] {
                let datatype = NamedNodeRef::new_unchecked(nrese_vector::DATATYPE);
                let datatype = nrese_rdf::DatatypeRef::new(datatype).unwrap();
                dictionary.intern(LiteralRef::new_typed_literal(lexical, datatype).into());
            }
        };
        let query = VectorQuery::new(vec![1.0], 1);
        let search = |dictionary: &Dictionary| {
            dictionary
                .vector_search(&query, dictionary.len(), &|_| true, unlimited())
                .unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let source = Dictionary::default();
        intern(&source, 0..m);
        source.set_derived_dir(dir.path().to_owned());
        source.set_vector_builder(std::sync::Arc::new(|_: VectorBuild| {
            Err(std::io::Error::other("refused"))
        }));
        search(&source);
        source.save_derived();
        assert_eq!(
            source.derived.saved.lock()[VECTORS],
            m as u64,
            "the file covers M"
        );
        let keys = source.export_keys(0, n as u64);
        let keys: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        for installed in [false, true] {
            let row = if installed { "A installed" } else { "A queued" };
            let reopened = Dictionary::default();
            reopened.restore_keys(&keys).unwrap();
            reopened.set_derived_dir(dir.path().to_owned());
            let (sent, jobs) = std::sync::mpsc::channel::<VectorBuild>();
            reopened.set_vector_builder(std::sync::Arc::new(move |build: VectorBuild| {
                sent.send(build)
                    .map_err(|_| std::io::Error::other("no executor"))
            }));
            let next = |what: &str| {
                jobs.recv_timeout(std::time::Duration::from_secs(300))
                    .unwrap_or_else(|_| panic!("{row}: {what}"))
            };
            let none = |what: &str| assert!(jobs.try_recv().is_err(), "{row}: {what}");
            let a = std::thread::scope(|scope| {
                let dir_lock = reopened.derived.dir.write();
                let searches = [
                    scope.spawn(|| search(&reopened)),
                    scope.spawn(|| search(&reopened)),
                ];
                let a = next("the search that didn't load starts build A");
                if installed {
                    a.install_kept();
                }
                intern(&reopened, n..m);
                drop(dir_lock);
                for search in searches {
                    search.join().unwrap();
                }
                a
            });
            if installed {
                // A's reservation ended with its install: the file's index (no graph)
                // takes the live one's place, and the load's search starts build B.
                let b = next("the loaded index has no graph: build B starts");
                drop(a);
                search(&reopened);
                none("A's end leaves B's reservation: no build C");
                drop(b);
            } else {
                none("the load starts no build B beside A");
                drop(a);
                search(&reopened);
                let b = next("A's end: build B starts");
                search(&reopened);
                none("no build C beside B");
                drop(b);
            }
        }
    }

    /// Package C3: a triple term keyed by its text (the first RDF 1.2 version's, restored as a
    /// checkpoint of that version holds it) is read back by `text_triple`, whose bound comes
    /// from the text's length ([`super::super::text_triple::bound`]). Over every shape its
    /// writer makes, and the densest text a key could hold: each, alone and under a triple
    /// term keyed by ids, decodes charged under an unlimited budget as the plain decode does,
    /// holding no byte beyond its charge, and that charge is the budget's use while it lives
    /// and nothing after; under a budget a byte short of the bound, it is refused, nothing
    /// allocated. Each shape's key length, bound and the plain decode's peak are printed.
    #[test]
    fn a_triple_term_keyed_by_its_text_holds_no_more_than_its_bound() {
        if !nrese_exec::measure::alone() {
            return;
        }
        use nrese_exec::{Budget, measure};
        use nrese_rdf::{BaseDirection, BlankNode, Literal, Triple};
        let iri = |s: &str| NamedNode::new_unchecked(format!("urn:{s}"));
        let long = |n: usize| NamedNode::new_unchecked(format!("urn:{}", "x".repeat(n)));
        let escaped = "a\"b\\c\nd\te\r\u{8}\u{c}\u{1}\u{7f}\u{fffe}é".repeat(300);
        // `depth` triple terms, one in the next.
        let nested = |depth: usize| {
            let mut term: Term = iri("o").into();
            for level in 0..depth {
                term = Triple::new(iri(&format!("s{level}")), iri("p"), term).into();
            }
            term
        };
        // As densely nested as text gets: a blank node and a short IRI a level.
        let dense = |depth: usize| {
            let mut term: Term = BlankNode::new_unchecked("o").into();
            for _ in 0..depth {
                let p = NamedNode::new_unchecked("u:p");
                term = Triple::new(BlankNode::new_unchecked("b"), p, term).into();
            }
            term
        };
        // Past the 64 levels the N-Triples parser took (the first RDF 1.2 version
        // wrote any depth), the text still reads back as the term.
        let past = "nested 65, past the parser";
        // A private-use tag of 32,768 subtags (the parser's tag check held 16
        // bytes for each).
        let long_tag = format!("x{}", "-a".repeat(32_768));
        let shapes: Vec<(&str, Term)> = vec![
            ("plain", Triple::new(iri("s"), iri("p"), iri("o")).into()),
            (
                "long IRIs",
                Triple::new(long(4096), long(4096), long(4096)).into(),
            ),
            (
                "blank node",
                Triple::new(
                    BlankNode::new_unchecked("b0"),
                    iri("p"),
                    BlankNode::new_unchecked("b1"),
                )
                .into(),
            ),
            (
                "escaped literal",
                Triple::new(iri("s"), iri("p"), Literal::new_simple_literal(&escaped)).into(),
            ),
            (
                "tagged literal",
                Triple::new(
                    iri("s"),
                    iri("p"),
                    Literal::new_language_tagged_literal_unchecked(&escaped, "en-gb"),
                )
                .into(),
            ),
            (
                "directional literal",
                Triple::new(
                    iri("s"),
                    iri("p"),
                    Literal::new_directional_language_tagged_literal_unchecked(
                        &escaped,
                        "ar",
                        BaseDirection::Rtl,
                    ),
                )
                .into(),
            ),
            (
                "typed literal",
                Triple::new(
                    iri("s"),
                    iri("p"),
                    Literal::new_typed_literal(
                        "x".repeat(65_536),
                        nrese_rdf::Datatype::new(long(1024)).unwrap(),
                    ),
                )
                .into(),
            ),
            (
                "64 KiB literal",
                Triple::new(
                    iri("s"),
                    iri("p"),
                    Literal::new_simple_literal("y".repeat(65_536)),
                )
                .into(),
            ),
            ("nested 2", nested(2)),
            ("nested 9", nested(9)),
            ("nested 32", nested(32)),
            ("nested 64", nested(64)),
            ("dense 64", dense(64)),
            (past, nested(65)),
            (
                "long private-use tag",
                Triple::new(
                    iri("s"),
                    iri("p"),
                    Literal::new_language_tagged_literal_unchecked("", long_tag.as_str()),
                )
                .into(),
            ),
        ];
        // The densest text: "dense 64" without the spaces the writer puts between tokens,
        // which no key of the writer's has but a damaged one might.
        let unspaced = "dense 64 unspaced";
        let shapes = shapes.into_iter().chain([(unspaced, dense(64))]);
        for (shape, text) in shapes {
            let mut key = Vec::new();
            assert_eq!(
                encode_key(text.as_ref(), &mut key),
                TermKind::Triple,
                "{shape}"
            );
            assert_eq!(key[0], TAG_TRIPLE, "{shape}");
            if shape == unspaced {
                key.retain(|&b| b != b' ');
            }
            // Entries 1 and 2 IRIs, 3 a triple term keyed by ids holding entry 0 as its object.
            let (mut t, mut p, mut over_key) = (Vec::new(), Vec::new(), Vec::new());
            encode_key(TermRef::NamedNode(iri("t").as_ref()), &mut t);
            encode_key(TermRef::NamedNode(iri("p").as_ref()), &mut p);
            let id = TermId::new(TermKind::Triple, 0);
            let ids = [
                TermId::new(TermKind::Iri, 1),
                TermId::new(TermKind::Iri, 2),
                id,
            ];
            triple_key(ids, &mut over_key);
            let dictionary = Dictionary::default();
            dictionary.restore_keys(&[&key, &t, &p, &over_key]).unwrap();
            let over = TermId::new(TermKind::Triple, 3);
            let with_over: Term = Triple::new(iri("t"), iri("p"), text.clone()).into();
            for (id, written) in [(id, &text), (over, &with_over)] {
                let bound = dictionary.decode_bound(id).unwrap();
                let (plain, peak) = measure::measure(|| dictionary.decode(id));
                let plain = plain.expect("a term");
                assert!(
                    &plain == written,
                    "{shape}: plain decode, not the term written"
                );
                let expected = &plain;
                println!(
                    "{shape}: key {} bytes, bound {bound}, plain decode's peak {peak}",
                    key.len()
                );
                let unlimited = Budget::unlimited();
                let (decoded, excess) = measure::measure_within(&unlimited, || {
                    let decoded = dictionary.decode_charged(id, |bytes| unlimited.charge(bytes));
                    assert_eq!(unlimited.used(), bound, "{shape}: the use while it lives");
                    decoded
                });
                assert_eq!(decoded.as_ref(), Ok(&Some(expected.clone())), "{shape}");
                assert_eq!(
                    excess, 0,
                    "{shape}: held {excess} bytes beyond its charge of {bound}"
                );
                drop(decoded);
                unlimited.release(bound);
                assert_eq!((unlimited.used(), unlimited.peak()), (0, bound), "{shape}");
                let short = Budget::new(bound - 1);
                let (refused, excess) = measure::measure_within(&short, || {
                    dictionary
                        .decode_charged(id, |bytes| short.charge(bytes))
                        .is_err()
                });
                assert!(refused, "{shape}: a budget short of its bound");
                assert_eq!((excess, short.used()), (0, 0), "{shape}: refused");
            }
        }
    }

    /// A triple term 65 levels deep, keyed by its text as the first
    /// RDF 1.2 version wrote it (that version set no depth limit), restored as its checkpoint
    /// holds it, under a triple term keyed by ids: the decode, plain and charged, gives the
    /// term built apart, not its text as a literal.
    #[test]
    fn a_deep_triple_term_keyed_by_its_text_reads_back_under_one_keyed_by_ids() {
        let iri = |s: &str| NamedNode::new_unchecked(format!("urn:{s}"));
        let mut deep: Term = iri("o").into();
        for level in 0..65 {
            deep = nrese_rdf::Triple::new(iri(&format!("s{level}")), iri("p"), deep).into();
        }
        let expected: Term = nrese_rdf::Triple::new(iri("t"), iri("p"), deep.clone()).into();
        let mut key = vec![TAG_TRIPLE];
        key.extend_from_slice(deep.to_string().as_bytes());
        let (mut t, mut p, mut over_key) = (Vec::new(), Vec::new(), Vec::new());
        encode_key(TermRef::NamedNode(iri("t").as_ref()), &mut t);
        encode_key(TermRef::NamedNode(iri("p").as_ref()), &mut p);
        let text = TermId::new(TermKind::Triple, 0);
        let ids = [
            TermId::new(TermKind::Iri, 1),
            TermId::new(TermKind::Iri, 2),
            text,
        ];
        triple_key(ids, &mut over_key);
        let dictionary = Dictionary::default();
        dictionary.restore_keys(&[&key, &t, &p, &over_key]).unwrap();
        let over = TermId::new(TermKind::Triple, 3);
        assert!(
            dictionary.decode(text) == Some(deep.clone()),
            "the text key alone"
        );
        assert!(
            dictionary.decode(over) == Some(expected.clone()),
            "under ids"
        );
        let charged = dictionary.decode_charged(over, |_| Ok::<(), ()>(()));
        assert!(charged == Ok(Some(expected)), "charged, under ids");
    }

    #[test]
    fn inner_lock_word_and_read_mostly_fields_occupy_distinct_cache_line_pairs() {
        let dictionary = Dictionary::default();
        let guard = dictionary.inner.read();
        let lock_base = (&raw const dictionary.inner).addr();
        let lock_size = std::mem::size_of_val(&dictionary.inner);
        let inner_addr = (&raw const *guard).addr();
        let inner_size = std::mem::size_of::<Inner>();
        let integers_addr = (&raw const dictionary.integers_in_dictionary).addr();
        assert!(std::mem::align_of::<Inner>() >= 128);
        assert!(std::mem::align_of::<RwLock<Inner>>() >= 128);
        assert_eq!(lock_base % 128, 0);
        assert_eq!(inner_addr % 128, 0);
        assert_eq!(lock_size % 128, 0);
        assert_eq!(inner_size % 128, 0);
        assert!(
            lock_size >= inner_size + 128,
            "lock word must occupy its own 128-byte block outside Inner"
        );
        assert!(
            integers_addr < lock_base || integers_addr >= lock_base + lock_size,
            "read-only dictionary flags must not share a cache-line pair with the lock word"
        );
    }
}
