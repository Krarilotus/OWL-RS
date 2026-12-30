# The benchmark protocol

The rules every benchmark in this directory follows. A number that wasn't measured this
way isn't used in a claim. The kits implement the rules: the suite's driver
(`suite/suitekit/`), the DL kit (`reasoning/dl/`), the perf lab. Where a kit departs from
a rule, its README says so and why.

Sources: the ORE 2015 competition report (Parsia et al., JAR 2017) on loading, timeouts and
correctness disputes; the reasoning benchmark design
([docs/design/reasoning-benchmark.md](../docs/design/reasoning-benchmark.md));
the DL performance plan ([docs/design/owl2-dl-performance.md](../docs/design/owl2-dl-performance.md)
§5); the owner's decisions on fairness (30 September and 2 October 2026).

## 1. Terms

| Term | Meaning |
|---|---|
| system | a store or reasoner as it is started (`suite/systems.toml`); a build variant (`variant-of`) is a system of its own |
| workload | data, a task (load, reason, query, update, validate, classify) and a check (`suite/workloads.toml`) |
| tier | a workload's size or variant (LUBM 100, `dbpedia-core`, ORE `dev`); the *standard tiers* are the ones a full comparison runs |
| regime | the entailment a system computes for a reasoning workload: none, rdfs, owl-horst, owl2-rl, owl2-ql, direct (DL) |
| pair | a workload tier on a system |
| run | one invocation of a driver over some pairs; it has a results directory, a manifest and a record |
| repetition | a pair measured again from a fresh store (`--runs`) |
| measured repeat | a query executed again within one repetition after the warm-up (`--query-runs`) |
| outcome | how a pair came out: ok, partial, wrong, failed, timeout, skipped, restricted |

## 2. Correctness before speed

- **Checked before timed.** A time counts only when its answer has been checked:
  - against the expected answers (LUBM's published counts, the W3C suites' results);
  - against a reference (owlrl's or Nemo's closure, the DL reference reasoners);
  - or against the other systems within the same regime (the driver's cross-check).
- **Rulesets before times.** The OWL 2 RL rules are complete only for ground assertions over RL ontologies without punning or annotation-property axioms (OWL 2 Profiles, Theorem PR1); elsewhere they are sound only, and stores add or omit axiomatic triples and some RDFS rules. When answer counts differ between rule reasoners, compare their rulesets first: a difference there is a semantics difference, not a wrong answer.
- **A wrong answer is a finding.** It is reported as `wrong`, never as a time. The report and the comparison list wrong answers first.
- **No majority votes.** When references disagree, a person settles the case with a minimised witness and records it (`reasoning/dl/private/disputed.tsv`, kept locally).
- **Match the oracle to the task.** Exact bags preserve duplicates and RDF term
  identity; a total order additionally permits exact sequence comparison. Unordered
  `LIMIT`, tied ordering and other permitted nondeterminism need case-specific
  legal-output checks. Different permitted outputs alone are not a wrong answer.
  Each system is compared with one reference, never by majority, and the strict and
  the value comparison are recorded apart: an integer typed `xsd:int` where the
  reference has `xsd:integer` is a value match, timed, with its datatype difference
  kept and named beside every verdict; no other type for an integer is timed
  ([suite/suitekit/answers.py](suite/suitekit/answers.py)). Don't add an ordering to
  the measured query, or treat equal counts as complete validation. An approximate
  task declares its quality target before timing.
- **Timeouts aren't answers.** An exact service never turns a timeout into "not entailed" or an empty result.

## 3. Fairness

- **Same hardware opportunity, declared resource scenario.** Every system of a
  comparison runs on the same machine and runtime. Numbers from different machines
  are never compared. Choose the scenario before running, and do not pool scenarios:
  - **Native capacity:** each system gets suitable documented settings and the
    available host capacity. Do not impose an extra memory or CPU quota merely to
    make the harness fit. Record actual heap, internal memory, thread, affinity and
    ancestor-cgroup settings; an unlimited container can still have a limited parent.
    `DOCKER_MEMORY=0` is the existing suite override for no added container memory cap;
    it does not remove a JVM heap or another system's internal limit.
  - **Matched resources:** all systems get the same explicitly selected external
    CPU/memory envelope for that scenario. A JVM heap is part of its process memory,
    not an equivalent envelope for a native process. Give each system appropriate
    internal settings within that envelope and record them.
  - **Scaling and frontiers:** vary a declared resource, concurrency, data-size or
    quality dimension; keep the other conditions fixed. Existing capped fast cases
    remain useful here. A boundary outcome is coverage, not a fast successful answer.
  Isolation and client capacity are prerequisites in every scenario. If a host
  cannot meet a case's requirements, report the blocked pairing or use a suitable
  host for the entire comparison; do not silently shrink its input or add a cap.
- **Every system's strengths count.** Nothing is switched off to level the field.
  - Systems with a result cache run twice: cache off (repeated runs measure evaluation), then, after a restart, cache on (what a user sending the query again sees).
  - Both lines are reported.
- **Two views of the client.** Some servers send a small answer in pieces and wait for the client's acknowledgement, which Linux delays by 40 ms on a reused connection. Every system's queries are therefore asked twice, by the same client from the same start (a server started afresh, its caches empty): as a plain client, and acknowledging at once at the server's own address.
  - The second view alone gives the verdict; the first stands beside it, waits of its connection included.
  - A lead is claimed only where seven conditions are all shown ([versus.py](suite/suitekit/versus.py)); anything else (one view alone, answers checked by counts only, a second attempt in the folder) gives none.
- **Defaults first, tuning documented.** Each system runs with its documented defaults and the vendor's recommended settings for the workload. Any further tuning is in its adapter, with the reason, and applies to every run.
- **The measurement infrastructure must accommodate the task.** Complete answer
  recording and validation belong to the harness. Their CPU, memory, disk and time
  are reported separately from the system under test, with any shared-host
  interference disclosed. A recorder retaining every prior answer is a harness
  defect, not a reason to truncate results, reduce the workload or omit a system.
  Preserve raw answers and exact multiplicities; validate large answers without
  accumulating the whole campaign in RAM. Keep validation outside timed execution
  and label lifetime peaks that include an untimed validation replay.
- **Regimes are compared only within themselves.** A reasoning workload names the regimes it accepts, in order of preference, and each system runs the first one it has.
  - **NRESE runs every case,** in every profile it has (RDFS variants, OWL-Horst, OWL 2 QL, RL, EL, DL). Each case keeps its own NRESE baseline. Competitors run only the cases whose semantics they support.
  - **Stores without reasoning** (QLever, Oxigraph, Virtuoso, …) run the plain-SPARQL cases. They also run a reasoning workload's queries over NRESE's closure loaded as data. That compares the query side fairly and puts a number on what reasoning in the store buys.
  - **Stores without reasoning, by rewriting:** a query that needs inference is also run on them as NRESE's own OWL 2 QL rewriter prints it, as property paths (`rdf:type/rdfs:subClassOf*`, the headline form) and as enumerated `VALUES` (secondary), never rewritten by hand. NRESE runs the path form too, with reasoning off. Expressible this way: OWL 2 QL, RDFS and property axioms between named individuals (sub-properties, inverse, symmetric, transitive, regular chains); RL and EL per query only. Queries needing recursive RL/EL rules, `sameAs` or DL are reported per system as not expressible.
  - **A profile no competitor supports** is reported in a column of its own, not as a comparison.
  - **Home turf:** each competitor also runs on what it documents as its strength (the v2 merge checklist, §3).
- **Licensed systems** follow [competitors/README.md](competitors/README.md):
  - their rows carry `publish = permission`, and their numbers stay on the machine;
  - their records say only that they ran (`restricted`).

## 4. Measurement

- **A fresh store per repetition.** Load, store size, restart until the server answers, then a count of every statement (lazy reasoners do their work there), then the queries, then the server's peak memory. After each repetition, its containers, store and scratch are removed.
- **Interleaved repetitions.** Per workload tier, every system's first repetition runs, then every system's second, each round in an order rotated by one. Drift on the machine (background I/O, heat, scanning of new files) then falls on every system alike. A regression check of one system runs the old build as a system of its own, interleaved in the same way (`benches/probes/ab-load.py` for loads).
- **Repetitions:**
  - 3 per pair for a check (`--runs 3`);
  - 10 for a run behind a published claim;
  - 1 only for a smoke test, which is never compared.
- **Warm-up and first execution.** Each query's first execution on a fresh server
  is recorded apart (`repeat` 0), followed by `--query-runs` measured repeats. The
  suite's preceding count query can already warm indexes, the JVM and filesystem
  cache. This is first-query latency, not evidence of an OS-cold run; a cold-cache
  claim needs the separately recorded cache-control procedure below.
- **Order.** Queries run in rounds over the whole mix, each round shuffled. Repetition r uses seed `seed·1000 + r`, so every system gets the same orders, and the order is recorded in each row. The DL kit shuffles the axiom order for its robustness runs.
- **Limits.**
  - Per load: `--timeout-s`, default 3600.
  - Per query: `--query-timeout-s`, default 300.
  - Per DL task: 300 s on the development tiers, 1,800 s on the full tiers (ORE's limit).
  - A limit is reached as `timeout`, never as a time.
- **Memory.** Report process peak RSS, container/cgroup charged lifetime peak and
  phase observations as different measurements. Cgroup accounting includes more
  than process RSS. Record which processes and phases each number includes; a
  cumulative high-water mark cannot be subtracted to obtain a phase peak. Missing
  lifetime accounting stays unknown. Sampled observations are labelled as samples,
  regardless of run length, and cannot establish that brief peaks were absent.
- **Isolation.**
  - No other benchmark runs on the machine at the same time.
  - Containers that must stay up are idle.
  - The manifest records the machine's Docker CPU and memory limits.

**Claim runs on Linux** (the checks host, a Linux workstation, or a cluster) add what a desktop can't promise:
- the memory limit of each system's cgroup (`memory.max`) and its peak (`memory.peak`) instead of sampled RSS, beside the process's peak RSS: the cgroup's counts the page cache its reads were charged, which depends on what the host had cached (the fast suite's LUBM 100: 2,375 to 4,700 MiB for one build);
- the system's cores pinned (`--cpuset-cpus`), the client on others;
- the CPU governor on `performance`, turbo as configured and recorded;
- the page cache dropped before each cold run (`echo 3 > /proc/sys/vm/drop_caches`, sudo);
- all of it recorded in the manifest.

## 5. Statistics

- **Per query:** the median of the measured repeats within a repetition, then the median over the repetitions.
- **Spread:** the range of the per-repetition medians relative to their median. With one repetition, the interquartile range of the repeats. The spread is reported next to every comparison.
- **Per pair:** the sum of the query medians (first and repeated executions apart), the load time, store size, restart time and peak memory, each as a median over the repetitions.
- **Comparing two runs or two systems:** the ratio per query, and the geometric mean of
  the ratios beside the ratio of the sums. A change counts only beyond a relative
  threshold, the measured spread of both sides and an absolute floor; throughput is
  judged per client width; lost cases and answers come first and never vanish into the
  work both sides finished. Thresholds are chosen before measuring, and their values and
  exceptions have one owner: [fast/README.md](fast/README.md#comparing).
- **Corpora** (ORE, the W3C suites, generated ontologies):
  - solved counts;
  - median, p90, p95 and p99;
  - a PAR-2 score (a timeout counts twice the limit);
  - cactus plots.
  - Never a mean over the solved tasks alone.
- **Claims are made on a blind holdout.** For a tuned corpus, a fixed and seeded 20% is never looked at while optimising.
- **Ablations.** An optimisation is shown as an on/off chain on one build, with the same hardware, input order and limits.

### The release gate

One question: does the head lose, in time or memory, on any workload, against the last release?
An earlier release timed beside it only tells ("Two releases", below); a gate against any other
baselines asks it of each of them. No loss is tolerated: a clear loss blocks
whatever its size, unless it is an approved trade-off (below). With it: every guard of
[docs/design/performance.md §0](../docs/design/performance.md) green, and every W3C suite at
its required counts. `fast/release_gate.py` decides; `scripts/release-gate.sh` runs it as fleet
steps; `release-gate.sh jobs HEAD` writes the jobs. Each part's verdict is `passed` only when
nothing blocks; `verdict` passes only when every part does. Every command runs the code of the
commit it is launched from, never changes not committed: run by hand, `w3c` or `guards` checks
that commit, not the working tree (only the gate's own shell scripts and checker start from it).

**The passes.** One harness for every side: the head's fast suite (its cases, checks and
generator); only the engine's binaries differ, each built by its own revision and toolchain
and verified by SHA-256 in every pass. Every case runs at its declared cap, never lowered: on
the timed host (a Linux desktop, 16 threads on one L3 and NUMA node, 29 GiB; 24 GB a case) those that fit,
on the big host (64 GB, Linux under WSL 2 on a Windows desktop) the
three that need 28 GB (sparqloscope-dblp, bsbm-explore-100m, bsbm-bi-100m), all three versions
there alike. The big host builds nothing: the build job packs the verified binaries
(`release-gate.sh pack`, a tar that keeps their modes) and the big job unpacks and verifies them
again. They are Linux ELF: `jobs` refuses a timed host that isn't Linux in
[hosts.toml](hosts.toml) (the big host's native Windows side, never), and `unpack` fails on any other
system and on a file that isn't ELF. A case left to the big host counts only when its timed part
has it in its plan (`verdict` checks); a case no host can run is *not run* and blocks. Nothing
waives it. The big host is a fleet host of link `wsl` (its VM given 40 GB: the case's 28 GB in a
35 GB slice; swap off, systemd on, the cases' datasets on its own disk); until it runs,
`rg-*-big` waits and the verdict can't pass. The data are prepared once, before any pass (`fast.py prepare`): taken from the host's verified fast inputs where they hold the
file (the generator's output preserved on 9 Oct 2026), else generated by the harness's own
perf lab; never by a side's: a pass on main's binaries would otherwise generate with main's perf
lab (it has no generator), and on v1.5's with an older one.
Every input is recorded with its SHA-256 and whether it is its freeze (`datasets.toml`); each
pass checks the prepared files are unchanged before and after it. A host keeps one read-only
copy of the prepared data for all its gates (`~/owlrs/fast-data-shared`: files by SHA-256,
hardlinked into each gate's `fast-data`, and an index by generator that lets the next gate link
them in instead of generating them); `clean` removes copies no gate has linked for two days. WatDiv's generated query sets
live with the data and are checked file by file against `sparql/queries.sha256`. The frozen
`bsbm-100m.nt` is not N-Triples (5,696,000 objects in Turtle's double shorthand, `2685.34e0`):
the gate **converts** it with `sparql/nt-numbers.py` (typed literals of the same lexical form,
every other line unchanged; the result's SHA-256 is pinned beside the freeze); a host's copy
that isn't the freeze (the timed host's is a Jena riot conversion of a regeneration) is reported as
such. Each timed host runs one fleet job of class *exclusive* (nothing else on the host) of
*blocks* (`release-gate.sh block`, `fast.py block`): in a block each case runs base, main, head,
head, main, base back to back, the next case after it. Each side's two runs of a case are then
centred on the same instant whatever the runs' durations, so a drift linear in time falls on
every side alike; a palindrome of whole passes isn't (a case's runs sit where the other cases'
durations put them: research round 8). The mirror cancels a linear drift, not the cost of a
block's first run (tf2-gate-1, 20 Oct 2026: 15.8 % on one series). So the blocks' orders are Latin
squares: in every k blocks (k sides) each side opens one block and holds each place once.
Each square's relabelling and row order are drawn from the round's seed (`GATE_SEED`, else drawn
and kept in the results), as is the cases' order in each block; both are recorded in every
report. A case's blocks are whole squares (release_gate.py `whole_squares()`: with three timed
sides 2 blocks become 3, 8 become 9): a partial square leaves part of the cost on one side. Every block times each
side from a copy of its build made for that block and removed after it (`fast.py block
--fresh-copies`): new files, read into new page-cache pages (below, *the unit*). A block writes
one report per side and run (`pass-<n>-<side>.json`, each record with its block, layout and
nanosecond times, the report its seed, orientation and copy).
A round's first two blocks run every case, each later block only the cases whose noise needs
more ([fast/measure.toml](fast/measure.toml), "Noise: reduced, not tolerated" below).

**The schedule is checked, not assumed.** Every required baseline is there; every block has
each side's two runs, one layout for all of them; each case's six runs in a block are back to
back and a palindrome (by their recorded nanosecond times); blocks don't overlap; every case is
in at least the round's blocks (two; fewer is diagnostic, never a release verdict; a declared
outcome's case one) and, with several layouts, its blocks cover them evenly. Each report is
complete, of its block's plan, on the clean harness revision at its start and end, on its side's
verified binaries copied for its block, one host and configuration, measured by the same calibration; the CPU
frequency policy the blocks met (each records the host's state) is the same in all.

**main's perf lab** (f9b515e8, a single file) has no `--routes`, requires `--queries`, and
reports per query only `p50_ms`, `min_ms`, `max_ms`, no samples. Its side runs with `fast.py
--no-routes --empty-queries` (read from the build's `CAPABILITIES`): checks of values only
`--routes` reports are *unchecked* (null), never wrong; rows are still checked. A comparison
with such a side uses one value per process on both sides, each process's p50 (the same
`times[len / 2]` in every revision's perf lab), never main's p50 against the head's raw
samples. Each query's rows are compared between the sides; rows that differ block unless a
check pins the head's answer (then the baseline's time is not compared). A case a baseline
can't run (an argument or tool it lacks, a wrong answer of its own) is *not compared* against
it, with that reason: it isn't evidence about the head, and it isn't a pass either: a declared
hypothesis any round didn't compare keeps the verdict NOT PASSED (`release_gate.py verdict`; `abba.py
report` exit 5), its reason listed, until the family or the baseline changes. Two declarations
change the family. A case whose baseline's *product* lacks the capability says so in the
catalogue (`absent = { main = "<capability>" }`): no hypothesis against that baseline, and the
verdict lists it as "main has no <capability>". A baseline whose product has it but whose
measurement build can't run it yet is absent only by an *absence* entry (below), listed
as "not compared by the owner's decision"; without one it stays not compared and blocks. A timed
block never runs a side declared absent either way (its record says `absent`), and the verdict
then counts, per baseline, the cases compared and those absent by product and by decision. The
head failing a case blocks; so does the head stopping at its declared limit where a baseline
completed. A pass that reaches its time limit with its scope held at its memory cap stopped at a
declared `memory-limit` as much as one killed there: the kernel can postpone that kill for many
minutes. Held means, read from the scope when the time limit came: its memory within 1 % of the
cap, and its tasks stalled on memory at least 10 % of the last 10 s (`suitekit/cases.py
held_at_cap`). Its record still says `timeout`; a timeout the cap wasn't holding, or with no such
reading, still fails.

**Two releases.** A gate can time two baselines, or one build under both names, once.

- *Who decides.* The newest release, by its version number, decides, exactly as this section says,
  whatever a job calls it; an earlier release beside it only tells. `RELEASES` in
  [suitekit/cases.py](suite/suitekit/cases.py) is the one place that says so: each release by its tree,
  a line more at each release.
  Where the newest of them isn't among the baselines (a line forgotten, a commit that is no release),
  every baseline decides, the stricter side. Only a baseline the job times can decide: a release named
  for a side it doesn't time is an error of the round. The planner names a baseline's release by its commit's
  tree (`GATE_RELEASES`), and the verdict checks it. The verdict's first line says who decided. A
  report that records no releases, one from before this rule: every baseline decides; reports that
  disagree pass nothing.
- *The plan holds what decides.* A row of a side that decides which was timed and isn't in the plan's
  family is an error of the round, a case with none of its rows too, so the verdict is NOT PASSED: a
  plan made for other baselines, or for another build under a name, would leave nothing to decide.
  Parts timed against different baselines pass nothing together either.
- *What telling means.* The earlier release is timed, tested and shown in every table of round 1 as the other.
  Nothing against it blocks, and no confirmation times it. Its rows are no part of the Holm family: rows that decide nothing would only lower
  alpha / m for those that do, and so hide losses against the last release.
- *What it tells:* the list "Slower than <release>" in the verdict and in `verdict.json`, which the
  release notes' section is written from. It holds each row whose interval lies on the worse side
  against it in any round that timed it, or whose cost emerged there: both times, the ratio and its interval, round
  by round, and how many of them showed it. A row is open until a trade-off naming that release (`against = "v1.5.0"`)
  covers it in every round that showed it. A row that can't be compared, or that the plan left out,
  stands there with why. The list shows a row at 2.5 % one-sided (its 95 % interval), whatever the
  gate's own flag is (4.5 %). So one reading in forty shows by chance; the verdict's head gives the
  number to expect, and the rows more rounds showed stand first.
- *Its own count.* Where an earlier release rightly gives another count than the case's `check`, the
  case says so with the reason (`older`). Then that side is checked against it, no other; a third count
  is wrong on either side, and the head is only ever held to `check`. The verdict names each case held
  to an own count, with both. Never for a query's rows, whose times would be of different work, and
  never in a paired look, whose two trees must count alike.
- *Not reported.* A value that only newer tools print names once the first release that does
  (`REPORTED_FROM`, [suite/suitekit/cases.py](suite/suitekit/cases.py)). On a release before it, by number, the value must be missing, its time is
  compared as any other, and the verdict says "not checked", with the path and the reason. A value that is missing
  without a declaration fails, on every side whose perf lab knows `--routes` (v1.5.0 and later).
- *Its cost.* A third side adds its share of round 1's timed minutes; `release_gate.py jobs` prints it.

The verdict also counts, over all parts, the catalogue's cases none of them planned ("Not planned"),
and names them at its end. It blocks nothing: it keeps a selection from reading like the whole.

**The inference** (`suitekit/gatestats.py`; research round 8, 19 Oct 2026). One question per
hypothesis, all of them declared before any result, the *family*: does the head lose on this
dimension (a case's series' time, a client width's QPS, the scope's anon + kernel memory, the
peak live requested bytes) against this baseline? `release_gate.py plan` writes the family into
the plan (cases x their series and gated metrics x both baselines; about 1,200 hypotheses over
the timed host and the big host); a declared hypothesis a round doesn't test counts at p = 1.

- *The unit.* A block's contrast is log(head's median in the block / the baseline's). With
  several layouts the blocks of a layout are averaged first: the layout is the unit, so its
  variance (tau^2 / K) stays in the error however many blocks repeat it; with one build per side
  each block is a unit. A block is a unit only because it times copies of its own: two rounds timing the same two files gave creaders' read p50 x1.032 and x0.951, each at
  p = 0.001, and a build against a byte-identical copy of itself x1.048 in one session
  and x0.983 in the next, the same in every block of a session. The offset belongs to the file's
  cached instance (up to 0.045 in log against 0.0075 between blocks of one instance); blocks
  timing one instance share it, so the round's blocks weren't independent and its p was
  anti-conservative. A copy per block draws the offset anew: it is in the blocks' variance, and
  a confirmation round no longer inherits round 1's instances. That each copy draws it
  independently is assumed, not yet shown: that run shows that two fixed files differ, not
  that copying and deleting per block redraws the offset (pages can be reused). The first A-A'
  floor run (the timed host) tests it, its copy-to-copy spread across blocks against that run's
  between-file spread; until then the false-block rates of `probes/gate-falseblock.py` (0 of
  2,000 simulated A/A gates with copies, against 0.2 % to 100 % without, by blocks a round) hold
  under that assumption only.
- *The floor.* `release_gate.py floor` writes `noise-floor/<host>.toml` (the private overlay's; `fast/` without one)
  from an A-A' gate on that host (every side one revision; the copies make them different
  instances): per case and dimension, the sd of one block's contrast. Each test takes its units'
  spread as at least that (floor / sqrt(k) for a unit of k blocks), so a loss must be clear
  against the noise measured between instances and sessions, not only against the few blocks'
  own spread. The report names the floor it used, or says the host has none. Open (none blocks):
  the floor file records no host identity, source hashes or freeze
  time, and `read_floor()` checks none; `rounds_of()` doesn't check that rounds are distinct
  campaigns; with layouts timed unevenly often the floor takes their mean replication, exact only
  for equal counts; the copies' file system device isn't recorded; the instance directories are
  the gate's, outside `suitekit/ns.py`'s ownership.
- *Evidence fails closed.* A declared hypothesis of a case the round ran that has neither a test
  nor a stated reason is an error, which blocks the verdict. Stated reasons: the candidate fails
  or doesn't run the case; a baseline can't run it; the baseline doesn't report the metric
  (unsupported by it); or the candidate lost the evidence the baseline has (a series, a client
  width, a memory reading on any pass), which blocks.
- *One build, timed once.* A baseline whose build is an earlier baseline's (a confirmation job's
  main that is its base) is timed once, as that one; the report takes it as that side and leaves
  its hypotheses out of the family rather than declaring them twice. The candidate always runs.
- *A disturbed block is repeated once.* The quiet watcher (`scripts/lib/quiet-watch.py`, started
  by `fast.py block` for the whole block) suspends only the job's own work and records what else
  ran; a block in which work not the job's own used more than a core in more than a tenth of the
  samples is disturbed. It is left out of the statistics, all sides (the disturbance is the
  host's, not a side's: leaving it out is unbiased), its reports kept aside, and run once more.
  *A disturbed block is never part of a verdict (since 8 Dec 2026):* a repeat disturbed again is
  left out too, and a round left with fewer blocks than it ran reads "disturbed: rerun". A pass
  without a watch that took samples reads "unwatched" (a gate pass from before 8 Dec 2026 has its
  block's `quiet-block-<n>.json` as its watch); either reading blocks the round.
- *The test* is one-sided for a loss (a better head is never a loss), a t-test on the units'
  mean log contrast (Student's t computed in the kit; it matches SciPy). Its calibration on
  identical binaries is checked below; an exact sign-flip p is reported beside it where the
  units are 16 or fewer, as a check on the tails, not used to decide (with few units it can't
  reach Holm's thresholds: its smallest p is 2^-n).
- *Rounds are prespecified.* A loss counts when two consecutive rounds show it: rounds 1 and 2,
  or 2 and 3 for one first seen in round 2 (while confirming another case's: kept, never
  dropped). A hypothesis's p is min(max(p1, p2) / 0.9, max(p2, p3) / 0.1), a round not run
  counting 1 (a Bonferroni split over the two paths). Round 2 runs (`release-gate.sh confirm`:
  `rg-<h8>-confirm`, its cases on the same host, their calibrated blocks, 2 to 30) the cases
  with a hypothesis at p1 <= 0.045; round 3 those whose round-2 p Holm could still reject if
  round 3 came out at 0 (with a thousand hypotheses that takes about alpha / m, not 0.005).
- *Holm over the whole family* at alpha 0.05 decides: what it rejects is a confirmed loss
  (blocks unless a trade-off covers it); a tested hypothesis it doesn't reject, with no
  confirmation round due, is *undecided*: the gate bounds no loss, so it never shows one to be
  no loss, and a verdict with one says UNDECIDED (exit 6) where nothing else blocks (else NOT
  PASSED, exit 1), never PASSED; one that any round given didn't compare (not compared, above)
  is NOT PASSED. A round that blocks nothing says UNDECIDED too (its JSON's `timing`;
  its `passed` says only that its report stands, and the report step ends 0). No interim look:
  no block early, so the error needs no spending.
- *The counter's resolution is no verdict either way.* A difference within the counter's step
  (1 µs, 1 µs / K batched, a coarser step the tool prints in, a byte) that the test doesn't reject is
  *unresolved*, reported; a consistent one is tested like any other. No relative tolerance.
  A reading below one step (a block's median under it, a phase printing 0.0) is a reading, never
  dropped: it stands for half a step. Below it on both sides in every block, a hypothesis is
  *below resolution*: outside the Holm family, and covered by its case's measured whole run
  (`time/wall`), or it blocks. Below it on the candidate alone in every block: *vanished*, a gain,
  outside the family. Below it on the baseline alone in every block: *emerged*, a cost appearing
  where there was none to time; outside the family, it blocks from whichever round has it unless
  an `[[emerged]]` entry of the owner's policy covers it. Any other mix of blocks is tested, and
  `unresolved` where it isn't rejected.

Other blocks (a case failing, lost series or answers, a run that doesn't qualify) aren't
retried away: they block from whichever round has them.

**What it gives** (`probes/gate-power.py`). Power is analytic: the noncentral t at alpha / m,
m about 1,200, a contrast's sd the series' run-to-run sd (each side's two runs of a block against
the other's: sigma^2 / 2 + sigma^2 / 2). A round needs, for 90 % power a round (two rounds: 81 %
together, 90 % as sqrt 0.9 a round in the plan) against a 2 % loss: 9 blocks at sd 0.5 %, 16 at
1 %, 40 at 2 %, 79 at 3 %, 206 at 5 %. The false losses on identical binaries, recomputed from
the A/A passes of 18-19 Oct (`gate-power.py aa`: the gate's own comparison and decision on
random pseudo-blocks), are in [NOISY.md](NOISY.md) with the noise per case. A noisy series
barely decides a small loss: those are a work list of their own ([NOISY.md](NOISY.md)), to be
fixed, not tolerated.

**Noise: reduced, not tolerated** ([NOISY.md](NOISY.md); 18-19 Oct 2026). With no tolerance
the gate's power is its noise: at 14 Oct's, a repeatable 2 % loss was caught (confirmed) at
least 90 % of the time in a third of the series. The harness takes the noise down where it
arises, the same for every side:

- *More executions where they are cheap.* `release_gate.py calibrate` writes
  [fast/measure.toml](fast/measure.toml) from the gate host's own passes (an A/A run: one binary
  as every side): a perf-lab case timed by its queries runs them until about 2 s of query time a
  process (`--runs`, at most 2,000, warm-ups 3), a DL tableau case up to 3 s of files a process
  (`repeat`, at most 30 and 40 % of its timeout); `fast.py run --measure` applies it to every
  side, whatever the case's own arguments say, and records it per case. A case whose runs are
  what it measures (a first execution, a reopened store, a replayed log, a sweep, commits) is
  left as it is. Repeated processes pool their samples.
- *Fresh processes where the noise is between them.* The same binary doing the same work
  (identical work counters in every process) takes a different time in each process: its
  memory layout (address randomisation, hash seeds) differs, and in-process repeats can't
  average that. Where a case misses the target even at eight passes, a pass runs up to five
  fresh processes (15 s together at most), the perf lab's `repeat`, a DL tool's `processes`
  (its `repeat` repeats inside one process). Layouts are averaged over, never pinned: one
  fixed layout would make its luck a repeatable difference between binaries.
- *Batched timing for the microsecond cases* (`perf_lab --batch K`: a sample times K executions,
  reported per execution to the nanosecond): a 9 µs query is nine steps of the report's
  microsecond, alone. It needs every side's perf lab to have it (the build's `CAPABILITIES`,
  `GATE_BATCH`). A series batched on both sides in every run has its sample's resolution, 1 µs /
  K: the report's microsecond steps, which a batch divides. v1.5's and main's perf labs can't
  batch, so against them a loss within a microsecond stays unresolved; the gate whose baselines
  batch (v2's successors against v2) resolves them. Likewise a series reported in coarser steps
  (an older perf lab's open time in whole milliseconds, the EL classifier's phases to a tenth)
  has its step as resolution (`release_gate.py quantum`), the coarser side's where they differ.
- *Code layout measured, not argued* (Mytkowicz et al., ASPLOS 2009; Curtsinger and Berger,
  STABILIZER, ASPLOS 2013). With `GATE_LAYOUTS=K` (`release_gate.py jobs --layouts K`) each
  side is built K times: layout 1 the plain build, layout L its timed tools linked with their
  functions in another order (rust-lld `--shuffle-sections=.text*=L`: the same code, other
  addresses; codegen units are not varied, that would change the optimisation, not the layout).
  Block b runs layout (b - 1) mod K + 1 on every side, so any K blocks in a row run all K; the
  layout is the test's unit (above). Built once per revision and layout, reused by every case
  and gate. Each process also gets an environment pad of random size (its initial stack moves,
  on top of address randomisation). `probes/gate-power.py layout` splits each series' variance,
  per revision, into the layouts' and the rest's.
- *Each confirmation runs a link order of its own.* A gate of one layout times round 1 on the plain build, the one that
  ships, and each confirmation round on every side's build in one link order (the timed tools and the server), which
  the round builds first: a row flagged in rounds 1 and 2 shows its loss on the plain builds and again on builds whose
  code sits elsewhere, never on one build's placement alone (a candidate's change moves its placement too). The order
  is drawn among the linker's 2^31 - 2 seeds, never one an earlier round ran. The earlier rounds' p-values are the draw's
  seed: nobody knows it before they are in, and a job written again for the same rounds has the same. The
  round's own report refuses passes that didn't verify every side's build in one order other than the plain build's
  (`release_gate.py confirmation_layout_errors`). The verdict and the next round's plan compare the reports before any
  round is combined: they refuse an order or a program of an earlier round's, and a report given twice
  (`confirmation_round_errors`). The verdict prints the order; it doesn't draw it again. `release-gate.sh build`
  refuses an order whose perf lab or server is byte-identical to the plain build's. The builds run beside other work;
  the round has its host alone from its first block. With a confirmation of a few blocks, Holm
  over the whole family confirms little on its own: the rows flagged in both rounds, each
  round's interval wholly on the loss side, are what the gate's list shows.
- *A row can move with the build.* One commit case took 2.5 to 2.7 ms in four builds of one source and 3.1 to 3.4 ms in
  three others, at equal instructions (29 December 2026). The verdict names each round's build beside its ratio. An
  undecided row slower on one build and faster on another, each interval wholly on its side of 1, *moves with the build*.
  The verdict marks it *undecided* where its rounds lean to a loss together, since a real loss smaller than the swing
  looks the same. Two rounds that agree don't settle such a row either: in that case two equal trees would differ alike
  in two rounds running some 6 % of the time. So a confirmed loss stays one. For the rows so marked and the confirmed
  losses no trade-off covers, the verdict prints one command for each timed part and baseline, of those a look can time:
  the paired comparison (below) in eleven link orders at 3 %, some three hours of builds and one or more alone on the
  host. The others are named with why. A row it clears can go to the approver of
  [release-tradeoffs.toml](release-tradeoffs.toml) with that evidence. A gain has the same doubt: one above some 15 % is
  published only after such a look. What none of this looks for: a loss that the plain build hides in round 1 asks for no
  confirmation; only where another row does can rounds 2 and 3 confirm it.
- *Builds are what they say* (`scripts/lib/gate-publish.sh`). The linker is the toolchain's own
  rust-lld (x86_64-unknown-linux-gnu's default since Rust 1.90; every side names 1.98.1),
  through `cc`, never a host's configured one (RUSTFLAGS replaces a config's, the linker
  variable is pinned); each build reads it back from its binaries (`Linker: LLD 22.1.8`) and
  fails for any other. A build lives in the directory of its identity (the commit built,
  toolchain and `rustc -vV`, the flags rustc gets, linker driver, profile, layout), so binaries
  from before are reused only when all of it matches; its `IDENTITY` adds the linker read back.
- *No thread started in a timed window.* Every revision's perf lab started a canceller thread
  per run just before its timer, and the thread's start ran inside the timed call (1-5 µs on
  microsecond queries, against 0.3-0.45 µs between the engines in a clean loop). One watchdog
  thread for the whole process, started and running before any timing, armed before the timer
  and disarmed after, replaces it: in the head's perf lab, and in v1.5's and main's through
  their *measurement commits*. A measurement commit is a reviewed commit on a side's revision
  that changes nothing but its perf lab (`crates/nrese-store/examples/`) and its two DL tools
  (`tableau_consistency.rs`, `context_classify.rs` in `crates/nrese-dl/examples/`); the gate builds and
  times it for that side ([fast/measurement-sides.toml](fast/measurement-sides.toml), pushed as
  `refs/measure/*`, and only once its side is on a remote ref: the push refuses an unpublished
  side). `release-gate.sh build` refuses one whose parent isn't the side's revision
  or that changes anything else; nothing is patched at build time. From that check to the
  checkout it compiles, every git call reads the objects as stored: no replace ref and no
  graft stands in for them. `BUILD.txt` names the
  commit built, `CAPABILITIES` its timing, and the report refuses sides timed differently.
  `probes/timing-loop.py` measures what the loop adds.
- *Nothing timed that the gate doesn't judge.* A gate's pass doesn't rerun a case past its
  limit (the frontier rerun: 226 s of a 1,018 s pass), and a case with a declared outcome (a
  known limit, whose status the gate checks but never times) runs in the first block only.
- *Blocks where the noise needs them.* Each case's noise (the largest sd of log pass medians
  among its series whose 2 % is above the resolution) sets its blocks a round for sqrt 0.9
  power against a 2 % loss at alpha / m (`gatestats.power_at`); every case gets two, and the
  blocks beyond go where they buy the most power a second, until the timed part's budget, at
  most 30. Later blocks carry the noisy ones.
- *Host hygiene, checked and recorded per pass* (`scripts/hosts/hygiene.py`, its state at the
  pass's start and end in the pass report, problems in the gate's report): the frequency policy
  (driver, governor, energy preference, boost), THP, the CPU and L3/NUMA topology, others' busy
  processes, swap, temperature. Timings are pinned to one L3 and NUMA node where the host's
  configuration names `cpus` (the checks host, a 16-core Ryzen 9 5950X: one CCD, `8-15,24-31`); each case's inputs are read
  into the page cache before it is timed (cold runs empty it themselves); each pass runs under the
  quiet watcher (the fleet's native jobs had none: this user's other busy processes stopped,
  never a desktop's compositor; others' work recorded); the gate's directories carry
  `.trackerignore` (the timed host's desktop indexer reads all of `$HOME`). Settings that need root
  (the governor, boost, THP) are recorded, never changed: the timed host's is performance with boost,
  the checks host's powersave with energy preference balance_performance (a shared host).
- *A timed block runs only on a host in its declared state.* The host's configuration declares its
  `governor` (the first word of the value) and the `background` processes it keeps; any other
  desktop indexer running, another governor, a governor unreadable on any policy, an indexer that
  couldn't be checked, or a host whose configuration can't be resolved, and the block exits 75
  before any case. A native pass is checked at both ends: one that met the host out of that state
  at its start or end, or whose reading there failed, is missing or wasn't checked against the
  declaration, is an error in the round's verdict (`release_gate.py` host_states): a host that is
  wrong throughout passes the between-passes check. `release-gate.sh block` refuses a harness from
  before this check (its fast.py has no `HOST_DECLARATION`). The declaration decides: a host
  declared powersave is in its state on powersave, with no code change. A timed job of its own
  records the same as its first step, `python3 benches/fast/fast.py host-check --out
  "$FLEET_OUT/host-state.json" || exit 75`, with the overlay's environment (`hosts.py`
  overlay_env) that gives it the declaration; the state is private host evidence, written only
  outside the checkout.
- *A row's place in its case's sequence.* The case order in a block is drawn from the seed, so a
  row's neighbouring case varies; the order of a case's own processes (its sweep entries, each
  with its cache modes) never does. A gate may name cases (`release_gate.py jobs --reversed`,
  GATE_REVERSED, carried into the confirmation) that each block runs once more per side after
  every row's run, their sweep entries reversed (each entry's cache order kept, so the first
  process stays warm). That run is kept beside the pass's records: it is no row, no hypothesis,
  enters no comparison, family or floor, and fails no block (its time is planned with the part).
  The report shows each named series's ratio in sequence and reversed, each the median over the
  blocks where both sides read of the block's ratio, with the number of blocks the reversed one
  rests on: one that holds reversed is the case's, one that follows the place is the sequence's.
  Every named case keeps a row per series its runs carry against each timed baseline, also where
  no block read on both sides (zero blocks, no ratio), with its reversed runs that read nothing
  counted by status (failed, absent, not run); a row is missing only for a case the gate did not
  name, and a case whose runs carry no series has one row. A case of one sweep
  entry has nothing to reverse, and naming one is refused.

**The paired comparison.** What a correctness fix costs an input that was right before it, bounded
([suitekit/paired.py](suite/suitekit/paired.py); `release_gate.py paired`, `paired-again`, `bounded`). Three runs of
26 and 27 December 2026 tried it on one host: a known loss of 42 % was signalled; a case known to be 3 % faster, and a
tree against itself, were not. All three were first looks and diagnostics: no run has read *cleared* yet, and the second
look has been tried on simulated passes only. Rows of some 4 µs are too short to be cleared (*The clock*, below).
The release gate asks whether any workload lost; this asks how much one fix can have cost, on the cases it reaches:

- *A control decides, the failing input doesn't.* The input the fix is for is answered wrongly by the reference, so its
  time has no baseline: its wall time and peak memory are shown on both trees, and clear nothing. A nearby input that
  both trees answer right, and that reaches the changed decision, is the control. Two trees that count different rows, or
  classify differently, in any process, are no verdict; a control whose answer no `check` judged in every pass is a
  diagnostic, which clears nothing: both trees may be wrong alike. Its required rows (all it has, or those
  named) and what work it skips are declared before the run; a required row without evidence is no verdict.
- *The bound.* Both trees are built in K link orders drawn at random (seeds of the linker's shuffle, 2 to 2^31 - 1,
  recorded before anything is timed), each timed in two blocks that each tree opens once. An order's reading is the mean
  of its blocks' log ratios. The r-th largest reading bounds the median reading, whatever the readings' distribution: it
  lies below it with probability sum(i < r) C(K, i) / 2^K (K = 5, r = 1: 3.1 %; 8, 2: 3.5 %; 11, 3: 3.3 %). The claim is
  about this protocol's readings on that host, noise included, not a placement's cost apart from it. The plain build is
  timed and shown beside the bound; the gate judges the shipped build.
- *Cleared, or not.* A row is bounded when that reading, at its worst clock end, is at most log(1 + the declared
  precision), 3 % by default. A loss is signalled when the r-th smallest, at its best end, is above zero: a signalled row
  never clears, however small its loss. A fix clears when every required row is bounded and none signals.
- *Two looks at most, one attempt each.* What the first look doesn't clear, a second on ten fresh orders (r = 2, 1.1 %)
  may, alone. Together a row slower than the precision passes at most 4.6 % of the time. A loss is confirmed when both
  looks signal it on the same row. A look is spent by its first timed reading, whatever comes after: a metric missing, a
  killed or disturbed block, a failed run. It is resumed by nothing; the host keeps its mark, and the same question meets it
  however it is asked: names in another order, another count of link orders, a commit that changes no product file. Only an
  interruption before that reading starts again. The reader checks the declaration against this rule again and against
  the digest its attempt recorded before anything was timed; and that the report and the settings read before the first
  block, kept as they were when it began, are of the job's latest attempt, the report of these very passes. It reads the
  cases as the harness holds them.
- *One host.* A look builds and reads the settings on the host that times it, beside other work, and has that host
  alone from its first block.
- *The clock.* Each raw reading is checked by its printed unit, which the tool declares (`time_digits`; a tool that says
  nothing prints as v1.5.0 does); the clock's own grid is measured in every block. What the two may add to a bound is at
  most a tenth of the precision, else the row stays undecided. At 3 % that takes a reading of some 7 µs where the clock
  moves in steps of 10 ns, as the timing host's does: a shorter one can be signalled slower there, never cleared.
- *The settings.* Both trees print the settings they run with; a pair that differs is refused before its first block,
  each setting and both values named, unless `--changes` names it as the change under test. An older tree prints its own
  through its measurement commit: its product tree plus what the perf lab and the two DL tools print. Git's list of that
  difference is kept beside the result, and a path outside those tools' sources is no verdict. Where a tree prints
  none, before the first block or in any one process, the pair is a diagnostic, "settings not checked", and clears
  nothing. The printed settings stay with the
  job's results: a page or a commit message never quotes them.

`probes/paired-rule.py` runs the whole rule, through the code that decides, on simulated comparisons: how often a real
loss passes, how often none is called one, and how often a row without a loss clears.

**Trade-offs and exceptions.** [release-tradeoffs.toml](release-tradeoffs.toml) is the only thing
that accepts what the bar forbids, and only its `approver` adds to it. Each entry carries the approval:
the date, `by` (the file's `approver`; in a file from before that key, its entries' one name), the reason, the approval's words verbatim
and their source. A *trade-off*
accepts a loss: it names a case, a dimension, optionally the baseline, the largest ratio the
loss's interval may reach, and the win that pays for it, which must show as *better* in the same
report. In every entry, and in a case's `absent`, `base` and `main` mean the two builds they were
written for (`ENTRY_BUILDS` in suitekit/cases.py), whatever a gate calls so now; a new entry names a
release. The `ready` rows of load cases go by the same rule, left out only against the old `base`, so
A-B-B-A runs and landing timings compare them too: 14 of 1,007 rows over the whole catalogue, 6 of a
landing's 54. A covered loss is reported as an *accepted trade-off*; anything beyond its bound, without
its win, or on another dimension blocks. An *absence* accepts that a baseline isn't compared on
some cases (`cases`, or a `pattern` of their names) because its measurement build can't run
them yet: it names the baseline (`side`), the reason and the `port` planned to compare them. An *exception* accepts one case's wrong answer: a
candidate's `wrong` outcome blocks unless one names that case and outcome, wherever the baselines
stand, even where the case declares the outcome and every baseline is wrong too; a declared
`outcome` and `known` issue explain evidence and grant nothing. Only `wrong`, plus confirmed
losses as now, needs a named exception. A declared `memory-limit`, `gave-up`, `timeout`
or `unsupported` blocks where a baseline completes. Where every side stops, it's listed in the
verdict and doesn't block: only wrong answers disqualify, and the bar's time and memory loss
rule. An *accepted* entry waives nothing: it lists rows accepted for a release with the reading
accepted (ratio and interval, on its tree), which the verdict prints beside the row's flag. The verdict reads
the file at the candidate's commit, never from a report, and lists every entry it applied and
every exception the candidate didn't need. The list starts empty.

**Memory, one policy** (research round 8). Tested, where both sides report them: the scope's
anonymous and kernel memory at its peak (Linux: `anon` + `kernel` of the case's cgroup
`memory.stat`, sampled every 50 ms by fast.py outside the measured process; the file cache the
case's reads were charged is left out, it depends on what the host had cached: rl-lubm100 2.3 GB
of 4.7) and, with `--count-live`, the perf lab's peak live requested bytes (allocated and not
yet freed; `requested_mib`, counted with `--count-allocations`, is the cumulative total, never a
peak; `--count-allocations` alone counts calls and bytes, as the baselines' perf labs do). Reported, never
tested: the process's own peak by its kind (`peak_kind`: VmHWM on Linux; on Windows
`peak_private_commit`, PeakPagefileUsage, beside `peak_working_set_bytes`), each phase's peak
(its own window: none where the platform can't start one, never the lifetime's under the
phase's name), the cgroup's `memory.peak`. Work counters are reported (more than 2 % more work
is marked); the gate's question is time and memory.

**W3C and guards** (the checks host, `release-gate.sh w3c`, `guards`). The suites run with their
data required (`NRESE_W3C_REQUIRED`: a suite without its data fails, never skips; the OWL 2
test cases pinned by SHA-256) and `--nocapture`; each suite's counts are checked against
[fast/w3c-expected.toml](fast/w3c-expected.toml): no failure, at least its passes, at most its
known skips and disputes. The kits are the ones that file declares, each with the suites its own
log reports; the checker launches them (`release_gate.py w3c --run`), and a kit that exits
non-zero or without passing libtest summaries fails, whatever its log says. The guards are the
test names §0's Guard column gives; each must run and pass (a name no test has, or an ignored
one, fails: docs and code disagree), under a test run that exited 0.

**One candidate.** Each check writes a receipt: the commit and tree it ran, the build identity
(`scripts/lib/gate-key.sh` `gate_identity`), the host and job, every unit it launched with its
exit code and log's SHA-256. `verdict CAND ...` passes only when every timed part timed CAND's
tree and every check's receipt names it (a merge commit of the same tree is the same candidate);
a result without a receipt, a timed directory without its report, or two results of one kind in
the checks' directory are refused. Each check's step first writes its attempt record, a new file
beside its result (`KIND.attempt.SEQUENCE.json`: the sequence its name, created exclusively, so
two overlapping attempts never hold one sequence and a taken name sends an attempt to the next;
never replaced or removed; inside, a fresh random id and the tree), and its result and receipt
carry that id: the verdict takes a result only of the newest record's id, so an earlier result the
step couldn't remove (a Windows reader holding it, or its record) is refused as stale, and a newest
record without its result is refused too. A history it can't order (a sequence held twice, a name
of another form, anywhere in it) passes nothing.

```sh
bash scripts/release-gate.sh jobs HEAD --out jobs/   # the build, timed, big and checks jobs
fleet submit jobs/*.toml                             # with FLEET_OWNER set; then fleet results ... --to R
bash scripts/release-gate.sh confirm R/rg-H8-timed R/rg-H8-big --out jobs/   # rg-H8-confirm, rg-H8-big-confirm
fleet submit jobs/rg-H8-*confirm*.toml               # then confirm again on every round's results, if pending
bash scripts/check.sh stack HEAD                     # the Windows stack guard's fleet job: the verdict needs its pass for the tree
bash scripts/release-gate.sh verdict HEAD R/rg-H8-timed R/rg-H8-confirm R/rg-H8-big R/rg-H8-big-confirm R/rg-H8-checks
```

## 6. Records: every number traceable

- **Raw results.** One CSV row per measured step (`suite/suitekit/schema.py`) and the logs. They stay in the run's directory, which git ignores.
- **Manifest.** `manifest.json` in the same directory, one entry per invocation:
  - the commit, and whether the tree was dirty;
  - the machine (CPU, threads, RAM, OS) and Docker's own limits;
  - the protocol settings and the relevant environment;
  - every image's content id and every dataset's size.
- **Run record.** `runs/<run>.toml`, committed ([runs/README.md](runs/README.md)): the
  builds compared and their identities, the host and scenario, the protocol, the inputs
  and results by SHA-256, and a verdict per case; the raw samples stay with the results.
- **Status.** `STATUS.md` is generated from the registries and the records.
- **Baselines.** `baselines/` holds committed NRESE numbers that later work is compared against. A change that makes a tier's sum more than 5% slower, beyond the noise, explains why or doesn't merge.

## 7. Publishing

- **Free systems.** Results of systems with `publish = free` may appear in committed documents.
- **Permission systems.** Results of systems with `publish = permission` (GraphDB, RDFox, Stardog, AnzoGraph) appear only with the vendor's written consent, recorded in [competitors/README.md](competitors/README.md).
- **Datasets.** Their licences are in `workloads.toml`. A dataset without a stated licence (the integration workload) needs its authors' agreement before its results are published.
- **Papers.** Every number in a paper names its run record.

## 8. When benchmarks run

- **In bulk.** Implementation and tests come first; benchmarks run in bulk at the end of a batch of work (`suite/batch.sh`), not after each change.
- **Before a milestone.** NRESE runs on its standard tiers and is compared against the last baseline run. The other systems rerun only where their pairs are missing or their versions changed.
- **Cleanup**, on every machine:
  - Containers, stores and scratch go after every run.
  - Verified shared inputs ([hosts.toml](hosts.toml)), seeds, hashes, unique fixtures,
    reference answers and retained results stay; neither a finished run nor low disk
    space authorizes deleting them.
  - Remove only identified owned disposable stores, containers, scratch and obsolete
    builds after final use. Keep caches and images planned runs need.
  - Installed tools and the `nrese-bench/*` images stay.

## 9. Threats to validity, and what answers them

| Threat | Answer |
|---|---|
| Docker Desktop's VM on Windows adds overhead to I/O and memory | every system runs under the same VM; the manifest records its limits; claim runs repeat on Linux (the checks host, or a cluster) |
| The OS page cache makes a second load faster | interleave fresh-store repetitions; identify OS-cold numbers only when the recorded cache-control procedure was used |
| A load timed around `docker run` includes the container's start (a few hundred ms on Docker Desktop), which dominates the smallest tiers | the manifest records a no-op container's start (`container_start_ms`); NRESE's own load phases are in its load log; small tiers are read as start-up plus load, and claims about load speed use tiers whose loads take seconds |
| Sampled `docker stats` can miss short peaks differently across systems | retain kernel lifetime accounting through container exit, record its scope and qualify its lifecycle; otherwise label memory as sampled/unavailable and withhold lifetime-peak claims |
| Freshly written datasets are scanned in the background while the first runs measure (batch 1 of 3 October: YAGO tiny's load 36% slower in the suite, 3% in an interleaved A/B) | datasets are frozen and kept (`benches/datasets.toml`), not prepared before each run; repetitions are interleaved |
| Thermal or background noise | shuffled order, repetitions, the spread reported, a noise threshold on comparisons |
| One dataset favours one design | several workloads per task; the basics mix uses five real datasets; DL corpora are stratified |
| Tuning on the test set | the blind holdout (§5) |
| An adapter misconfigures a competitor | defaults and vendor recommendations only (§3); the first run of an adapter confirms its capabilities; answer counts are cross-checked |

## 10. Checklist for a run

- [ ] `suite.py status`: the pairs to run are chosen, and the baseline run is named.
- [ ] The machine is quiet: no build, no other benchmark, nothing touching the shared containers.
- [ ] `suite.py run --dry-run`: the steps are as intended.
- [ ] Run it through `suite/batch.sh`, from a worktree of one commit.
- [ ] Check with `suite.py report`, then `suite.py compare BASE NEW`: wrong answers first, then regressions.
- [ ] Record with `suite.py ledger`, fill in purpose, baseline and findings, then `suite.py status --write`.
- [ ] Commit `runs/` and `STATUS.md`, never the raw results.
- [ ] Clean up: containers, stores and scratch at once; datasets once the results are concluded (or below 100 GB free).
