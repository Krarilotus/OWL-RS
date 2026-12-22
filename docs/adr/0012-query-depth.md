# ADR-0012: Query depth: sequences n-ary in the algebra, one nesting limit, one stack sized from it

Status: proposed (12 October 2026); decision 4 and the guard rewritten to what landed with the
product's threads (December 2026).

## Context

A query whose algebra was deep enough overflowed the stack after parsing, so one request
could abort the process.

Three causes:

- **Representation.** `nrese-sparql-syntax`'s algebra held `UNION`, joins, path sequences
  and alternatives, and runs of `BIND`s as binary or unary nodes, built as a fold. A tree
  of them is as deep as the query is long. The same goes for a SELECT's expressions, GROUP
  BY's, and the parts the executor's triple-term rewrite binds. The logical plan already
  held joins and unions as lists, but lowered them back to chains.
- **Passes.** About 90 functions in the SPARQL crates, the reference evaluator, SHACL and
  the store recurse over the algebra on their own: the optimiser's rewrites, EXPLAIN, the
  cache key, QL rewriting, the writer, evaluation. Each recursed once per element of a
  chain.
- **The limit.** The parser's nesting limit (128) counted braces, brackets and expression
  chains. A chain is flat in braces and deep in the algebra.

## Decision

1. **Sequences are n-ary and flattened when built.** `GraphPattern::Union` and `Join`
   hold a list of patterns, and `PropertyPathExpression::Sequence` and `Alternative` a list
   of paths. `GraphPattern::Extend` holds its bindings in order, each seeing the ones
   before it: a run of `BIND`s, a SELECT list or GROUP BY's expressions are one node.
   The constructors flatten: `union_all`, `join_all`, `PropertyPathExpression::sequence`,
   `alternative` and `GraphPattern::extend`. `&&` and `||` are balanced trees
   (`Expression::balanced`), log n deep. The plan's lists map one to one. Every pass
   iterates over a node's children, so it recurses as deep as the query nests, never as
   long as it is. That holds for the rewrites too: the triple-term rewrite, QL rewriting,
   eager aggregation and filter pushdown add a level or two, not a level per element.
2. **What nests stays nested.** `OPTIONAL`, `MINUS` and `LATERAL` each take everything
   before them in their group as their left side, and they aren't associative. They stay
   binary. `FILTER` over a group, `GRAPH`, `SERVICE`, subqueries and their modifiers, and
   `EXISTS` each wrap one pattern, and expressions nest as written. Their depth is the
   query's real nesting.
3. **One limit counts the algebra.** `DEFAULT_MAX_NESTING` bounds how deep the algebra a
   query builds may nest. The parser counts as it reads: braces, brackets, expression
   chains, and each `OPTIONAL`, `MINUS`, `LATERAL` and `BIND` (unless the `BIND`
   continues a run of them) that wraps its group. Once a query or update is parsed, it
   measures `GraphPattern::depth`, which counts the levels a subquery's modifiers add.
   Past the limit, the query is a syntax error ("nested deeper than N levels"), HTTP 400.
   The shared walker (`nrese_sparql_syntax::visit`) and `depth` use a stack of their own,
   so searching or measuring a tree never recurses.
4. **One stack for the product's query and update threads, sized from the limit.** Every
   thread on which the product parses or runs a query or an update has the same stack,
   `QUERY_STACK` (`nrese_sparql_syntax`, which `nrese_server::threads` re-exports):
   - the async runtime's threads: its workers parse the server's queries; its blocking
     threads parse updates and the queries a cache pin holds, plan, explain and run
     queries, and apply updates;
   - the process's parallel pool (Rayon's global one), on which filters over many rows and
     SHACL's constraints evaluate;
   - the thread the server's commands run on, in place of the process's first thread;
     `serve` is the exception: it blocks on its runtime from the first thread, and its
     start's parses of the kept shapes and the pinned queries run on a thread of this stack
     (in the store's open, for every repository).

   Neither `RUST_MIN_STACK` nor the stack an operating system gives a process's first
   thread decides it.
   - The size follows from the limit: `stack_for(levels)` is `STACK_BASE` and `levels`
     times `STACK_PER_LEVEL`, in whole 64 KiB steps (Windows reserves stacks in that step),
     and never less than std's default of 2 MiB. `QUERY_STACK` is
     `stack_for(DEFAULT_MAX_NESTING)`: 192 KiB and 128 × 20 KiB, 2,752 KiB.
   - `STACK_BASE` (192 KiB) is the sizing allowance for what a query or an update takes
     outside its nesting, and `STACK_PER_LEVEL` (20 KiB) for each level of it. Both are
     set from the release build's fixtures on the larger of the two systems, Windows; they
     are allowances, not proven maxima, and give the same stack on every system.
   - Any stack overflows at some depth, so a larger stack can't replace the limit. It
     would only allow a larger one. A higher limit grows the stack only when the sizing
     crosses a 64 KiB step above the 2 MiB floor; before raising it, first lower the bytes
     the deepest pass takes per level.
   - Callers outside the product, such as tests and embedding applications, run queries on
     threads of their own, and the parser's nesting limit applies to them as it does to the
     product. A stack size set in the server's runtime would leave every other caller of
     the store on its own stack.

## The guard

`query_threads_tests` (`nrese-server`, release builds only, since the frames are the release
build's) holds both the routes and the figures:

- **The routes answer.** The command line's `query` answers the deepest query of each
  shape the parser accepts, and its `print-query` prints it or, as expected, refuses one it
  can't print without reasoning. The server answers the deepest query of each shape, its
  EXPLAIN and the deepest update. It refuses a commit by a SHACL shape whose constraint is
  nested as deep as the parser accepts, validated in parallel over many focus nodes, and
  answers after the refusal. The server runs with `RUST_MIN_STACK` set below the default.
- **The figures hold** (`the_stack_figures_hold`). For each shape it measures the smallest
  stack on which a probe runs its whole workload through those routes, to the stack's step,
  each try in a process of its own. A nested shape at the deepest the parser accepts, and
  the SHACL commit, must take at most the base and the per-level figure for each
  repetition of the fixture's nesting. A long shape must take at most the base, and no
  more when longer but for a step. One figure a level serves every shape: the guard fails
  when any shape grows beyond its allowance, and names each one that does.
- **Its allowance on each system.** On Windows, the threads' own figures: 192 KiB and
  20 KiB a level. On Linux, an independently calibrated check of its own: 96 KiB and
  18,720 B a level, from the same measurement there.
- **Where it runs.** No landing tier builds the release profile, so the guard runs:
  - in the Linux nightly, each of its tests alone by its exact name, its outcome in the
    nightly's receipt; a red guard fails the nightly;
  - in the release gate's guards step on Linux (`docs/design/performance.md` names its
    tests);
  - on Windows, through `scripts/check.sh stack` in the Windows part's job, its pass
    recorded for the commit's tree as the other tiers' are.

## Consequences

- Every consumer of the algebra changed its `Union`, `Join`, `Extend`, `Sequence` and
  `Alternative` arms: the syntax crate, `nrese-sparql`, the reference evaluator, SHACL, the
  store and the Oxigraph comparison. A pass written for a binary node now loops.
- The cache key, EXPLAIN's steps and the plan show one node where a chain showed several.
- The guard of the algebra (`nrese-sparql`, `depth_tests`): long chains of every sequence
  answer on a 2 MiB thread, through parse, plan, EXPLAIN and evaluation with the result
  cache, and so does an update. Each nested shape answers at the deepest the parser accepts
  and is refused past it.
- A change that grows a shape's stack beyond its allowance fails `the_stack_figures_hold`
  before it reaches a release; raising `DEFAULT_MAX_NESTING` raises `QUERY_STACK` once the
  sizing crosses a step.
