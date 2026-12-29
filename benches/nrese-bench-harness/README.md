# nrese-bench-harness

A Rust HTTP client that drives SPARQL endpoints for the benchmark kits. Its own Cargo
workspace (own `Cargo.lock`, checked by `scripts/check-locks.sh`); the gate runs its tests.

```sh
cargo run --release --manifest-path benches/nrese-bench-harness/Cargo.toml -- <command> [options]
```

| Command | What | Used by |
|---|---|---|
| `query-mix` | runs a directory of queries against an endpoint: warm-up, repeated runs, fixed or seeded shuffled order, timings and result counts | the suite (`benches/suite`) |
| `write-scaling` | batch-load throughput, single inserts and sequential COUNT latency as the store grows | the suite |
| `generate` | writes entities of the form `write-scaling` loads as an N-Triples file | `benches/competitors/prepare-entities.sh` |

`fixtures/catalog-cache/` holds published vocabularies ([sources and licences](fixtures/catalog-cache/README.md)); a test of the store reads PROV's.

`cargo run … -- help` prints every option. Reports go where `--report-json` says; nothing is
written into the repository.

`write-scaling` accepts NRESE, a reference endpoint, or both. For a reference endpoint alone,
pass `--reference-kind <kind> --reference-base-url <repository-url>`. It checks
the numeric Person count and every expected probe subject after each step; an HTTP
200 response alone cannot qualify a result. Requested sizes are rounded down to
whole four-triple entities. Reports distinguish requested triples, actual entity
triples, newly loaded triples and cumulative probes. These checks do not compare
every generated label, date and link or validate an inferred closure.

The default `--reset true` drops all data in each selected benchmark repository.
`--reset false` preserves unrelated background data but requires an empty benchmark
namespace and no existing Person instances; it is not a resume mode. Compare only
runs with the same initial-state policy. Data checks run outside per-operation
latency samples. Concurrent readers and incremental reasoning are separate workloads.
