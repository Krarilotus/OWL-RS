//! The threads the server and the command line parse and run queries and updates on, and
//! their stack, [`QUERY_STACK`]: the parser's crate sizes it from the deepest nesting it
//! accepts, so neither the environment (`RUST_MIN_STACK`) nor the stack an operating system
//! gives a process's first thread decides it (ADR-0012).

pub use nrese_sparql_syntax::{QUERY_STACK, STACK_BASE, STACK_PER_LEVEL, stack_for};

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
