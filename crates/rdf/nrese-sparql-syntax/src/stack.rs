//! The stack of every thread that parses a query or an update, or runs one: sized from the
//! deepest nesting the parser accepts ([`DEFAULT_MAX_NESTING`]), so neither the environment
//! (`RUST_MIN_STACK`) nor the stack an operating system gives a process's first thread
//! decides it (ADR-0012). The figures are the release build's, held by the server's
//! `query_threads_tests` in release on Linux and Windows.

use crate::DEFAULT_MAX_NESTING;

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
