//! The parser: one pass of recursive descent over the text, building the algebra as it
//! goes (SPARQL 1.1 §18.2 and the SPARQL 1.2 additions).
//!
//! It is scannerless: each rule looks at the next bytes itself, so a `<` can be an IRI
//! where a term may stand and an operator where an operator may, and a keyword is a
//! keyword only where one may stand (`select:x` is a prefixed name). Each rule dispatches
//! on the next byte or word; nothing is tried and undone.
//!
//! Names the translation needs (aggregate results, `GROUP BY` expressions, `DESCRIBE`
//! IRIs, anonymous blank nodes) are numbered: `__agg0`, `__b1`, … If the query itself uses
//! a name with that prefix, the prefix is one `_` longer than the longest run of `_` its
//! names start with, so the same text always gives the same algebra.

#[cfg(test)]
mod aggregate_tests;
mod expr;
mod lexical;
#[cfg(test)]
mod name_tests;
mod pattern;
mod query;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use nrese_rdf::charge::{Charge, Refused};
use nrese_rdf::{BlankNode, Iri, IriParseError, NamedNode, Variable};

use crate::algebra::{AggregateExpression, GraphPattern, PropertyPathExpression};
use crate::query::{GraphUpdateOperation, Query, Update};

/// Nesting allowed by default: of groups, brackets, paths, collections, triple terms and
/// annotation blocks as the text is read, and of the algebra it builds ([`GraphPattern::depth`]). The passes
/// over the algebra recurse as deep as it nests, and at this depth every one fits on a
/// thread of 2 MiB with room to spare (ADR-0012). Deeper input is an error, not a stack
/// overflow.
pub const DEFAULT_MAX_NESTING: usize = 128;

/// Parses SPARQL queries and updates. The options are those of the text's surroundings:
/// a base IRI, prefixes, functions the engine treats as aggregates, and which extensions
/// of SPARQL 1.1 are accepted.
#[derive(Clone, Debug)]
pub struct SparqlParser {
    base_iri: Option<Iri<String>>,
    prefixes: HashMap<String, Namespace>,
    custom_aggregates: HashSet<NamedNode>,
    sparql_12: bool,
    lateral: bool,
    adjust: bool,
    max_nesting: usize,
    /// A variable that stands for a property path in the predicate position
    /// ([`Self::with_path_variable`]).
    path_variable: Option<(Variable, PropertyPathExpression)>,
    /// What a parse is charged to ([`Self::charged`]).
    charge: Option<Arc<dyn Charge>>,
}

impl Default for SparqlParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SparqlParser {
    /// SPARQL 1.1 with SPARQL 1.2, `LATERAL` (SEP-0006) and `ADJUST` (SEP-0002).
    pub fn new() -> Self {
        Self {
            base_iri: None,
            prefixes: HashMap::new(),
            custom_aggregates: HashSet::new(),
            sparql_12: true,
            lateral: true,
            adjust: true,
            max_nesting: DEFAULT_MAX_NESTING,
            path_variable: None,
            charge: None,
        }
    }

    /// [`Self::new`], with what a parse holds beyond its text charged to `charge` before it
    /// is held: its expanded and resolved IRIs, its copies of terms and patterns, and its
    /// generated names. A refusal ends the parse ([`SparqlSyntaxError::memory_refusal`]). A
    /// request's text is parsed charged; [`Self::new`] is for text its caller bounds.
    pub fn charged(charge: Arc<dyn Charge>) -> Self {
        Self {
            charge: Some(charge),
            ..Self::new()
        }
    }

    /// The IRI relative IRIs resolve against, unless the text declares its own `BASE`.
    pub fn with_base_iri(mut self, base_iri: impl Into<String>) -> Result<Self, IriParseError> {
        self.base_iri = Some(query::absolute(Iri::parse(base_iri.into())?));
        Ok(self)
    }

    /// A prefix the text may use without declaring it.
    pub fn with_prefix(
        mut self,
        prefix: impl Into<String>,
        iri: impl Into<String>,
    ) -> Result<Self, IriParseError> {
        let iri = Iri::parse(iri.into())?;
        self.prefixes.insert(prefix.into(), Namespace::new(iri));
        Ok(self)
    }

    /// A function called by its IRI that is an aggregate (`<f>(DISTINCT ?x)`), not a
    /// function of one row.
    pub fn with_custom_aggregate_function(mut self, name: impl Into<NamedNode>) -> Self {
        self.custom_aggregates.insert(name.into());
        self
    }

    /// Whether SPARQL 1.2 syntax is accepted (default: yes).
    pub fn with_sparql_12(mut self, enabled: bool) -> Self {
        self.sparql_12 = enabled;
        self
    }

    /// Whether `LATERAL` (SEP-0006) is accepted (default: yes).
    pub fn with_lateral(mut self, enabled: bool) -> Self {
        self.lateral = enabled;
        self
    }

    /// Whether `ADJUST` (SEP-0002) is accepted (default: yes).
    pub fn with_adjust(mut self, enabled: bool) -> Self {
        self.adjust = enabled;
        self
    }

    /// How deep groups, brackets, paths, collections, triple terms and annotation blocks,
    /// and the algebra they build, may nest ([`DEFAULT_MAX_NESTING`]).
    pub fn with_max_nesting(mut self, depth: usize) -> Self {
        self.max_nesting = depth;
        self
    }

    /// Reads `variable` as the predicate of a triple pattern as `path`: the pattern is
    /// translated as if the text had the path there (one step a triple, `/` through fresh
    /// blank nodes), and only there, not in a literal, a comment or a longer name. This is
    /// SHACL-SPARQL's `$PATH` (SHACL §5.3); any other use of the variable stays a variable.
    pub fn with_path_variable(mut self, variable: Variable, path: PropertyPathExpression) -> Self {
        self.path_variable = Some((variable, path));
        self
    }

    pub fn parse_query(&self, text: &str) -> Result<Query, SparqlSyntaxError> {
        let query = self.parse_with_names(text, |p| p.query())?;
        let (Query::Select { pattern, .. }
        | Query::Construct { pattern, .. }
        | Query::Describe { pattern, .. }
        | Query::Ask { pattern, .. }) = &query;
        self.within_nesting([pattern])?;
        Ok(query)
    }

    pub fn parse_update(&self, text: &str) -> Result<Update, SparqlSyntaxError> {
        let update = self.parse_with_names(text, |p| p.update())?;
        self.within_nesting(
            update
                .operations
                .iter()
                .filter_map(|operation| match operation {
                    GraphUpdateOperation::DeleteInsert { pattern, .. } => Some(pattern.as_ref()),
                    _ => None,
                }),
        )?;
        Ok(update)
    }

    /// The algebra the text built nests no deeper than the limit (ADR-0012): the passes
    /// over it (planning, rewriting, evaluating, printing) recurse that deep. Braces count
    /// as the text is read; this counts what a group builds of them too (each `OPTIONAL`,
    /// `MINUS` or `BIND` wraps what is before it).
    fn within_nesting<'p>(
        &self,
        patterns: impl IntoIterator<Item = &'p GraphPattern>,
    ) -> Result<(), SparqlSyntaxError> {
        for pattern in patterns {
            let depth = pattern.depth();
            if depth > self.max_nesting {
                return Err(SparqlSyntaxError::new(
                    format!(
                        "nested deeper than {} levels: its operators nest {depth} deep",
                        self.max_nesting
                    ),
                    None,
                ));
            }
        }
        Ok(())
    }

    /// Parses with the shortest run of `_`, at least two, that starts none of the text's
    /// variables and blank node labels, as the prefix for generated names. The text is read
    /// with `__`; if a name starts with it, again with a prefix no name can start with, to
    /// find the longest run of `_` the names start with; and last with one `_` more than
    /// that run. At most three readings.
    fn parse_with_names<T>(
        &self,
        text: &str,
        rule: impl Fn(&mut Parser<'_>) -> Result<T, SparqlSyntaxError>,
    ) -> Result<T, SparqlSyntaxError> {
        // A reading with `prefix`: its result, or if it is to be read again (`again`, given
        // whether a name starts with `prefix`), the longest run of `_` its names start with.
        let read = |prefix: &str, again: fn(bool) -> bool| {
            let mut parser = Parser::new(text, self, prefix);
            let result = rule(&mut parser);
            // A memory refusal ends the parse, whatever the names.
            let refused = matches!(&result, Err(error) if error.refused.is_some());
            if refused || !again(parser.names_collide) {
                return Ok(result);
            }
            // Each reading is charged on its own: one read again gives back what it took,
            // once what it made is dropped.
            let (charged, run) = (parser.charged.get(), parser.longest_run);
            drop((result, parser));
            if let Some(charge) = &self.charge {
                charge.release(charged);
            }
            Err(run)
        };
        // No variable or blank node label can hold U+0000 (SPARQL 1.1 §19.8), so the
        // second reading's generated names equal none of the text's: it stops at no error
        // such an equality would cause, and so notes every name the last reading notes.
        read("__", |collide| collide)
            .or_else(|_| read("\0", |_| true))
            .or_else(|run| read(&"_".repeat(run.max(1) + 1), |_| false))
            .expect("the last reading is kept")
    }
}

/// A declared prefix's IRI, and whether a local name of plain characters (letters,
/// digits, `_`, `-`, `.`) appended to it is sure to give a valid IRI: it is when the IRI
/// already has a path, query or fragment (after an authority without a path the
/// characters would land in the host or port), so such prefixed names skip the IRI check.
#[derive(Clone, Debug)]
pub(crate) struct Namespace {
    pub(crate) iri: String,
    pub(crate) extendable: bool,
}

impl Namespace {
    pub(crate) fn new(iri: Iri<String>) -> Self {
        let extendable =
            !iri.path().is_empty() || iri.query().is_some() || iri.fragment().is_some();
        Self {
            iri: iri.into_inner(),
            extendable,
        }
    }
}

/// A position in the text: line and column (from 0, in characters) and byte offset.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TextPosition {
    pub line: u64,
    pub column: u64,
    pub offset: u64,
}

/// Why a text is not SPARQL, and where.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct SparqlSyntaxError {
    message: String,
    location: Option<TextPosition>,
    refused: Option<Refused>,
}

impl SparqlSyntaxError {
    pub(crate) fn new(message: impl Into<String>, location: Option<TextPosition>) -> Self {
        Self {
            message: message.into(),
            location,
            refused: None,
        }
    }

    /// The error of a parse whose charge refused (`refused`): what it was charged to has no
    /// room for it.
    pub fn refused(refused: Refused) -> Self {
        Self {
            message: format!("the request's memory has no room to parse it: {refused}"),
            location: None,
            refused: Some(refused),
        }
    }

    /// The parse's charge refused ([`SparqlParser::charged`]): not a syntax error.
    pub fn memory_refusal(&self) -> Option<&Refused> {
        self.refused.as_ref()
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Where the text stops being SPARQL; `None` for an error of the options.
    pub fn location(&self) -> Option<TextPosition> {
        self.location
    }
}

impl fmt::Display for SparqlSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.location {
            Some(at) => write!(
                f,
                "line {}, column {}: {}",
                at.line + 1,
                at.column + 1,
                self.message
            ),
            None => f.write_str(&self.message),
        }
    }
}

impl From<IriParseError> for SparqlSyntaxError {
    fn from(error: IriParseError) -> Self {
        Self::new(format!("an invalid base IRI: {error}"), None)
    }
}

pub(crate) type ParseResult<T> = Result<T, SparqlSyntaxError>;

/// The aggregates a query's list holds that are found by a scan: an aggregate equal to one of
/// a list this short is found by comparing it with each, as cheap as hashing it. A list that
/// outgrows them is indexed by hash once, so the work stays linear in the aggregates.
const SCANNED: usize = 8;

/// The aggregates of a `SELECT`, each with its variable: an equal aggregate shares the
/// variable. Each is held once, in the list. Up to [`SCANNED`], an aggregate is found by a
/// scan of the list; past them, it is first compared with the one last found, then found by
/// its hash ([`Parser::hash`]) and compared with those of that hash.
#[derive(Default)]
struct Aggregates {
    list: Vec<(Variable, AggregateExpression)>,
    /// The places in `list` of each hash's aggregates, in the list's order: empty while the
    /// list holds [`SCANNED`] or fewer, built as it outgrows them.
    by_hash: HashMap<u64, smallvec::SmallVec<[usize; 1]>, std::hash::BuildHasherDefault<Hashed>>,
    /// The place in `list` of the aggregate an indexed list last found by its hash or took.
    last: std::cell::Cell<Option<usize>>,
}

/// The bytes of an entry of [`Aggregates::by_hash`].
const INDEX_ENTRY: usize = size_of::<(u64, smallvec::SmallVec<[usize; 1]>)>();

impl Aggregates {
    /// Whether an aggregate is found by its hash: the list has outgrown [`SCANNED`].
    fn indexed(&self) -> bool {
        self.list.len() > SCANNED
    }

    /// The aggregate last found by its hash or added, if `aggregate` is equal to it: a repeat
    /// costs one comparison, as the line's scan of a list whose first aggregate it repeats.
    fn again(&self, aggregate: &AggregateExpression) -> Option<&Variable> {
        let (variable, last) = &self.list[self.last.get()?];
        (last == aggregate).then_some(variable)
    }

    /// The first aggregate in the list equal to `aggregate`: by its hash, `hash`, in an indexed
    /// list, where it is then the one last found; by a scan in another.
    fn find(&self, hash: Option<u64>, aggregate: &AggregateExpression) -> Option<&Variable> {
        let i = match hash {
            Some(hash) => {
                let i = self
                    .by_hash
                    .get(&hash)?
                    .iter()
                    .copied()
                    .find(|&i| self.list[i].1 == *aggregate)?;
                self.last.set(Some(i));
                i
            }
            None => self.list.iter().position(|(_, a)| a == aggregate)?,
        };
        Some(&self.list[i].0)
    }

    /// The room the index is to reserve before it takes one more hash ([`Parser::room`]).
    fn room(&self, parser: &Parser<'_>) -> ParseResult<usize> {
        parser.room(self.by_hash.len(), self.by_hash.capacity(), INDEX_ENTRY)
    }

    /// The room the index reserves as it is built: the entries it is built with, the list's
    /// [`SCANNED`] and the one past them, charged first ([`Parser::table`]).
    fn first_room(parser: &Parser<'_>) -> ParseResult<usize> {
        parser.table(SCANNED + 1, INDEX_ENTRY)?;
        Ok(SCANNED + 1)
    }

    /// `aggregate`, whose hash is `hash`, added with its variable to an indexed list, the index
    /// first given room for `more` hashes; it is then the one compared first.
    fn add(&mut self, hash: u64, variable: Variable, aggregate: AggregateExpression, more: usize) {
        self.by_hash.reserve(more);
        self.by_hash.entry(hash).or_default().push(self.list.len());
        self.last.set(Some(self.list.len()));
        self.list.push((variable, aggregate));
    }

    /// `aggregate` added with its variable to a list of [`SCANNED`], which it outgrows: the
    /// index is built, given room for `more` hashes, of `hashes`, the hash of each aggregate
    /// in the list and then `aggregate`'s; `aggregate` is then the one compared first.
    fn add_indexing(
        &mut self,
        hashes: &[u64],
        variable: Variable,
        aggregate: AggregateExpression,
        more: usize,
    ) {
        self.last.set(Some(self.list.len()));
        self.list.push((variable, aggregate));
        self.by_hash.reserve(more);
        for (i, &hash) in hashes.iter().enumerate() {
            self.by_hash.entry(hash).or_default().push(i);
        }
    }
}

/// The hashes of a set of variables ([`Parser::hash`]), for a check of whether a variable is
/// among them: one whose hash is absent is not; one whose hash is present is looked for where
/// the variables are. The first few are held in place, without an allocation or a charge; the
/// table that takes the rest is charged before it grows.
#[derive(Default)]
pub(super) struct VariableHashes {
    few: smallvec::SmallVec<[u64; 8]>,
    hashes: HashSet<u64, std::hash::BuildHasherDefault<Hashed>>,
}

/// The hasher of a table of hashes made with the parse's key: a key is its own hash.
#[derive(Default)]
struct Hashed(u64);

impl std::hash::Hasher for Hashed {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

impl VariableHashes {
    fn holds(&self, hash: u64) -> bool {
        self.few.contains(&hash) || self.hashes.contains(&hash)
    }

    pub(super) fn has(&self, parser: &Parser<'_>, variable: &Variable) -> bool {
        self.holds(parser.hash(variable))
    }

    /// `variable`'s hash added; false if it was there already. Growing the table is charged
    /// before it grows.
    pub(super) fn add(&mut self, parser: &Parser<'_>, variable: &Variable) -> ParseResult<bool> {
        let hash = parser.hash(variable);
        // Before `insert`, which makes room for one more even for a hash it holds.
        if self.holds(hash) {
            return Ok(false);
        }
        if self.few.len() < self.few.inline_size() {
            self.few.push(hash);
            return Ok(true);
        }
        let more = parser.room(self.hashes.len(), self.hashes.capacity(), size_of::<u64>())?;
        self.hashes.reserve(more);
        self.hashes.insert(hash);
        Ok(true)
    }

    /// The variables in scope in `p` added; a refused charge ends it.
    pub(super) fn gather(&mut self, parser: &Parser<'_>, p: &GraphPattern) -> ParseResult<()> {
        let mut added = Ok(());
        p.on_in_scope_variable(|v| {
            if added.is_ok() {
                added = self.add(parser, v).map(drop);
            }
        });
        added
    }
}

/// The state of one parse.
pub(crate) struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    options: &'a SparqlParser,
    base: Option<Iri<String>>,
    prefixes: HashMap<String, Namespace>,
    /// Blank node labels of groups already closed: a label belongs to one group.
    used_blank_nodes: HashSet<String>,
    /// Blank node labels of the group being read.
    current_blank_nodes: HashSet<String>,
    /// The aggregates of the queries being read that have one, innermost last, each with its
    /// query's place in [`Self::open_queries`]: a query's entry is made at its first aggregate,
    /// so a query without one adds nothing here.
    aggregates: Vec<(usize, Box<Aggregates>)>,
    /// How many queries (the query, and the subqueries around the text being read) are open.
    open_queries: usize,
    /// Whether an aggregate may stand here (select expressions, `HAVING`, `ORDER BY`).
    aggregates_allowed: bool,
    name_prefix: &'a str,
    next_name: usize,
    /// The text uses a name that starts like a generated one.
    names_collide: bool,
    /// The longest run of `_` a name the text uses starts with.
    longest_run: usize,
    depth: usize,
    /// What this attempt took of the parse's charge ([`Self::charge`]).
    charged: std::cell::Cell<usize>,
    /// The key of the attempt's hashes ([`Self::hash`]), made at the first.
    hasher: std::cell::OnceCell<std::hash::RandomState>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, options: &'a SparqlParser, name_prefix: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
            options,
            base: options.base_iri.clone(),
            prefixes: options.prefixes.clone(),
            used_blank_nodes: HashSet::new(),
            current_blank_nodes: HashSet::new(),
            aggregates: Vec::new(),
            open_queries: 0,
            aggregates_allowed: false,
            name_prefix,
            next_name: 0,
            names_collide: false,
            longest_run: 0,
            depth: 0,
            charged: std::cell::Cell::new(0),
            hasher: std::cell::OnceCell::new(),
        }
    }

    /// `value`'s hash, keyed for this attempt: the hash of a variable or an aggregate in a
    /// table of hashes ([`VariableHashes`], [`Aggregates`]).
    fn hash(&self, value: &impl std::hash::Hash) -> u64 {
        use std::hash::BuildHasher as _;
        self.hasher
            .get_or_init(std::hash::RandomState::new)
            .hash_one(value)
    }

    // --- Errors ---------------------------------------------------------------------

    fn position(&self, offset: usize) -> TextPosition {
        let offset = offset.min(self.bytes.len());
        let before = &self.text[..floor_char_boundary(self.text, offset)];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        TextPosition {
            line: before.bytes().filter(|&b| b == b'\n').count() as u64,
            column: before[line_start..].chars().count() as u64,
            offset: offset as u64,
        }
    }

    /// An error at `offset`.
    fn error_at(&self, offset: usize, message: impl Into<String>) -> SparqlSyntaxError {
        SparqlSyntaxError::new(message, Some(self.position(offset)))
    }

    /// Charges a copy of `bytes` the parse is about to hold, twice over for its growth
    /// ([`SparqlParser::charged`]); a refusal ends the parse.
    pub(crate) fn charge(&self, bytes: usize) -> ParseResult<()> {
        let Some(charge) = &self.options.charge else {
            return Ok(());
        };
        let bytes = bytes.saturating_mul(2);
        charge.take(bytes).map_err(|refused| SparqlSyntaxError {
            location: Some(self.position(self.pos)),
            ..SparqlSyntaxError::refused(refused)
        })?;
        self.charged.set(self.charged.get() + bytes);
        Ok(())
    }

    /// The room a hash table of `len` entries of `entry` bytes, sized for `capacity`, is to
    /// reserve before it takes one more: none while it has room; when full, twice its capacity,
    /// charged first for the new buckets and the old ones it holds while it moves, together at
    /// most 24/7 per entry it grows to (a power of two of them), each an entry and a control
    /// byte.
    fn room(&self, len: usize, capacity: usize, entry: usize) -> ParseResult<usize> {
        if len < capacity {
            return Ok(0);
        }
        let grown = (2 * capacity).max(4);
        self.table(grown, entry)?;
        Ok(grown - len)
    }

    /// Charges a hash table's room for `entries` of `entry` bytes before it is reserved, as
    /// [`Self::room`] charges a table it grows to that many.
    fn table(&self, entries: usize, entry: usize) -> ParseResult<()> {
        self.charge(entries * 3 * (entry + 1))
    }

    /// An error at the next token.
    fn error(&mut self, message: impl Into<String>) -> SparqlSyntaxError {
        self.ws();
        self.error_at(self.pos, message)
    }

    /// "expected X, found …" at the next token.
    fn expected(&mut self, what: &str) -> SparqlSyntaxError {
        self.ws();
        let found = self.describe_next();
        self.error_at(self.pos, format!("expected {what}, found {found}"))
    }

    fn describe_next(&self) -> String {
        let rest = &self.text[self.pos..];
        if rest.is_empty() {
            return "the end of the text".into();
        }
        let token: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace())
            .take(20)
            .collect();
        format!("'{token}'")
    }

    // --- Nesting --------------------------------------------------------------------

    fn enter(&mut self) -> ParseResult<()> {
        self.depth += 1;
        if self.depth > self.options.max_nesting {
            return Err(self.error(format!(
                "nested deeper than {} levels",
                self.options.max_nesting
            )));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    // --- The cursor -----------------------------------------------------------------

    /// Skips white space and comments.
    fn ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                b'#' => {
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if b == b'\n' || b == b'\r' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    /// The next byte after white space.
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.bytes.get(self.pos).copied()
    }

    /// The offset of the next token.
    fn peek_offset(&mut self) -> usize {
        self.ws();
        self.pos
    }

    fn byte_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(offset).copied()
    }

    fn at_end(&mut self) -> bool {
        self.peek().is_none()
    }

    /// Whether the next bytes are `s` (after white space).
    fn looking_at(&mut self, s: &str) -> bool {
        self.ws();
        self.bytes[self.pos..].starts_with(s.as_bytes())
    }

    /// Consumes `s` if it comes next.
    fn eat(&mut self, s: &str) -> bool {
        if self.looking_at(s) {
            self.pos += s.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, s: &str) -> ParseResult<()> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(self.expected(&format!("'{s}'")))
        }
    }

    /// Whether the keyword `kw` (any case) comes next, as a whole word.
    fn looking_at_keyword(&mut self, kw: &str) -> bool {
        self.ws();
        let end = self.pos + kw.len();
        self.bytes
            .get(self.pos..end)
            .is_some_and(|word| word.eq_ignore_ascii_case(kw.as_bytes()))
            && !self.byte_at(end).is_some_and(is_word_byte)
    }

    /// Consumes the keyword `kw` (any case) if it comes next.
    fn keyword(&mut self, kw: &str) -> bool {
        if self.looking_at_keyword(kw) {
            self.pos += kw.len();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> ParseResult<()> {
        if self.keyword(kw) {
            Ok(())
        } else {
            Err(self.expected(kw))
        }
    }

    /// The word (letters, digits, `_`) at the cursor, without consuming it.
    fn peek_word(&mut self) -> &'a str {
        self.ws();
        let start = self.pos;
        let mut end = start;
        while self
            .byte_at(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            end += 1;
        }
        &self.text[start..end]
    }

    /// Whether a prefixed name starts at the cursor: name characters, then `:`.
    fn at_prefixed_name(&mut self) -> bool {
        self.ws();
        let mut i = self.pos;
        while let Some(b) = self.byte_at(i) {
            if b == b':' {
                return true;
            }
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.') || b >= 0x80 {
                i += 1;
            } else {
                return false;
            }
        }
        false
    }

    // --- Generated names ------------------------------------------------------------

    /// A generated name, charged before it is made: its prefix is as long as the text's
    /// names make it, not as the text. The charge is for four copies (`charge` doubles), one
    /// more than the parser holds of one at a time (a `DESCRIBE` variable: projected, its
    /// expression, and the set of visible variables that checks the projection); an
    /// aggregate's variable charges each further copy as it is made.
    fn generated_name(&mut self, kind: &str) -> ParseResult<String> {
        use std::fmt::Write as _;
        let digits = self
            .next_name
            .checked_ilog10()
            .map_or(1, |d| d as usize + 1);
        let len = self.name_prefix.len() + kind.len() + digits;
        self.charge(2 * len)?;
        let mut name = String::with_capacity(len);
        name.push_str(self.name_prefix);
        name.push_str(kind);
        write!(name, "{}", self.next_name).expect("a String takes any text");
        self.next_name += 1;
        Ok(name)
    }

    pub(crate) fn fresh_variable(&mut self, kind: &str) -> ParseResult<Variable> {
        Ok(Variable::new_unchecked(self.generated_name(kind)?))
    }

    pub(crate) fn fresh_blank_node(&mut self) -> ParseResult<BlankNode> {
        Ok(BlankNode::new_unchecked(self.generated_name("b")?))
    }

    /// Notes a name the text uses, so generated ones keep clear of it. Every prefix starts
    /// with `_` or is one no name can start with (`\0`), so a name that doesn't start with
    /// `_` is passed by its first byte.
    fn note_name(&mut self, name: &str) {
        if name.starts_with('_') {
            self.note_underscored(name);
        }
    }

    #[inline(never)]
    fn note_underscored(&mut self, name: &str) {
        if name.starts_with(self.name_prefix) {
            self.names_collide = true;
        }
        let run = name.bytes().take_while(|&b| b == b'_').count();
        self.longest_run = self.longest_run.max(run);
    }
}

/// Bytes that continue a keyword (so `SELECTx` and `select:x` are no keywords).
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b':' || b >= 0x80
}

fn floor_char_boundary(text: &str, mut offset: usize) -> usize {
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}
