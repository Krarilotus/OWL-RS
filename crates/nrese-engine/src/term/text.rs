//! Full-text index over the dictionary's string literals.
//!
//! An inverted index from lower-cased words to the literals (simple and language-tagged
//! strings) that contain them, by their entry numbers in the dictionary; postings are
//! varint deltas, the words in 256 shards by their first byte, so that the build runs on
//! every core (DBpedia's 40 M terms). It is built the first time a query searches, and extended
//! with the terms the dictionary gained since before each later search: the dictionary is
//! append-only, so nothing indexed ever changes. Whether a literal still occurs in the data
//! is the query's business (it joins the matches with the statements).
//!
//! Scores are BM25 (k1 = 1.2, b = 0.75) summed over the query's words and divided by the
//! best match's, so relevance lies in (0, 1] as Blazegraph's does.
//!
//! A part of the query in double quotes is a phrase (`"quick brown" fox`): it matches the
//! literals whose words hold it as a sequence, and counts as one of the query's terms.
//! Its words find the candidates in the index; each is checked against its text.
//!
//! A word after `-` is excluded: literals that have it don't match. A word ending in `~`
//! (or `~1`, `~2`) matches the indexed words within that many edits (insertions, deletions,
//! substitutions, transpositions; `~` is two), as Lucene's fuzzy queries do.
//!
//! With a stemming language ([`TextQuery::stem`]), words match by their Snowball stem
//! (`connected` finds `connection` and `connecting`), phrases too. The index keeps the
//! words as written; per language, a map from stems to the indexed words with that stem
//! is built at the first stemmed search and extended at later ones.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use rust_stemmers::{Algorithm, Stemmer};

mod private;
mod scope;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) use private::{Local, Private};
pub(crate) use scope::Bits;
pub use scope::Corpus;

/// What to search for.
#[derive(Debug, Clone, PartialEq)]
pub struct TextQuery {
    /// The words to find; a word ending in `*` matches every word it starts, and words in
    /// double quotes are a phrase.
    pub text: String,
    /// Every word must occur (else any word may).
    pub all_words: bool,
    /// Every word matches as a prefix.
    pub prefix: bool,
    /// Match words by their stem in this language (ISO 639-1: `en`, `de`, `fr`, ...;
    /// [`stemmer`] lists them). `None`, or a language without a stemmer: as written.
    pub stem: Option<String>,
}

/// The Snowball stemmer for `language` (an ISO 639-1 code, a region after `-` ignored).
pub fn stemmer(language: &str) -> Option<Stemmer> {
    let code = language.split('-').next()?.to_ascii_lowercase();
    let algorithm = match code.as_str() {
        "ar" => Algorithm::Arabic,
        "da" => Algorithm::Danish,
        "nl" => Algorithm::Dutch,
        "en" => Algorithm::English,
        "fi" => Algorithm::Finnish,
        "fr" => Algorithm::French,
        "de" => Algorithm::German,
        "el" => Algorithm::Greek,
        "hu" => Algorithm::Hungarian,
        "it" => Algorithm::Italian,
        "no" | "nb" | "nn" => Algorithm::Norwegian,
        "pt" => Algorithm::Portuguese,
        "ro" => Algorithm::Romanian,
        "ru" => Algorithm::Russian,
        "es" => Algorithm::Spanish,
        "sv" => Algorithm::Swedish,
        "ta" => Algorithm::Tamil,
        "tr" => Algorithm::Turkish,
        _ => return None,
    };
    Some(Stemmer::create(algorithm))
}

/// How a query word matches indexed words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Match {
    Exact,
    Prefix,
    /// Within this many edits.
    Fuzzy(u8),
}

/// Whether `a` and `b` are at most `max` edits apart: insertions, deletions and
/// substitutions of characters, and transpositions of neighbours, as Lucene counts them
/// (optimal string alignment).
fn within_edits(a: &str, b: &str, max: usize) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > max {
        return false;
    }
    let mut before: Vec<usize> = Vec::new();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 0..a.len() {
        let mut next = vec![i + 1; b.len() + 1];
        for j in 0..b.len() {
            let mut cost = (row[j] + usize::from(a[i] != b[j]))
                .min(row[j + 1] + 1)
                .min(next[j] + 1);
            if i > 0 && j > 0 && a[i] == b[j - 1] && a[i - 1] == b[j] {
                cost = cost.min(before[j - 1] + 1);
            }
            next[j + 1] = cost;
        }
        if next.iter().min().is_some_and(|&least| least > max) {
            return false;
        }
        before = std::mem::replace(&mut row, next);
    }
    row[b.len()] <= max
}

/// The key of a stemming language: its code, lower case, without a region.
fn stem_key(language: &str) -> String {
    language
        .split('-')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// A literal that matched, with its relevance (the best match has 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMatch {
    pub id: u64,
    pub relevance: f64,
}

/// The text an IRI is found by in autocompletion: its local name (after the last `#`,
/// `/` or `:`) with camel case split into words, and the local name whole
/// (`AlbertEinstein` → `Albert Einstein AlbertEinstein`).
pub(crate) fn local_name_text(iri: &str) -> Option<String> {
    let local = iri.rsplit(['#', '/', ':']).next()?;
    if local.is_empty() {
        return None;
    }
    // Measured first, so the text is made in one allocation of exactly its length
    // ([`local_name_text_bytes`] bounds it).
    let split = |previous: Option<char>, c: char| {
        previous.is_some_and(|p| p.is_lowercase() && c.is_uppercase())
    };
    let mut previous = None;
    let mut spaces = 0;
    for c in local.chars() {
        spaces += usize::from(split(previous, c));
        previous = Some(c);
    }
    let alphanumeric = |c: &char| c.is_alphanumeric();
    let whole: usize = local.chars().filter(alphanumeric).map(char::len_utf8).sum();
    let mut text = String::with_capacity(local.len() + spaces + 1 + whole);
    let mut previous = None;
    for c in local.chars() {
        if split(previous, c) {
            text.push(' ');
        }
        text.push(c);
        previous = Some(c);
    }
    text.push(' ');
    text.extend(local.chars().filter(alphanumeric));
    Some(text)
}

/// The most bytes [`local_name_text`] allocates for an IRI of `iri_len` bytes: its one
/// allocation, of the local name (at most the IRI), a space at most a byte before each of
/// its bytes, one more, and its letters and digits (at most the local name again).
pub(crate) const fn local_name_text_bytes(iri_len: usize) -> usize {
    3 * iri_len + 1
}

/// The words of `text`: maximal runs of letters and digits, lower-cased.
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// Words go into shards by their first byte, so that a build fills the shards in parallel
/// and a prefix reads one.
const SHARDS: usize = 256;

/// Documents tokenised per parallel part of a build. Fewer than two parts are indexed on one
/// thread, so a part is small beside a batch of dictionary entries: a batch in which few
/// entries are texts still runs in parallel.
const BUILD_PART: usize = 1 << 12;

/// One shard's entries from one tokenised part: word, document, count.
type ShardEntries = Vec<(Box<str>, u64, u16)>;

/// Tokenised parts of a large extension, ready for [`TextIndex::fill`]. Each entry owns its
/// word, so the caller may release the input documents and what they borrow before filling.
pub(crate) struct TextParts {
    /// Per part, in part order: its entries by shard.
    parts: Vec<Vec<ShardEntries>>,
    lanes: usize,
}

fn shard_of(word: &str) -> usize {
    usize::from(word.as_bytes()[0])
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn get_varint(bytes: &[u8], position: &mut usize) -> u64 {
    let (mut value, mut shift) = (0u64, 0);
    loop {
        let byte = bytes[*position];
        *position += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return value;
        }
        shift += 7;
    }
}

/// A word's documents and occurrences, document numbers ascending: varint deltas, about
/// two bytes a document where a pair of numbers took sixteen.
#[derive(Debug, Default, Clone)]
struct Postings {
    bytes: Vec<u8>,
    last: u64,
    len: u32,
}

impl Postings {
    fn push(&mut self, document: u64, count: u16) {
        let delta = match self.len {
            0 => document,
            _ => document - self.last,
        };
        put_varint(&mut self.bytes, delta);
        put_varint(&mut self.bytes, u64::from(count));
        self.last = document;
        self.len += 1;
    }

    fn decode(&self) -> Vec<(u64, u16)> {
        let mut out = Vec::with_capacity(self.len as usize);
        let (mut position, mut document) = (0, 0u64);
        for _ in 0..self.len {
            document += get_varint(&self.bytes, &mut position);
            let count = get_varint(&self.bytes, &mut position) as u16;
            out.push((document, count));
        }
        out
    }
}

/// What a search ranks among ([`TextIndex::search_over`]): its documents' number and words,
/// and a word's postings restricted to its documents. Every indexed document ([`Whole`]),
/// or a reader's corpus ([`Corpus`]); the search body is one, monomorphised per scope, so
/// the whole index's search does the work it did before scopes existed.
pub(crate) trait Scope {
    fn documents(&self) -> u64;
    fn total_words(&self) -> u64;
    /// `list`, a word's postings in the index, restricted to this scope's documents.
    fn postings<'l>(&self, list: Cow<'l, [(u64, u16)]>) -> Cow<'l, [(u64, u16)]>;
}

impl<T: Scope> Scope for &T {
    #[inline(always)]
    fn documents(&self) -> u64 {
        (**self).documents()
    }

    #[inline(always)]
    fn total_words(&self) -> u64 {
        (**self).total_words()
    }

    #[inline(always)]
    fn postings<'l>(&self, list: Cow<'l, [(u64, u16)]>) -> Cow<'l, [(u64, u16)]> {
        (**self).postings(list)
    }
}

/// Every document of an index: its own statistics, its postings as they are.
pub(crate) struct Whole<'a>(pub(crate) &'a TextIndex);

impl Scope for Whole<'_> {
    #[inline]
    fn documents(&self) -> u64 {
        self.0.documents
    }

    #[inline]
    fn total_words(&self) -> u64 {
        self.0.total_words
    }

    #[inline(always)]
    fn postings<'l>(&self, list: Cow<'l, [(u64, u16)]>) -> Cow<'l, [(u64, u16)]> {
        list
    }
}

/// The index. Documents are numbered by the caller (the dictionary's entry numbers), in
/// ascending order as they are added.
#[derive(Debug)]
pub(crate) struct TextIndex {
    /// Dictionary entries looked at so far.
    covered: u64,
    /// Word → its postings, in the shard of its first byte.
    shards: Vec<BTreeMap<Box<str>, Postings>>,
    /// Words per document, by document number (0: not indexed).
    lengths: Vec<u16>,
    documents: u64,
    total_words: u64,
    /// Distinct words so far: when it changed, the stem maps are stale.
    word_count: usize,
    /// Per stemming language ([`stem_key`]): its stems' words.
    stems: HashMap<String, Stems>,
}

impl Default for TextIndex {
    fn default() -> Self {
        Self {
            covered: 0,
            shards: vec![BTreeMap::new(); SHARDS],
            lengths: Vec::new(),
            documents: 0,
            total_words: 0,
            word_count: 0,
            stems: HashMap::new(),
        }
    }
}

/// The indexed words by stem, for one language.
#[derive(Debug, Default)]
struct Stems {
    /// [`TextIndex::word_count`] when the map was built.
    covered: usize,
    /// Stem → its words.
    groups: HashMap<Box<str>, Vec<Box<str>>>,
}

/// A document's words with their occurrences, and how many words it has.
fn tokens(text: &str) -> (HashMap<String, u16>, u16) {
    let mut counts: HashMap<String, u16> = HashMap::new();
    let mut length: u16 = 0;
    for word in words(text) {
        let count = counts.entry(word).or_default();
        *count = count.saturating_add(1);
        length = length.saturating_add(1);
    }
    (counts, length)
}

/// How many words a document holding `text` has, as [`TextIndex::add`] counts them (0: it
/// is not a document), counted in place: nothing is allocated.
pub(crate) fn word_length(text: &str) -> u16 {
    u16::try_from(word_count(text)).unwrap_or(u16::MAX)
}

/// The words of `text` as [`words`] splits them, counted without making them.
pub(crate) fn word_count(text: &str) -> usize {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .count()
}

/// The version of [`TextIndex::write`]'s layout.
const TEXT_FORMAT: u32 = 1;

/// Lengths written per piece.
const LENGTH_PIECE: usize = 1 << 16;

impl TextIndex {
    pub(crate) fn covered(&self) -> u64 {
        self.covered
    }

    /// The index as bytes ([`super::derived`]); the stem maps are left out (built again
    /// per language at the first stemmed search).
    pub(crate) fn write<W: std::io::Write>(
        &self,
        out: &mut super::derived::Writer<W>,
    ) -> std::io::Result<()> {
        out.u32(TEXT_FORMAT)?;
        out.u64(self.covered)?;
        out.u64(self.documents)?;
        out.u64(self.total_words)?;
        out.u64(self.word_count as u64)?;
        out.u64(self.lengths.len() as u64)?;
        for piece in self.lengths.chunks(LENGTH_PIECE) {
            let bytes: Vec<u8> = piece.iter().flat_map(|l| l.to_le_bytes()).collect();
            out.bytes(&bytes)?;
        }
        for shard in &self.shards {
            out.u64(shard.len() as u64)?;
            for (word, postings) in shard {
                out.blob(word.as_bytes())?;
                out.u64(postings.last)?;
                out.u32(postings.len)?;
                out.blob(&postings.bytes)?;
            }
        }
        Ok(())
    }

    /// The index [`Self::write`] wrote; `None` if the bytes aren't one.
    pub(crate) fn read(input: &mut super::derived::Reader<'_>) -> Option<Self> {
        if input.u32()? != TEXT_FORMAT {
            return None;
        }
        let covered = input.u64()?;
        let documents = input.u64()?;
        let total_words = input.u64()?;
        let word_count = usize::try_from(input.u64()?).ok()?;
        let n = input.len(2)?;
        let lengths: Vec<u16> = input
            .bytes(n * 2)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect();
        let mut shards = Vec::with_capacity(SHARDS);
        for _ in 0..SHARDS {
            let words = input.len(1)?;
            let mut shard = BTreeMap::new();
            for _ in 0..words {
                let word = std::str::from_utf8(input.blob()?).ok()?;
                let last = input.u64()?;
                let len = input.u32()?;
                let bytes = input.blob()?.to_vec();
                shard.insert(Box::from(word), Postings { bytes, last, len });
            }
            shards.push(shard);
        }
        input.is_done().then_some(Self {
            covered,
            shards,
            lengths,
            documents,
            total_words,
            word_count,
            stems: HashMap::new(),
        })
    }

    fn record_length(&mut self, document: u64, length: u16) {
        let i = document as usize;
        if self.lengths.len() <= i {
            self.lengths.resize(i + 1, 0);
        }
        self.lengths[i] = length;
        self.documents += 1;
        self.total_words += u64::from(length);
    }

    /// Indexes document `document` (after every one added before) holding `text`.
    pub(crate) fn add(&mut self, document: u64, text: &str) {
        let (counts, length) = tokens(text);
        if length == 0 {
            return;
        }
        self.record_length(document, length);
        for (word, count) in counts {
            let shard = &mut self.shards[shard_of(&word)];
            match shard.get_mut(word.as_str()) {
                Some(postings) => postings.push(document, count),
                None => {
                    let mut postings = Postings::default();
                    postings.push(document, count);
                    shard.insert(word.into_boxed_str(), postings);
                    self.word_count += 1;
                }
            }
        }
    }

    /// Indexes `documents` (numbers ascending, after every one added before): tokenised in
    /// parallel parts, then every shard filled in parallel from the parts in order. Both
    /// parallel steps run through [`nrese_exec::slices`] because the caller holds the
    /// dictionary's locks.
    #[cfg(test)]
    pub(crate) fn extend(&mut self, documents: &[(u64, &str)]) {
        if let Some(mut parts) = self.tokenize(documents, None) {
            self.fill(&mut parts, None);
        }
    }

    /// First half of a batch extension (numbers ascending, after every one added before). Small
    /// inputs are indexed directly and return `None`; large ones tokenise in parallel parts
    /// through [`nrese_exec::slices`], record document lengths, and return owned [`TextParts`]
    /// so the caller can release `documents` and what they borrow before [`Self::fill`].
    pub(crate) fn tokenize(
        &mut self,
        documents: &[(u64, &str)],
        #[cfg(test)] probe: Option<&test_support::BuildProbe>,
    ) -> Option<TextParts> {
        if documents.len() < 2 * BUILD_PART {
            for &(document, text) in documents {
                self.add(document, text);
            }
            return None;
        }
        type Part = (Vec<(u64, u16)>, Vec<ShardEntries>);
        let chunks: Vec<&[(u64, &str)]> = documents.chunks(BUILD_PART).collect();
        let lanes = nrese_exec::slices::lanes_for(documents.len(), BUILD_PART);
        let parts: Vec<Part> = nrese_exec::slices::map(&chunks, lanes, |_, part| {
            #[cfg(test)]
            if let Some(probe) = probe {
                probe.on_item(test_support::Site::TextParts);
            }
            let mut lengths = Vec::with_capacity(part.len());
            let mut by_shard: Vec<ShardEntries> = vec![Vec::new(); SHARDS];
            for &(document, text) in *part {
                let (counts, length) = tokens(text);
                if length == 0 {
                    continue;
                }
                lengths.push((document, length));
                for (word, count) in counts {
                    by_shard[shard_of(&word)].push((word.into_boxed_str(), document, count));
                }
            }
            (lengths, by_shard)
        });
        // Lengths recorded in part order; the parts stay in that order for the fill.
        let mut by_part = Vec::with_capacity(parts.len());
        for (lengths, by_shard) in parts {
            for (document, length) in lengths {
                self.record_length(document, length);
            }
            by_part.push(by_shard);
        }
        Some(TextParts {
            parts: by_part,
            lanes,
        })
    }

    /// Second half of a batch extension: fills each shard in parallel through
    /// [`nrese_exec::slices`] from `parts` in part order. A word already in the shard is
    /// borrowed for the lookup; a new one is moved out of its entry into the shard, leaving
    /// the entry's word empty. The caller drops `parts` afterwards.
    pub(crate) fn fill(
        &mut self,
        parts: &mut TextParts,
        #[cfg(test)] probe: Option<&test_support::BuildProbe>,
    ) {
        let shard_lanes = parts.lanes.min(self.shards.len());
        let part_count = parts.parts.len();
        // Each shard with its entry lists, borrowed from every part in part order.
        let mut work: Vec<_> = self
            .shards
            .iter_mut()
            .map(|shard| (shard, Vec::with_capacity(part_count)))
            .collect();
        for by_shard in &mut parts.parts {
            for ((_, lists), entries) in work.iter_mut().zip(by_shard) {
                lists.push(entries);
            }
        }
        let new_words: usize =
            nrese_exec::slices::map_mut(&mut work, shard_lanes, |_, (shard, lists)| {
                #[cfg(test)]
                if let Some(probe) = probe {
                    probe.on_item(test_support::Site::TextShards);
                }
                let mut new_words = 0;
                for entries in lists.iter_mut() {
                    for (word, document, count) in entries.iter_mut() {
                        match shard.get_mut(word.as_ref()) {
                            Some(postings) => postings.push(*document, *count),
                            None => {
                                let mut postings = Postings::default();
                                postings.push(*document, *count);
                                shard.insert(std::mem::take(word), postings);
                                new_words += 1;
                            }
                        }
                    }
                }
                new_words
            })
            .into_iter()
            .sum();
        self.word_count += new_words;
    }

    /// Marks the dictionary entries below `covered` as looked at.
    pub(crate) fn cover(&mut self, covered: u64) {
        self.covered = covered;
    }

    /// Whether the stems of `language` cover every indexed word (or it has no stemmer).
    pub(crate) fn stems_ready(&self, language: &str) -> bool {
        stemmer(language).is_none()
            || self
                .stems
                .get(&stem_key(language))
                .is_some_and(|stems| stems.covered == self.word_count)
    }

    /// Groups the indexed words by their stem in `language` (again, where words came since).
    pub(crate) fn prepare_stems(&mut self, language: &str) {
        let Some(stemmer) = stemmer(language) else {
            return;
        };
        let mut groups: HashMap<Box<str>, Vec<Box<str>>> = HashMap::new();
        for shard in &self.shards {
            for word in shard.keys() {
                groups
                    .entry(stemmer.stem(word).into())
                    .or_default()
                    .push(word.clone());
            }
        }
        self.stems.insert(
            stem_key(language),
            Stems {
                covered: self.word_count,
                groups,
            },
        );
    }

    /// The postings of `word`: of the words it starts as a prefix, of the words within the
    /// edits of a fuzzy match, of the words with its stem with `stems`, else its own; merged
    /// by document (occurrences added up).
    fn postings_of(
        &self,
        word: &str,
        matching: Match,
        stems: Option<(&Stemmer, &Stems)>,
    ) -> Cow<'_, [(u64, u16)]> {
        let lists: Vec<&Postings> = match (matching, stems) {
            (Match::Fuzzy(edits), _) => self
                .shards
                .iter()
                .flat_map(|shard| shard.iter())
                .filter(|(key, _)| within_edits(key, word, usize::from(edits)))
                .map(|(_, list)| list)
                .collect(),
            (Match::Prefix, _) => self.shards[shard_of(word)]
                .range::<str, _>((std::ops::Bound::Included(word), std::ops::Bound::Unbounded))
                .take_while(|(key, _)| key.starts_with(word))
                .map(|(_, list)| list)
                .collect(),
            (Match::Exact, Some((stemmer, stems))) => stems
                .groups
                .get(stemmer.stem(word).as_ref())
                .into_iter()
                .flatten()
                .filter_map(|word| self.shards[shard_of(word)].get(word))
                .collect(),
            (Match::Exact, None) => self.shards[shard_of(word)].get(word).into_iter().collect(),
        };
        match lists.as_slice() {
            [] => Cow::Borrowed(&[]),
            [list] => Cow::Owned(list.decode()),
            _ => {
                let mut merged: Vec<(u64, u16)> =
                    lists.into_iter().flat_map(Postings::decode).collect();
                merged.sort_unstable_by_key(|&(id, _)| id);
                merged.dedup_by(|later, kept| {
                    let same = later.0 == kept.0;
                    if same {
                        kept.1 = kept.1.saturating_add(later.1);
                    }
                    same
                });
                Cow::Owned(merged)
            }
        }
    }

    /// Words per document (1 where unknown).
    fn length(&self, document: u64) -> f64 {
        match self.lengths.get(document as usize) {
            Some(&length) if length > 0 => f64::from(length),
            _ => 1.0,
        }
    }

    /// The literals matching `query`, best first (ties by id); `text_of` gives a literal's
    /// text, to check phrases. Ranked among every indexed document ([`Whole`]).
    pub(crate) fn search(
        &self,
        query: &TextQuery,
        text_of: &dyn Fn(u64) -> Option<String>,
    ) -> Vec<TextMatch> {
        self.search_over(query, text_of, &Whole(self))
    }

    /// The documents of `scope` matching `query`, best first (ties by id), scored by BM25
    /// with `scope`'s statistics alone: its document count and mean length, each word's
    /// frequency among its documents, the best match among them ([`Scope`]: every indexed
    /// document, or a reader's corpus). `text_of` gives a document's text, to check phrases.
    pub(crate) fn search_over<S: Scope>(
        &self,
        query: &TextQuery,
        text_of: &dyn Fn(u64) -> Option<String>,
        scope: &S,
    ) -> Vec<TextMatch> {
        search_with(
            query,
            text_of,
            &Indexed::new(self, scope, query.stem.as_deref()),
        )
    }
}

/// Where a search reads its documents' statistics, a word's postings among them and a
/// document's length from ([`search_with`]): one index and a scope of it ([`Indexed`]), or
/// a private snapshot's shared index below its own terms and the index of its own documents
/// ([`Private`]; one search body over one document domain).
pub(crate) trait Source {
    fn documents(&self) -> u64;
    fn total_words(&self) -> u64;
    /// The postings of `word` among the source's documents: of the words it starts as a
    /// prefix, within the edits of a fuzzy match, with its stem where stemming, else its
    /// own; merged by document, ascending.
    fn postings(&self, word: &str, matching: Match) -> Cow<'_, [(u64, u16)]>;
    /// The documents with `word` (its stem where stemming), of the whole of each index the
    /// source reads: what an exclusion takes out of the matches.
    fn excluding(&self, word: &str) -> Vec<u64>;
    /// Words of `document` (1 where unknown).
    fn length(&self, document: u64) -> f64;
    /// The stemmer, where the query stems and its stems are prepared.
    fn stemmer(&self) -> Option<&Stemmer>;
}

/// An index and a scope of it, with the query's stems where prepared: the global search
/// ([`Whole`]) and a reader's ([`Corpus`]).
pub(crate) struct Indexed<'a, S> {
    index: &'a TextIndex,
    scope: S,
    stems: Option<(Stemmer, &'a Stems)>,
}

impl<'a, S: Scope> Indexed<'a, S> {
    /// Stemming in `language` where it has a stemmer and `index` has its stems prepared.
    pub(crate) fn new(index: &'a TextIndex, scope: S, language: Option<&str>) -> Self {
        let stems = language
            .and_then(|language| Some((stemmer(language)?, index.stems.get(&stem_key(language))?)));
        Self {
            index,
            scope,
            stems,
        }
    }

    fn stems(&self) -> Option<(&Stemmer, &Stems)> {
        self.stems
            .as_ref()
            .map(|(stemmer, stems)| (stemmer, *stems))
    }
}

impl<S: Scope> Source for Indexed<'_, S> {
    #[inline]
    fn documents(&self) -> u64 {
        self.scope.documents()
    }

    #[inline]
    fn total_words(&self) -> u64 {
        self.scope.total_words()
    }

    #[inline]
    fn postings(&self, word: &str, matching: Match) -> Cow<'_, [(u64, u16)]> {
        self.scope
            .postings(self.index.postings_of(word, matching, self.stems()))
    }

    fn excluding(&self, word: &str) -> Vec<u64> {
        self.index
            .postings_of(word, Match::Exact, self.stems())
            .iter()
            .map(|&(id, _)| id)
            .collect()
    }

    #[inline]
    fn length(&self, document: u64) -> f64 {
        self.index.length(document)
    }

    #[inline]
    fn stemmer(&self) -> Option<&Stemmer> {
        self.stems.as_ref().map(|(stemmer, _)| stemmer)
    }
}

/// The literals or IRI names of `source` matching `query`, best first (ties by id), scored
/// by BM25 with `source`'s statistics alone: its document count and mean length, each
/// word's frequency among its documents, the best match among them. `text_of` gives a
/// document's text, to check phrases. One body for every source, monomorphised per source,
/// so the global search does the work it did before scopes existed.
pub(crate) fn search_with<R: Source>(
    query: &TextQuery,
    text_of: &dyn Fn(u64) -> Option<String>,
    source: &R,
) -> Vec<TextMatch> {
    {
        let documents = source.documents() as f64;
        if documents == 0.0 {
            return Vec::new();
        }
        let average = source.total_words() as f64 / documents;
        let (k1, b) = (1.2, 0.75);
        // Words compared in phrases: their stems when stemming.
        let stemmer = source.stemmer();
        let normal = |word: &str| -> String {
            match stemmer {
                Some(stemmer) => stemmer.stem(word).into_owned(),
                None => word.to_owned(),
            }
        };
        // Quoted parts are phrases; the rest are words, and the words to exclude.
        let mut terms: Vec<(String, Match)> = Vec::new();
        let mut excluded: Vec<String> = Vec::new();
        let mut phrases: Vec<Vec<String>> = Vec::new();
        for (i, part) in query.text.split('"').enumerate() {
            if i % 2 == 1 {
                let phrase: Vec<String> = words(part).collect();
                match phrase.len() {
                    0 => {}
                    1 => terms.push((phrase[0].clone(), Match::Exact)),
                    _ => phrases.push(phrase),
                }
                continue;
            }
            for raw in part.split_whitespace() {
                if let Some(rest) = raw.strip_prefix('-').filter(|rest| !rest.is_empty()) {
                    excluded.extend(words(rest));
                    continue;
                }
                let (raw, matching) = match raw.split_once('~') {
                    Some((word, edits)) => {
                        let edits = edits.parse::<u8>().unwrap_or(2).min(2);
                        (word, Match::Fuzzy(edits))
                    }
                    None if query.prefix || raw.ends_with('*') => (raw, Match::Prefix),
                    None => (raw, Match::Exact),
                };
                for word in words(raw) {
                    if !terms.iter().any(|(w, m)| *w == word && *m == matching) {
                        terms.push((word, matching));
                    }
                }
            }
        }
        if terms.is_empty() && phrases.is_empty() {
            return Vec::new();
        }
        // Per literal: its score, and how many of the query's terms it has.
        let mut scores: HashMap<u64, (f64, usize)> = HashMap::new();
        let bm25 = |list: &[(u64, u16)], out: &mut HashMap<u64, f64>| {
            let frequency = list.len() as f64;
            let idf = (1.0 + (documents - frequency + 0.5) / (frequency + 0.5)).ln();
            for &(id, count) in list {
                let length = source.length(id);
                let tf = f64::from(count);
                *out.entry(id).or_default() +=
                    idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * length / average));
            }
        };
        for phrase in &phrases {
            let lists: Vec<Cow<'_, [(u64, u16)]>> = phrase
                .iter()
                .map(|word| source.postings(word, Match::Exact))
                .collect();
            if lists.iter().any(|list| list.is_empty()) {
                continue;
            }
            let mut phrase_scores: HashMap<u64, f64> = HashMap::new();
            for list in &lists {
                bm25(list, &mut phrase_scores);
            }
            let phrase: Vec<String> = phrase.iter().map(|word| normal(word)).collect();
            // The literals with every word of the phrase, then with them in sequence.
            let rarest = lists
                .iter()
                .min_by_key(|list| list.len())
                .expect("two words");
            for &(id, _) in rarest.iter() {
                let in_all = lists
                    .iter()
                    .all(|list| list.binary_search_by_key(&id, |&(i, _)| i).is_ok());
                let in_sequence = in_all
                    && text_of(id).is_some_and(|text| {
                        let text: Vec<String> = words(&text).map(|word| normal(&word)).collect();
                        text.windows(phrase.len())
                            .any(|window| window == phrase.as_slice())
                    });
                if in_sequence {
                    let entry = scores.entry(id).or_default();
                    entry.0 += phrase_scores.get(&id).copied().unwrap_or(0.0);
                    entry.1 += 1;
                }
            }
        }
        for (word, matching) in &terms {
            let found = source.postings(word, *matching);
            let frequency = found.len() as f64;
            let idf = (1.0 + (documents - frequency + 0.5) / (frequency + 0.5)).ln();
            for &(id, count) in found.iter() {
                let length = source.length(id);
                let tf = f64::from(count);
                let score = idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * length / average));
                let entry = scores.entry(id).or_default();
                entry.0 += score;
                entry.1 += 1;
            }
        }
        let needed = if query.all_words {
            terms.len() + phrases.len()
        } else {
            1
        };
        let excluded: std::collections::HashSet<u64> = excluded
            .iter()
            .flat_map(|word| source.excluding(word))
            .collect();
        let mut matches: Vec<TextMatch> = scores
            .into_iter()
            .filter(|(id, (_, words))| *words >= needed && !excluded.contains(id))
            .map(|(id, (score, _))| TextMatch {
                id,
                relevance: score,
            })
            .collect();
        let best = matches
            .iter()
            .map(|m| m.relevance)
            .fold(f64::MIN_POSITIVE, f64::max);
        for m in &mut matches {
            m.relevance /= best;
        }
        matches.sort_by(|a, b| {
            b.relevance
                .total_cmp(&a.relevance)
                .then_with(|| a.id.cmp(&b.id))
        });
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(texts: &[&str]) -> TextIndex {
        let mut index = TextIndex::default();
        for (i, text) in texts.iter().enumerate() {
            index.add(i as u64, text);
        }
        index
    }

    fn ids(matches: &[TextMatch]) -> Vec<u64> {
        matches.iter().map(|m| m.id).collect()
    }

    #[test]
    fn words_prefixes_all_words_and_ranking() {
        let texts = [
            "The quick brown fox",
            "A brown dog",
            "Fox, fox and FOX",
            "Überschrift über Füchse",
            "nothing here",
            "brown, quick: the fox",
        ];
        let index = index(&texts);
        let text_of = |id: u64| texts.get(id as usize).map(|t| (*t).to_owned());
        let query = |text: &str, all_words: bool, prefix: bool| {
            index.search(
                &TextQuery {
                    text: text.to_owned(),
                    all_words,
                    prefix,
                    stem: None,
                },
                &text_of,
            )
        };
        // A phrase: its words in sequence (punctuation between words doesn't count).
        assert_eq!(ids(&query("\"quick brown\"", false, false)), [0]);
        assert_eq!(ids(&query("\"brown quick\"", false, false)), [5]);
        assert_eq!(
            ids(&query("\"quick brown\" dog", true, false)),
            Vec::<u64>::new()
        );
        let mut either = ids(&query("\"quick brown\" dog", false, false));
        either.sort_unstable();
        assert_eq!(either, [0, 1]);
        // The literal with fox three times in three words ranks first, at relevance 1.
        let fox = query("fox", false, false);
        assert_eq!(ids(&fox), [2, 0, 5]);
        assert_eq!(fox[0].relevance, 1.0);
        assert!(fox[1].relevance < 1.0 && fox[1].relevance > 0.0);
        // Any word, or all of them.
        let mut any = ids(&query("brown fox", false, false));
        any.sort_unstable();
        assert_eq!(any, [0, 1, 2, 5]);
        assert_eq!(ids(&query("brown fox", true, false)), [0, 5]);
        // Prefixes, by `*` or for every word; case and non-ASCII letters.
        assert_eq!(ids(&query("qui*", false, false)), [0, 5]);
        assert!(query("qui", false, false).is_empty());
        assert_eq!(ids(&query("qu", false, true)), [0, 5]);
        assert_eq!(ids(&query("ÜBER", false, false)), [3]);
        assert_eq!(ids(&query("füchs*", false, false)), [3]);
        assert!(query("", false, false).is_empty());
        assert!(query("cat", false, false).is_empty());
    }

    /// With a stemming language, a word finds the words with its stem, in phrases too;
    /// prefixes stay prefixes, and a language without a stemmer searches as written.
    #[test]
    fn stemmed_words_and_phrases() {
        let texts = [
            "Connected systems",
            "The connection of systems",
            "connecting a system",
            "Les chevaux sont connectés",
            "unrelated",
        ];
        let mut index = index(&texts);
        let text_of = |id: u64| texts.get(id as usize).map(|t| (*t).to_owned());
        assert!(!index.stems_ready("en"));
        index.prepare_stems("en");
        assert!(index.stems_ready("en-GB"));
        assert!(index.stems_ready("xx"));
        let query = |index: &TextIndex, text: &str, stem: Option<&str>| {
            let mut found = ids(&index.search(
                &TextQuery {
                    text: text.to_owned(),
                    all_words: false,
                    prefix: false,
                    stem: stem.map(str::to_owned),
                },
                &text_of,
            ));
            found.sort_unstable();
            found
        };
        assert_eq!(query(&index, "connect", None), Vec::<u64>::new());
        assert_eq!(query(&index, "connect", Some("en")), [0, 1, 2]);
        assert_eq!(query(&index, "connections", Some("en")), [0, 1, 2]);
        assert_eq!(query(&index, "\"connected system\"", Some("en")), [0]);
        assert_eq!(query(&index, "\"connecting systems\"", Some("en")), [0]);
        assert_eq!(
            query(&index, "\"connected system\"", None),
            Vec::<u64>::new()
        );
        assert_eq!(query(&index, "connect", Some("xx")), Vec::<u64>::new());
        // Words indexed later are stemmed at the next preparation.
        index.add(9, "reconnecting systems");
        assert!(!index.stems_ready("en"));
        index.prepare_stems("en");
        assert_eq!(query(&index, "system", Some("en")), [0, 1, 2, 9]);
        // French has its own stemmer: `connectés` and `connection` stem to `connect`.
        index.prepare_stems("fr");
        assert_eq!(query(&index, "connecté", None), Vec::<u64>::new());
        assert_eq!(query(&index, "connecté", Some("fr")), [1, 3]);
    }

    #[test]
    fn local_names_split_for_autocompletion() {
        assert_eq!(
            local_name_text("http://dbpedia.org/resource/Albert_Einstein").as_deref(),
            Some("Albert_Einstein AlbertEinstein")
        );
        assert_eq!(
            local_name_text("http://example.com/onto#hasPart").as_deref(),
            Some("has Part hasPart")
        );
        assert_eq!(local_name_text("urn:isbn:123").as_deref(), Some("123 123"));
        assert_eq!(local_name_text("http://example.com/"), None);
    }

    /// `local_name_text` makes its text in one allocation of its
    /// length, within `local_name_text_bytes` of the IRI. The IRIs: a long one (`urn:`
    /// and 1,025 `a`s), camel case at every letter, non-ASCII letters, a local name of
    /// separators only.
    #[test]
    fn local_name_text_is_one_allocation_within_its_bound() {
        let iris = [
            format!("urn:{}", "a".repeat(1025)),
            "http://example.com/aBaBaBaBaB".to_owned(),
            "http://example.com/überÄpfel_Ölß".to_owned(),
            "http://example.com/x#-_-".to_owned(),
            "http://dbpedia.org/resource/Albert_Einstein".to_owned(),
        ];
        for iri in &iris {
            let text = local_name_text(iri).unwrap();
            assert_eq!(text.capacity(), text.len(), "{iri}");
            assert!(text.capacity() <= local_name_text_bytes(iri.len()), "{iri}");
        }
        assert_eq!(
            local_name_text("http://example.com/aBaB").as_deref(),
            Some("a Ba B aBaB")
        );
    }

    /// `-word` excludes the literals that have it; `word~` matches words within two edits,
    /// `word~1` within one.
    #[test]
    fn exclusion_and_fuzzy_words() {
        let texts = [
            "the quick brown fox",
            "a brown dog",
            "the quack of a duck",
            "quickly",
        ];
        let index = index(&texts);
        let text_of = |id: u64| texts.get(id as usize).map(|t| (*t).to_owned());
        let query = |text: &str| {
            let mut found = ids(&index.search(
                &TextQuery {
                    text: text.to_owned(),
                    all_words: false,
                    prefix: false,
                    stem: None,
                },
                &text_of,
            ));
            found.sort_unstable();
            found
        };
        assert_eq!(query("brown -fox"), [1]);
        assert_eq!(query("brown -fox -dog"), Vec::<u64>::new());
        assert_eq!(query("-fox"), Vec::<u64>::new());
        assert_eq!(query("quick~1"), [0, 2]);
        // Two edits: `quickly` (two letters more) and `duck` too.
        assert_eq!(query("quick~"), [0, 2, 3]);
        assert_eq!(query("quick~0"), [0]);
        assert_eq!(query("quik~1"), [0]);
        assert!(within_edits("kitten", "sitting", 3));
        assert!(!within_edits("kitten", "sitting", 2));
        assert!(within_edits("über", "uber", 1));
        assert!(within_edits("brigde", "bridge", 1));
    }

    /// A build in parallel parts gives the same answers as one document at a time.
    #[test]
    fn parallel_builds_equal_sequential_ones() {
        let texts: Vec<String> = (0..70_000u64)
            .map(|i| {
                format!(
                    "word{} common w{} {}",
                    i % 1000,
                    i % 7,
                    if i % 3 == 0 { "third" } else { "" }
                )
            })
            .collect();
        let documents: Vec<(u64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, text)| (i as u64 * 2, text.as_str()))
            .collect();
        let mut parallel = TextIndex::default();
        parallel.extend(&documents);
        let mut sequential = TextIndex::default();
        for &(document, text) in &documents {
            sequential.add(document, text);
        }
        let text_of = |id: u64| texts.get(id as usize / 2).cloned();
        for text in [
            "word7",
            "w3 third",
            "\"common w3\"",
            "word99*",
            "commn~1",
            "third -w2",
        ] {
            let query = TextQuery {
                text: text.to_owned(),
                all_words: true,
                prefix: false,
                stem: None,
            };
            let a = parallel.search(&query, &text_of);
            let b = sequential.search(&query, &text_of);
            assert!(!a.is_empty(), "{text}");
            assert_eq!(a, b, "{text}");
        }
        assert_eq!(parallel.word_count, sequential.word_count);
    }

    /// A word in parts 0 and 2 of a three-part build, whose shard has no word at all in
    /// part 1, gets its documents from both parts, in order, with their counts; and the
    /// whole index (postings, lengths, totals, distinct words) is the one-at-a-time build's.
    #[test]
    fn parallel_build_keeps_a_word_from_parts_around_a_part_without_its_shard() {
        let part_of = |i: usize| i / BUILD_PART;
        let texts: Vec<String> = (0..3 * BUILD_PART)
            .map(|i| match (part_of(i), i % 1000) {
                (1, _) => format!("berry {}", i % 7),
                (0, 0) => "apricot pear".to_owned(),
                (2, 0) => "Apricot, apricot!".to_owned(),
                _ => format!("pear {}", i % 7),
            })
            .collect();
        let documents: Vec<(u64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, text)| (i as u64 * 2 + 1, text.as_str()))
            .collect();
        let mut parallel = TextIndex::default();
        parallel.extend(&documents);
        let mut serial = TextIndex::default();
        for &(document, text) in &documents {
            serial.add(document, text);
        }
        let apricot: Vec<(u64, u16)> = (0..3 * BUILD_PART)
            .filter(|&i| i % 1000 == 0 && part_of(i) != 1)
            .map(|i| (i as u64 * 2 + 1, if part_of(i) == 0 { 1 } else { 2 }))
            .collect();
        let built = parallel.snapshot_for_test();
        assert_eq!(
            built.postings[usize::from(b'a')].get("apricot"),
            Some(&apricot)
        );
        assert_eq!(built, serial.snapshot_for_test());
    }
}
