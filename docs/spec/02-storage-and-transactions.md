# Storage and Transaction Model

This is the contract the storage engine (`nrese-engine`, layer L1) and the mutation pipeline (`nrese-store`, L3) give to everything above them. The design rationale is in [ADR-0002](../adr/0002-engine-storage-lsm-permutations.md); implementation status is in the [capability matrix](06-target-capability-matrix.md).

## Data model

- A dataset is a set of quads `(subject, predicate, object, graph)`. The default graph is a graph like any other, with a reserved id.
- Term identity is RDF term identity.
  - Literals keep their lexical form exactly as written: `"030"^^xsd:integer` and `"30"^^xsd:integer` are different terms.
  - Graph patterns match terms. `FILTER` comparisons compare values.
- Named graphs exist iff they contain at least one quad.
  - `CREATE GRAPH` stores nothing.
  - `CLEAR`/`DROP` of an empty named graph succeeds and changes nothing.
- Asserted and inferred statements are stored separately (ADR-0003, roadmap E6).
  - The *asserted* stack holds what clients wrote, in any graph.
  - The *inferred* stack holds what the reasoner derived, always in the default graph.
  - The two are disjoint: a statement that is both asserted and derivable counts as asserted.
  - An N-Quads export holds the asserted statements only; an image backup holds the inferred
    ones too ([backups](../ops/backups.md)).
- Blank nodes are scoped to one payload by default. Every write request (update, Graph Store write, `TELL`, restore) gets fresh blank nodes. Within one payload, labels stay consistent. RDF4J statement writes with `preserveNodeId=true` keep the payload's labels instead, where N-Triples can write them, so a label names the store's node with that label. The startup ontology preload gives the file's blank nodes the same stored names at each start, so loading an unchanged file again adds nothing. Statements of the file that were deleted from the store come back at the next start, on the same nodes; a start removes nothing. A Turtle, TriG, N3 or RDF/XML file that was edited, or is at another place (also where only a link in its path points elsewhere), adds its blank nodes without a label (in RDF/XML also those with an `rdf:nodeID` that N-Triples can't write) anew, under new names; a JSON-LD file's are counted, so after an edit one may be taken for another that had its number.

## Reads

- Every query, Graph Store read and export runs on one snapshot, a consistent committed revision.
  - A snapshot never observes a partial commit.
  - Readers never wait for a commit, compaction or checkpoint to finish. Taking the latest snapshot reads the current version under a brief lock (`Versions::load`), held only while a finished version is published; reading a snapshot already taken takes no lock. The dictionary's lookups and the first build of a derived structure (a text order, a statistics set, a cache) can take locks of their own.
- Every read takes one read model:
  - `Materialised` (the default): asserted plus inferred statements
  - `Asserted`: explicit statements only
  - `Inferred`: implicit statements only

  A query picks `Asserted` with `infer=false` ([HTTP interface](../ops/http-api.md#query-parameters)). Naming GraphDB's `onto:explicit`/`onto:implicit` pseudo-graphs in `FROM` picks `Asserted` or `Inferred`, and naming both picks `Materialised`.
- Every triple pattern is a contiguous range in one of a stack's index permutations: O(r·log n + k) for k results over r runs, with r = O(log n). A stack has one of two layouts (`index::Layout`):
  - Quads: SPOG, POSG, OSPG, GSPO, GPOS, GOSP and GPSO, seven permutations for quads in any graph.
  - Default graph: SPOG, POSG, OSPG and PSOG, four permutations. A graph-first order over one constant graph sorts like the matching graph-last one, so the graph-first ones would be copies. The inferred stack always has it; the asserted stack has it until it holds a quad in a named graph (checkpoint format 9 and later).

## Writes

Every write goes through the mutation pipeline:

1. The command is applied to an engine transaction. Nothing is visible yet.
   - Later operations of one request see earlier ones.
   - The pending delta is exact: inserts are absent from the base, and deletes are present in it.
2. The gates run on the transaction's state: the reasoner maintains the inferred stack and rejects inconsistencies incrementally, from the delta (`mutation/pipeline.rs`; under `owl2-dl` also its consistency gate), and SHACL validates the changed focus nodes (`shacl.rs`).
3. The request's ticket decides the race against a timeout. A timed-out request is guaranteed not to be committed, and cancelling it also stops SPARQL evaluation.
4. The delta is appended to the WAL and synced, then published atomically as the next revision.

### Guarantees

- Asserted and inferred changes commit together, under one revision.
- Disjointness is enforced by the engine.
  - The reasoner can't infer an asserted statement.
  - Asserting an inferred statement makes it explicit.
  - Retracting an asserted statement leaves the inferred stack alone. Re-deriving a statement that is still supported is the reasoner's job.
  - These rules apply to the transaction's final state, so asserting and retracting a statement within one request changes nothing.
- Request paths write asserted statements only. SPARQL Update, the Graph Store Protocol and restore can't reach the inferred stack. `DELETE`, `CLEAR` and `DROP` retract asserted statements, never inferred ones.
- Writes are serialised by the engine's writer slot. Commit cost is O(d log d) for a delta of d quads, independent of the dataset size, but for the reasoning of a store whose ontology uses an inverse property expression, which is rebuilt at every commit ([limits](../limits.md#reasoning)).
- Revisions increase by one per commit with a net change. They are persistent in on-disk mode and don't change for no-op writes.
- Any error before the commit discards the whole request. There are no partial writes.

## Bulk loads

Initial loads and full restores bypass the per-commit path (`Engine::bulk_load`; `nrese-server load`):

- A bulk load holds the writer slot and publishes one revision. `Append` adds to the asserted data; `Replace` swaps it and clears the inferred stack.
- The load isn't written to the WAL. A checkpoint of the new revision is written before the revision is published, so a crash either loses the whole unacknowledged load or none of it. Its cost is O(dataset), which is why regular writes use transactions.
- Batches are parsed and interned from many threads. The dictionary encodes, hashes and deduplicates a batch before taking its lock.
- Blank nodes are fresh per load, and consistent across the chunks of one load.
- Bulk loads are operator actions and don't run validation gates.

## Durability (on-disk mode)

- A commit is acknowledged only after its WAL record is synced (`SyncPolicy::EveryCommit`, the default).
- Checkpoints run in the background once the WAL grows past a threshold. Writers keep committing while a checkpoint is written, and covered WAL segments are deleted afterwards.
- Recovery loads the newest checkpoint and then replays later WAL records.
  - A checkpoint whose header says another revision than its file name is a startup error that names the file and leaves it and the log as they are.
  - A torn record at the end of the log (a crash mid-write: one incomplete last record, or zeros to the end, with no intact record after it) is cut; it was never acknowledged. Its bytes are kept in `wal-cut/`.
  - Other damage in the newest segment is a startup error that leaves the log as it is (`store.wal_damage = "refuse"`, the default), or, opted into, the log is kept up to the damage with the rest copied to `wal-cut/` (`"keep-prefix"`).
  - Invalid data in an older segment is a startup error, never silently skipped.
  - A log segment is named after its first revision, or a later one: a new segment is named after every segment there, so it never replaces one that holds a record. Where the newest segment starts after the next revision and holds no record, the open warns and names the revisions that may be missing, until the next commit; a record after the next revision is a startup error (`WAL gap`).
- The data directory is locked against a second process.
- An open writes nothing but the lock file before it has recovered the store in memory and its caller has accepted what it holds (`Engine::open_locked`, `Judge`): the store judges the directory's role there and writes `store.role`, durably, first. Leftover files, the log's directories, the cut of a torn tail with its copy, and the first log file come after it. A point-in-time restore cuts while it replays, in a directory of its own.
- WAL segments and checkpoints carry a format version in their magic bytes (`durability/wal.rs`, `durability/checkpoint.rs`, which lists what each version added). Formats this build reads (WAL 4 to 7, checkpoints 4 to 13) are read; any other is rejected at startup with `UnsupportedFormat` instead of being reported as corrupt, and a restore refuses an image of one before it writes anything.
- **A raised store** writes WAL 7 and checkpoint 13, which hold what WAL 6 and checkpoint 12 do. Checkpoint 13 also has room for a section that a later version may write. This one reads such a file right, skips the section and checks nothing by it, so nobody should take it for protection before a reader checks it. A checkpoint with a flag this build doesn't know is refused as `UnsupportedFormat`. The two formats say that the store holds no language string without a language that could be made a plain string, and that its ways of writing have refused them since. The newest log segment decides whether a store is raised, without one its checkpoint. `StoreFormat` says what an open does: raise the store, the default of `StoreService`; keep the format it finds, the engine's own default; or write the earlier format, as every replica does, whose primary may be older. It is decided after recovery and before anything is written to the log. A store that holds something to convert is opened in the earlier format, converted, closed and opened again.
- A raised store serves no log record from before it was raised (`Engine::log_since`), so a replica never holds part of a conversion.
- Every commit is stamped with the wall clock as its record goes to the log (a bulk load: as its checkpoint is completed), but never earlier than any commit of the store whose time it knows, so those times never go back. The store's clock survives commits of unknown time (format 11 checkpoints, untimed log records), checkpoints and reopens. Once a store holds a commit of unknown time, its later versions' times are unknown too, a bulk replacement's included: that commit may have been made after any time the clock gives. Stores that keep integer literals in their dictionary (created before inline integers) log no times, so their times are lost at each reopen. A restore by time keeps the commits made up to the time and refuses to start from a checkpoint whose last commit was made after it, or whose time isn't known.

## Limits

- Index runs are packed (compressed keys) in memory and in checkpoints. In on-disk mode a restart, a bulk load and a background checkpoint map the checkpoint and use its dictionary and packed runs in place (`durability/checkpoint.rs`, `crate::mapped`): the OS pages in what queries touch. Runs written since the last checkpoint are on the heap.
- One commit holds at most 4 GiB of WAL payload, about 130 M quads. Larger loads go through the bulk loader.
- A commit's reasoning is incremental (the delta executor) unless the program changes, the ontology uses an inverse property expression, or a compact-equality split falls back to a whole-dataset rebuild, in the commit's transaction and holding the writer ([reasoner design](../design/reasoner-v2.md) §2.1); the `rules-mvp` reasoner, whose every write cost O(dataset), was removed (the server refuses the name).

## Evidence

| Guarantee | Test |
|---|---|
| Visibility rule, all pattern shapes, compaction | `crates/nrese-engine/src/index/model_tests.rs` |
| Snapshot isolation, overlay reads, concurrent readers | `crates/nrese-engine/tests/it/engine_tests.rs` |
| Bulk loads equal transactional loads (parallel, append/replace, durable) | `crates/nrese-engine/tests/it/bulk_load_tests.rs`, `crates/nrese-store/tests/it/bulk_load_tests.rs` |
| Inferred stack: read models, disjointness, both stacks against a model across compaction, checkpoints and reopening | `crates/nrese-engine/tests/it/inferred_stack_tests.rs` |
| Crash recovery, torn tails, corruption, checkpoints | `crates/nrese-engine/tests/it/durability_tests.rs` |
| SPARQL semantics against an oracle | `crates/nrese-sparql/tests/it/differential_tests.rs`, `native_differential_tests.rs` |
| Pipeline: cancel vs. commit, gate rejection | `crates/nrese-store/tests/it/mutation_pipeline_tests.rs` |
| Write cost independent of size (HTTP, end to end) | `benches/baselines/v2-write-scaling-*.json` |
