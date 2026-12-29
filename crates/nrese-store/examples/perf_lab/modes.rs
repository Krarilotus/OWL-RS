//! The perf lab's measurements beyond a query set, for the fast suite (`benches/fast`):
//! commits through the mutation pipeline with readers alongside, clients running the query
//! set concurrently, blank-node canonicalisation, and Turtle parsing alone.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nrese_engine::{QuadPattern, ReadModel};
use nrese_store::{
    CancellationToken, MutationCommand, MutationPipeline, MutationTicket, PreparedQuery, ReadScope,
    Requester, ShaclGate, ShaclValidation, ShaclValidationRequest, SparqlUpdateRequest,
    StoreService,
};

use crate::{CountingSink, TIME_DIGITS};

/// `p50`, `p99` and `max` of `times`, in ms (sorted here).
pub fn percentiles(times: &mut [Duration]) -> (f64, f64, f64) {
    times.sort();
    let at = |share| at_share(times, share);
    (at(0.5), at(0.99), at(1.0))
}

/// The value at `share` of `sorted` times, in ms; 0 where there are none.
fn at_share(sorted: &[Duration], share: f64) -> f64 {
    let last = sorted.len().saturating_sub(1) as f64;
    let time = sorted.get((last * share).round() as usize);
    time.map_or(0.0, |time| time.as_secs_f64() * 1e3)
}

/// Counts the objects of a JSON answer as it is written, discarding the data: the work of a
/// [`CountingSink`], so that a reader's time stays comparable with an earlier perf lab's.
#[derive(Default)]
struct ObjectSink(u64);

impl Write for ObjectSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.iter().filter(|&&b| b == b'{').count() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// How many variables `query` names in its head, where the rows of its answer can be counted by
/// [`rows`]: `SELECT ?a ?b WHERE`, nothing computed.
fn named(query: &str) -> Option<u64> {
    let (head, _) = query.split_once("WHERE")?;
    let variables = head.matches('?').count() as u64;
    (variables > 0 && !head.contains('(')).then_some(variables)
}

/// The rows of `query`'s JSON answer of so many `objects`: three enclose the rows, and a row is one
/// and holds one for each variable. None where they don't come out even (a row without a value for each).
fn rows(query: &str, objects: u64) -> Option<u64> {
    let each = 1 + named(query)?;
    let inner = objects.checked_sub(3)?;
    (inner % each == 0).then_some(inner / each)
}

/// What readers saw: their latencies, and the fewest and the most objects in each query's answers.
struct Reads {
    times: Vec<Duration>,
    objects: Vec<(u64, u64)>,
}

impl Reads {
    fn of(queries: usize) -> Self {
        Self {
            times: Vec::new(),
            objects: vec![(u64::MAX, 0); queries],
        }
    }

    fn saw(&mut self, query: usize, (least, most): (u64, u64)) {
        let seen = &mut self.objects[query];
        *seen = (seen.0.min(least), seen.1.max(most));
    }

    fn add(&mut self, other: Self) {
        self.times.extend(other.times);
        for (query, seen) in other.objects.into_iter().enumerate() {
            self.saw(query, seen);
        }
    }

    /// One read of each query by this thread, untimed.
    fn read_each(&mut self, store: &StoreService, queries: &[PreparedQuery]) -> Result<(), String> {
        for (query, prepared) in queries.iter().enumerate() {
            let mut sink = ObjectSink::default();
            store
                .run_query(prepared, &CancellationToken::new(), &mut sink)
                .map_err(|e| e.to_string())?;
            self.saw(query, (sink.0, sink.0));
        }
        Ok(())
    }
}

/// Readers cycling through `queries` until `stop`, each from its own offset, and what they saw.
fn spawn_readers(
    store: &Arc<StoreService>,
    queries: &[String],
    readers: usize,
    stop: &Arc<AtomicBool>,
) -> Vec<std::thread::JoinHandle<Result<Reads, String>>> {
    (0..readers)
        .map(|reader| {
            let (store, stop) = (Arc::clone(store), Arc::clone(stop));
            let queries = queries.to_vec();
            std::thread::spawn(move || {
                let prepared: Vec<PreparedQuery> = queries
                    .iter()
                    .map(|q| PreparedQuery::parse(&crate::request(q)))
                    .collect::<Result<_, _>>()
                    .map_err(|e| e.to_string())?;
                let mut reads = Reads::of(prepared.len());
                let mut i = reader;
                while !stop.load(Ordering::Relaxed) && !prepared.is_empty() {
                    let query = i % prepared.len();
                    let mut sink = ObjectSink::default();
                    let started = Instant::now();
                    store
                        .run_query(&prepared[query], &CancellationToken::new(), &mut sink)
                        .map_err(|e| e.to_string())?;
                    reads.times.push(started.elapsed());
                    reads.saw(query, (sink.0, sink.0));
                    i += 1;
                }
                Ok(reads)
            })
        })
        .collect()
}

fn join_readers(
    handles: Vec<std::thread::JoinHandle<Result<Reads, String>>>,
    queries: usize,
) -> Result<Reads, String> {
    let mut all = Reads::of(queries);
    for handle in handles {
        let one = handle
            .join()
            .map_err(|_| "a reader panicked".to_owned())??;
        all.add(one);
    }
    Ok(all)
}

/// `commits.read_rows`: the fewest and the most rows of each query (by its `names`) that a read found.
fn read_rows(names: &[String], queries: &[String], reads: &Reads) -> String {
    let members = names.iter().zip(queries).zip(&reads.objects);
    let members = members.filter_map(|((name, query), &(least, most))| {
        let (least, most) = (rows(query, least)?, rows(query, most)?);
        Some(format!(
            "\"{name}\": {{\"least\": {least}, \"most\": {most}}}"
        ))
    });
    members.collect::<Vec<_>>().join(", ")
}

/// The store a query set was measured on (`--then-commits`): as loaded, or as a file's commits
/// left it.
pub struct State {
    pub name: String,
    commits: usize,
    /// The statements the commits took away: by how many the visible ones fell, summed over the
    /// commits. A commit that adds as many as it deletes hides them, so a file deletes in a
    /// commit of its own. Where the last commit deleted loaded statements and more than one run
    /// is left, their deletions lie in the index: only a merge with the loaded run, which
    /// leaves one, drops them.
    removed: u64,
    /// Merges of runs during the commits.
    merges: u64,
    /// The index's runs, the fewer of those after the commits and after the measurement: 1 is a
    /// store without a trace of its commits.
    runs: usize,
}

impl State {
    pub fn loaded(store: &StoreService) -> Self {
        Self {
            name: "loaded".into(),
            commits: 0,
            removed: 0,
            merges: 0,
            runs: store.engine_stats().runs,
        }
    }

    /// Applies every line of `file`, one SPARQL update each, as a commit. A refused one is an
    /// error: the state would not be the one named.
    pub fn after(
        pipeline: &MutationPipeline,
        file: &Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let store = pipeline.store();
        let before = store.engine_stats();
        let (mut commits, mut removed, mut quads) = (0, 0, before.quads);
        let updates = std::fs::read_to_string(file)?;
        for update in updates.lines().filter(|l| !l.trim().is_empty()) {
            pipeline.apply(
                MutationCommand::Update(SparqlUpdateRequest::new(update.to_owned())),
                &Requester::all(),
                &MutationTicket::new(),
            )?;
            commits += 1;
            let now = store.engine_stats().quads;
            removed += quads.saturating_sub(now);
            quads = now;
        }
        let stats = store.engine_stats();
        Ok(Self {
            name: file
                .file_stem()
                .ok_or("--then-commits needs a file")?
                .to_string_lossy()
                .into_owned(),
            commits,
            removed,
            merges: stats.compactions - before.compactions,
            runs: stats.runs,
        })
    }

    /// The queries ran: a merge meanwhile counts.
    pub fn measured(&mut self, store: &StoreService) {
        self.runs = self.runs.min(store.engine_stats().runs);
    }

    /// A member of the report's `states`.
    pub fn json(&self) -> String {
        format!(
            "\"{}\": {{\"commits\": {}, \"runs\": {}, \"removed\": {}, \"merges\": {}}}",
            self.name, self.commits, self.runs, self.removed, self.merges
        )
    }
}

/// The commits applied, those that moved the store's revision, and those of them that the SHACL
/// gate checked or found no active shape for, by the receipt each left: an update that changes
/// nothing leaves the one before.
/// `kept`: whether the store has receipts at all.
#[derive(Default)]
pub struct Receipts {
    pub commits: usize,
    pub moved: usize,
    pub checked: usize,
    pub without_shapes: usize,
    pub kept: bool,
}

/// The lab is also built over v1.5.0, whose store has no receipts: there this method answers. A
/// store's own `published_receipt` goes before it, and then nothing calls it.
#[allow(dead_code)]
trait WithoutReceipts {
    fn published_receipt(&self) -> NoReceipt {
        NoReceipt
    }
}
impl WithoutReceipts for StoreService {}

#[derive(Debug)]
struct NoReceipt;

#[allow(dead_code)]
impl NoReceipt {
    fn kind(self) -> Self {
        self
    }
}

/// The name of the last commit's receipt, `Checked` where the gate checked it: by name, since
/// v1.5.0 has no type for it.
fn receipt(store: &StoreService) -> String {
    format!("{:?}", store.published_receipt().kind())
}

/// The proof's word: the points that failed; else `held`, but only over a store with receipts.
pub fn verdict(failed: &[String], kept: bool) -> String {
    match (failed.is_empty(), kept) {
        (true, true) => "held".to_owned(),
        (true, false) => "no receipts: this store doesn't say which commits its gate checked; the \
                          update and the data are as they should be"
            .to_owned(),
        (false, _) => format!("failed: {}", failed.join("; ")),
    }
}

/// The `gate` section, after the commits of `receipts`: whether the SHACL gate did what `policy`
/// says. `proof` is `held`, or says which of three points failed:
/// 1. the receipts: every commit changed the store, and was checked under a gate that is on, none
///    under one that is off. With the second of `probes` the commits may take the last active
///    shape away, which leaves the gate nothing to check with, and the receipt says so;
/// 2. the update of the first of `probes`, which violates a shape: refused at its node, the first
///    it names, or let through by a gate that is off; and that of the second, which violated a
///    shape until the commits changed it: let through. One let through must change the store;
/// 3. the data: a validation of the whole store finds after the commits what `before` found.
///
/// Where the store keeps no receipts and nothing else failed, it says that instead of `held`.
pub fn gate(
    pipeline: &MutationPipeline,
    policy: ShaclGate,
    receipts: &Receipts,
    before: Option<&ShaclValidation>,
    probes: [Option<&Path>; 2],
) -> Result<String, Box<dyn std::error::Error>> {
    let store = pipeline.store();
    let on = policy != ShaclGate::Off;
    let Receipts {
        commits,
        moved,
        checked,
        without_shapes,
        kept,
    } = *receipts;
    let mut failed = Vec::new();
    let answered = checked + usize::from(probes[1].is_some()) * without_shapes;
    if moved != commits || (kept && answered != if on { commits } else { 0 }) {
        failed.push(format!(
            "1 the receipts: {checked} of {commits} commits checked, {moved} changed the store"
        ));
    }
    let found = |validation: &ShaclValidation| {
        let results = validation.report.results.iter();
        let mut found: Vec<String> = results.map(|result| format!("{result:?}")).collect();
        found.sort();
        found
    };
    let left = found(&store.validate_shacl(
        &ReadScope::All,
        &ShaclValidationRequest::default(),
        &CancellationToken::new(),
    )?);
    let mut outcomes = Vec::new();
    for (file, refused) in probes.into_iter().zip([on, false]) {
        let Some(file) = file else { continue };
        let update = std::fs::read_to_string(file)?;
        let pattern = update.split_once('{').map_or("", |(_, pattern)| pattern);
        let node = pattern.split(['<', '>']).nth(1).unwrap_or_default();
        let revision = store.current_revision();
        let outcome = pipeline.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(update.clone())),
            &Requester::all(),
            &MutationTicket::new(),
        );
        let (as_it_should, outcome) = match outcome {
            Ok(_) if store.current_revision() == revision => (false, "changed nothing".to_owned()),
            Ok(_) => (!refused, "let through".to_owned()),
            Err(e) => {
                let why = e.to_string();
                let there = !node.is_empty() && why.contains(&format!("<{node}>"));
                (refused && there, format!("refused: {why}"))
            }
        };
        if !as_it_should {
            failed.push(format!("2 the update at <{node}>: {outcome}"));
        }
        outcomes.push(outcome);
    }
    if outcomes.is_empty() {
        failed.push("2 the update: none to ask the gate with".into());
    }
    match before {
        Some(before) if before.applicable && found(before) == left => {}
        Some(before) => failed.push(format!(
            "3 the data: {} results before the commits, {} after; anything checked before: {}",
            before.report.results.len(),
            left.len(),
            before.applicable
        )),
        None => failed.push("3 the data: no validation before the commits".into()),
    }
    let (results, outcome) = (left.len(), outcomes.join("; "));
    let proof = verdict(&failed, kept);
    let policy = if on { "enforce" } else { "off" };
    eprintln!("SHACL gate {policy}: {proof}");
    Ok(format!(
        "{{\"policy\": {policy:?}, \"commits\": {commits}, \"checked\": {checked}, \"results\": {results}, \
         \"probe\": {outcome:?}, \"proof\": {proof:?}}}"
    ))
}

/// How many asserted statements a reader finds in the store, one by one ([`agreed`] with the store's
/// own number).
fn statements(store: &StoreService) -> Result<u64, Box<dyn std::error::Error>> {
    let snapshot = store.read_snapshot(None)?;
    let all = snapshot.quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all());
    let said = snapshot.len_in(ReadModel::Asserted);
    Ok(agreed(all.count() as u64, said)?)
}

/// The statements a read `found`, where the store `said` the same number. A merge and a checkpoint
/// carry the store's number over unread: where the two differ, a write was counted and lost.
fn agreed(found: u64, said: u64) -> Result<u64, String> {
    match found == said {
        true => Ok(found),
        false => Err(format!(
            "a read finds {found} statements, the store says {said}"
        )),
    }
}

/// Applies every line of `file` (one SPARQL update each) as a commit through `pipeline`,
/// with `readers` threads running `queries` meanwhile. The `commits` section: commit and read
/// latencies, whether every commit was maintained incrementally (no full rematerialisation
/// since `revision_before`), and the time of the commit that was refused, if one was (it ends
/// the run). With `first_read` the thread that committed also reads after each commit, the
/// queries in turn, and the same query once more: the `first_reads` section. The first reads'
/// rows are summed apart after the commits that insert and after the others, since a read that
/// lags behind its commit finds too few after the ones and too many after the others. `receipts`
/// counts the commits and those the SHACL gate checked, read after each commit's time is taken.
/// `watch` sees each commit's syncs of a file's data, and probes the disk between the commits.
/// Without reasoning, `statements_after_adding`: the store's own number of asserted statements before
/// the first commit that doesn't insert (one addition, between two commits' times), and
/// `statements_after`: those a read finds once the readers have stopped ([`statements`]); and
/// [`read_rows`] of the readers' reads and of this thread's own at those two moments, so that a query
/// is read with all that the commits add, whether a reader came by or not. Neither for a query set
/// whose rows can't be counted ([`named`]).
pub fn commits(
    pipeline: &MutationPipeline,
    file: &Path,
    (names, queries): (&[String], &[String]),
    readers: usize,
    first_read: bool,
    mut receipts: Option<&mut Receipts>,
    mut watch: Option<&mut crate::disk::Watch>,
) -> Result<Vec<(&'static str, String)>, Box<dyn std::error::Error>> {
    let store = Arc::clone(pipeline.store());
    let after: Vec<PreparedQuery> = queries
        .iter()
        .filter(|_| first_read)
        .map(|q| PreparedQuery::parse(&crate::tsv_request(q)))
        .collect::<Result<_, _>>()?;
    let (mut first_reads, mut again) = (Vec::new(), Vec::new());
    let (mut adding_rows, mut removing_rows, mut again_rows) = (0u64, 0u64, 0u64);
    let updates: Vec<String> = std::fs::read_to_string(file)?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    let rematerialised_before = store.last_materialisation().map(|m| m.revision);
    let stop = Arc::new(AtomicBool::new(false));
    // Checkpoints written meanwhile: on a durable store, the automatic ones the commits'
    // log growth asks for (checkpoint-under-readers checks that they overlap).
    let checkpoints_before = store.engine_stats().checkpoints;
    let handles = spawn_readers(&store, queries, readers, &stop);
    let (mut times, mut inserted, mut deleted, mut rounds) = (Vec::new(), 0u64, 0u64, 0usize);
    // The maintenance's work over the commits, in counts (equality cases compare these).
    let mut work = [0u64; 9];
    let counted = pipeline.reasoner().mode() == nrese_reasoner::ReasoningMode::Disabled;
    let mut added = None;
    let rows_counted = counted && queries.iter().all(|q| named(q).is_some());
    let mut own = Reads::of(queries.len());
    let own_queries: Vec<PreparedQuery> = queries
        .iter()
        .filter(|_| rows_counted)
        .map(|q| PreparedQuery::parse(&crate::request(q)))
        .collect::<Result<_, _>>()?;
    let started = Instant::now();
    let mut failure = None;
    let mut revision = store.current_revision();
    if let Some(receipts) = &mut receipts {
        receipts.kept = receipt(&store) != format!("{NoReceipt:?}");
    }
    for update in &updates {
        if counted && added.is_none() && !update.starts_with("INSERT") {
            added = Some(store.read_snapshot(None)?.len_in(ReadModel::Asserted));
            own.read_each(&store, &own_queries)?;
        }
        let syncs_before = crate::disk::syncs();
        let at = Instant::now();
        match pipeline.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(update.clone())),
            &Requester::all(),
            &MutationTicket::new(),
        ) {
            Ok(_) => {}
            Err(e) => {
                failure = Some((at.elapsed(), format!("{e}")));
                break;
            }
        }
        times.push(at.elapsed());
        if let Some(watch) = &mut watch {
            watch.commit(syncs_before)?;
        }
        if let Some(receipts) = &mut receipts {
            let before = std::mem::replace(&mut revision, store.current_revision());
            let moved = revision != before;
            let receipt = receipt(&store);
            receipts.commits += 1;
            receipts.moved += usize::from(moved);
            receipts.checked += usize::from(moved && receipt == "Checked");
            receipts.without_shapes += usize::from(moved && receipt == "Marked(NoShapes)");
        }
        if !after.is_empty() {
            let query = &after[first_reads.len() % after.len()];
            let read = || -> Result<(Duration, u64), Box<dyn std::error::Error>> {
                let mut sink = CountingSink::default();
                let at = Instant::now();
                store.run_query(query, &CancellationToken::new(), &mut sink)?;
                Ok((at.elapsed(), sink.lines.saturating_sub(1))) // the TSV header
            };
            let (first, rows) = read()?;
            first_reads.push(first);
            match update.starts_with("INSERT") {
                true => adding_rows += rows,
                false => removing_rows += rows,
            }
            let (second, rows) = read()?;
            again.push(second);
            again_rows += rows;
        }
        if let Some(run) = pipeline.last_reasoning_run() {
            inserted += run.inferred_inserted;
            deleted += run.inferred_deleted;
            rounds = rounds.max(run.rounds);
            let w = &run.work;
            let plan = |plan| u64::from(w.plan == plan);
            let counts = [
                plan(nrese_reasoner::delta::policy::Plan::Recompute),
                plan(nrese_reasoner::delta::policy::Plan::Rebuild),
                w.region_terms,
                w.region_facts,
                w.overdeleted,
                w.rederived,
                w.dred_estimate,
                w.recompute_estimate,
                w.rebuild_estimate,
            ];
            for (total, count) in work.iter_mut().zip(counts) {
                *total = total.saturating_add(count);
            }
        }
    }
    let whole = started.elapsed();
    // Written by the time the commits ended, before the readers stop: overlapping both.
    let checkpoints = store.engine_stats().checkpoints - checkpoints_before;
    stop.store(true, Ordering::Relaxed);
    let mut reads = join_readers(handles, queries.len())?;
    let mut kept = String::new();
    if counted {
        let left = statements(&store)?;
        let adding = added.unwrap_or(left);
        own.read_each(&store, &own_queries)?;
        reads.add(own);
        let read_rows = match rows_counted {
            true => read_rows(names, queries, &reads),
            false => String::new(),
        };
        kept = format!(
            "\"statements_after_adding\": {adding}, \"statements_after\": {left}, \"read_rows\": {{{read_rows}}}, "
        );
    }
    let mut reads = reads.times;
    let read_qps = reads.len() as f64 / whole.as_secs_f64();
    let incremental = store.last_materialisation().map(|m| m.revision) == rematerialised_before;
    let (p50, p99, max) = percentiles(&mut times);
    let p95 = at_share(&times, 0.95);
    let samples = samples_ms(&times);
    let (r50, r99, _) = percentiles(&mut reads);
    eprintln!(
        "commits: {} in {:.2} s, p50 {p50:.3} ms, p95 {p95:.3} ms, p99 {p99:.3} ms, max {max:.1} ms; inferred +{inserted} -{deleted}; \
         {} reads (p50 {r50:.2} ms, p99 {r99:.2} ms) by {readers} readers; incremental: {incremental}",
        times.len(),
        whole.as_secs_f64(),
        reads.len(),
    );
    let names = [
        "recomputed",
        "rebuilt",
        "region_terms",
        "region_facts",
        "overdeleted",
        "rederived",
        "dred_estimate",
        "recompute_estimate",
        "rebuild_estimate",
    ];
    let work: Vec<String> = names
        .iter()
        .zip(work)
        .map(|(name, count)| format!("\"{name}\": {count}"))
        .collect();
    let commits = format!(
        "{{\"commits\": {}, \"whole_s\": {:.3}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"p95_ms\": {p95:.TIME_DIGITS$}, \"p99_ms\": {p99:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \
         \"inferred_inserted\": {inserted}, \"inferred_deleted\": {deleted}, \"max_rounds\": {rounds}, \
         \"incremental\": {incremental}, \"readers\": {readers}, \"reads\": {}, \"read_p50_ms\": {r50:.TIME_DIGITS$}, \
         \"read_p99_ms\": {r99:.TIME_DIGITS$}, \"read_qps\": {read_qps:.1}, \"checkpoints\": {checkpoints}, \
         {kept}\"samples_ms\": [{}], \"work\": {{{}}}{}}}",
        times.len(),
        whole.as_secs_f64(),
        reads.len(),
        samples,
        work.join(", "),
        failure.map_or(String::new(), |(took, why)| format!(
            ", \"refused_ms\": {:.TIME_DIGITS$}, \"error\": {why:?}",
            took.as_secs_f64() * 1e3
        ))
    );
    let mut sections = vec![("commits", commits)];
    if !first_reads.is_empty() {
        // In the commits' order: which commits a reader waits after.
        let samples = samples_ms(&first_reads);
        let (p50, p99, max) = percentiles(&mut first_reads);
        let (a50, a99, _) = percentiles(&mut again);
        eprintln!(
            "first read after each commit: {}, p50 {p50:.4} ms, p99 {p99:.3} ms, max {max:.1} ms; \
             again p50 {a50:.4} ms, p99 {a99:.3} ms",
            first_reads.len()
        );
        sections.push((
            "first_reads",
            format!(
                "{{\"reads\": {}, \"rows_after_adding\": {adding_rows}, \"rows_after_removing\": {removing_rows}, \
                 \"p50_ms\": {p50:.TIME_DIGITS$}, \"p99_ms\": {p99:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \
                 \"again_reads\": {}, \"again_rows\": {again_rows}, \"again_p50_ms\": {a50:.TIME_DIGITS$}, \
                 \"again_p99_ms\": {a99:.TIME_DIGITS$}, \"samples_ms\": [{samples}]}}",
                first_reads.len(),
                again.len(),
            ),
        ));
    }
    Ok(sections)
}

/// `times` in ms, as the members of a JSON array.
fn samples_ms(times: &[Duration]) -> String {
    let samples: Vec<String> = times
        .iter()
        .map(|t| format!("{:.TIME_DIGITS$}", t.as_secs_f64() * 1e3))
        .collect();
    samples.join(", ")
}

/// `clients` threads cycling through `queries` for `duration`: throughput and latency.
pub fn clients(
    store: &Arc<StoreService>,
    queries: &[String],
    clients: usize,
    duration: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    let stop = Arc::new(AtomicBool::new(false));
    let handles = spawn_readers(store, queries, clients, &stop);
    std::thread::sleep(duration);
    stop.store(true, Ordering::Relaxed);
    let mut times = join_readers(handles, queries.len())?.times;
    let qps = times.len() as f64 / duration.as_secs_f64();
    let (p50, p99, max) = percentiles(&mut times);
    eprintln!(
        "clients: {clients} for {:.0} s: {} queries, {qps:.0}/s, p50 {p50:.3} ms, p99 {p99:.3} ms",
        duration.as_secs_f64(),
        times.len()
    );
    Ok(format!(
        "{{\"clients\": {clients}, \"queries\": {}, \"qps\": {qps:.1}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"p99_ms\": {p99:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}}}",
        times.len()
    ))
}

/// Canonicalises each N-Triples file `runs` times; every file must come out the same (the
/// fast suite passes one graph under different labels and orders).
pub fn canonicalize(
    files: &[std::path::PathBuf],
    runs: usize,
) -> Result<String, Box<dyn std::error::Error>> {
    use nrese_rdf_io::{RdfFormat, RdfParser};
    let mut graphs = Vec::new();
    for file in files {
        let bytes = std::fs::read(file)?;
        let mut graph = nrese_rdf::Graph::new();
        for triple in RdfParser::from_format(RdfFormat::NTriples).for_slice(&bytes) {
            graph.insert(&nrese_rdf::Triple::from(triple?));
        }
        graphs.push(graph);
    }
    let mut times = Vec::new();
    let mut forms = Vec::new();
    for _ in 0..runs {
        forms.clear();
        for graph in &graphs {
            let mut graph = graph.clone();
            let at = Instant::now();
            graph.canonicalize();
            times.push(at.elapsed());
            forms.push(graph.to_string());
        }
    }
    let equal = forms.windows(2).all(|w| w[0] == w[1]);
    let (p50, _, max) = percentiles(&mut times);
    eprintln!(
        "canonicalised {} graphs × {runs}: p50 {p50:.2} ms, max {max:.2} ms; equal: {equal}",
        graphs.len()
    );
    Ok(format!(
        "{{\"graphs\": {}, \"runs\": {runs}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \"equal\": {equal}}}",
        graphs.len()
    ))
}

/// SplitMix64, for the kernels' data (the same as the generators').
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A kernel on generated data, `runs` times: `sort-u128-N` sorts N random 128-bit keys
/// (two id columns) with the executor's `IdTable::sort_by`, and, for scale, the same keys as
/// `u128` with the standard library's unstable sort.
pub fn kernel(name: &str, runs: usize) -> Result<String, Box<dyn std::error::Error>> {
    let rows: usize = name
        .strip_prefix("sort-u128-")
        .ok_or(format!("unknown kernel {name}"))?
        .parse()?;
    let mut state = 1u64;
    let a: Vec<u64> = (0..rows).map(|_| splitmix(&mut state)).collect();
    let b: Vec<u64> = (0..rows).map(|_| splitmix(&mut state)).collect();
    let (mut table_times, mut std_times) = (Vec::new(), Vec::new());
    let mut sorted = true;
    for _ in 0..runs {
        let mut table = nrese_exec::IdTable::from_columns(vec![a.clone(), b.clone()]);
        let at = Instant::now();
        table.sort_by(&[0, 1]);
        table_times.push(at.elapsed());
        sorted &= (1..table.len()).all(|i| {
            (table.get(i - 1, 0), table.get(i - 1, 1)) <= (table.get(i, 0), table.get(i, 1))
        });
        let mut keys: Vec<u128> = a
            .iter()
            .zip(&b)
            .map(|(&x, &y)| (u128::from(x) << 64) | u128::from(y))
            .collect();
        let at = Instant::now();
        keys.sort_unstable();
        std_times.push(at.elapsed());
    }
    let samples: Vec<String> = table_times
        .iter()
        .map(|t| format!("{:.TIME_DIGITS$}", t.as_secs_f64() * 1e3))
        .collect();
    let (p50, _, _) = percentiles(&mut table_times);
    let (std50, _, _) = percentiles(&mut std_times);
    let megabytes = (rows * 16) as f64 / 1048576.0;
    eprintln!(
        "{name}: IdTable::sort_by p50 {p50:.1} ms ({:.0} MB/s), std sort_unstable {std50:.1} ms; sorted: {sorted}",
        megabytes / (p50 / 1e3)
    );
    Ok(format!(
        "{{\"name\": {name:?}, \"rows\": {rows}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"mb_per_s\": {:.1}, \"std_p50_ms\": {std50:.TIME_DIGITS$}, \
         \"sorted\": {sorted}, \"samples_ms\": [{}]}}",
        megabytes / (p50 / 1e3),
        samples.join(", ")
    ))
}

/// A Turtle file parsed `runs` times on this thread from memory, nothing stored: the
/// Turtle parser's own cost (`perf_lab generate turtle` writes the data). The quads are
/// borrowed and counted; any error fails the run.
pub fn parse_turtle(file: &Path, runs: usize) -> Result<String, Box<dyn std::error::Error>> {
    use nrese_rdf_io::{RdfFormat, RdfParser};
    let bytes = std::fs::read(file)?;
    let mut times = Vec::new();
    let mut quads = 0u64;
    for _ in 0..runs {
        let at = Instant::now();
        let mut parser = RdfParser::from_format(RdfFormat::Turtle).for_slice(&bytes);
        let mut count = 0u64;
        while let Some(quad) = parser.next_ref() {
            quad?;
            count += 1;
        }
        times.push(at.elapsed());
        quads = count;
    }
    let (p50, _, max) = percentiles(&mut times);
    eprintln!(
        "parsed {quads} quads from {} bytes × {runs}: p50 {p50:.1} ms, max {max:.1} ms",
        bytes.len()
    );
    Ok(format!(
        "{{\"quads\": {quads}, \"bytes\": {}, \"runs\": {runs}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}}}",
        bytes.len()
    ))
}

/// The file read `runs` times on this thread as a bulk load reads a format that it doesn't split
/// (its format by its ending, from a reader, recovering, each statement its own copy), nothing
/// stored: the reader's own cost. A statement that can't be read fails the run.
pub fn read(file: &Path, runs: usize) -> Result<String, Box<dyn std::error::Error>> {
    use nrese_rdf_io::{RdfFormat, RdfParser};
    let ending = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let format = RdfFormat::from_extension(ending).ok_or(format!("no format: .{ending}"))?;
    let (mut times, mut quads) = (Vec::new(), 0u64);
    for _ in 0..runs {
        let at = Instant::now();
        let parser = RdfParser::from_format(format)
            .with_base_iri("file:///data")?
            .recovering()
            .for_reader(std::io::BufReader::new(std::fs::File::open(file)?));
        quads = 0;
        for quad in parser {
            std::hint::black_box(quad?);
            quads += 1;
        }
        times.push(at.elapsed());
    }
    let samples = samples_ms(&times);
    let (p50, _, max) = percentiles(&mut times);
    eprintln!("read {quads} quads × {runs}: p50 {p50:.2} ms, max {max:.2} ms");
    Ok(format!(
        "{{\"quads\": {quads}, \"runs\": {runs}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \"samples_ms\": [{samples}]}}"
    ))
}

/// A Turtle file cut into up to `parts` chunks for parallel parsing `runs` times from
/// memory, recovering as bulk load does (`RdfParser::split_slice_for_parallel_parsing`):
/// the skim alone, nothing parsed.
pub fn split_turtle(
    file: &Path,
    parts: usize,
    runs: usize,
) -> Result<String, Box<dyn std::error::Error>> {
    use nrese_rdf_io::{RdfFormat, RdfParser};
    let bytes = std::fs::read(file)?;
    let mut times = Vec::new();
    let mut chunks = 0;
    for _ in 0..runs {
        let at = Instant::now();
        chunks = RdfParser::from_format(RdfFormat::Turtle)
            .recovering()
            .split_slice_for_parallel_parsing(&bytes, parts)?
            .len();
        times.push(at.elapsed());
    }
    let (p50, _, max) = percentiles(&mut times);
    eprintln!(
        "split {} bytes into {chunks} chunks × {runs}: p50 {p50:.1} ms, max {max:.1} ms",
        bytes.len()
    );
    Ok(format!(
        "{{\"chunks\": {chunks}, \"parts\": {parts}, \"bytes\": {}, \"runs\": {runs}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}}}",
        bytes.len()
    ))
}

/// Parsing and planning a query without running it, `runs` times: the cost of the parser
/// and the rewrites on large or deeply nested queries. The JSON object of a query in the
/// report, with the plan's size (steps and rewrites) as its counts and no `rows`: no query
/// runs, so there is no answer to count.
pub fn parse_and_plan(
    store: &StoreService,
    name: &str,
    text: &str,
    runs: usize,
) -> Result<(String, f64), Box<dyn std::error::Error>> {
    let mut times = Vec::new();
    let (mut steps, mut rewrites) = (0, 0);
    for _ in 0..runs {
        let at = Instant::now();
        let prepared = PreparedQuery::parse(&crate::request(text))?;
        let plan = store.plan_query(&prepared, &CancellationToken::new())?;
        times.push(at.elapsed());
        steps = plan.steps.len();
        rewrites = plan.rewrites.len();
    }
    let samples: Vec<String> = times
        .iter()
        .map(|t| format!("{:.TIME_DIGITS$}", t.as_secs_f64() * 1e3))
        .collect();
    let (p50, _, max) = percentiles(&mut times);
    println!("{name:<28} parse and plan p50 {p50:.2} ms, {steps} steps, {rewrites} rewrites");
    let json = format!(
        "    {{\n      \"name\": \"{name}\",\n      \"p50_ms\": {p50:.TIME_DIGITS$},\n      \"max_ms\": {max:.TIME_DIGITS$},\n      \"steps\": {steps},\n      \"rewrites\": {rewrites},\n      \"samples_ms\": [{}]\n    }}",
        samples.join(", ")
    );
    Ok((json, p50))
}

/// The store's OWL 2 DL classification (`/classification`), `runs` times on fresh stores'
/// state: the engine that classified, the hierarchy's size, whether it is complete.
pub fn classification(
    store: &StoreService,
    runs: usize,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..runs {
        let at = Instant::now();
        let report = store.classify(&nrese_store::ReadScope::All)?;
        times.push(at.elapsed());
        last = Some(report);
    }
    let report = last.ok_or("--runs must be > 0")?;
    let samples: Vec<String> = times
        .iter()
        .map(|t| format!("{:.TIME_DIGITS$}", t.as_secs_f64() * 1e3))
        .collect();
    let (p50, _, max) = percentiles(&mut times);
    eprintln!(
        "classification ({}): {} subsumptions, {} unsatisfiable, {}, {} reasons it may be incomplete; p50 {p50:.1} ms",
        report.engine,
        report.subsumptions.len(),
        report.unsatisfiable.len(),
        report.consistency.as_str(),
        report.incomplete.len()
    );
    // `consistent` (`null` where undecided) stays for harnesses that check it.
    let consistent = match report.consistency.decided() {
        Some(decided) => decided.to_string(),
        None => "null".to_owned(),
    };
    Ok(format!(
        "{{\"engine\": {:?}, \"subsumptions\": {}, \"unsatisfiable\": {}, \"consistency\": {:?}, \
         \"consistent\": {consistent}, \"incomplete\": {}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \
         \"samples_ms\": [{}]}}",
        report.engine,
        report.subsumptions.len(),
        report.unsatisfiable.len(),
        report.consistency.as_str(),
        report.incomplete.len(),
        samples.join(", ")
    ))
}

/// Read replicas' log shipping (`--replication COMMITS:QUADS`): a durable primary commits
/// COMMITS transactions of QUADS new statements each; then, `runs` times, a fresh durable
/// follower started from the primary's image (taken before those commits) catches up in
/// the server's batches (8 MiB), each read from the primary's feed (`Engine::log_since`)
/// and applied (`Engine::apply_log`). Feed and apply are timed apart, per run; `catch_up`
/// is the peak memory of a run's catch-up (the apply's, with one batch beside it); and
/// `caught_up` whether every follower ended at the primary's revision holding exactly the
/// statements the generator wrote: their decoded set's digest against the generator's own
/// (`content_ok`), computed after the run's timed and measured window.
/// Without background maintenance on either engine: no checkpoint lands in a run.
/// `swap_one` (`--replication-probe swap-one`, for testing that check) has the primary write
/// one statement other than the generator's: the same revision and count, other content,
/// which must make the report ineligible.
pub fn replication(
    spec: &str,
    runs: usize,
    store: Option<&Path>,
    swap_one: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    use nrese_engine::{DurabilityConfig, Engine, EngineConfig, SyncPolicy};
    use nrese_rdf::{GraphName, Literal, NamedNode, Quad};
    let (commits, quads) = spec
        .split_once(':')
        .ok_or(format!("--replication COMMITS:QUADS, not {spec}"))?;
    let (commits, quads): (u64, u64) = (commits.parse()?, quads.parse()?);
    let config = |sync| EngineConfig {
        background_maintenance: false,
        durability: DurabilityConfig {
            sync,
            ..DurabilityConfig::default()
        },
        ..EngineConfig::default()
    };
    let root = match store {
        Some(dir) => tempfile::tempdir_in(dir)?,
        None => tempfile::tempdir()?,
    };
    let (primary_dir, image_dir) = (root.path().join("primary"), root.path().join("image"));
    // The primary's commits are set-up, not measured: buffered.
    let primary = Engine::open(&primary_dir, config(SyncPolicy::OsBuffered))?;
    let quad = |n: u64| {
        Quad::new(
            NamedNode::new_unchecked(format!("http://example.com/s{}", n / 8)),
            NamedNode::new_unchecked(format!("http://example.com/p{}", n % 8)),
            Literal::new_simple_literal(format!("value {n}")),
            GraphName::DefaultGraph,
        )
    };
    let expected = digest(
        std::iter::once(u64::MAX)
            .chain(0..commits * quads)
            .map(|n| quad(n).to_string())
            .collect(),
    );
    let held = |engine: &Engine| contents(&engine.snapshot()).map(digest);
    let mut tx = primary.transaction();
    tx.insert(quad(u64::MAX).as_ref());
    tx.commit()?;
    std::fs::create_dir_all(&image_dir)?;
    primary.write_image(&image_dir)?;
    let started = Instant::now();
    for commit in 0..commits {
        let mut tx = primary.transaction();
        for n in 0..quads {
            let n = commit * quads + n;
            match swap_one && n == 0 {
                // Another value in the statement's place: the same count.
                true => tx.insert(
                    Quad::new(
                        NamedNode::new_unchecked("http://example.com/s0"),
                        NamedNode::new_unchecked("http://example.com/p0"),
                        Literal::new_simple_literal("swapped"),
                        GraphName::DefaultGraph,
                    )
                    .as_ref(),
                ),
                false => tx.insert(quad(n).as_ref()),
            };
        }
        tx.commit()?;
    }
    let commit_s = started.elapsed().as_secs_f64();
    let latest = primary.stats();
    let (mut feed_times, mut apply_times) = (Vec::new(), Vec::new());
    let (mut records, mut bytes, mut caught_up, mut content_ok) = (0usize, 0usize, true, true);
    let mut peaks = Vec::new();
    for run in 0..runs {
        let follower_dir = root.path().join(format!("follower-{run}"));
        std::fs::create_dir_all(&follower_dir)?;
        for entry in std::fs::read_dir(&image_dir)? {
            let entry = entry?;
            std::fs::copy(entry.path(), follower_dir.join(entry.file_name()))?;
        }
        // The follower syncs every commit, as a server's replica does by default.
        let follower = Engine::open(&follower_dir, config(SyncPolicy::EveryCommit))?;
        let phase = crate::Phase::start();
        let caught = catch_up(
            follower.stats().revision,
            latest.revision,
            |at| primary.log_since(at, BATCH_BYTES),
            |batch, at| {
                follower
                    .apply_log(
                        &batch.frames,
                        &batch.expectation(at),
                        &nrese_exec::stop::StopSource::none(),
                    )
                    .map(|applied| applied.revision)
            },
        )?;
        peaks.push(phase.json());
        // After the run's window: what the follower holds, against the generator.
        let reached = follower.stats();
        let same = held(&follower).is_ok_and(|held| held == expected);
        content_ok &= same;
        caught_up &= reached.revision == latest.revision && reached.quads == latest.quads && same;
        (records, bytes) = (caught.records, caught.bytes);
        feed_times.push(caught.feed);
        apply_times.push(caught.apply);
        drop(follower);
        std::fs::remove_dir_all(&follower_dir)?;
    }
    let ms = |times: &[Duration]| -> Vec<String> {
        times
            .iter()
            .map(|t| format!("{:.TIME_DIGITS$}", t.as_secs_f64() * 1e3))
            .collect()
    };
    let (feed_samples, apply_samples) = (ms(&feed_times), ms(&apply_times));
    let (feed_p50, _, _) = percentiles(&mut feed_times);
    let (apply_p50, _, _) = percentiles(&mut apply_times);
    let per_s = |p50_ms: f64| records as f64 / (p50_ms / 1e3).max(1e-9);
    let mib = bytes as f64 / 1048576.0;
    eprintln!(
        "replication {spec}: {records} records ({mib:.1} MiB); feed p50 {feed_p50:.1} ms ({:.0} records/s), \
         apply p50 {apply_p50:.1} ms ({:.0} records/s); caught up: {caught_up}",
        per_s(feed_p50),
        per_s(apply_p50)
    );
    Ok(format!(
        "{{\"commits\": {commits}, \"quads_per_commit\": {quads}, \"records\": {records}, \"frames_mib\": {mib:.3}, \
         \"commit_s\": {commit_s:.3}, \"feed_p50_ms\": {feed_p50:.TIME_DIGITS$}, \"apply_p50_ms\": {apply_p50:.TIME_DIGITS$}, \
         \"feed_records_per_s\": {:.1}, \"apply_records_per_s\": {:.1}, \"caught_up\": {caught_up}, \"content_ok\": {content_ok}, \
         \"feed_samples_ms\": [{}], \"apply_samples_ms\": [{}], \"catch_up\": [{}]}}",
        per_s(feed_p50),
        per_s(apply_p50),
        feed_samples.join(", "),
        apply_samples.join(", "),
        peaks.join(", ")
    ))
}

/// A replica's catch-up batch size: the server's (8 MiB).
pub const BATCH_BYTES: usize = 8 << 20;

/// What a catch-up took: the feed's and the apply's time apart, and the records and frame
/// bytes it carried.
pub struct CatchUp {
    pub feed: Duration,
    pub apply: Duration,
    pub records: usize,
    pub bytes: usize,
}

/// A follower's catch-up from revision `at` to `latest`: each batch read from the primary's
/// feed (`feed(at)`) and applied (`apply(batch, at)`, the revision reached), timed apart.
pub fn catch_up<E: std::error::Error + 'static>(
    mut at: u64,
    latest: u64,
    mut feed: impl FnMut(u64) -> Result<nrese_engine::LogBatch, E>,
    mut apply: impl FnMut(&nrese_engine::LogBatch, u64) -> Result<u64, E>,
) -> Result<CatchUp, Box<dyn std::error::Error>> {
    let mut run = CatchUp {
        feed: Duration::ZERO,
        apply: Duration::ZERO,
        records: 0,
        bytes: 0,
    };
    while at < latest {
        let started = Instant::now();
        let batch = feed(at)?;
        run.feed += started.elapsed();
        let started = Instant::now();
        at = apply(&batch, at)?;
        run.apply += started.elapsed();
        run.records += batch.records;
        run.bytes += batch.frames.len();
    }
    Ok(run)
}

/// Every asserted statement `snapshot` holds, decoded, as N-Quads lines, sorted.
pub fn contents(snapshot: &nrese_engine::Snapshot) -> Result<Vec<String>, String> {
    let mut lines = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|q| {
            snapshot
                .decode_quad(q)
                .map(|q| q.to_string())
                .ok_or_else(|| "a statement doesn't decode".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    lines.sort_unstable();
    Ok(lines)
}

/// The digest of a set of statements: their N-Quads lines, sorted, hashed.
pub fn digest(mut lines: Vec<String>) -> String {
    use sha2::{Digest, Sha256};
    lines.sort_unstable();
    let mut hasher = Sha256::new();
    for line in &lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// How `--upload` sends its file (`--upload-as`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadRoute {
    /// A Graph Store PUT into a named graph.
    GraphStore,
    /// RDF4J's statements Add into three contexts.
    Statements,
    /// An RDF4J transaction's DELETE of the file's statements, put there first.
    Delete,
}

/// An RDF4J transaction's DELETE of `data`, from `graph`, as the server makes it when the
/// body arrives (`http/rdf4j.rs` `removals`).
fn delete_ops(
    data: nrese_store::RdfPayload,
    graph: nrese_rdf::GraphName,
) -> Result<Vec<nrese_store::StatementOp>, Box<dyn std::error::Error>> {
    Ok(vec![nrese_store::StatementOp::remove_patterns(
        data,
        vec![graph],
        false,
    )?])
}

/// The upload path (`--upload FILE`): the file sent along `route` to a fresh in-memory
/// store, `runs` times, each run its own store, through the mutation pipeline as the server
/// applies it (parse, write, commit). The route's times, the last run's peak memory, and
/// the statements the store holds after it (the case's check).
pub fn upload(
    config: &nrese_store::StoreConfig,
    file: &Path,
    format: nrese_store::GraphResultFormat,
    route: UploadRoute,
    runs: usize,
) -> Result<String, Box<dyn std::error::Error>> {
    use nrese_store::{
        GraphTarget, GraphWriteRequest, RdfPayload, ReadContext, StatementOp, StatementPattern,
        StatementsRequest,
    };
    const GRAPH: &str = "urn:perf-lab:upload";
    let graph = || nrese_rdf::NamedNode::new_unchecked(GRAPH);
    let payload = std::fs::read(file)?;
    let data = || RdfPayload {
        payload: payload.clone().into(),
        format,
        base_iri: None,
    };
    let put = || {
        MutationCommand::GraphWrite(GraphWriteRequest {
            target: GraphTarget::NamedGraph(GRAPH.to_owned()),
            format,
            base_iri: None,
            payload: payload.clone().into(),
            replace: true,
        })
    };
    let (mut times, mut statements, mut peak) = (Vec::new(), 0, String::from("null"));
    for _ in 0..runs.max(1) {
        let store = Arc::new(StoreService::new(config.clone())?);
        let pipeline = MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(nrese_reasoner::ReasonerService::new(Default::default())),
        );
        let apply = |command| pipeline.apply(command, &Requester::all(), &MutationTicket::new());
        if route == UploadRoute::Delete {
            // The statements to delete, put there first (not timed).
            apply(put())?;
        }
        let phase = crate::Phase::start();
        let started = Instant::now();
        match route {
            UploadRoute::GraphStore => drop(apply(put())?),
            // RDF4J's `/statements` with three `context` parameters: each statement into
            // three graphs.
            UploadRoute::Statements => {
                let contexts = (0..3)
                    .map(|i| nrese_rdf::NamedNode::new_unchecked(format!("{GRAPH}:{i}")).into())
                    .collect();
                let add = StatementOp::Add {
                    data: data(),
                    contexts,
                };
                drop(apply(MutationCommand::Statements(StatementsRequest::new(
                    vec![add],
                )))?);
            }
            // An RDF4J transaction's DELETE of the statements in the graph: its arrival, a
            // read inside the transaction (its pending operations applied), its commit.
            UploadRoute::Delete => {
                let request = StatementsRequest::new(delete_ops(data(), graph().into())?);
                store.count(
                    &ReadContext {
                        pending: Some(&request),
                        ..ReadContext::all()
                    },
                    &StatementPattern::default(),
                )?;
                drop(apply(MutationCommand::Statements(request))?);
            }
        }
        times.push(started.elapsed());
        peak = phase.json();
        statements = store.count(&ReadContext::all(), &StatementPattern::default())?;
    }
    let runs = times.len();
    let (p50, _, max) = percentiles(&mut times);
    let min = times.first().map_or(0.0, |t| t.as_secs_f64() * 1e3);
    Ok(format!(
        "{{\"p50_ms\": {p50:.TIME_DIGITS$}, \"min_ms\": {min:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \"runs\": {runs}, \"statements\": {statements}, \"bytes\": {}, \"memory\": {peak}}}",
        payload.len()
    ))
}

/// `commits`' readings of what a writer waits for.
#[cfg(test)]
mod commit_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    use nrese_store::{
        MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest,
        StoreConfig, StoreService,
    };

    use super::{agreed, rows, spawn_readers};

    const EX: &str = "http://example.org/fast/";

    /// `updates`, one commit each, on an empty store under `mode`, `query` read after each: the
    /// report's sections.
    fn run(
        name: &str,
        mode: ReasoningMode,
        updates: &[String],
        query: Option<String>,
    ) -> serde_json::Value {
        let store = StoreService::new(StoreConfig::in_memory()).expect("an in-memory store");
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
        let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(reasoner));
        let file = std::env::temp_dir().join(format!("nrese-{name}-{}.ru", std::process::id()));
        std::fs::write(&file, updates.join("\n")).expect("the updates written");
        let queries: Vec<String> = query.into_iter().collect();
        let first_read = !queries.is_empty();
        let measured = super::commits(
            &pipeline,
            &file,
            (&["q".to_owned()], &queries),
            0,
            first_read,
            None,
            None,
        );
        std::fs::remove_file(&file).expect("the updates removed");
        let sections = measured.expect("measured").into_iter();
        let section = |json: String| serde_json::from_str(&json).expect("a JSON object");
        sections
            .map(|(name, json)| (name.to_owned(), section(json)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    #[test]
    fn the_first_read_after_each_commit_sees_that_commit_and_its_inferences() {
        let (sub, member) = (
            "<http://www.w3.org/2000/01/rdf-schema#subPropertyOf>",
            format!("<{EX}memberOf>"),
        );
        let sections = run(
            "first-read",
            ReasoningMode::Owl2Rl,
            &[
                format!(
                    "INSERT DATA {{ {member} {sub} <{EX}worksWith> . <{EX}x> {member} <{EX}d> }}"
                ),
                format!("INSERT DATA {{ <{EX}y> {member} <{EX}d> }}"),
                format!("DELETE DATA {{ <{EX}x> {member} <{EX}d> }}"),
            ],
            Some(format!("SELECT ?x WHERE {{ ?x <{EX}worksWith> <{EX}d> }}")),
        );
        let reads = &sections["first_reads"];
        assert_eq!(reads["reads"], 3, "one read after each commit");
        // One member, two, then one again. The halves apart: a read from before its commit finds
        // fewer rows after an adding commit and more after a removing one, so a sum can hide it.
        assert_eq!(reads["rows_after_adding"], 1 + 2);
        assert_eq!(reads["rows_after_removing"], 1);
        assert_eq!(reads["samples_ms"].as_array().map(Vec::len), Some(3));
        // The same query once more after each, on the same revision: the same rows.
        assert_eq!(reads["again_reads"], 3);
        assert_eq!(reads["again_rows"], 1 + 2 + 1);
        assert!(reads["again_p50_ms"].is_number(), "{reads}");
        assert_eq!(sections["commits"]["commits"], 3);
    }

    /// Two readers of a query: the fewest and the most rows of either. Then rows out of objects, for
    /// one variable, two, a query of none by name, and an answer in which a row lacks a value.
    #[test]
    fn the_readers_fewest_and_most_rows_are_kept() {
        let mut seen = super::Reads::of(1);
        seen.saw(0, (803, 843));
        seen.saw(0, (801, 803));
        assert_eq!(seen.objects, [(801, 843)]);
        let one = "SELECT ?s WHERE { ?s ?p ?o }";
        assert_eq!((rows(one, 801), rows(one, 843)), (Some(399), Some(420)));
        assert_eq!(rows("SELECT ?s ?o WHERE { ?s ?p ?o }", 9), Some(2));
        assert_eq!(rows("SELECT * WHERE { ?s ?p ?o }", 9), None);
        assert_eq!((rows(one, 804), rows(one, 2)), (None, None));
        assert_eq!(rows("SELECT (COUNT(?s) AS ?n) WHERE { ?s ?p ?o }", 5), None);
    }

    /// What the readers found themselves, apart from the lab's own reads: a store of three statements.
    #[test]
    fn a_reader_s_own_answers_are_counted() {
        let store = StoreService::new(StoreConfig::in_memory()).expect("an in-memory store");
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
        let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(reasoner));
        let insert = format!("INSERT DATA {{ <{EX}a> <{EX}p> <{EX}b>, <{EX}c>, <{EX}d> }}");
        let insert = MutationCommand::Update(SparqlUpdateRequest::new(insert));
        pipeline
            .apply(insert, &Requester::all(), &MutationTicket::new())
            .expect("inserted");
        let queries = ["SELECT ?o WHERE { ?s ?p ?o }".to_owned()];
        let mut reads = super::Reads::of(1);
        while reads.times.is_empty() {
            let stop = Arc::new(AtomicBool::new(false));
            let readers = spawn_readers(pipeline.store(), &queries, 2, &stop);
            std::thread::sleep(Duration::from_millis(5));
            stop.store(true, Ordering::Relaxed);
            reads.add(super::join_readers(readers, 1).expect("the readers' reads"));
        }
        let (least, most) = reads.objects[0];
        assert_eq!(
            (rows(&queries[0], least), rows(&queries[0], most)),
            (Some(3), Some(3))
        );
    }

    #[test]
    fn a_counted_statement_that_a_read_does_not_find_ends_the_run() {
        assert_eq!(agreed(6, 6), Ok(6));
        assert!(agreed(6, 7).is_err());
        assert!(agreed(7, 6).is_err());
    }

    #[test]
    fn the_statements_are_counted_after_the_adding_commits_and_after_the_last() {
        // Added and removed again: a lost insert and its lost delete leave no trace at the end, so
        // the count between them shows it. What was there before, and stays, counts in both.
        let said = |verb: &str, s: u64| format!("{verb} DATA {{ <{EX}s{s}> <{EX}p> 1, 2 }}");
        let all = [
            said("INSERT", 0),
            said("INSERT", 1),
            said("INSERT", 2),
            said("DELETE", 1),
            said("DELETE", 2),
        ];
        for (updates, adding, last) in [(&all[..], 6, 2), (&all[..3], 6, 6), (&all[..4], 6, 4)] {
            let commits = &run("counted", ReasoningMode::Disabled, updates, None)["commits"];
            let n = updates.len();
            assert_eq!(commits["commits"], n);
            assert_eq!(commits["statements_after_adding"], adding, "of {n}");
            assert_eq!(commits["statements_after"], last, "of {n}");
        }
        // The lab's own two reads, where no reader ran: all that was added, and what is left.
        let query = Some("SELECT ?s ?o WHERE { ?s ?p ?o }".to_owned());
        let commits = &run("read", ReasoningMode::Disabled, &all, query)["commits"];
        assert_eq!(
            commits["read_rows"]["q"],
            serde_json::json!({"least": 2, "most": 6})
        );
        // A query that computes its value has no rows to count, and nothing is read for it.
        let query = Some("SELECT (COUNT(?s) AS ?n) WHERE { ?s ?p ?o }".to_owned());
        let commits = &run("computed", ReasoningMode::Disabled, &all, query)["commits"];
        assert_eq!(commits["read_rows"], serde_json::json!({}));
        // Under rules the closure is checked instead.
        let commits = &run("uncounted", ReasoningMode::Owl2Rl, &all, None)["commits"];
        assert_eq!(commits["commits"], 5);
        assert!(commits["statements_after_adding"].is_null());
        assert!(commits["statements_after"].is_null());
        assert!(commits["read_rows"].is_null());
    }

    #[test]
    fn a_refused_commit_s_time_is_its_own_reading_and_no_commit_s() {
        let disjoint = "<http://www.w3.org/2002/07/owl#disjointWith>";
        let sections = run(
            "refused",
            ReasoningMode::Owl2Rl,
            &[
                format!("INSERT DATA {{ <{EX}A> {disjoint} <{EX}B> . <{EX}x> a <{EX}A> }}"),
                format!("INSERT DATA {{ <{EX}x> a <{EX}B> }}"),
            ],
            None,
        );
        let commits = &sections["commits"];
        assert!(commits["error"].is_string(), "the second commit is refused");
        assert_eq!(commits["commits"], 1, "a refused commit is no commit");
        assert_eq!(commits["samples_ms"].as_array().map(Vec::len), Some(1));
        let refused = commits["refused_ms"].as_f64();
        assert!(refused.is_some_and(|ms| ms > 0.0), "{refused:?}");
    }
}

/// Spec: the value that a share of the times doesn't exceed, whatever order they come in.
#[test]
fn percentiles_are_of_the_sorted_times() {
    let mut times: Vec<_> = (1..=101).rev().map(Duration::from_secs).collect();
    assert_eq!(percentiles(&mut times), (51e3, 100e3, 101e3));
    assert_eq!(at_share(&times, 0.95), 96e3);
    assert_eq!(percentiles(&mut []), (0.0, 0.0, 0.0));
}

/// `parse_and_plan`'s query object: the plan's counts and no `rows`, since no query runs (the
/// gate would compare rows as an answer).
#[cfg(test)]
mod parse_only_tests {
    use nrese_store::{StoreConfig, StoreService};

    #[test]
    fn a_parse_only_query_reports_its_plan_s_counts_and_no_rows() {
        let store = StoreService::new(StoreConfig::in_memory()).expect("an in-memory store");
        let (json, _) = super::parse_and_plan(&store, "all", "SELECT * WHERE { ?s ?p ?o }", 1)
            .expect("planned");
        let query: serde_json::Value = serde_json::from_str(&json).expect("a JSON object");
        assert_eq!(query.get("rows"), None, "rows of a query that never ran");
        assert!(query["steps"].as_u64().is_some(), "the plan's steps");
    }
}

#[cfg(test)]
mod read_tests {
    /// Spec: `--read` reads the whole file by its ending, `runs` times, and a statement it can't
    /// read fails the run instead of being passed over.
    #[test]
    fn a_file_is_read_whole_or_not_measured() {
        let dir = tempfile::tempdir().expect("a directory");
        let read = |name: &str, text: &str| {
            let file = dir.path().join(name);
            std::fs::write(&file, text).expect("written");
            super::read(&file, 3).map_err(|e| e.to_string())
        };
        let two = read("two.nt", "<e:a> <e:p> <e:b> .\n<e:b> <e:p> <e:c> .\n").expect("read");
        let two: serde_json::Value = serde_json::from_str(&two).expect("a JSON object");
        assert_eq!((&two["quads"], &two["runs"]), (&2.into(), &3.into()));
        assert!(read("bad.nt", "<e:a> <e:p> <e:b> .\n<e:b> nonsense\n").is_err());
        assert!(read("two.unknown", "").is_err());
    }
}

/// What proves that the SHACL gate did what `--shacl-gate` says.
#[cfg(test)]
mod gate_tests {
    use std::sync::Arc;

    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    use nrese_store::{MutationPipeline, ShaclGate, StoreConfig, StoreService};

    const SHAPES: &str = "PREFIX sh: <http://www.w3.org/ns/shacl#>
        <e:S> a sh:NodeShape ; sh:targetClass <e:Person> ;
            sh:property [ sh:path <e:name> ; sh:minCount 1 ] .";
    const TWO: &str = "INSERT DATA { <e:a> <e:note> 1 }\nINSERT DATA { <e:a> <e:name> \"b\" }\n";
    const NAMELESS: &str = "INSERT DATA { <e:new> a <e:Person> }";

    /// The report's `gate` after `commits` on a store of one person and `more`, asked with `probe`:
    /// a flag and its update.
    fn gate(
        name: &str,
        policy: &str,
        more: &str,
        commits: &str,
        probe: (&str, &str),
    ) -> serde_json::Value {
        let dir = std::env::temp_dir().join(format!("nrese-gate-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let person = "<e:a> a <e:Person> ; <e:name> \"a\" .";
        let files = [
            ("--load", "data.ttl", format!("{person} {more}")),
            ("--shapes", "shapes.ttl", SHAPES.to_owned()),
            ("--commits", "commits.ru", commits.to_owned()),
            (probe.0, "probe.ru", probe.1.to_owned()),
        ];
        let mut raw = ["--runs", "1", "--shacl-gate", policy]
            .map(str::to_owned)
            .to_vec();
        for (flag, file, text) in files {
            std::fs::write(dir.join(file), text).expect("written");
            raw.extend([flag.to_owned(), dir.join(file).display().to_string()]);
        }
        let mut report = crate::Report::default();
        let ended = crate::parse_args(raw)
            .and_then(|args| crate::run(&args, &mut report).map_err(|e| e.to_string()));
        std::fs::remove_dir_all(&dir).expect("removed");
        assert_eq!(ended, Ok(()));
        let gate = report.sections.iter().find(|(name, _)| *name == "gate");
        serde_json::from_str(&gate.expect("the gate's section").1).expect("JSON")
    }

    const REFUSED: (&str, &str) = ("--gate-probe", NAMELESS);
    const PASSES: (&str, &str) = ("--gate-passes", NAMELESS);
    const OLD: &str = "<e:old> a <e:Person> .";

    /// The commit that switches the one shape off.
    fn switched_off() -> String {
        let graph = nrese_store::DEFAULT_SHAPES_GRAPH;
        let off = "<http://www.w3.org/ns/shacl#deactivated> true";
        format!("INSERT DATA {{ GRAPH <{graph}> {{ <e:S> {off} }} }}")
    }

    /// Spec: the proof holds when every commit was checked with the gate on, but for the one that
    /// switches the last shape off and says so by its receipt, and none with it off,
    /// when the gate refuses an update that violates a shape at its node, or lets it through where
    /// it is off or the commits switched the shape off, and when a validation of the whole store
    /// finds after the commits exactly what it found before, an old violation included.
    #[test]
    fn the_proof_holds_for_what_the_gate_should_do() {
        let touched = "INSERT DATA { <e:old> <e:note> 1 }\nINSERT DATA { <e:old> <e:note> 2 }";
        let off = switched_off();
        for (name, policy, more, commits, probe, seen) in [
            ("on", "enforce", "", TWO, REFUSED, (2, 2, 0)),
            ("off", "off", "", TWO, REFUSED, (2, 0, 0)),
            ("old", "enforce", OLD, touched, REFUSED, (2, 2, 1)),
            ("switched", "enforce", "", off.as_str(), PASSES, (1, 0, 0)),
        ] {
            let gate = gate(name, policy, more, commits, probe);
            assert_eq!(gate["proof"], "held", "{name}: {gate}");
            let counts = ["commits", "checked", "results"].map(|count| gate[count].as_u64());
            assert_eq!(counts, [Some(seen.0), Some(seen.1), Some(seen.2)], "{name}");
        }
    }

    /// Spec: over a store without receipts the proof never holds. It says so, and names the points
    /// that failed where any did; that no commit is known to be checked is none of them.
    #[test]
    fn a_store_without_receipts_is_never_proven() {
        assert_eq!(super::verdict(&[], true), "held");
        assert!(super::verdict(&[], false).starts_with("no receipts: "));
        for kept in [true, false] {
            assert_eq!(super::verdict(&["2 it".into()], kept), "failed: 2 it");
        }
        let store = StoreService::new(StoreConfig::in_memory()).expect("an in-memory store");
        let rules = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
        let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(rules));
        let on = ShaclGate::Enforce(nrese_store::GateSeverity::Violation);
        for (moved, first) in [(2, "failed: 2 the update"), (1, "failed: 1 the receipts")] {
            let receipts = super::Receipts {
                commits: 2,
                moved,
                ..Default::default()
            };
            let gate = super::gate(&pipeline, on, &receipts, None, [None, None]);
            let gate = gate.expect("measured");
            assert!(gate.contains(first), "{gate}");
        }
    }

    /// Spec: an update that changes nothing is no commit, and the gate isn't asked about it. The
    /// proof fails at the point that rests on it, whether the gate is on or off.
    #[test]
    fn an_update_that_changes_nothing_proves_nothing() {
        let twice = "INSERT DATA { <e:a> <e:note> 1 }\n".repeat(2);
        let there = "INSERT DATA { <e:a> <e:name> \"a\" }";
        let proofs = [
            ("twice-on", "enforce", twice.as_str(), REFUSED),
            ("twice-off", "off", twice.as_str(), REFUSED),
            ("probe", "off", TWO, ("--gate-probe", there)),
            ("passes", "enforce", TWO, ("--gate-passes", there)),
        ]
        .map(|(name, policy, commits, probe)| {
            let gate = gate(name, policy, "", commits, probe);
            let proof = gate["proof"].as_str().expect("text");
            proof.chars().take("failed: 1".len()).collect::<String>()
        });
        assert_eq!(proofs, ["failed: 1", "failed: 1", "failed: 2", "failed: 2"]);
    }

    /// Spec: a proof that fails says which point did; that the last shape is gone is a failure where
    /// the run doesn't say that its commits change the shapes.
    #[test]
    fn a_proof_that_fails_names_the_point() {
        let harmless = ("--gate-probe", "INSERT DATA { <e:a> <e:note> 2 }");
        let elsewhere = "INSERT DATA { <e:a> <e:note> 2 . <e:new> a <e:Person> }";
        let nameless = NAMELESS.replace("new", "newer");
        let off = switched_off();
        for (name, policy, commits, probe, point) in [
            ("harmless", "enforce", TWO, harmless, "2 the update"),
            (
                "elsewhere",
                "enforce",
                TWO,
                ("--gate-probe", elsewhere),
                "2 the update",
            ),
            ("still-on", "enforce", TWO, PASSES, "2 the update"),
            ("gone", "enforce", off.as_str(), REFUSED, "1 the receipts"),
            ("violated", "off", nameless.as_str(), REFUSED, "3 the data"),
        ] {
            let gate = gate(name, policy, "", commits, probe);
            let proof = gate["proof"].as_str().expect("text");
            assert!(
                proof.starts_with(&format!("failed: {point}")),
                "{name}: {proof}"
            );
        }
        let store = StoreService::new(StoreConfig::in_memory()).expect("an in-memory store");
        let rules = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
        let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(rules));
        let receipts = super::Receipts {
            commits: 2,
            moved: 2,
            checked: 1,
            kept: true,
            ..Default::default()
        };
        let gate = super::gate(&pipeline, ShaclGate::Off, &receipts, None, [None, None])
            .expect("measured");
        assert!(gate.contains("failed: 1 the receipts"), "{gate}");
    }
}
