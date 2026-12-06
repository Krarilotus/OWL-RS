//! The threads the server and the command line parse and run queries and updates on, and
//! their stack. The product sets it from the deepest nesting its parsers accept
//! ([`DEFAULT_MAX_NESTING`]), so neither the environment (`RUST_MIN_STACK`) nor the stack an
//! operating system gives a process's first thread decides it (ADR-0012). The figures are
//! the release build's, held by `query_threads_tests` in release on Linux and Windows.

use nrese_sparql_syntax::DEFAULT_MAX_NESTING;

/// The stack a query or an update takes outside its nesting, at most: the most any long
/// shape of `query_threads_tests` took through the routes, in release on Linux and on
/// Windows (Windows', the larger), with half of it again to spare.
pub const STACK_BASE: usize = 192 << 10;

/// The stack a level of nesting takes, at most: with [`STACK_BASE`], enough for each nested
/// shape of `query_threads_tests` at the deepest the parser accepts, through the routes, in
/// release on Linux and on Windows (Windows', the larger), the tightest with about 13 % to
/// spare.
pub const STACK_PER_LEVEL: usize = 20 << 10;

/// The stack of every thread that parses or runs a query or an update: from the larger
/// system's figures, the same on every system.
pub const QUERY_STACK: usize = stack_for(DEFAULT_MAX_NESTING);

/// Never less than std's default for a thread.
const FLOOR: usize = 2 << 20;

/// Windows reserves stacks in steps of this size.
const STEP: usize = 64 << 10;

/// [`STACK_BASE`] and `levels` × [`STACK_PER_LEVEL`], in whole [`STEP`]s, at least std's
/// default of 2 MiB.
pub const fn stack_for(levels: usize) -> usize {
    let bytes = (STACK_BASE + levels * STACK_PER_LEVEL).div_ceil(STEP) * STEP;
    if bytes < FLOOR { FLOOR } else { bytes }
}

/// The async runtime with `stack` bytes for each of its threads: its workers parse the
/// server's queries, its blocking threads plan, explain and run them and apply updates.
pub fn runtime(stack: usize) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(stack)
        .build()
}

/// The process's parallel pool (Rayon's global one) with `stack` bytes for each thread:
/// filters over many rows and SHACL's constraints evaluate on it. Before anything uses it.
pub fn start_parallel_pool(stack: usize) -> Result<(), rayon::ThreadPoolBuildError> {
    rayon::ThreadPoolBuilder::new()
        .stack_size(stack)
        .build_global()
}

/// `work` on a thread of `stack` bytes, which ends before this returns; its panic is
/// resumed here.
pub fn on_thread<T: Send>(stack: usize, work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("nrese-main".to_owned())
            .stack_size(stack)
            .spawn_scoped(scope, work)?;
        Ok(thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}
