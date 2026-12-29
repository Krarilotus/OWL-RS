# Cross-cutting contracts

This page is an inventory of the source at engine-v2 `2f0d2c9e` (7 November 2026), not the contract of a release. [ARCHITECTURE.md](../ARCHITECTURE.md) owns the layer model and crate
boundaries; [ADRs](../adr/README.md) own design decisions. Change a shared contract at its owner, then migrate callers. This inventory does not approve
API changes or classify the listed bypasses as defects.

Line numbers refer to the baseline above; proposed APIs and guards are not implemented contracts.

## Cancellation

The owner is `nrese_exec::stop::{StopSource, StopCheck, Ticker, Stop}` in `crates/nrese-exec/src/stop.rs:65`, :104, :126 and :28; contract at :1. Use one
source per request and one ticker per sequential loop or parallel task. Tick attempted work, check before and after opaque calls, and finish before
accepting results. The interval is 4096 work units per executing task; one large tick does not bound the opaque work inside it. Under nested counted
reads (a read suspended while another runs inside its callback), with d suspended levels, up to 4096 plus one run plus d × 4096
units run between two asks, and up to d × 4096 after a refusal: the bound is stated at `nrese_reasoner::Poller` (`crates/nrese-reasoner/src/eval.rs`). Retain the original
stop reason when adapting bool callbacks. See [execution-core](../design/execution-core.md).

Known bypasses:

- `crates/nrese-exec/src/graph.rs:269`: SCC root modulo polling of a bool callback.
- `crates/nrese-exec/src/graph.rs:432`: Reachability component modulo polling.
- `crates/nrese-exec/src/join.rs:91`: Private cancellation flag polling in join `Limit`, beside row accounting.
- `crates/nrese-dl/src/context/links.rs:164`: Poll/observe each 4096 found conclusions.
- `crates/nrese-dl/src/context/rules/hyper.rs:108`: Same 4096-found checkpoint, with detached scratch.
- `crates/nrese-dl/src/datatypes/theory.rs:526`: `STOP_EVERY` assignment counter and bool stop.
- `crates/nrese-dl/src/tableau/engine.rs:489`: Wrapping saturation counter checks time and memory every 4096 steps.
- `crates/nrese-sparql/src/native/mod.rs:5501`: Probe loop polls cancellation every 4096 input rows, then accounts output growth.
- `crates/nrese-sparql/src/native/spatial.rs:1693`: Local 1024-row `Context::check` cadence.
- `crates/nrese-sparql/src/native/wcoj.rs:1277`: Private poll each 4096 units, one count for all levels of a join, combines sibling cancellation and caller callback.
- `crates/nrese-store/src/dl/query/gap.rs:89`: Lower-row hash construction cancellation every 1024 rows.
- `crates/nrese-store/src/dl/query/gap.rs:108`: Upper-row term collection repeats the same cadence.
- `crates/nrese-store/src/dl/query/gap.rs:131`: Candidate selection repeats the same cadence.
- `crates/nrese-store/src/dl/upper.rs:394`: Local bool stop plus process-memory fallback collapsed to `GaveUp`.
- `crates/nrese-store/src/dl/upper.rs:480`: Collecting all view facts polls each 1024 facts.
- `crates/nrese-store/src/dl/upper.rs:557`: Copying derived triples polls each 1024 triples.
- `crates/nrese-store/src/dl/upper.rs:564`: Equality-member expansion repeats the same cadence.
- `crates/nrese-store/src/support.rs:995`: Support decisions check local `Work::go_on` every 4096 quads.
- `crates/nrese-dl/src/context/engine.rs:350`: Locally composes cancellation, deadline, process-memory sampling and exhausted latch.
- `crates/nrese-shacl/src/validate.rs:179`: Validator has its own cancellation-to-latched-error adapter.
- `crates/nrese-reasoner/src/eval.rs:321`: Recursive `walk` has no stop argument, even while scanning unsuccessful bindings.
- `crates/nrese-reasoner/src/eval.rs:350`: `walk_until` stops only when emit returns true; an already-running scan is passed over, and rejected bindings never reach emit.
- `crates/nrese-exec/src/graph.rs:155`: Transitive output checks once per 256 components; one component can emit quadratically without another poll.
- `crates/nrese-exec/src/graph.rs:118`: Plain closure has no cancellation argument and pushes all reachable pairs.

At this baseline no production loop uses `Ticker`; `Resources::stop` at `crates/nrese-sparql/src/query.rs:37` only creates a source.

## Memory

The owner is `nrese_exec::budget::{SharedBudget, Envelope, Budget, Reservation, ChargedVec, Gauge}` (`crates/nrese-exec/src/budget.rs:8`); `MemoryWatch`
observes process memory (`crates/nrese-exec/src/memory.rs:297`). Reserve before allocation, retain the reservation with memory, free before release,
and account old-plus-new transient buffers and nested owned payloads. Request parts share one envelope under the shared root. `Gauge` estimates and
sampled `MemoryWatch` are not exact pre-allocation admission. See [resource lifetimes](../design/execution-core.md#execution-and-resource-lifetime).

**The budget's resolution.** Memory is charged ahead of its use in two places, so that a copy or a row doesn't charge
every level one at a time: a grant's spare (`Grant`), and an envelope's credit at the server. Both are charged at every
level above them while unused. Once the charges and releases in progress have settled (a release reaches the credit
whole and is trimmed to its cap after; charges at once on one envelope can each take credit before either publishes),
the server holds charged at most this much more than is in use:
- the spare of every live grant, which is at most a grant cap per envelope part (64 KiB, and no more than a 64th of the
  envelope's limit), shared among the part's workers;
- plus every live envelope's credit, at most 64 KiB, and no more than a 65,536th of the server's limit.

That sum is how early a request can be refused near a limit. A recorded peak is a high-water mark of reservations:
beyond that sum, it may hold a charge the envelope took and a level above then refused.
A shared level (the queries' budget within the process's) shows a charge only once every level admitted it: under a
lock of its own it checks that the charge fits, has the level above charge it, and only then adds it, and its peak with
it; a refill likewise. A charge refused at any level is seen at none: it refuses no other request, shows in no reading
of the room, and stays in no peak. Releases take no lock.
A grant lives while its operator runs, or while its request's text is parsed: one grant a parse, given back when the
parse ends. The number of parses at once is bounded only by the threads that parse. A query and a saved query's check
parse on the async runtime's workers, one a core unless `TOKIO_WORKER_THREADS` sets their number; an update and a
cache pin's query parse on its blocking pool, at most 512 threads, tokio's default. So the parses at once hold at most
one grant cap of spare per async worker plus one per blocking-pool thread, whatever the limits. No limit on requests
in flight bounds it further.

A parallel operator whose parts charge a query's budget runs them through `nrese_exec::parts::Parts`
(`crates/nrese-exec/src/parts.rs`): grouped aggregation, the index join's chunks, a spatial filter's chunks, the
index's group walks and the node count's two walks. Where the operator's budget is an unlimited part of an
envelope, the parts charge a budget beside it, an optional part of the same envelope, which records no refusal
(`Budget::unrecorded_beside`); for any other budget they charge the operator's own. What the operator makes of
their outputs (the index join's one table, the spatial filter's one list) is judged with them (`Parts::run_and`:
it charges the operator's budget only through `Finish`, which records a refusal only after the run one at a time),
and an index join's chunk reads the index with a reader of its own, on the budget its run charges, whose refusal
is the chunk's stop, before any it met after (`Snapshot::reading_within`); a refused match ends its read
where the read expands equality classes, the only read its reader charges, so that nothing after it is made or
charged there (`ProbeCursor::for_each_until`); every other read, one of the named graphs only included, visits
every match, as before. On a refusal by the query's own limit
they are let go, their rows counted included, and run again one at a time in index order, whose verdict is final
and recorded. Cancellation wins, wherever it is seen: before a part starts, once the parts have ended, once they
are let go, once that finishing has; then a refusal by the shared limit, final and recorded; then, where no part
was refused by the query's own limit, an operator's own stop, the first in index order. Sites decide no stop of
their own: a cancellation reaches the operator's caller typed, before it charges more. A part takes its grant's and
cache's share from the number of parts (at most 64), never from the pool, so the run one at a time is the run on
one worker.

A regular expression a client sends is storage of its request, built, kept and searched with in one place
(`nrese_sparql::value::Patterns`, `crates/nrese-sparql/src/native/pattern.rs`); no other code compiles one. Its
request reserves the most a build can hold, builds it in stages that each stop at a limit (its text, its nesting,
its classes, its program), then holds what the library reports for as long as anything holds the pattern. That
reserve is a fit to a search for the worst text, not a bound by construction: a new version of the library needs
that search again. No request waits for another's search. Where a request has no room for a new pattern, those nobody
uses go first. A stop is asked for before each text; one build and one match run to their end.

Known bypasses:

- `crates/nrese-sparql/src/native/pattern.rs`: the tables that the searches of a pattern fill are uncharged, at most about 9 MiB for each place where a pattern stands in a query or in shapes, and each thread that has searched there, two sets where a pattern is also searched without its run (`pattern/fixed.rs`); a query can hold those of up to 16 patterns until it ends. A replacement that refers to groups can be charged for the places of its pattern's groups, which then serves one thread at a time.
- `crates/nrese-store/src/statements.rs:212`: Pattern matching materializes decoded quads in a plain growing vector.
- `crates/nrese-store/src/dl/source.rs:109`: Transaction ontology reader collects all asserted `Statement`s before `nrese_owl::read`, without an envelope parameter.
- `crates/nrese-store/src/dl/source.rs:126`: Snapshot ontology reader repeats the full uncharged collection.
- `crates/nrese-store/src/dl/upper.rs:478`: U1 `view_facts` grows a plain whole-view triple vector; process stop is not an allocation reservation.
- `crates/nrese-store/src/dl/bounds.rs:163`: Inserted/deleted asserted triples collected without a reservation at preparation.
- `crates/nrese-store/src/access/control.rs:203`: Whole before/after encoded access state held in two plain `BTreeSet`s (:204).
- `crates/nrese-store/src/access/control.rs:205`: Removed-state difference collects decoded owned quads.
- `crates/nrese-store/src/access/control.rs:206`: Added-state difference independently repeats that collection.
- `crates/nrese-store/src/access/rdf.rs:82`: Access-state RDF encoder grows a plain quad vector.
- `crates/nrese-store/src/access/queries.rs:141`: Saved-query RDF encoder returns a plain quad vector with owned text.
- `crates/nrese-store/src/support.rs:206`: `Following` hand-maintains mutex reservation/resize/refusal state for capacity callbacks.
- `crates/nrese-dl/src/context/memory.rs:11`: `Observer` maintains its own sampled capacity counters and per-task limit beside a shared `Gauge`.
- `crates/nrese-dl/src/tableau/engine.rs:628`: Solver checks estimated current bytes then `Gauge::follow` (:645); this observes after growth rather than enforcing every allocation beforehand.
- `crates/nrese-engine/src/term/vectors.rs:136`: Vector-space growth parses literals and pushes persistent vectors without a budget parameter; :287 only reports bytes.
- `crates/nrese-shacl/src/compile.rs`: `compile_with` builds the shapes and uses a walk stack, both linear in the compiled shapes graph and uncharged; their regular expressions are charged.
- `crates/nrese-shacl/src/validate.rs:143`: Validator precomputes class/subclass lists into a plain map at :159 without reserving this container there.
- `crates/nrese-sparql/src/native/mod.rs:999`: a query's whole pattern is copied, uncharged, before its filters are pushed down, and every leaf of it for the other two rewritings (`crates/nrese-sparql/src/plan/mod.rs:112`): as long as the query's text, whatever the data.
- `crates/nrese-sparql/src/native/mod.rs:1173`: `Solutions` owns a plain IdTable without carrying its charge; manual produced/consumed accounting elsewhere must stay synchronized.
- `crates/nrese-exec/src/graph.rs:118`: Plain closure produces a growing IdTable with no budget argument.
- `crates/nrese-exec/src/graph.rs:148`: Transitive closure produces a plain Vec of potentially quadratic pairs without reservation; :155 constructs the output.

What stays outside a request's envelope in v1.5, by design (users read the short form in
[limits](../limits.md#memory-and-stopping)):

- Charged only after it is built: a join's output, and the rows a query produces.
- Outside: the full-text index and the text order, built at first need and kept; operators' working state
  (`OPTIONAL`'s keys, `ORDER BY`'s decoded terms, `GROUP BY`'s ids, the aggregates' members, the table of `MINUS`
  and `NOT EXISTS`, `CONTAINS`'s view of the dictionary, `BIND`'s copy, `FILTER`'s mask); a cyclic count's working
  state; the sample of `EXPLAIN`'s cyclic estimate; the range hints' counts; `REPLACE`'s output; a vector charged only after it was allocated (`adopt_vec`); the keys and
  values a charged map holds apart from its table; the request's and its parts' bookkeeping; the planner's small
  temporaries (a few words per pattern of a basic graph pattern, at most 4,096 states of the join order's exact
  search, the characteristic-set search's copies, bounded at 2¹⁶ steps); cache entries still held after the cache
  released their charge; reasoning's `owl:sameAs` copies; and everything else reasoning allocates, polled rather
  than charged.
- The planner's distinct-value counts live in a table of 16,384 entries charged to the engine's budget, not the
  request's, and a count stops when its query does. What a characteristic-set build holds isn't charged, a view of
  the data builds sets of its own that no budget limits, and closing the store doesn't stop a rebuild.
- A join's cap, half the room left at its start, is checked every 1,024 rows, and the capacity of its vectors and
  the joining of its parts can exceed it. A join that its cap stops has the cache of decoded terms let go, and is
  made once more where its cap is larger then.
- The query's tables, sorts and joins have the cache of decoded terms let go before they are refused. A charge made
  elsewhere still can be refused while the cache holds memory it could give back: an index scan's, one key's matches
  and the later chunks' tables in an index join, the texts of an `ORDER BY` key, a `LATERAL`'s results,
  `CONSTRUCT`'s triples.

DL documents sampled accounting in `crates/nrese-dl/src/memory.rs:1`; it is not exact pre-allocation admission.

A dropped transaction does not undo dictionary interning (`crates/nrese-engine/src/engine/transaction.rs:503–515`). Uploads insert each statement as it is read, their pending growth charged; one that fails part-way is discarded with its transaction, and the new terms it interned stay (`crates/nrese-store/src/rdf_io.rs`).

## Lock order

The owners are `Engine`, `Transaction`, `Versions` in `crates/nrese-engine/src/engine/mod.rs:21`; `Dictionary` in
`crates/nrese-engine/src/term/dictionary.rs:24`. Follow writer → checkpoint → compaction → WAL → current version → dictionary; inside the dictionary,
one index → inner → order → derived bookkeeping, never two locks of one level. Rayon workers use fallible slot admission rather than waiting;
compaction holders run serial work. Vector filters use `SearchInput` after index locks are released (`crates/nrese-engine/src/term/vectors.rs:480`).
A commit's note (`Transaction::note_commit`, `crates/nrese-engine/src/engine/writer.rs`) runs with the writer slot, the WAL and, where the
commit converts the stack, the compaction slot held: it takes no lock and calls nothing in the engine, and its journal's sync holds back
compaction, checkpoints and the served log for its length (quarantine readmissions only).
The publication report (`Transaction::note_publication`) runs after the current-version lock is released, under the writer slot, with the
WAL on durable commits and the compaction slot on layout conversions. A no-op reports the unchanged revision under the writer slot alone.
State that changes only between commits takes a
`WriterHeld` proof (the store's reasoning certificate: `StoreService::invalidate_held`, `record_reasoning` under `Rematerialisation::finish_held`).

A write publishes only with the rights it was evaluated with (`RightsCheck::hold`, `crates/nrese-store/src/access/control.rs`): the pipeline holds the access
state's read lock from before quarantine clears its assessment until `commit()` returns. Order: dataset writer slot, ground cache → the pipeline's
`installation` (`crates/nrese-store/src/mutation/prepare.rs`), held from the commit's claim until `commit()` returns, so that a repository's removal comes
before the claim, and refuses the write, or after the publication → access state → engine commit locks. The removal waits for that one
commit holding the id's reservation, the repository's lifecycle lock and a read guard of its pipeline slot, and a claimed commit waits for none of them.
`AccessControl::apply` waits for the write lock holding only its `writer` mutex, its system-store commit done; the holder takes nothing of
access control's and never reads the state again (a read queued behind `apply` would wait for itself), and no Rayon task reads it. One measured wait:
39 ms behind a commit merging the full inline window (32 Ki entries; in-memory, debug build, `access::tests::publication`); a larger delta, a layout
conversion and a durable store's WAL sync add to it.

A version's own slots (`OwnSlots`, `crates/nrese-engine/src/engine/snapshot/own_state.rs:92`) have a leaf lock: held only to look a
value up or store one (:102), never while a value is made or dropped, and nothing is taken while it is held. `make` runs unlocked, so it may read
the snapshot and its other slots. The engine takes it under none of its own locks: an installed version is a value no snapshot held
(`Versions::install`), so nothing drains it.

The store's QL rewriting (`QlRewriting`, `crates/nrese-sparql/src/ql/mod.rs`; per closure, the rewritings a store makes share one `cached` and
one `notes` for the store's life): a read takes its `cached` mutex, then `notes` inside it, then reads the snapshot and its dictionary under
`cached`; a commit takes `notes` alone, under the writer slot and the access state's read lock, after it has read its changes. `notes` is a leaf,
released before any engine call. The store's slot per closure (`ql_rewritings`, `crates/nrese-store/src/service.rs`), a rewriting no publication
carries and so with no answers, is a leaf taken under the writer slot.

The `owl2-dl` bounds (U1) are `Bounds` in `crates/nrese-store/src/dl/bounds.rs:145`. Its `state` and `view` mutexes guard
serial work only: taking what a read or a commit needs, a revision check, publishing, applying a computed change. The engine's writer slot and
the mutation pipeline's ground cache (`crates/nrese-store/src/mutation/pipeline.rs:227`) come before the mutation-side `state`, which `install`
takes after the commit returns (:363). A build cell's `building` mutex (`crates/nrese-exec/src/cell.rs:269`) comes before the `state`/`view`
check its `kept` closure makes. Inside a build cell, the end of a build nests the cell's `building` mutex → the build's `state` mutex → its
terminal's lock; nothing takes an outer one of these while holding an inner one.
No path that holds a bounds guard enters the Rayon pool or the dictionary, nor the engine but for the one check below: U1's change, its
builds, the taxonomy and a view's runs hold none, and a revision's builds go through the `BuildCell` under the bounded rule (a Rayon worker
builds its own instead of waiting). "Before the dictionary" is the guards' place in the hierarchy, not permission to call the dictionary or a
dictionary callback under one. Until it was changed, `state` was held across that parallel work. At pool widths 1 and 2 the cycle with pool readers
was reproduced on `2f0d2c9e`.
One engine call is made under `state`, and only this one: a read that built U1 afresh checks that its publication is the engine's current one
(`Engine::snapshot`, compared by `Snapshot::same_version`) before it replaces the root (`published_for_read`). Under `state` it takes two
successive read locks, never both at once: the engine's current-version lock, released before its canonical-view budget lock. A `state`
waiter can so wait behind a writer of either, a version's publication or the budget setter. Nothing takes `state` under either: publication
callbacks and listeners run after `current` is released, the budget setter only replaces its `Arc`, and building the snapshot enters no
dictionary, writer slot or Rayon work. The check stays under `state` so that no commit installs between it and the
replacement; outside it, a read of a superseded publication could replace the writer's root. The engine has no lock-free read of its current
version that would keep `state` a leaf here.

Known bypasses and gaps:

- `crates/nrese-engine/src/term/dictionary.rs:1437`: Public with_view runs a caller closure while inner.read is held (:1441–1445), beyond the module's named callback exceptions.
- `crates/nrese-engine/src/term/dictionary.rs:1161`: String scan retains inner.read across strings::scan (:1200), whose parallel scan/sort is at `crates/nrese-engine/src/term/strings.rs:225`.
- `crates/nrese-engine/src/term/dictionary.rs:1252`: Prefix path retains inner and order guards through order::extend (:1266), which can enter parallel ordering.
- `crates/nrese-engine/src/term/dictionary.rs:1294`: text_order retains inner/order while sorted_within (:1313) enters parallel work (`crates/nrese-engine/src/term/order.rs:131`).
- `crates/nrese-engine/src/term/dictionary.rs:1533`: Pending numbering and remap execute under upgradable inner read (:1536–1540); numbering is parallel (`crates/nrese-engine/src/term/pending.rs:220`).

## Durability

The owners are `Durable` (`crates/nrese-engine/src/durability/mod.rs:105`), `Transaction::commit` (`crates/nrese-engine/src/engine/transaction.rs:477`),
`BulkLoad` (`crates/nrese-engine/src/engine/bulk.rs:3`), and application `MutationPipeline`/`MutationTicket`
(`crates/nrese-store/src/mutation/pipeline.rs:36`; `crates/nrese-store/src/mutation/ticket.rs:21`). Ordinary commit builds, appends/syncs WAL, then
publishes. A journal beside the log that must agree with it (the quarantine's resolutions) is written as the commit's note, before the record,
and holds a record in effect only where the recovered store holds its revision; the log is poisoned wherever a journal may name a revision
no commit published. `EveryCommit` survives power loss; `OsBuffered` may lose recent commits after OS/power failure. Checkpoint publication writes aside, syncs,
renames and syncs the directory. Bulk/rematerialisation checkpoint before publication without a large WAL record. If cancellation loses to commit,
await the actual outcome. See [storage ADR](../adr/0002-engine-storage-lsm-permutations.md) and [one engine API](../adr/0007-one-engine-api.md).

Known bypasses:

- `crates/nrese-engine/src/term/derived.rs:115`: Derived index files repeat write-aside/sync/rename/directory-sync at :137–141.
- `crates/nrese-store/src/loader.rs:40`: Ontology preload commits directly without `MutationPipeline`.
- `crates/nrese-store/src/language_strings.rs`: `make_plain` commits directly at the open; it reports what the shapes say and refuses nothing.
- `crates/nrese-store/src/service.rs:1512`: `apply_ungated` commits without ticket/gates.
- `crates/nrese-store/src/bulk_load.rs:187`: Bulk load has its own final stop check and commits via `finish`; quarantine commit follows at :192.

## HTTP errors

The owners are `StoreError` cause classification (`crates/nrese-store/src/error.rs:161`, :172, :183) and `ApiError` response rendering
(`crates/nrese-server/src/error.rs:138`). Preserve typed causes and operation context. Query/mutation adapters distinguish shared memory (503), request
memory (413), forbidden (403), request fault (400) and internal fault (500); cancellation and incomplete answers have dedicated meanings. Do not
classify formatted error strings. Transport ownership follows [ARCHITECTURE.md](../ARCHITECTURE.md#3-where-to-fix-what).

Known bypasses:

- `crates/nrese-server/src/http/mutation.rs:46`: Repeats query adapter's memory/forbidden/request/server classification.
- `crates/nrese-server/src/http/rdf4j.rs:174`: Namespace-change adapter repeats the memory/request/internal split.
- `crates/nrese-server/src/http/rdf4j.rs:185`: Separate read adapter recognizes only forbidden versus internal.
- `crates/nrese-server/src/http/admin_dataset.rs:207`: Backup adapter maps all errors to internal.
- `crates/nrese-server/src/http/shacl.rs:122`: Hand-selects evaluation errors for query mapper, then repeats request/internal split.

No universal transport classifier exists at this baseline; operation semantics must remain explicit.

## Work admission and limits

The owners are `Resources` (`crates/nrese-sparql/src/query.rs:14`), `RowLimit` (`crates/nrese-exec/src/join.rs:60`), `Workers`
(`crates/nrese-exec/src/workers.rs:9`), checked narrowing (`crates/nrese-exec/src/narrow.rs:9`), and `RequestLimits`
(`crates/nrese-server/src/policy.rs:83`). Pass one request envelope and cancellation through evaluations; apply row bounds across parallel outputs and
refuse at exact representation boundaries. `Workers::limited` narrows a handle, not nested kernels. QL `Work` (`crates/nrese-owl/src/ql/witness.rs:33`)
and rewrite `Budget` (`crates/nrese-owl/src/ql/rewrite.rs:122`) own domain-specific deterministic work.

Known bypasses:

- `crates/nrese-sparql/src/native/wcoj.rs:598`: Local atomic emitted-row accounting in chunks duplicates shared join limit mechanics.
- `crates/nrese-sparql/src/native/mod.rs:1538`: Local remaining-byte→rows policy and synthetic memory refusal (:1564) reproduce allocation-admission reasoning at a caller.

No general admission `Work` type exists; QL, solver and kernel units remain distinct.

## Datatypes

The owner is `nrese-xsd`, especially `owl::{Datatype, Value, ValueSet, Rational}` (`crates/rdf/nrese-xsd/src/owl/mod.rs:20`); `Value::parse` is at
`crates/rdf/nrese-xsd/src/owl/value.rs:56`. Reuse lexical parsers and datatype facts; preserve exact OWL identity and ill-typed versus unsupported
distinctions. The DL caller is `crates/nrese-dl/src/datatypes/ranges.rs:217`. Keep SPARQL promotion and canonical-only inline packing/RDF term identity
separate. See [RDF bundle](../design/rdf-bundle.md) and [DL design](../design/owl2-dl.md).

Known bypasses:

- `crates/nrese-shacl/src/datatype.rs:14`: Local integer lexical grammar.
- `crates/nrese-shacl/src/datatype.rs:20`: Local decimal grammar.
- `crates/nrese-shacl/src/datatype.rs:28`: Integer-derived range logic and i128-overflow fallback, dispatched at :57.
- `crates/nrese-sparql/src/native/value.rs:49`: Private integer-derived datatype/range table duplicates `Datatype::integer_bounds`.
- `crates/nrese-engine/src/term/inline.rs:95`: Integer parsing plus canonical grammar at :110.
- `crates/nrese-engine/src/term/inline.rs:125`: Another derived integer datatype/range table, used at :148.
- `crates/nrese-engine/src/term/inline.rs:186`: Local decimal lexical/canonical scan for bit packing.
- `crates/nrese-engine/src/term/inline.rs:320`: Private calendar/date parsing and `days_in_month` at :337, reused by date/datetime encoders (:386, :402).
- `crates/nrese-reasoner/src/engine/datatypes.rs:29`: RL has a private Data model and equality at :41, reproducing OWL value identity. nrese_xsd::owl::Value can cover the shared semantic facts; keep RL violation production local.
- `crates/nrese-reasoner/src/engine/datatypes.rs:70`: Fourth private integer-derived range table.
- `crates/nrese-reasoner/src/engine/datatypes.rs:90`: Private literal conversion, trimmed lexical forms and datatype dispatch; unsupported/ill-typed values collapse to None.
- `crates/nrese-reasoner/src/engine/datatypes.rs:128`: Private value-space membership; string-derived types all share the same Data::String test (:146–148).

`Value` alone cannot validate arbitrarily long valid-but-unrepresentable lexical values.

## Reasoner verdicts

The owners are nrese-dl `Verdict` (`crates/nrese-dl/src/verdict.rs:8`), re-exported as store `dl::Verdict`; store `Checked`
(`crates/nrese-store/src/dl/consistency.rs:18`); query `Completeness/Regime` (`crates/nrese-sparql/src/completeness.rs:12`, :50), tableau `Answer`
(`crates/nrese-dl/src/tableau/mod.rs:229`) and beyond `Verdict` (`crates/nrese-dl/src/beyond/mod.rs:65`, converted by `consistency()`). The verdict has
no default: classification states `Consistent`, `Inconsistent` or `Unknown(why)`, and its reports (`crates/nrese-store/src/classification.rs`) list
nothing for an inconsistent ontology and always carry a reason for an undecided one (`reasons`, :72). Consistent requires established consistency;
unknown includes unsupported or exhausted runs and parts left out of the reading. Completeness means all certain answers under the regime; soundness
means each returned answer is certain. `ReasonerRunStatus::Completed` (`crates/nrese-reasoner/src/capability.rs:33`) is lifecycle telemetry. Preserve
reasons and revision/regime identity; map tableau Unsupported/GaveUp to Unknown (:138 in consistency.rs), lower guarantees for unknown consistency,
and refuse exact answers without completeness. See [reasoning semantics](../spec/reasoning-semantics.md).

## Dataset and bench inputs

The owners are the Python case registry `suitekit.cases::{load, load_at, problems}` (`benches/suite/suitekit/cases.py:63`, :79, :97), frozen dataset `Store`
(`benches/suite/suitekit/datasets.py:58`), result `Result` (`benches/suite/suitekit/schema.py:38`), and prepared-run inputs
(`benches/fast/fast.py:1486`). Load common case identities, use `load_at` for historical jobs, retain frozen bytes/hash/provenance/source version,
prepare once with sidecars, and verify each pass. Size checks are not full hash verification. See [case schema](../../benches/cases/README.md) and
[benchmark protocol](../../benches/PROTOCOL.md).

Known bypasses:

- `benches/reasoning/datalog/datalog.py:74`: Separate cases.toml reader/schema/source join outside common case registry.
- `benches/reasoning/dl/ore.py:175`: ORE lab index is a separate selected-case manifest.
- `benches/fast/release_gate.py:1642`: Independent frozen-dataset TOML reader beside `suitekit.datasets.load`.
- `benches/suite/suitekit/sparql_plans.py:84`: Generated-query pin parsing/directory hash comparison.
- `benches/fast/release_gate.py:1743`: Second query-pin parser/selection pipeline for preparation.
- `benches/fast/prepare-support-stress.py:37`: Script privately parses dataset catalogue and verifies its files.
- `benches/fast/release_gate.py:1635`: Private case-input expansion (`volume:`, `concat:`, extras) beside fast runner's input specification traversal at :1406 in fast.py.
