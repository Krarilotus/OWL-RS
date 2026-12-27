//! Bulk loading of RDF files (E5): initial loads and full restores that bypass the mutation
//! pipeline.
//!
//! - **Parsing.** N-Triples and N-Quads files are split into chunks and parsed on all cores.
//!   Other formats are parsed on one thread while interning runs in parallel. Turtle is not
//!   split, because splitting it is only best effort (prefixes declared mid-file and
//!   multi-line literals can break chunking).
//! - **Blank nodes** are fresh per load, like every other write path: each label gets a
//!   prefix unique to this load, applied identically in every chunk, so labels stay
//!   consistent within the load.
//! - **Gates.** A bulk load is an operator action on an offline or otherwise idle store. It
//!   doesn't run the validation gates; SHACL and reasoning validate the result when they
//!   next run in full (M2, M3).
//! - **Bad statements** ([`InvalidStatements`]). By default a statement with a syntax error
//!   goes into the repository's quarantine ([`crate::quarantine`]) and the load goes on: a
//!   line of N-Triples or N-Quads, a statement of Turtle or TriG up to its `.`, the rest of
//!   an RDF/XML node element below `rdf:RDF`, a top-level node object of JSON-LD. An error
//!   after which the parser reads no further stops the load, nothing committed: malformed
//!   XML or JSON, any error in N3 or Binary RDF, a file that ends inside a statement (it may
//!   be cut off), and a read error. Strict, the first error stops the load.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use nrese_engine::{BulkLoad, BulkMode, Engine, ReadModel, memory};
use nrese_rdf::{BlankNode, GraphName, NamedOrBlankNode, Quad, Term};
use nrese_rdf_io::{RdfFormat, RdfParseError, RdfParser, RdfSyntaxError};
use rayon::prelude::*;

use crate::error::{StoreError, StoreResult};
use crate::graph_store::GraphTarget;
use crate::quarantine::{
    Collector, FileVersion, InvalidStatements, LoadFile, Quarantine, QuarantinedStatement,
};
use crate::rdf_io::{file_base_iri, file_format};
use crate::repairs::{Repaired, Repairs};
use crate::{Publication, RecordPublication, WriteEffect};

/// Quads per interning batch: large enough to amortise the dictionary lock, small enough
/// to keep all cores busy.
const BATCH: usize = 32 * 1024;
/// Bytes at which a batch is interned, as well as at [`BATCH`] statements; the batches waiting
/// to be interned hold no more.
const BATCH_BYTES: usize = 64 << 20;
/// How many bad statements, and bytes of what they are read under, may wait for their records
/// ([`Aside`]): enough that the parser seldom waits.
const WAITING: (usize, usize) = (64, 1 << 20);
/// How many a task is started for: one for each would cost the parser a thread's waking each.
const TOGETHER: usize = 16;
/// Batches a parsing thread adds between releases of the memory it freed ([`memory`]):
/// about 256 thousand quads. Each release takes well under a millisecond; at one per two
/// million quads per thread, freed memory reached 3 GB at the end of DBpedia's parse.
const BATCHES_PER_RELEASE: u64 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkLoadRequest {
    /// RDF files; the format is taken from each file's extension.
    pub files: Vec<PathBuf>,
    /// Replace the dataset instead of adding to it.
    pub replace: bool,
    /// Graph for triple formats (N-Triples, Turtle, RDF/XML); quad formats keep their own.
    pub graph: GraphTarget,
    /// What a statement with a syntax error does; `None`: the store's setting
    /// (`store.invalid_statements`, quarantine by default).
    pub invalid: Option<InvalidStatements>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkLoadReport {
    pub revision: u64,
    /// Whether the load published `revision`; `false`: it changed nothing, whether its
    /// statements were there already or none could be read (its quarantine may still be
    /// recorded), and `revision` is the one the store served before.
    pub published: bool,
    /// Quads parsed, including duplicates.
    pub parsed: u64,
    /// Asserted quads added and removed.
    pub inserted: u64,
    pub deleted: u64,
    /// Of the quads parsed, those that were the same as another one: of the files, or, adding
    /// to a store, one it held.
    pub merged: u64,
    /// Asserted quads the store holds after the load: the others parsed and, adding to a
    /// store, what it held.
    pub quad_count: u64,
    pub repaired: Repaired,
    /// Statements lost to syntax errors, all that an element or statement skipped for one held
    /// ([`crate::quarantine`]); `quarantined_at_least`: there may be more.
    pub quarantined: u64,
    pub quarantined_at_least: bool,
    /// The quarantine's records that hold them.
    pub quarantined_records: u64,
    /// The load's id in the quarantine, if it quarantined any.
    pub load: Option<String>,
    /// The first of them in the files' order (at most [`crate::quarantine::EXAMPLES`]).
    pub examples: Vec<QuarantinedStatement>,
    pub elapsed: Duration,
}

/// Where a syntax error goes: `None` to stop with it.
#[derive(Clone, Copy)]
struct Skipping<'c, 'q> {
    collector: &'c Collector<'q>,
    /// The file's place in the load.
    file: usize,
    /// The file as its parser opened it.
    version: Option<FileVersion>,
}

impl Skipping<'_, '_> {
    /// This for a parser that reads `version` and hasn't begun.
    fn reading(self, version: Option<FileVersion>) -> Self {
        Self { version, ..self }
    }

    /// Quarantines the statement of `error`, if it is one to skip ([`skipped`]).
    fn skip(&self, error: RdfParseError) -> StoreResult<()> {
        self.record(&skipped(error)?)
    }

    fn record(&self, error: &RdfSyntaxError) -> StoreResult<()> {
        self.collector.add(self.file, self.version, error)
    }
}

/// `Ok` for a syntax error the parser reads on after, the error otherwise: skipping one that ends
/// its document would load its first part as the whole. A triple term nested past the reader's
/// limit is the bound's refusal, not a statement to skip.
fn skipped(error: RdfParseError) -> StoreResult<RdfSyntaxError> {
    match error {
        error if error.ends_document() => Err(error.into()),
        RdfParseError::Syntax(syntax) if syntax.term_too_deep().is_some() => {
            Err(RdfParseError::Syntax(syntax).into())
        }
        RdfParseError::Syntax(syntax) => Ok(syntax),
        error => Err(error.into()),
    }
}

/// The bad statements of a file parsed on one thread, quarantined beside it, so that the parser
/// doesn't wait for their records: in their order, by one task of the pool at a time.
#[derive(Default)]
struct Aside(parking_lot::Mutex<Waiting>);

#[derive(Default)]
struct Waiting {
    errors: VecDeque<RdfSyntaxError>,
    /// The bytes of what they are read under.
    bytes: usize,
    /// A task is at them, or will be.
    taken: bool,
    /// Why one couldn't be recorded: the load ends with it.
    failed: Option<StoreError>,
}

impl Aside {
    /// Hands `error` to the task that records, a new one on `scope` once [`TOGETHER`] wait and there
    /// is none. Where as many wait as may ([`WAITING`]), the parser works for the pool until fewer do.
    fn add<'scope>(
        &'scope self,
        scope: &rayon::Scope<'scope>,
        skipping: Skipping<'scope, 'scope>,
        error: RdfSyntaxError,
    ) -> StoreResult<()> {
        let mut waiting = self.0.lock();
        if let Some(failed) = waiting.failed.take() {
            return Err(failed);
        }
        waiting.bytes += under(&error);
        waiting.errors.push_back(error);
        let enough = waiting.errors.len() >= TOGETHER || waiting.bytes >= WAITING.1;
        let start = enough && !std::mem::replace(&mut waiting.taken, true);
        drop(waiting);
        if start {
            scope.spawn(move |_| self.record(skipping));
        }
        while self.full() {
            // The task may stand in this thread's own queue.
            if rayon::yield_now() != Some(rayon::Yield::Executed) {
                std::thread::yield_now();
            }
        }
        Ok(())
    }

    fn full(&self) -> bool {
        let waiting = self.0.lock();
        waiting.errors.len() >= WAITING.0 || waiting.bytes >= WAITING.1
    }

    /// Records what waits, until nothing does.
    fn record(&self, skipping: Skipping<'_, '_>) {
        loop {
            let mut waiting = self.0.lock();
            let Some(error) = waiting.errors.pop_front() else {
                waiting.taken = false;
                return;
            };
            waiting.bytes -= under(&error);
            drop(waiting);
            if let Err(failed) = skipping.record(&error) {
                *self.0.lock() = Waiting {
                    failed: Some(failed),
                    ..Waiting::default()
                };
                return;
            }
        }
    }

    /// The end of the file, `parsed`, its tasks done: records what still waits. A record that failed
    /// was of a statement before the end.
    fn end<T>(&self, skipping: Option<Skipping<'_, '_>>, parsed: StoreResult<T>) -> StoreResult<T> {
        if let Some(skipping) = skipping {
            self.record(skipping);
        }
        self.0.lock().failed.take().map_or(parsed, Err)
    }
}

/// The bytes of what the statement of `error` is read under.
fn under(error: &RdfSyntaxError) -> usize {
    error.statement().map_or(0, |s| s.context.len())
}

/// How far a bulk load is, and a way to stop it: shared with whoever watches it (an import
/// job). The loader checks cancellation before each file and before handing the load
/// to the engine to publish. The same cancellation can stop the SHACL count refresh.
#[derive(Debug, Default)]
pub struct LoadProgress {
    files_done: AtomicU64,
    files: AtomicU64,
    parsed: AtomicU64,
    repaired: AtomicU64,
    cancelled: nrese_sparql::CancellationToken,
    latest: parking_lot::Mutex<Option<Arc<LoadCompletion>>>,
}

#[derive(Debug)]
struct LoadCompletion {
    publication: Publication,
    unchanged: parking_lot::Mutex<Option<u64>>,
}

pub(crate) struct LoadRun<'a> {
    progress: &'a LoadProgress,
    completion: Arc<LoadCompletion>,
    publication: RecordPublication,
}

impl LoadRun<'_> {
    /// The load's result, read against its record once, at its end.
    pub(crate) fn told<T>(&self, result: StoreResult<T>) -> StoreResult<T> {
        self.publication.told(result)
    }
}

impl LoadProgress {
    pub(crate) fn begin(&self) -> LoadRun<'_> {
        let (answer, publication) = Publication::record();
        let completion = Arc::new(LoadCompletion {
            publication: answer,
            unchanged: parking_lot::Mutex::new(None),
        });
        *self.latest.lock() = Some(completion.clone());
        self.repaired.store(0, Ordering::Relaxed);
        LoadRun {
            progress: self,
            completion,
            publication,
        }
    }

    /// The result of the load's installation step, once the engine answered it.
    pub fn completed_revision(&self) -> Option<u64> {
        let latest = self.latest.lock();
        let completion = latest.as_ref()?;
        completion
            .publication
            .effect()
            .revision()
            .or(*completion.unchanged.lock())
    }

    /// The latest call's effect. A load's own outcome uses its individual record.
    pub fn load_effect(&self) -> WriteEffect {
        self.latest
            .lock()
            .as_ref()
            .map_or(WriteEffect::NothingPublished, |run| {
                run.publication.effect()
            })
    }

    /// The latest load's repaired statements ([`BulkLoadReport::repaired`]), once the engine
    /// answered it: what fails after that still tells them.
    pub fn repaired(&self) -> u64 {
        self.repaired.load(Ordering::Relaxed)
    }

    /// [`Self::repaired`] as a sentence after a space; nothing if there are none.
    pub fn repaired_note(&self) -> String {
        let count = self.repaired();
        let told =
            format!(" Language strings without a language tag read as plain strings: {count}.");
        if count > 0 { told } else { String::new() }
    }

    /// Files loaded, of how many.
    pub fn files(&self) -> (u64, u64) {
        (
            self.files_done.load(Ordering::Relaxed),
            self.files.load(Ordering::Relaxed),
        )
    }

    /// Statements parsed so far (whole files).
    pub fn parsed(&self) -> u64 {
        self.parsed.load(Ordering::Relaxed)
    }

    /// Asks the load or the SHACL count refresh to stop.
    pub fn cancel(&self) {
        self.cancelled.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.is_cancelled()
    }

    pub(crate) fn stop(&self) -> nrese_exec::stop::StopSource {
        nrese_exec::stop::StopSource::new(Some(self.cancelled.flag()), None)
    }
}

pub(crate) fn bulk_load(
    engine: &Engine,
    request: &BulkLoadRequest,
    run: &LoadRun<'_>,
    invalid: InvalidStatements,
    quarantine: &Quarantine,
    receipt: crate::Receipt,
    // Clears the reasoning certificate under the load's writer slot as it publishes (a load
    // doesn't maintain the inferences), returning the record the new version carries: the
    // rules' hold, where there is one.
    invalidate: &dyn Fn(
        nrese_engine::WriterHeld<'_>,
        crate::Receipt,
    ) -> StoreResult<Option<nrese_engine::Certificate>>,
) -> StoreResult<BulkLoadReport> {
    let progress = run.progress;
    let started = Instant::now();
    let sources = request
        .files
        .iter()
        .map(|path| Source::for_file(path))
        .collect::<StoreResult<Vec<_>>>()?;
    let graph = request.graph.graph_name()?;
    let mode = match request.replace {
        true => BulkMode::Replace,
        false => BulkMode::Append,
    };
    let mut load = engine.try_bulk_load(mode)?;
    load.note_publication(run.publication.note(receipt));
    #[cfg(test)]
    crate::service::hooks::run(&crate::service::hooks::BEFORE_LOAD_READS);
    let blank_nodes = BlankNodeScope::new(engine.snapshot().revision());
    let collector = match invalid {
        InvalidStatements::Strict => None,
        InvalidStatements::Quarantine => Some(
            quarantine.begin(
                sources
                    .iter()
                    .map(|source| LoadFile {
                        path: source.path.to_path_buf(),
                        format: source.format,
                        base: file_base_iri(source.path).ok(),
                    })
                    .collect(),
                &graph,
                blank_nodes.prefix.clone(),
            ),
        ),
    };
    let (mut parsed, mut quad_count) = (0, 0);
    let repairs = Repairs::default();
    // Chunks are numbered in input order over all files, from 1 (the engine's own `add`
    // numbers chunk 0): new terms take their ids in the order they first occur.
    let mut next_chunk = 1;
    progress
        .files
        .store(sources.len() as u64, Ordering::Relaxed);
    for (file, source) in sources.iter().enumerate() {
        // Dropping the load unfinished aborts it: nothing is committed (nor quarantined).
        if progress.is_cancelled() {
            return Err(StoreError::LoadCancelled);
        }
        let skipping = collector.as_ref().map(|collector| Skipping {
            collector,
            file,
            version: None,
        });
        let set = |parser| {
            let name = source.path.display().to_string();
            let parser = repairs.of(parser, request.replace, &name);
            match skipping {
                Some(_) => parser.recovering(),
                None => parser,
            }
        };
        let quads =
            source.load_into(&load, &mut next_chunk, &graph, &blank_nodes, set, skipping)?;
        parsed += quads;
        progress.parsed.fetch_add(quads, Ordering::Relaxed);
        progress.files_done.fetch_add(1, Ordering::Relaxed);
    }
    if progress.is_cancelled() {
        return Err(StoreError::LoadCancelled);
    }
    // Remove the marker durably before writing the checkpoint. Readers still see the old
    // version's record until the new data and any carried hold publish together.
    let prepared = load.prepare_with(|writer| {
        let withheld = invalidate(writer, receipt).map_err(|error| match error {
            StoreError::Io(error) => nrese_engine::EngineError::Io(error),
            error => nrese_engine::EngineError::Io(std::io::Error::other(error.to_string())),
        })?;
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_INVALIDATION);
        Ok(withheld)
    });
    let summary = prepared
        .and_then(|load| {
            let certificate = load.snapshot().certificate().cloned();
            quad_count = load.snapshot().len_in(ReadModel::Asserted);
            load.adopt(certificate)
        })
        .map(|finished| finished.summary());
    let published = run.publication.installed();
    if !published && let Ok(summary) = &summary {
        *run.completion.unchanged.lock() = Some(summary.revision);
    }
    let repaired = (published || summary.is_ok()).then(|| repairs.finish());
    let repaired = repaired.unwrap_or_default();
    progress.repaired.store(repaired.count, Ordering::Relaxed);
    memory::release_all();
    let summary = summary?;
    // A no-op load can still have a quarantine to record.
    let quarantined = collector
        .map(|collector| collector.commit(published))
        .transpose()
        .map_err(StoreError::LoadQuarantineNotRecorded)?
        .unwrap_or_default();
    if quarantined.count > 0 {
        tracing::warn!(
            records = quarantined.count,
            statements = quarantined.lost.0,
            at_least = quarantined.lost.1,
            load = quarantined.load.as_deref().unwrap_or_default(),
            "the load quarantined statements it couldn't read"
        );
    }
    Ok(BulkLoadReport {
        revision: summary.revision,
        published,
        parsed,
        inserted: summary.inserted,
        deleted: summary.deleted,
        merged: match request.replace {
            true => parsed - quad_count,
            false => parsed - summary.inserted,
        },
        quad_count,
        repaired,
        quarantined: quarantined.lost.0,
        quarantined_at_least: quarantined.lost.1,
        quarantined_records: quarantined.count,
        load: quarantined.load,
        examples: quarantined.examples,
        elapsed: started.elapsed(),
    })
}

impl BulkLoadReport {
    /// What the load lost, in words.
    pub fn lost(&self) -> String {
        let at_least = if self.quarantined_at_least {
            "at least "
        } else {
            ""
        };
        format!(
            "{at_least}{} statements could not be read, in {} quarantined records (load {})",
            self.quarantined,
            self.quarantined_records,
            self.load.as_deref().unwrap_or_default()
        )
    }
}

struct Source<'a> {
    path: &'a Path,
    format: RdfFormat,
}

impl<'a> Source<'a> {
    fn for_file(path: &'a Path) -> StoreResult<Self> {
        let format = file_format(path)?;
        Ok(Self { path, format })
    }

    /// Parses the file into `load` with a parser `set` up, its chunks numbered from
    /// `next_chunk` on (which moves past them); returns the number of quads parsed.
    fn load_into(
        &self,
        load: &BulkLoad<'_>,
        next_chunk: &mut u32,
        graph: &GraphName,
        blank_nodes: &BlankNodeScope,
        set: impl Fn(RdfParser) -> RdfParser,
        skipping: Option<Skipping<'_, '_>>,
    ) -> StoreResult<u64> {
        match self.format {
            // Split exactly (Turtle and TriG at statement ends, by a skim of the file) and
            // parsed on its lanes, a thread each.
            RdfFormat::NTriples | RdfFormat::NQuads | RdfFormat::Turtle | RdfFormat::TriG => {
                let parts = lanes(
                    std::fs::metadata(self.path)?.len(),
                    rayon::current_num_threads(),
                );
                let parser = RdfParser::from_format(self.format)
                    .with_base_iri(file_base_iri(self.path)?)
                    .map_err(|error| StoreError::Configuration(error.to_string()))?;
                let parser = match self.format.supports_datasets() {
                    true => parser,
                    false => parser.with_default_graph(graph.clone()),
                };
                let chunks = set(parser).split_file_for_parallel_parsing(self.path, parts)?;
                let first = *next_chunk;
                *next_chunk += u32::try_from(chunks.len()).expect("fewer than 2^32 chunks");
                chunks
                    .into_par_iter()
                    .enumerate()
                    .map(|(i, chunk)| {
                        let chunk_number = first + i as u32;
                        let file = chunk.reader().map(|part| part.get_ref().get_ref());
                        let version = file.and_then(|file| FileVersion::of(file.metadata()));
                        let skipping = skipping.map(|skipping| skipping.reading(version));
                        let fed = feed(load, chunk_number, chunk, blank_nodes, skipping);
                        fed.map_err(|error| match error {
                            StoreError::RdfParse(RdfParseError::Syntax(error)) => {
                                let read = (self.format, self.path);
                                let unplaced = FileVersion::unplaced(version, read, &error);
                                RdfParseError::Syntax(unplaced.unwrap_or(error)).into()
                            }
                            other => other,
                        })
                    })
                    .sum()
            }
            format => {
                let parser = RdfParser::from_format(format)
                    .with_base_iri(file_base_iri(self.path)?)
                    .map_err(|error| StoreError::Configuration(error.to_string()))?;
                let parser = match format.supports_datasets() {
                    true => parser,
                    false => parser.with_default_graph(graph.clone()),
                };
                let file = File::open(self.path)?;
                let version = FileVersion::of(file.metadata());
                let skipping = skipping.map(|skipping| skipping.reading(version));
                let quads = set(parser).for_reader(BufReader::new(file));
                // Parse here, intern on the pool; one chunk, its batches in order.
                let chunk = *next_chunk;
                *next_chunk += 1;
                let in_flight = &AtomicUsize::new(0);
                let aside = &Aside::default();
                let parsed = rayon::scope(|scope| {
                    let mut batch = Vec::with_capacity(BATCH);
                    let mut terms = TripleTerms::default();
                    let (mut parsed, mut number, mut bytes) = (0, 0, 0);
                    for quad in quads {
                        let quad = match (quad, &skipping) {
                            (Ok(quad), _) => quad,
                            // An earlier statement's refusal stops the load before this one
                            // counts.
                            (Err(error), Some(skipping)) => {
                                terms.check(load, &batch)?;
                                aside.add(scope, *skipping, skipped(error)?)?;
                                continue;
                            }
                            (Err(error), None) => {
                                terms.check(load, &batch)?;
                                return Err(error.into());
                            }
                        };
                        let quad = blank_nodes.scope(quad, &mut terms, batch.len());
                        bytes += held(&quad);
                        batch.push(quad);
                        if batch.len() == BATCH || bytes >= BATCH_BYTES {
                            terms.check(load, &batch)?;
                            parsed += batch.len() as u64;
                            let full = std::mem::replace(&mut batch, Vec::with_capacity(BATCH));
                            let (at, size) = (number, std::mem::take(&mut bytes));
                            number += 1;
                            // Past the bytes the waiting batches may hold, interned here.
                            if in_flight.load(Ordering::Acquire) + size >= BATCH_BYTES {
                                load.add_checked_at(chunk, at, &full);
                                continue;
                            }
                            in_flight.fetch_add(size, Ordering::AcqRel);
                            scope.spawn(move |_| {
                                load.add_checked_at(chunk, at, &full);
                                drop(full);
                                in_flight.fetch_sub(size, Ordering::AcqRel);
                            });
                        }
                    }
                    parsed += batch.len() as u64;
                    terms.check(load, &batch)?;
                    load.add_checked_at(chunk, number, &batch);
                    Ok(parsed)
                });
                aside.end(skipping, parsed)
            }
        }
        .map_err(|error: StoreError| match error {
            StoreError::RdfParse(source) => StoreError::FileParse {
                path: self.path.to_path_buf(),
                source,
            },
            other => other,
        })
    }
}

/// The bytes `quad` holds in a batch, its slot and its terms' lengths; a triple term's follow
/// its objects, as dropping it would.
fn held(quad: &Quad) -> usize {
    let names = quad.subject.heap_bytes() + quad.predicate.heap_bytes();
    size_of::<Quad>() + names + quad.object.heap_bytes() + quad.graph_name.heap_bytes()
}

/// Parses `quads` (a file's chunk `chunk`) in batches into `load` on the current thread,
/// the batches numbered in order; returns the count.
fn feed(
    load: &BulkLoad<'_>,
    chunk: u32,
    quads: impl Iterator<Item = Result<Quad, RdfParseError>>,
    blank_nodes: &BlankNodeScope,
    skipping: Option<Skipping<'_, '_>>,
) -> StoreResult<u64> {
    let mut batch = Vec::with_capacity(BATCH);
    let mut terms = TripleTerms::default();
    let (mut parsed, mut number, mut bytes) = (0, 0, 0);
    for quad in quads {
        let quad = match (quad, &skipping) {
            (Ok(quad), _) => quad,
            // An earlier statement's refusal stops the load before this one counts.
            (Err(error), Some(skipping)) => {
                terms.check(load, &batch)?;
                skipping.skip(error)?;
                continue;
            }
            (Err(error), None) => {
                terms.check(load, &batch)?;
                return Err(error.into());
            }
        };
        let quad = blank_nodes.scope(quad, &mut terms, batch.len());
        bytes += held(&quad);
        batch.push(quad);
        if batch.len() == BATCH || bytes >= BATCH_BYTES {
            terms.check(load, &batch)?;
            load.add_checked_at(chunk, number, &batch);
            number += 1;
            parsed += batch.len() as u64;
            batch.clear();
            bytes = 0;
            if (parsed / BATCH as u64).is_multiple_of(BATCHES_PER_RELEASE) {
                memory::release_thread();
            }
        }
    }
    terms.check(load, &batch)?;
    load.add_checked_at(chunk, number, &batch);
    Ok(parsed + batch.len() as u64)
}

/// The lanes a file is parsed and interned on at least, pool permitting (D16-468). Each lane
/// is a thread heap, and the load's peak grows with the lanes: from 8 to 16 it grew by 19 to
/// 27 MiB a lane on average (16 threads, two hosts; loads of 113, 330 and 338 MB). Our
/// reading, not shown, is that with transparent huge pages each heap keeps its partly used
/// huge pages until the load ends. Fewer lanes cost time instead: at 6 the 338 MB load
/// (1.78 M triples: `benches/oxigraph-comparison/results/2026-10-01-step-5-end-to-end.md`)
/// took 0.370 s against 0.345 on 16 lanes, and at 4 the 113 MB one (1.2 M quads) 0.300
/// against 0.240; at 8 the first was faster than on 16 (0.320 s) and the second within 2 %
/// (0.245 s), and the peaks of the measured loads were 28 to 45 % lower than on 16.
const MIN_LANES: usize = 8;

/// The input a lane takes past [`MIN_LANES`] before another is added. A lane added 19 to
/// 27 MiB to the peak on average (above); what it saves in time was mixed at about 40 MiB a
/// lane: 16 lanes instead of 8 were 9 % faster on one 330 MB load and 8 % slower on a 338 MB
/// one. 64 MiB is a step past that, so a lane is added only where it parses more than was
/// measured; between 338 MB and 1.1 GB the rule is not measured, and from 1.1 GB up a
/// 16-thread pool keeps its 16.
const BYTES_PER_LANE: u64 = 64 << 20;

/// The lanes a file of `bytes` is parsed and interned on, with `threads` in the pool: a
/// chunk of the file and a thread each. [`MIN_LANES`] up to `MIN_LANES` × [`BYTES_PER_LANE`]
/// (512 MiB), then a lane per `BYTES_PER_LANE`, never more than the pool's threads.
fn lanes(bytes: u64, threads: usize) -> usize {
    let by_size = usize::try_from(bytes.div_ceil(BYTES_PER_LANE)).unwrap_or(usize::MAX);
    threads.min(by_size.max(MIN_LANES))
}

/// Makes blank-node labels unique to one load by prefixing them. Deterministic per label,
/// so every chunk of the load maps a label the same way.
struct BlankNodeScope {
    prefix: String,
}

impl BlankNodeScope {
    fn new(revision: u64) -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            prefix: format!("bulk{revision:x}x{nanos:x}x"),
        }
    }

    fn node(&self, node: &BlankNode) -> BlankNode {
        BlankNode::new_unchecked(format!("{}{}", self.prefix, node.as_str()))
    }

    /// `term` with its blank nodes, inside triple terms too, in this load's scope.
    fn term(&self, term: Term) -> Term {
        match term {
            Term::BlankNode(node) => self.node(&node).into(),
            Term::Triple(triple) => {
                let triple = *triple;
                nrese_rdf::Triple::new(
                    match triple.subject {
                        NamedOrBlankNode::BlankNode(node) => self.node(&node).into(),
                        named => named,
                    },
                    triple.predicate,
                    self.term(triple.object),
                )
                .into()
            }
            other => other,
        }
    }

    /// `quad`, the `at`th of its batch, in this load's blank-node scope, in the graph the store
    /// keeps it in ([`crate::rdf_io::stored`]). An object that is a triple term is noted in
    /// `terms` for the batch's check, on the branch scoping takes for it anyway, so a flat
    /// statement pays nothing for the bound.
    fn scope(&self, quad: Quad, terms: &mut TripleTerms, at: usize) -> Quad {
        let Quad {
            subject,
            predicate,
            object,
            graph_name,
        } = crate::rdf_io::stored(quad);
        Quad {
            subject: match subject {
                NamedOrBlankNode::BlankNode(node) => self.node(&node).into(),
                named => named,
            },
            predicate,
            object: match object {
                Term::BlankNode(node) => self.node(&node).into(),
                Term::Triple(_) => self.triple_object(object, terms, at),
                other => other,
            },
            graph_name: match graph_name {
                GraphName::BlankNode(node) => self.node(&node).into(),
                other => other,
            },
        }
    }

    /// `object`, a triple term and the `at`th quad's, in this load's scope, noted in `terms`.
    /// One past the ceiling is noted with its refusal and left as it is: scoping would walk it
    /// recursively, and its batch's check refuses it before anything of the batch is interned.
    #[inline(never)]
    fn triple_object(&self, object: Term, terms: &mut TripleTerms, at: usize) -> Term {
        terms.places.push(at);
        match nrese_rdf::check_term_depth(object.as_ref(), nrese_rdf::MAX_TRIPLE_TERM_DEPTH) {
            Ok(()) => self.term(object),
            Err(error) => {
                terms.past.get_or_insert((at, StoreError::from(error)));
                object
            }
        }
    }
}

/// What a lane's open batch holds of triple terms, noted as [`BlankNodeScope::scope`] scopes
/// its quads, where each quad lands: the places of the quads whose object is one, and the
/// first past the ceiling. Read when the batch closes, or the input errs while it is open
/// ([`Self::check`]). Noted at the lane, not the reader: a reader that reads ahead (Turtle
/// builds a statement's every triple term before its first quad) would tie a term to the
/// batch before the one its quad lands in.
#[derive(Default)]
struct TripleTerms {
    /// The batch's quads whose object is a triple term, by place, in order, not yet checked.
    places: Vec<usize>,
    /// The first object past the ceiling: its place in the batch and its refusal.
    past: Option<(usize, StoreError)>,
}

impl TripleTerms {
    /// `batch`'s noted quads, in their order, before anything of the batch is interned: an
    /// object past the ceiling is refused, and each other triple-term object is the load's to
    /// take, its held exception included ([`BulkLoad::check_term`], on the scoped term). The
    /// load stops at the first refusal, never quarantined: nothing is skipped. Checked places
    /// are dropped, so the batch's next check, or the next batch's, reads only what was noted
    /// since; a batch without a triple term reads none of its quads.
    fn check(&mut self, load: &BulkLoad<'_>, batch: &[Quad]) -> StoreResult<()> {
        match self.places.is_empty() {
            true => Ok(()),
            false => self.check_noted(load, batch),
        }
    }

    #[cold]
    #[inline(never)]
    fn check_noted(&mut self, load: &BulkLoad<'_>, batch: &[Quad]) -> StoreResult<()> {
        for at in self.places.drain(..) {
            if let Some((_, error)) = self.past.take_if(|(past, _)| *past == at) {
                return Err(error);
            }
            load.check_term(batch[at].object.as_ref())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::lanes;

    const MIB: u64 = 1 << 20;

    /// A file of up to 512 MiB is parsed on 8 lanes however many threads the pool has
    /// beyond them: each lane's thread heap holds memory until the load ends (D16-468).
    #[test]
    fn a_file_up_to_512_mib_is_parsed_on_eight_lanes() {
        for bytes in [0, 1, 113_565_549, 337_695_911, 512 * MIB] {
            assert_eq!(lanes(bytes, 16), 8, "{bytes} bytes, 16 threads");
            assert_eq!(lanes(bytes, 32), 8, "{bytes} bytes, 32 threads");
        }
    }

    /// Past 512 MiB a lane is added for every further 64 MiB, up to the pool's threads.
    #[test]
    fn a_larger_file_takes_a_lane_per_64_mib_up_to_the_threads() {
        assert_eq!(lanes(512 * MIB + 1, 32), 9);
        assert_eq!(lanes(1_110_583_574, 32), 17);
        assert_eq!(lanes(1_110_583_574, 16), 16);
        assert_eq!(lanes(4096 * MIB, 32), 32);
    }

    /// A pool of fewer threads than 8 parses on all of them.
    #[test]
    fn a_small_pool_parses_on_every_thread() {
        assert_eq!(lanes(113_565_549, 1), 1);
        assert_eq!(lanes(113_565_549, 4), 4);
        assert_eq!(lanes(1_110_583_574, 4), 4);
    }
}
