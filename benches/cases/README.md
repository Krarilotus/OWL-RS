# Cases

Every measured case of the benchmark suite, one schema for all of them: a focused case of one
bottleneck and a home-turf comparison with a competitor's benchmark alike. The schema has
this one owner; [suite/suitekit/cases.py](../suite/suitekit/cases.py) validates it
(`python benches/suite/suite.py --check`, and the gate's suite contracts on every commit).

## Files

One file per group, so that the groups' authors never edit the same file. A case's name is
unique across all of them; its group is its file's name.

| File | Group | What |
|---|---|---|
| `core.toml` | core | NRESE's own focused cases: every reasoning profile, maintenance, DL, memory caps, query shapes and operators, services, kernels, layout, plans (the fast suite) |
| `sparql.toml` | sparql | the SPARQL stores on their home turf: QLever, Virtuoso, Oxigraph, Jena; Sparqloscope, BSBM, WatDiv |

A group's file exists once it has a case: the rule reasoners', the DL reasoners' and the
breadth's home-turf benchmarks (Claros, SPB, Datalog programs; ORE 2015, OWL2Bench; SHACL,
GeoSPARQL, vectors) run in their kits today, outside this registry. Which contender has no
home-turf case yet: STANDINGS.md, "Home turf, per contender".

A benchmark family (BSBM, WatDiv, LUBM, ...) is an entry in
[suite/workloads.toml](../suite/workloads.toml): its source, licence, tiers and state, for
the coverage matrix. A case is what runs: one family at one tier, or one bottleneck, and it
names its family with `workload` and `tier`.

## A case

```toml
[[case]]
name = "bsbm-explore-100k"                 # unique across benches/cases/
area = "query"
what = "BSBM explore mix, 100 k products: 12 queries of an e-commerce browsing session"
workload = "bsbm"                           # the family it measures (workloads.toml)
tier = "100k"
levels = ["full"]                           # focused (level 2), full (level 3), or both
semantics = "none"                          # what NRESE computes
data = "volume:bsbm-100k.nt"                # a frozen dataset (datasets.toml), or a generator
queries = "@bsbm-explore"                   # benches/competitors/queries/bsbm-explore
metric = "sum_p50_ms"
check = { "q.q01.rows" = 10 }               # known answers, before any time counts
expect = { answers = ["jena", "oxigraph"] } # the reference systems, in order (answers.py)
systems = ["virtuoso:plain", "qlever:plain", "oxigraph:plain", "jena:plain"]
home_turf = "virtuoso"                      # whose documented strength this is
scenario = "native"                         # native, matched or frontier (PROTOCOL.md §3)
needs = ["docker"]                          # what the host must have (hosts.toml `has`)
cap_gb = 16
est_min = 20
```

| Field | Meaning |
|---|---|
| `name`, `area`, `what` | the case, its area (below), what it measures in a line. Required |
| `workload`, `tier` | the benchmark family and tier it runs (a key of suite/workloads.toml) |
| `levels` | `focused`, `full`: the levels that run it ([../README.md](../README.md#four-levels)); default both |
| `est_min` | minutes a run is expected to take on a measure host: what the queue plans with |
| `needs` | `docker`, `java`, `apptainer`: what the host must have; a runner refuses a host without |
| `scenario` | `native` (default; each system as its documentation tunes it), `matched` (the same CPUs and memory for all) or `frontier` (one dimension swept) |
| `semantics` | what NRESE computes: `none`, `rdfs`, `rdfs-full`, `rdfs-plus`, `owl-horst`, `owl2-ql`, `owl2-rl`, `owl2-el`, `owl2-dl`, `custom` (N3 rules), `el`, `dl`, `canonical`. Required |
| `data` | `KIND key=value ...` for `perf_lab generate` (seeded, with its own answers in `.expect.json`), `volume:FILE` (the datasets: a full-level case's file is frozen in [../datasets.toml](../datasets.toml)), `ore:ID` (an ORE 2015 ontology), `concat:A+B`, or `none`. Required |
| `extra`, `data_alt` | more data specs loaded with it; a second file the DL tools check |
| `queries` | a directory of `.rq` files: `NAME` (benches/fast/queries/NAME), `@FAMILY` (benches/competitors/queries/FAMILY), `lubm` or `owl2bench` (benches/reasoning/queries), or a generated set (`@vectors`, `@parse`, `@cache-log`) |
| `tool`, `args`, `env`, `setup`, `repeat`, `sweep`, `tool_loads` | how NRESE measures it: `perf_lab` (default), `tableau`, `classify-el`, `classify-horn`, `endpoint-classify` (a fresh server per process: the data loaded by `PUT /dataset/data?default`, one `GET /dataset/classification` timed, its answer checked against `reference`, or its `subsumptions`, the pairs of its closure, counted; marked incomplete or not 200 fails as not answered), `endpoint-consistency` (the same server under OWL 2 DL: the load timed, in which it decides the consistency, then its word in `/dataset/info`, the `answer`); their arguments (`{data}`, `{scratch}` substituted), environment, a one-time setup, fresh-process repetitions, argument sweeps (substituted too) |
| `fresh_scratch` | `true`: every fresh process starts with an empty `{scratch}`, removed after the case: a load into a new store (`--store {scratch}/store`) each repetition, never into the one an earlier process filled. Not with `setup` |
| `page_cache` | `["warm"]` (default), or with `"cold"` and/or `"store-cold"`: fresh processes alternate, the page cache emptied before each cold and store-cold one by the host's `cold_cache` command; store-cold then reads the binary and its libraries back in (store cold, code warm; native runtime only); a host without the command runs warm and says so |
| `timeout_s`, `cap_gb` | the time limit of a DL tool; the memory cap without swap (required) |
| `metric`, `counters` | the number the case is timed by (a path in the result: `sum_p50_ms`, `reason.p50_ms`, `load_s`, `cold_ms`, `whole_ms`, `clients.p99_ms`, ...); further work counters to compare exactly. `metric` is required |
| `check`, `pinned` | known answers, checked before a time counts: `path = value` (`expect.KEY` is the generator's answer; a number or string is pinned, with `pinned` saying where it comes from, required for a bare number), or `">= 0.9"`, `"has X"` |
| `timed_only` | in place of `check`: why no check judges the answer in a run of NRESE alone (fast.py). The run's record, its `--rows` and the gate's row say it |
| `route` | the plan or engine path the case must take: `path = "OP VALUE"` (`==`, `<=`, `>=`, `has`, `lacks`) |
| `expect` | `{ answers = [SYSTEM, ...] }`: the reference systems the comparators' captured answers are checked against, in order (the first with a complete, stable answer, confirmed by the next; never NRESE: [../suite/suitekit/answers.py](../suite/suitekit/answers.py)); default jena, oxigraph, virtuoso, qlever. Single answers the case checks (`q.NAME.value`, `q.NAME.rows`) are known answers to every system, but for one that runs its own rules of a name in `OWN_RULES` (below) |
| `reference` | a reference taxonomy file for the classification cases |
| `phases` | a classifier tool's case (`classify-el`, `classify-horn`): the phases it is compared by; default all the tool prints and `wall`, the process's whole run as the harness times it (below, "What the tool can resolve"). A case that leaves one out declares `wall` too. The others stay in each record and report. A server's case (`endpoint-classify`, `endpoint-consistency`) has its request alone and no `wall`: it declares `["request"]` |
| `older` | `{ "v1.5.0" = { check = { "reason.inferred" = N }, why = "REASON" } }`: the count an earlier release gives where `check` pins another, a number and never a query's rows. A release gate checks that release's side against it, and no other side ([../PROTOCOL.md](../PROTOCOL.md) §5). What an older release's tools don't report at all stands once, with the first release that does (`REPORTED_FROM`, [../suite/suitekit/cases.py](../suite/suitekit/cases.py)) |
| `absent` | `{ "v1.5.0" = "CAPABILITY" }`: a release-gate baseline, by its release (`base` and `main` mean the two builds before v1.5.0), whose product lacks what the case needs; the gate declares no hypothesis against it and the verdict names it "main has no CAPABILITY" ([../PROTOCOL.md](../PROTOCOL.md) §5). A baseline that has it but whose measurement build can't run it is absent only by the maintainer's entry in [../release-tradeoffs.toml](../release-tradeoffs.toml) |
| `outcome`, `known`, `frontier` | a known product issue: the outcome a run ends as (`memory-limit`, `gave-up`, `timeout`, `unsupported`, `wrong`), what the issue is (required with an outcome), and the settings to run it once more past its limit (`cap_gb`, `timeout_s`) |
| `systems` | the comparators, `SYSTEM:SEMANTICS`: `plain` (the same SPARQL on the same data), `closure` (NRESE's closure, for stores without reasoning), `rewritten` (NRESE's rewritten queries), or the system's own `rdfs`, `rdfs-plus`, `owl-horst`, `owl2-rl`, `owl2-ql`, `custom`, `el`, `dl`, `shacl`, `text`, `geosparql`, `federation`, `vector`. A system is a key of [../suite/systems.toml](../suite/systems.toml). `[]`: NRESE only. Required |
| `home_turf` | the competitor whose documented strength the case is ([../CATALOG.md](../CATALOG.md) §6); the standings count the case for it |
| `rewrite`, `hangs`, `not_run`, `settings`, `tracks` | what rewriting can express (`expressible`, `per-query`, `not-expressible`); comparator pairs known to hang (`"system:semantics" = "why"`, not run again); pairs not run because no fair measurement of them exists yet (as `hangs`, with the reason); the suite's settings for every comparison of the case (`SKIP_COUNT = "1"`); comparator settings tracks (defaults, best configuration), each beside those |
| `guards` | the wins of docs/design/performance.md §0 the case measures |

Areas: `access`, `cache`, `concurrency`, `dl`, `federation`, `geo`, `kernel`, `layout`, `load`,
`maintenance`, `memory`, `operator`, `parse`, `plan`, `query`, `rdf12`, `reasoning`,
`rules`, `service`, `shacl`, `text`, `vector`. `access` is reasoning under access control: what
a restricted reader may see of the inferred statements.

Paths in a perf-lab result: `reason.inferred`, `reason.rounds`, `reason.p50_ms`,
`commits.p50_ms`, `commits.incremental`, `closure_after_commits.equal`, `loaded`, `load_s`,
`shacl.results`, `clients.qps`, `canonicalize.equal`, `q.QUERY.rows`, `q.QUERY.value`,
`q.QUERY.operators`, `sum_p50_ms`, `peak_mib`, `cgroup_peak_mib`; the DL tools': `answer`,
`whole_ms`, their telemetry's counters (`branch_points`, `clauses`, `nodes_created`, ...),
`hash`.

- `load_spilled`: whether the load's statements went to disk in chunks (`budgets.bulk_load_memory`), as the engine
  says it when it publishes the load.
- `commits.statements_after_adding`: without reasoning, the asserted statements before the first commit that
  doesn't insert, by the store's own number. The commits' data are added and removed again, so a lost insert
  and its lost delete leave no trace at the end: only this number shows them.
- `commits.statements_after`: those at the end, read one by one once the readers have stopped. The store's own
  number must be the same, or the run fails: so a write that was counted and lost, at once or in a later
  merge or checkpoint, is found. Both, and the look-up before a delete, use the index's subject order.
- What neither shows: a statement missing only from the predicate or the object order, or one that reads miss for
  a while and a delete still finds (`commits.read_rows` shows some of these); the same wrong graph or term in an
  insert and its delete; one statement lost and one too many before the same count; what is missing on the disk
  alone (`disk.proof` checks that).
- `commits.read_rows.QUERY.least`, `.most`: without reasoning, the fewest and the most rows that a read of the
  query found while the commits ran: by the readers beside them, and by two reads of the lab's own, untimed,
  one before the first commit that doesn't insert and one at the end. So the most doesn't hang on when a reader
  comes by. Reported where every query of the set names its variables and computes none; each row must have a
  value for each, and no value holds a brace. `churn-stated` asks by predicate and object, by object and by
  subject, so it shows a statement it asks for that one of these orders of the index lacks. It doesn't show:
  - a statement it doesn't ask for: it asks for one added person in 500;
  - a loss from the order by predicate, then subject: none of its queries reads that one;
  - too few rows while people are being added, as long as the 400 stated before are there: 402 for 405 passes;
  - a wrong term in the place of a right one: rows are counted, not compared.
  Before these queries the readers of the same five cases asked for what only rules derive, and found nothing:
  figures of those reads don't compare with today's.
- `commits.refused_ms`: the time of the commit that was refused (it ends the commits, and is
  none of `commits.p50_ms`'s).
- `first_reads.p50_ms`, `first_reads.p99_ms`: with `--first-read`, the query run right after each
  commit by the thread that committed, timed whole. `first_reads.again_p50_ms`: the same query once
  more on the same revision, its cost without the wait.
- `first_reads.rows_after_adding`, `first_reads.rows_after_removing`: the first reads' rows, summed
  apart over the commits that insert and the others. Checked both: reads that lag behind their
  commits lose rows in the one and gain as many in the other. Reads that find nothing show no lag.
- `answers.QUERY`: a digest of the query's whole answer as it is written, in its order. For a
  query whose `ORDER BY` fixes one answer: a tie it leaves open would make a legal answer wrong.
  Writing it runs the query once more after its timed runs.
- `bag.QUERY`: the same with the rows in any order, for a query without `ORDER BY`. Only where
  the rows are fixed: a `LIMIT` that leaves a choice has many right answers.
- `states.STATE.runs`, `states.STATE.removed`: with `--then-commits FILE`, which measures the
  queries again (`QUERY@STATE`) after each file's commits, the index's runs in that state and
  the statements its commits removed. The state is the file's stem, before the first `loaded`.
  One run left means a merge folded the commits into the load, and the case no longer times
  what it names. `commits` and `merges` tell how many there were.
- `q.QUERY.cache_hits`: with `--cache-hits`, what the result cache (`--cache-bytes`) answered in the
  query's timed runs, whole results and parts. 0 where a case says that its queries never repeat.
- `q.QUERY.cache_entries`: with `--empty-cache`, what the query's last run left in the cache that was
  emptied before it. 0 where nothing of it is kept.
- `recall`, `recall_worst`: of a vector case, the share of the true nearest its five queries found, and
  the worst query's own. Read from the answers each side's perf lab writes.
- `gate.proof`: with `--shacl-gate`, `held` where the SHACL commit gate did what the setting says:
  every commit changed the store and was checked or, with it off, none was (with `--gate-passes`, one
  that takes the last active shape away has the receipt that says so); the violating update of
  `--gate-probe` refused at its node or, with it off, let through, and that of `--gate-passes`,
  which the commits' changed shapes allow, let through; and a validation of the whole store finding
  the same before and after the commits (`shacl.results`: how many). Else it names the points that
  failed. Over a store without receipts, as v1.5.0's, it says `no receipts` and never `held`.
- `disk.proof`: with `--disk-proof`, `held` where the commits did with the disk what their store
  says. On disk: every single one made an `fdatasync`, each of a file longer than the last one's, the
  last as long as the log; the file system is one that a disk keeps; and the store's files, copied and
  opened, hold its revision and statements. In memory: none made an `fdatasync`. Else it names the
  points that failed. That the data outlives a power cut isn't shown.
- `disk.probe_p50_ms`: as many bytes as a commit logs, appended to a file and synced, after every 20th
  commit: the disk's own share. `commits.whole_s` holds these probes too. `disk.marker_write_ms`, `disk.marker_write_many_ms`: a small file
  replaced durably by the product's own steps, beside the store and in a directory of 10,000 files.
- `reopen.proof`: with `--reopened`, `held` where the open replayed the log of a killed store
  whole, wrote nothing and rebuilt nothing; else it names the points that failed (what each asks:
  perf_lab `crash.rs`). Whether inferences are current is asked with `--reason` only.
  `reopen.replayed`: the commits that came from the log. `reopen.without_log_ms`: a copy without the
  log, opened later in the same process: what the open takes without a replay. The first process also
  makes that copy's log directory, so its figure is higher.
- `transaction.proof`: with `--transaction`, `held` where every search in the transaction found exactly
  the documents the generator names, the published one after the rollbacks its own, and no commit came
  beside a transaction. `transaction.lists_first`, `transaction.lists_again`: the lists of the
  transaction's documents that the engine built, by its own count: the fewest at a first search, the most
  at the next ones. `transaction.first_p50_ms`, `transaction.again_p50_ms`: summed over the queries.
- `log.answers`: a digest of a replayed log (`@cache-log`): every entry's rows and, of a one-row
  answer, its value. Both are reported anyway, so the check runs nothing more; the content of the
  longer answers is not in it.
- A query refused at its memory limit has no answer: its `answers.QUERY`, and a log's digest, are
  then unjudged, never wrong, and the run fails for the refusal.

A perf-lab case timed by its load (`load_s`) has a second series, `ready` (per sweep entry,
`ready ENTRY`): the load plus the planner statistics build the load command runs before it
returns, where the side has one (the perf lab's `statistics_ms`, timed apart); a side without
such a step is ready when loaded, its `ready` its load. The release gate compares `ready`
against main only. Against the release base it is not comparable: base's perf lab leaves out
the build its server runs at load, so the gate declares no hypothesis there and `load_s`
compares the load proper.

## Rules every case keeps

- **Answers before time.** Every case checks its answer (`check`): against the generator's count,
  another free system's or a published one. A number that rests on a run of NRESE alone is a guard
  against change, no proof, and `pinned` says so. A case that can't check its answer says that and why
  (`timed_only`); it is refused in a family and clears nothing in a paired comparison. The validation
  refuses a case with neither, unless it is declared to end without an answer (`outcome`), and a bare
  number without `pinned`. What NRESE's own rules reach is no known answer for a system with rules of its
  own (`OWN_RULES`, [../suite/suitekit/workloads.py](../suite/suitekit/workloads.py)). Every comparator's full answers are captured and checked against the reference
  systems ([../suite/suitekit/answers.py](../suite/suitekit/answers.py)) before its time
  counts. A wrong or incomplete answer is a verdict, never a time.
- **Equal terms.** All systems of a comparison run on the same host and configuration
  ([../hosts.toml](../hosts.toml); compare refuses otherwise), under the case's `scenario`;
  native means each as its documentation tunes it, matched the same CPUs and memory.
- **Home turf.** A competitor's case is its own benchmark, its own data and queries, at its
  published scale, with its recommended configuration; NRESE runs the same.
- **Licences.** Results of licensed systems never leave the machine
  without the vendor's written consent ([../competitors/README.md](../competitors/README.md)).
- **Known issues stay visible.** An expected outcome fails no gate but every run's verdict
  says it; a case is never weakened to pass.
- **What the tool can resolve.** A phase that prints 0 at the tool's own step is a reading
  below its resolution, never a missing one. The gate judges it as such (PROTOCOL.md, "The
  counter's resolution"), and `wall`, the whole process timed by the harness, covers it. A
  classifier case's family holds every phase and `wall` by default, so no case needs to leave a
  phase out. A case that does (`phases`) declares `wall` too, and names why in a comment.

## Running

| What | How |
|---|---|
| a change timed against its base, on the fleet | `python benches/suite/abba.py run --a BASE --b CHANGE --cases A,B` or `--areas X` (`--plan`: the estimate and where it can run; [../abba/README.md](../abba/README.md)) |
| the release gate, on the fleet | `python benches/fast/release_gate.py jobs CAND --base BASE --main MAIN --plan`, then `--submit` |
| NRESE's measurement of cases | `python benches/fast/fast.py run --cases A,B` (Docker, or `NRESE_FAST_RUNTIME=native`) |
| the comparators of cases | `python benches/fast/fast.py compete --cases A,B [--systems S]` |
| a comparison of two runs | `python benches/fast/fast.py compare BASE NEW` |
| validation | `python benches/suite/suite.py --check` |
