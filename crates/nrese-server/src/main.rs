use anyhow::{Context, Result};
use axum::serve::ListenerExt;
use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_store::{
    BulkLoadRequest, CancellationToken, GraphResultFormat, GraphTarget, LoadProgress,
    SolutionsResultFormat, SparqlQueryRequest, StoreService, WriteEffect,
};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use nrese_server::ai::AiSuggestionService;
use nrese_server::{
    AppState, CliCommand, CliConfig, LoadCommand, PrintQueryCommand, QueryCommand, ServerConfig,
    build_app,
};

/// mimalloc (Pf7a): 7-20% faster query sets and 30% faster bulk loads than the system
/// allocator in the perf lab (benches/baselines/perf-lab/2026-09-27-r198-*).
#[cfg(not(any(system_alloc, alloc_profile)))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// `RUSTFLAGS="--cfg system_alloc"`: the system allocator, to compare (with `alloc_profile`
/// too: the system allocator, counted).
#[cfg(all(system_alloc, alloc_profile))]
#[global_allocator]
static GLOBAL: nrese_exec::heap::Counting<std::alloc::System> =
    nrese_exec::heap::Counting(std::alloc::System);

/// `RUSTFLAGS="--cfg alloc_profile"`: mimalloc with every allocation counted, so /metrics
/// shows the bytes the program holds beside what the process holds (soak runs: growth
/// that is the program's, or the allocator's). The counting slows allocation-heavy work.
#[cfg(all(alloc_profile, not(system_alloc)))]
#[global_allocator]
static GLOBAL: nrese_exec::heap::Counting<mimalloc::MiMalloc> =
    nrese_exec::heap::Counting(mimalloc::MiMalloc);

fn main() -> Result<()> {
    // Built for a CPU with more than this one has (NRESE_TARGET_CPU): stop here, with the
    // reason, before any code compiled for that CPU runs (the async runtime is built after
    // this), not on an illegal instruction later.
    nrese_store::cpu::exit_if_missing();
    // `--version`, alone: the version and the revision the build was given, nothing else
    // started; an output that can't be written is an error, as for every command.
    let mut arguments = std::env::args_os().skip(1);
    if arguments
        .next()
        .is_some_and(|argument| argument == "--version")
    {
        if let Some(argument) = arguments.next() {
            anyhow::bail!("unsupported argument: {:?}", argument);
        }
        use std::io::Write as _;
        let version = env!("CARGO_PKG_VERSION");
        let mut out = std::io::stdout().lock();
        match nrese_server::build_revision() {
            Some(revision) => writeln!(out, "nrese-server {version} {revision}")?,
            None => writeln!(out, "nrese-server {version}")?,
        }
        out.flush()?;
        return Ok(());
    }
    // What threads freed goes back to the system after bulk loads and reasoning.
    // SAFETY: mimalloc's `mi_collect` may be called at any time, from any thread.
    nrese_store::set_memory_release(|force| unsafe { libmimalloc_sys::mi_collect(force) });
    // Every thread that parses or runs a query or an update has the product's stack
    // (`threads`): the parallel pool's, the async runtime's, and, for every command but
    // `serve`, the one the command runs on in place of this one, whose stack is the operating
    // system's. `serve` blocks on its runtime from this thread: it parses no query here (its
    // requests are parsed and run on the runtime's threads, the store's open parses its kept
    // shapes and pinned queries on a thread of its own), and what its start allocates stays
    // with this thread's heap, where the requests' frees can be reused.
    let stack = nrese_server::threads::QUERY_STACK;
    let start = move || {
        let runtime =
            nrese_server::threads::runtime(stack).context("starting the async runtime failed")?;
        // `.env` after the async runtime and before the parallel pool, each as it was: the
        // runtime takes no setting from it (TOKIO_WORKER_THREADS), the pool does
        // (RAYON_NUM_THREADS).
        let _ = dotenvy::dotenv();
        nrese_server::threads::start_parallel_pool(stack)
            .context("starting the parallel pool failed")?;
        let result = runtime.block_on(run());
        // After a stop, work a drain cut short (a long query on a blocking thread) isn't
        // waited for: the process ends as on a kill, and every acknowledged commit is
        // already synced.
        runtime.shutdown_timeout(std::time::Duration::from_secs(1));
        result
    };
    // Which command, only to choose the thread: run() reads the command line again and
    // reports what doesn't parse.
    let serves =
        CliConfig::from_args(std::env::args_os()).is_ok_and(|cli| cli.command == CliCommand::Serve);
    if serves {
        start()
    } else {
        nrese_server::threads::on_thread(stack, start)
            .context("starting the commands' thread failed")?
    }
}

/// How long the requests in flight may finish after a stop signal, leaving the rest of
/// [`STOP_DEADLINE`] for the replica's follower and the store to close.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// The whole stop's bound, from the signal: inside the 10 s a container runtime
/// (`docker stop`) waits before it kills, with room for the process to end.
const STOP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(8);

#[test]
fn the_stop_deadline_fits_inside_docker_stop() {
    assert!(STOP_DEADLINE < std::time::Duration::from_secs(10));
    #[cfg(all(debug_assertions, feature = "fault-points"))]
    if std::env::var_os("NRESE_TEST_STOP_DEADLINE_MS").is_some() {
        eprintln!("skipping the default deadline check: NRESE_TEST_STOP_DEADLINE_MS is set");
        return;
    }
    assert_eq!(stop_deadline(), STOP_DEADLINE);
}

fn stop_deadline() -> std::time::Duration {
    #[cfg(all(debug_assertions, feature = "fault-points"))]
    if let Some(ms) = std::env::var("NRESE_TEST_STOP_DEADLINE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return std::time::Duration::from_millis(ms);
    }
    STOP_DEADLINE
}

/// What a stop under way waits for: an index into [`STOP_STEPS`], for the line the deadline
/// logs.
static STOP_STEP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const STOP_STEPS: [&str; 3] = [
    "the requests in flight",
    "the replica's follower",
    "the store's close (a checkpoint or merge in progress)",
];

fn stop_step(step: usize) {
    STOP_STEP.store(step, std::sync::atomic::Ordering::SeqCst);
}

/// A close that takes long (a checkpoint of a large store), for the stop deadline's test:
/// `NRESE_TEST_HOLD_CLOSE_MS` in a debug build with the test hooks enabled.
fn hold_the_close_for_a_test() {
    #[cfg(all(debug_assertions, feature = "fault-points"))]
    if let Some(ms) = std::env::var("NRESE_TEST_HOLD_CLOSE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// The stop's deadline: a thread made before the server serves (it doesn't serve without
/// one), armed by the signal. At [`STOP_DEADLINE`] after it, if the stop hasn't ended the
/// process, it ends it with code 0, as a kill would, saying what the stop still waited
/// for. What is left is abandoned: every acknowledged commit is synced, and the next open
/// recovers from the checkpoint and the log.
struct StopDeadline(std::sync::mpsc::Sender<&'static str>);

impl StopDeadline {
    fn start() -> std::io::Result<Self> {
        let (arm, armed) = std::sync::mpsc::channel::<&'static str>();
        std::thread::Builder::new()
            .name("nrese-stop-deadline".to_owned())
            .spawn(move || {
                // Never armed: the server ended without a signal.
                let Ok(signal) = armed.recv() else { return };
                let deadline = stop_deadline();
                std::thread::sleep(deadline);
                let step = STOP_STEP.load(std::sync::atomic::Ordering::SeqCst);
                let waiting_for = STOP_STEPS[step.min(STOP_STEPS.len() - 1)];
                // The line on a thread of its own, given a moment: a log reader that stopped
                // reading can't hold the end.
                let _ = std::thread::Builder::new().spawn(move || {
                    tracing::warn!(
                        signal,
                        seconds = deadline.as_secs(),
                        waiting_for,
                        "nrese-server stop deadline reached: ending the process"
                    );
                });
                std::thread::sleep(std::time::Duration::from_millis(200));
                end_now();
            })?;
        Ok(Self(arm))
    }

    /// Starts the deadline: the stop has begun.
    fn arm(&self, signal: &'static str) {
        let _ = self.0.send(signal);
    }
}

/// Ends the process at once with code 0, as a kill would: no exit handlers, no destructors,
/// nothing that could wait.
fn end_now() -> ! {
    #[cfg(unix)]
    // SAFETY: `_exit` takes no pointers and only ends the process.
    unsafe {
        libc::_exit(0)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the current process's pseudo-handle, which needs no closing.
        unsafe {
            TerminateProcess(GetCurrentProcess(), 0);
        }
        // Not reached: the process ends in `TerminateProcess`.
        std::process::abort()
    }
}

/// The stop signals, listened for from the call on: SIGTERM (`docker stop`, systemd,
/// Kubernetes) and SIGINT (ctrl-c). Resolves to the one that came first.
#[cfg(unix)]
fn stop_signals() -> std::io::Result<impl std::future::Future<Output = &'static str>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        }
    })
}

/// The stop signal on Windows: ctrl-c in the server's console.
#[cfg(windows)]
fn stop_signals() -> std::io::Result<impl std::future::Future<Output = &'static str>> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        ctrl_c.recv().await;
        "ctrl-c"
    })
}

async fn run() -> Result<()> {
    let cli = CliConfig::from_args(std::env::args_os())?;
    init_tracing(&cli.command);

    if let CliCommand::Convert(convert) = &cli.command {
        let statements = nrese_store::convert_file(&convert.input, &convert.output)
            .with_context(|| format!("converting {}", convert.input.display()))?;
        tracing::info!(statements, output = %convert.output.display(), "converted");
        return Ok(());
    }
    if cli.command == CliCommand::ConfigSchema {
        println!(
            "{}",
            serde_json::to_string_pretty(&nrese_server::config::settings::schema())?
        );
        return Ok(());
    }
    if let CliCommand::PrintQuery(print) = &cli.command
        && !print.schema.is_empty()
    {
        // Against the schema files alone: no configured store.
        let store = StoreService::new(nrese_store::StoreConfig::in_memory())?;
        bulk_load(
            &store,
            LoadCommand {
                files: print.schema.clone(),
                ..LoadCommand::default()
            },
            &LoadProgress::default(),
        )?;
        return print_query(&store, print.clone(), false);
    }
    let config = ServerConfig::load_with(cli.config_path.as_deref(), &cli.overrides)?;
    if matches!(&cli.command, CliCommand::Load(_)) {
        config.store.check_bulk_load()?;
        nrese_store::image_backup::check_marks(&config.store.data_dir)?;
    }
    config.install_process_memory_policy()?;
    config.install_process_settings()?;
    // The default repository's settings as changed through the engine API (kept in the data
    // directory) are in effect for it: its reasoning and its store's modes. The configured
    // reasoning stays the server's, for the repositories that name none.
    let default =
        nrese_server::repositories::Effective::of_default(&config.store, &config.reasoner)
            .map_err(|error| anyhow::anyhow!(error))?;
    let default_reasoner = default
        .reasoning
        .clone()
        .unwrap_or_else(|| config.reasoner.clone());
    if default.reasoning.is_some() {
        tracing::info!(
            reasoning = ?default_reasoner.mode(),
            "the default repository's stored settings choose its reasoning"
        );
    }
    if cli.command == CliCommand::CheckConfig {
        // Loading validated everything; show what takes effect. `reasoner.mode` is the
        // server's, for the repositories that name none; the default repository's own, if its
        // stored settings choose one, is its line.
        print!("{}", config.summary());
        if default.reasoning.is_some() {
            println!(
                "default repository reasoning: {} (its stored settings)",
                default_reasoner.mode().as_str()
            );
        }
        println!("cpu: {}", nrese_store::cpu::summary());
        println!("configuration is valid");
        return Ok(());
    }
    if let CliCommand::PruneArchive(Some(revision)) = cli.command {
        let archive = config.store.data_dir.join("wal-archive");
        let removed = nrese_store::prune_wal_archive(&archive, revision)
            .with_context(|| format!("pruning {}", archive.display()))?;
        tracing::info!(removed, revision, archive = %archive.display(), "archive pruned");
        return Ok(());
    }
    if let CliCommand::Restore(restore) = &cli.command {
        let (manifest, revision, report) = nrese_store::restore_until_within(
            &restore.backup,
            &config.store.data_dir,
            &restore.wal,
            restore.until_revision,
            restore.until_time,
            config.store.compaction_memory(),
        )
        .with_context(|| format!("restoring {}", restore.backup.display()))?;
        tracing::info!(
            image_revision = manifest.revision,
            revision,
            stopped_at = ?report.stop,
            latest_commit_micros = ?report.latest_commit_micros,
            data_dir = %config.store.data_dir.display(),
            "restored"
        );
        return Ok(());
    }
    if cli.command == CliCommand::Serve {
        // First of all: the repository isn't changed before the server's own store is known to
        // be that, which its directory then says.
        nrese_store::SystemStore::check_beside(&config.store)?;
    }
    let replica = config.store.replica;
    if replica && cli.command == CliCommand::Serve {
        // A replica's start: the primary's image, if the data directory holds no store.
        if let Some(revision) =
            nrese_server::replication::bootstrap(&config.replication, &config.store.data_dir)
                .await
                .context("starting the replica from its primary's image")?
        {
            tracing::info!(revision, primary = ?config.replication.primary, "replica started from an image");
        }
    }
    // The role is the store's before it opens: a replica takes no certificate at its open.
    let only_reads = matches!(
        &cli.command,
        CliCommand::Backup(_) | CliCommand::PrintQuery(_)
    );
    let store = StoreService::new(nrese_store::StoreConfig {
        format: match only_reads {
            true => nrese_store::StoreFormat::AsFound,
            false => config.store.format,
        },
        rules_name_untagged: default_reasoner.names_untagged() || config.reasoner.names_untagged(),
        ..config.store.clone()
    })?;
    if only_reads {
        let held = store.untagged_language_strings();
        if held > 0 {
            eprintln!(
                "this store has {held} literals of a form RDF doesn't have, language strings \
                 without a language: open it once for writing to convert them (a replica takes \
                 that from its primary, and a store whose rules name one keeps them)"
            );
        }
    }
    default.apply(&store);
    if let CliCommand::Backup(dir) = &cli.command {
        let manifest = store
            .backup_image(dir)
            .with_context(|| format!("backing up into {}", dir.display()))?;
        tracing::info!(
            revision = manifest.revision,
            quads = manifest.quads,
            bytes = manifest.bytes,
            dir = %dir.display(),
            "backed up"
        );
        return Ok(());
    }
    let program = default_reasoner.materialised_program();
    if let CliCommand::Query(query) = cli.command {
        bring_inferences_up_to_date(&store, &default_reasoner)?;
        // A replica's marker is left from a start as a primary: one not for the configured
        // rules vouches for a closure they don't make. Here, not in the shared arm: the
        // server's start goes on to apply the primary's rebuild.
        let stale = replica
            && store.reasoning_state().is_some()
            && program
                .as_ref()
                .is_none_or(|p| !store.reasoning_is_current(p));
        anyhow::ensure!(
            !stale,
            "this replica's inferences were reasoned under other rules or semantics: rebuild \
             its primary and re-bootstrap it into an empty data directory, or query its server"
        );
        return query_once(&store, query);
    }
    if let CliCommand::PrintQuery(print) = cli.command {
        // Its schema and its equality check read the asserted statements alone: no
        // inference to bring up to date.
        let ql_without_basis = program.as_ref().and_then(|program| program.base())
            == Some(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
            && store.reasoning_state().is_none();
        return print_query(&store, print, ql_without_basis);
    }
    if let CliCommand::Load(load) = cli.command {
        load_and_settle(&store, load, program.as_ref())?;
        // The planner's statistics belong to the loaded store: built here, saved beside
        // the checkpoint, read by the server at its first query.
        let started = std::time::Instant::now();
        store.prepare_statistics();
        tracing::info!(
            ms = started.elapsed().as_millis() as u64,
            "planner statistics prepared"
        );
        return Ok(());
    }
    bring_inferences_up_to_date(&store, &default_reasoner)?;
    if config.store.federation.enabled() {
        let client = nrese_server::federation::HttpServiceClient::new(
            config.store.federation.clone(),
            tokio::runtime::Handle::current(),
        )?;
        store.set_service_client(std::sync::Arc::new(client));
        tracing::info!(allow = ?config.store.federation.allow, "SERVICE may call these endpoints");
    }
    let reasoner = ReasonerService::new(config.reasoner.clone());
    let ai = AiSuggestionService::new(config.ai.clone())?;
    let ontology_path = store
        .preloaded_ontology_path()
        .map(|path| path.to_path_buf());
    let state = AppState::try_new(
        store.clone(),
        reasoner.clone(),
        config.policy.clone(),
        ai,
        config.deployment_posture,
    )?;
    let state = state
        .with_replication(config.replication.clone())
        .with_public_url(config.public_url.clone());
    // Held for as long as the server serves; stopped when it ends.
    let follower = if replica {
        let follower = nrese_server::replication::follow(state.clone())?;
        tracing::info!(primary = ?config.replication.primary, "following the primary's log");
        Some(follower)
    } else {
        None
    };
    state.mark_ready();
    let app = build_app(state);

    let listener = TcpListener::bind(config.bind_address)
        .await
        .with_context(|| format!("failed to bind {}", config.bind_address))?;

    // The address bound, not the one configured: port 0 names the port the system chose.
    let bound_address = listener
        .local_addr()
        .with_context(|| format!("reading the address bound for {}", config.bind_address))?;
    // Before the server says it serves: a stop sent from then on is heard, and bounded.
    let stop = stop_signals().context("listening for stop signals")?;
    let deadline = StopDeadline::start().context("starting the stop's deadline")?;
    tracing::info!(
        bind_address = %bound_address,
        deployment_posture = config.deployment_posture.as_str(),
        data_dir = %store.config().data_dir.display(),
        reasoning_mode = ?reasoner.config().mode(),
        default_reasoning_mode = ?default_reasoner.mode(),
        reasoner_profile = reasoner.profile_name(),
        reasoner_capabilities = reasoner.capabilities().len(),
        ontology_path = ontology_path.as_ref().map(|path| path.display().to_string()),
        "nrese-server bootstrap complete"
    );

    // Without TCP_NODELAY a response written in several pieces (every streamed result)
    // waits for the client's delayed acknowledgement: about 40 ms on Linux, whatever the
    // query took.
    let listener = listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "could not set TCP_NODELAY on a connection");
        }
    });
    // Peer addresses for the mtls mode's trusted proxies. On a stop signal it accepts no
    // more connections, closes idle ones, and lets the requests in flight finish, for up to
    // DRAIN; then the replica's follower stops and the store closes, all within
    // STOP_DEADLINE of the signal.
    let (stopping, mut stopped_by) = tokio::sync::oneshot::channel();
    let mut serve = Box::pin(std::future::IntoFuture::into_future(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            // The deadline runs from here, whichever way serving then ends.
            let signal = stop.await;
            deadline.arm(signal);
            let _ = stopping.send((signal, std::time::Instant::now()));
        }),
    ));
    let mut stopped = None;
    let served = tokio::select! {
        Ok((signal, started)) = &mut stopped_by => {
            let drained = tokio::time::timeout(DRAIN, &mut serve).await;
            stopped = Some((signal, started, drained.is_err()));
            drained.unwrap_or(Ok(()))
        }
        served = &mut serve => served,
    };
    // Serving can end in the same poll as the signal that ended it.
    let stopped = stopped.or_else(|| {
        let (signal, started) = stopped_by.try_recv().ok()?;
        Some((signal, started, false))
    });
    stop_step(1);
    if let Some(follower) = follower {
        follower.stop().await;
    }
    // The store closes here (its maintenance ends first) unless a request the drain cut
    // still holds it; then at the runtime's shutdown.
    stop_step(2);
    drop(serve);
    hold_the_close_for_a_test();
    drop(store);
    if let Some((signal, started, requests_cut)) = stopped {
        tracing::info!(
            signal,
            ms = started.elapsed().as_millis() as u64,
            requests_cut,
            "nrese-server stopped"
        );
    }
    served.context("nrese-server terminated unexpectedly")
}

/// The inferences brought in line with the configured rules
/// ([`StoreService::settle_inferences`]), and what that did logged: before the first read of
/// the server, and of `query`.
fn bring_inferences_up_to_date(store: &StoreService, reasoning: &ReasonerConfig) -> Result<()> {
    use nrese_store::SettledInferences::{Cleared, Current, Rebuilt, Replica};
    let program = reasoning.materialised_program();
    let settled = rebuilding(store, || store.settle_inferences(reasoning));
    match settled.context(match program {
        Some(_) => "startup reasoning failed",
        None => "clearing inferences failed",
    })? {
        Replica => {
            tracing::info!("read replica: no reasoning here, the primary's log carries it");
        }
        Current => {
            let ruleset = program.map(|program| program.name());
            tracing::info!(ruleset = ruleset.as_deref(), "inferred stack is current");
        }
        Cleared(cleared) if cleared > 0 => {
            tracing::info!(cleared, "reasoning is off: inferred stack cleared");
        }
        Rebuilt | Cleared(_) => {}
    }
    Ok(())
}

/// `rebuild` of the store's inferences; a panic in it (a defect) ends in a message that names
/// the store and how to start without reasoning, not an anonymous exit. A debug build
/// panics there for a test with `NRESE_TEST_PANIC_IN_REBUILD`.
fn rebuilding<T>(
    store: &StoreService,
    rebuild: impl FnOnce() -> nrese_store::StoreResult<T>,
) -> Result<T> {
    let rebuild = || {
        #[cfg(debug_assertions)]
        assert!(std::env::var_os("NRESE_TEST_PANIC_IN_REBUILD").is_none());
        rebuild()
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(rebuild)) {
        Ok(report) => Ok(report?),
        Err(_) => anyhow::bail!(
            "rebuilding the inferences of the store in {} failed on a defect; to start without \
             reasoning, set reasoner.mode = \"disabled\" (or NRESE_REASONING_MODE=disabled); if its \
             rules name language strings without a language, such a start makes those plain strings",
            store.config().data_dir.display()
        ),
    }
}

/// `nrese-server query`: one query on the configured store, its inferences first brought up
/// to date ([`bring_inferences_up_to_date`]), its results on standard output.
fn query_once(store: &StoreService, command: QueryCommand) -> Result<()> {
    use std::io::Write as _;
    let text = match (command.query, command.file) {
        (Some(text), _) => text,
        (None, Some(file)) => {
            std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?
        }
        (None, None) => anyhow::bail!("`query` needs a query or --file"),
    };
    // The operator on the command line reads every graph.
    let mut request = SparqlQueryRequest::all(text);
    if let Some(format) = command.format.as_deref() {
        match format.to_ascii_lowercase().as_str() {
            "json" => request.solutions_format = SolutionsResultFormat::Json,
            "xml" => request.solutions_format = SolutionsResultFormat::Xml,
            "csv" => request.solutions_format = SolutionsResultFormat::Csv,
            "tsv" => request.solutions_format = SolutionsResultFormat::Tsv,
            other => {
                request.graph_format = GraphResultFormat::from_extension(other)
                    .with_context(|| format!("unknown result format {other}"))?;
            }
        }
    }
    let prepared = store
        .prepare_query(&request)
        .context("parsing the query failed")?;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    store
        .run_query(&prepared, &CancellationToken::new(), &mut out)
        .context("the query failed")?;
    out.flush()?;
    Ok(())
}

/// `nrese-server print-query`: the query as standard SPARQL 1.1 for a store without
/// reasoning on standard output, after a comment with the completeness of its answers; what
/// keeps it from being written exactly on standard error, with exit status 2.
fn print_query(
    store: &StoreService,
    command: PrintQueryCommand,
    ql_without_basis: bool,
) -> Result<()> {
    use nrese_sparql::ql::{PrintForm, Printed};
    let text = match (command.query, command.file) {
        (Some(text), _) => text,
        (None, Some(file)) => {
            std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?
        }
        (None, None) => anyhow::bail!("`print-query` needs a query or --file"),
    };
    let form = command
        .form
        .as_deref()
        .map_or(Some(PrintForm::Paths), PrintForm::from_name)
        .context("--form is paths or values")?;
    match store
        .print_query(&text, form)
        .context("printing the query failed")?
    {
        Printed::Query { text, completeness } => {
            let header = if ql_without_basis {
                nrese_sparql::Completeness::not_certified().header()
            } else {
                completeness.header()
            };
            println!("# NRESE completeness: {header}");
            println!("{text}");
            Ok(())
        }
        Printed::NotExpressible(reasons) => {
            eprintln!("not expressible in SPARQL 1.1 without reasoning:");
            for reason in reasons {
                eprintln!("  {reason}");
            }
            std::process::exit(2);
        }
    }
}

/// `nrese-server load`: bulk-loads files into the configured store and exits.
fn load_and_settle(
    store: &StoreService,
    load: LoadCommand,
    program: Option<&nrese_reasoner::RuleProgram>,
) -> Result<()> {
    let progress = LoadProgress::default();
    let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bulk_load(store, load, &progress)
    }));
    let load_effect = progress.load_effect();
    let defect = loaded.is_err();
    let load = loaded.unwrap_or_else(|_| match load_effect.revision() {
        Some(revision) => Err(anyhow::anyhow!(
            "the bulk load stopped on a defect after publishing revision {revision}. Don't load it again.{}",
            progress.repaired_note()
        )),
        None => Err(anyhow::anyhow!("the bulk load stopped on a defect")),
    });
    log_publication(load_effect);
    let settle = || -> Result<()> {
        let Some(program) = program else {
            return Ok(());
        };
        let report = rebuilding(store, || store.rematerialise(program)).with_context(|| {
            match load_effect.revision() {
                Some(revision) => format!(
                    "the load completed at published revision {revision}. Don't load it again.{} The rebuild of the inferences didn't complete",
                    progress.repaired_note()
                ),
                None => "reasoning after the bulk load failed".to_owned(),
            }
        })?;
        let publication = store.publication_report();
        use nrese_store::ConsistencyStatus::{Inconsistent, NotAssessed, Undecided};
        if let Inconsistent { violations } = publication.claim.consistency() {
            anyhow::bail!(
                "the loaded data is inconsistent under {}: {}{} violation(s)",
                program.name(),
                if publication.claim.ql_report().is_none() && report.violations_at_least {
                    "at least "
                } else {
                    ""
                },
                violations
            );
        }
        if publication.rule_policy_held {
            anyhow::bail!("the loaded data violate the user rule policy");
        }
        if publication.quarantined
            && let Undecided { violations, why } = publication.claim.consistency()
        {
            let causes = publication.undecided.map_or_else(String::new, |report| {
                format!(" ({})", report.reason.causes.join(", "))
            });
            anyhow::bail!("the loaded data: {}{causes}", why.text(violations));
        }
        if publication.claim.consistency() == NotAssessed {
            println!("consistency: not-assessed");
        }
        Ok(())
    };
    match load {
        // A load that is installed needs its inferences, whatever failed after it.
        Err(load) if load_effect.revision().is_some() && !defect => match settle() {
            Ok(()) => Err(load),
            Err(settling) => Err(anyhow::anyhow!("{load:#}\n{settling:#}")),
        },
        load => load.and_then(|()| settle()),
    }
}

fn log_publication(effect: WriteEffect) {
    let log = |text: std::fmt::Arguments<'_>| tracing::info!(effect = %text, "load publication");
    match effect {
        WriteEffect::NothingPublished => log(format_args!("nothing published")),
        WriteEffect::Published { revision, receipt } => match receipt.kind() {
            nrese_store::ReceiptKind::Marked(cause) => {
                log(format_args!(
                    "revision {revision}, unchecked ({})",
                    cause.as_str()
                ));
            }
            kind => log(format_args!("revision {revision}, {kind:?}")),
        },
    }
}

fn bulk_load(store: &StoreService, load: LoadCommand, progress: &LoadProgress) -> Result<()> {
    #[cfg(feature = "fault-points")]
    if std::env::var_os("NRESE_TEST_FAIL_QUARANTINE_COMMIT").is_some() {
        store.quarantine().fail_next_commit();
    }
    // The load's quarantine file is placed and its directory's sync fails.
    #[cfg(feature = "fault-points")]
    if std::env::var_os("NRESE_TEST_FAIL_QUARANTINE_SYNC").is_some() {
        store.quarantine().fail_next_placement_sync();
    }
    // The load's quarantine file is placed, its directory's sync fails, and so does taking
    // the file back.
    #[cfg(feature = "fault-points")]
    if std::env::var_os("NRESE_TEST_FAIL_QUARANTINE_REMOVAL").is_some() {
        store.quarantine().fail_next_placement_sync();
        store.quarantine().fail_next_record_removal();
    }
    let request = BulkLoadRequest {
        files: load.files,
        replace: load.replace,
        graph: load
            .graph
            .map_or(GraphTarget::DefaultGraph, GraphTarget::NamedGraph),
        invalid: load.invalid,
    };
    let report = store.bulk_load_with(&request, progress).map_err(|error| match error {
        nrese_store::StoreError::LoadQuarantineNotRecorded(error) => {
            let data_dir = &store.config().data_dir;
            anyhow::Error::msg(error.unpublished_message("load", Some(data_dir)))
        }
        error @ nrese_store::StoreError::ShaclImportRefused => anyhow::Error::new(error),
        error => match (error.unkept_quarantine(), progress.load_effect().revision()) {
            (Some((revision, reason)), _) => anyhow::anyhow!(
                "the load completed at published revision {revision}. Its quarantine record couldn't be kept: {reason}.{} Don't load it again.{}",
                reason.published_note(),
                progress.repaired_note()
            ),
            (None, Some(revision)) => anyhow::Error::new(error).context(
                format!(
                    "the load was published at revision {revision}. Don't load it again.{}",
                    progress.repaired_note()
                ),
            ),
            (None, None) if error.is_unsettled() => anyhow::Error::new(error).context(
                "whether the load was applied is unknown: read the data before loading it again",
            ),
            (None, None) => anyhow::Error::new(error).context("bulk load failed"),
        },
    })?;
    let seconds = report.elapsed.as_secs_f64();
    tracing::info!(
        revision = report.revision,
        parsed = report.parsed,
        inserted = report.inserted,
        deleted = report.deleted,
        merged = report.merged,
        quad_count = report.quad_count,
        repaired = report.repaired.count,
        seconds,
        quads_per_second = (report.parsed as f64 / seconds) as u64,
        quarantined = report.quarantined,
        quarantined_at_least = report.quarantined_at_least,
        quarantined_records = report.quarantined_records,
        "bulk load complete"
    );
    if report.repaired.count > 0 {
        eprintln!(
            "warning: {} statements had a language string without a language tag, read as the plain string, the first:",
            report.repaired.count
        );
        for example in &report.repaired.examples {
            eprintln!("  {example}");
        }
    }
    if let Some(why) = store.shacl_gate_state().dont_compile() {
        eprintln!(
            "warning: {why}. While the SHACL gate is on, data writes are refused until the shapes graph is repaired or cleared"
        );
    }
    if report.quarantined_records > 0 {
        eprintln!("warning: {}, the first:", report.lost());
        for example in &report.examples {
            match example.line {
                0 => eprintln!("  {}: {}", example.file, example.reason),
                line => eprintln!("  {} line {line}: {}", example.file, example.reason),
            }
        }
    }
    Ok(())
}

/// A load whose checkpoint is in place and may not last (its directory's sync fails) is told as
/// unknown, not as failed. Here the store opened again holds it.
#[test]
fn a_load_of_unknown_outcome_is_told_as_unknown() -> Result<()> {
    use nrese_engine::fault_points::fail_dir_sync_of;
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let file = dir.path().join("one.nt");
    std::fs::write(&file, "_:a <urn:p> <urn:b> .\n")?;
    let load = LoadCommand {
        files: vec![file],
        ..LoadCommand::default()
    };
    let store = StoreService::new(nrese_store::StoreConfig::on_disk(&data))?;
    // The first write after an open syncs the directory before it places anything: not this one.
    load_and_settle(&store, load.clone(), None)?;
    fail_dir_sync_of(Some((&data, std::io::ErrorKind::Other)));
    let told = load_and_settle(&store, load, None);
    fail_dir_sync_of(None);
    let told = format!("{:?}", told.expect_err("the load's sync failed"));
    assert!(told.contains("revision 2 may be committed"), "{told}");
    assert_eq!(
        told.lines().next(),
        Some("whether the load was applied is unknown: read the data before loading it again"),
        "{told}"
    );
    drop(store);
    let store = StoreService::new(nrese_store::StoreConfig::on_disk(&data))?;
    assert_eq!(store.current_revision(), 2);
    assert_eq!(store.stats()?.quad_count, 2);
    Ok(())
}

/// Log lines go to standard error, except the server's: a command's standard output is its
/// result (`query`'s answers, `print-query`'s query, the configuration schema), which a log
/// line before it would corrupt. The server's stay on standard output, where its operators
/// read them.
fn init_tracing(command: &CliCommand) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let logs = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact();
    if *command == CliCommand::Serve {
        logs.init();
    } else {
        logs.with_writer(std::io::stderr).init();
    }
}
