# Instruction counts of a landing

How many instructions a change adds to or takes from seven store cases, counted under callgrind for two commits
in one fleet job. **It reports and decides nothing.** A merge page quotes it only as a count. It can't see time
(the same instructions can take longer: cache and TLB misses, layout), memory, input and output, or waiting.
It counts the whole process with a thread pool of one: no thread's work is lost, but a change that only takes
effect with more threads doesn't show. Such a change needs a run with several threads that reaches the changed
path, or a timed run.

**Large copies go by vectors** in both counts (`COPIES` in `report.py`). By itself the C library copies a block above a
size that the machine sets, some 2 to 32 KiB, with an instruction that callgrind counts once a byte, about ten times as much.

    export FLEET_OWNER=t3:<your own thread>
    bash benches/count/count.sh BEFORE AFTER     # the line's tip before and after; prints "no count yet"
    bash benches/count/count.sh report JOB       # once the job has ended, from AFTER's version of the tool

BEFORE is an ancestor of AFTER. The job is shareable, never timed, and runs on one host only: `COUNT_HOST`, or the
list `count` in the private overlay's `[fleet]`. The report's last line names it where it is known: leave that
line out of a public text. A run costs about 35 host-minutes, about 18 on the clock with the runner's own checks.
Put the first command's line on the merge page and replace it with the report: a count that never came stays
visible there. The job goes to the fleet as `background`, behind everything somebody waits for, and gives up after
a day; `COUNT_PURPOSE=builder` before the command names another purpose.

## The cases

| case | one call | what it answers |
|---|---|---|
| commit | two SPARQL updates that move a member's type and back, under OWL 2 RL | the inferred types moved |
| request | a three-pattern SELECT, parsed, run and written as JSON, without the result cache | all 300 rows |
| lookup | whom one node knows, under a filter of two conditions, asked as the request is | both rows |
| lateral | whom each known node knows, by `LATERAL`: the right side runs for each of 300 nodes | all 1,600 rows |
| rebuild | a full OWL 2 RL closure over a chain of 32 classes with 64 members | the same number inferred on both sides |
| classify-horn | the classification of 1,500 Horn classes (the suite's timed case has 3,000) | context-core, 284,399 subsumptions |
| classify-tableau | the classification of number restrictions over a union | tableau, 2 subsumptions |

HTTP and loading are outside all of them. Of a query's answers the first and the last are checked row by row, those
between by their length. **Reads that no case shows:** the counted count and the reads under compact equality. A
landing that changes them gets a hand-made count; the first loss found that way brings its case in.

## What a row says

- **no count**: a run failed or answered wrongly, the runner fails its own tests or clippy, the job didn't
  end well, or a file the report needs is missing or fails its check (then all seven).
- **not comparable**: the runner doesn't build on a side, the sides' tools, release settings or answers
  differ, or a side's runner and server turn on different features of our crates.
- **not compared**: both sides are one program.
- **within the spread**: no larger than equal runs differ.
- **below the threshold**: more than the spread, at most 0.25 %; for the two classifications at most 1 %.
- **a step**: more than both.

**The 1 % of the classifications rests on one set of 15 equal runs** (22 Dec 2026). They differed by up to
0.8 % (horn) and 1.3 % (tableau), probably by the hash tables' seed, one per process. Of all their splits
into five and five others, the largest difference of the two medians was 0.94 %, so 1 % leaves little
room. With a step between 1 and 2 % in a classification, count the pair once more before looking for a cause.

A train's step belongs to the whole train: count its packages one by one to find it.

## Changing it

`report.py` holds the plan (cases, calls, runs), `src/` the cases, `job.sh` the recipe, with its
build in `job-parts.sh`. Both sides are counted with AFTER's runner and plan.

The crate isn't listed in the root workspace: the product's Dockerfile copies `crates/` and the root
manifests only, and a member elsewhere would break its build. `job-parts.sh` adds it on both sides alike. The
price: a gate only checks that the runner compiles over the releases that `night.toml` names, where it changed
(scripts/lib/over-release.sh); none lints it or runs its tests. A store call that changed shows as "not comparable" or "no
count" in the next count and is repaired then. Each job runs the runner's tests and clippy first.

## The night plan

A second plan, with its own list and report: the catalogue's cases on the last release and on one head.

    export FLEET_OWNER=t3:<your own thread>
    bash benches/count/night.sh [HEAD] [--crates A,B]   # prints the job's name and how to get its table; --crates: only their rows
    bash benches/count/night.sh report JOB [--json] [--best TABLE.json ...]   # the table, what counted more first

`night.toml` is the list and says what a row can be. **A row's figure** is what one call costs: the median of
five processes with twice the calls less the median of five with the calls, over the calls. A load is a file
against one of twice its size, so it is the second half's cost.

**It says what it saw of the instructions, never "level" or "faster".** A pool, a table or a lock that threads
share can cost far more time than instructions, so only a time beside a row clears it.

**Above its best:** keep each night's `--json`, and give the earlier ones with `--best`. Each row then says how far its
ratio to the release stands above its lowest in them, and at which commit that was. A row that is above it by more
than its bound, or above any other of them, both spreads taken off, stands first every night, whatever it says against
the release, until it is back or somebody accepts it: from then on, the tables before that day are no longer given. That
accepts everything they hold, the other rows' rises too. A wider `bound` in `night.toml` accepts one row's rise, against the
release and every night. A row with a wider bound that is above its best by more than 0.5 % says so in words, whatever else it says.

- Only the same row counts: its definition, the text of its query, update and rules, for a landing row the runner's source,
  and the head's own answer. A row that isn't comparable with the release is held against a night when it wasn't either. If the
  perf lab has changed, the row says so: the change may then be the lab's.
- Only a table whose processes started like today's counts: relative paths, a fixed environment, the same settings of the C
  library. After a change of these the first table says in its first line that the tool has changed; count the heads that
  hold a best once more.
- Only a head in this head's history counts, so a package isn't held against a line it doesn't hold. A commit with a
  release's tag counts for every head, though a patch release stands on a branch of its own.
- "Not known" is not "unchanged". Under the table stands how many rows have a best, and which tables were left out.

**Two releases.** The word in a table is always against the last release. While `night.toml` also names a `[first]` one, each
row has a second figure against that: the head's ratio to the last release times the last release's own ratio to the first,
which is counted once, at its tag, for all rows (`COUNT_BEFORE=<first> night.sh <last release>`). Give that table with
`--best` every night.

- A bound below 0, a gain that has to stay, holds against the first release; against the last one the usual 0.5 % does.
- A row above the first release by more than its bound is **open**. The first line names these rows, and they stand above
  the quiet ones, but without a cry, except in the first table that shows one: it stands on top, marked "new". Once open, by
  the tag's table or a night's, a row stays so until its figure is within its bound. A guarded gain that the last release
  didn't have yet is "new" too when a head loses it.
- A figure within its bound has no word, also where the spreads of its two counts reach over the bound.
- **What isn't known is named in the first line too:**
  - "At its limit": the figure lies above the bound, but by less than half of it or than both spreads together, whichever is
    more, so it isn't shown that the row does. A guarded gain (a bound below 0) isn't named there: its margin is 0.25 points or
    both spreads, and by so little it is still a gain.
  - "To be counted again": the last release counts otherwise tonight than in its tag's table, though it is the same program.
    Count that table again.
  - "Not counted": the row is new or has changed since the tag, or has no count in that table: count it again. Or it has no
    count tonight.
  - "Answers otherwise": the answers of the two releases or of the head differ, or the sides of a `kept-` row keep a different
    number of parts of the same answer. There is no figure, and somebody has to look.
- A row with a memory limit (`fits`) isn't held against the first release.
- What makes only the first release dearer or cheaper, such as a change of the perf lab, isn't seen here. So count the head
  against it directly once a week and for each release candidate (`COUNT_BEFORE=<first> night.sh`): a table of its own, to be
  read beside the night's.
- With a new last release the bests begin anew: the nights against an earlier one are left out.
- Mispredicted branches and missed code lines are held against the last release alone.
- A wider `bound` holds in all of these: against both releases, and in the check on the tag's table.

**A table clears only what its rows run.** A change in code that no row runs shows as no more.

| It says | When |
|---|---|
| **more** | by more than the bound (0.5 %; 1 % for the classifications, 1.5 % for two repeated LIMIT queries), the spread taken off |
| fewer | by more than the spread and more than the bound |
| more, within its bound | by more than the spread |
| no more | the rest that was compared |
| **gain shrank** | in a count against the first release: the row's bound is below 0, a gain that has to stay, and it no longer does |
| **unsteady** | the spread leaves open whether the change is beyond the bound |
| fits, **no longer fits** | the query was answered within the row's memory limit, or no more on the head; it is not counted |
| not comparable, not compared | the sides answer differently, keep a different number of parts of the answer in the cache, or one of them doesn't build; both are one program |
| no count | a run failed or answered wrongly, or didn't keep the answer of a `kept-` row; every row, if the job didn't end well or a file is missing |

- **Code lines missed, branches mispredicted,** the release to the head, a call: for the smallest rows, simulated in three
  runs beside the five, with a second-level cache (`[code]` in `night.toml`). A query can be slower at the same count because the
  processor waits for code. They don't change what the row says. It is **to be timed** where it mispredicts 5 % more branches, and
  more by 200 or by 3 for each 1,000 instructions of the release, whichever is less: the first line names it. All three
  numbers are provisional. **A row without the mark isn't cleared:** a query can be slower with no more instructions and no more
  mispredicted branches, so only a time clears it.
- **The planted loss:** one row's query runs 2 % more often on the head than the row says. If the report
  doesn't find that, beyond what the same query's own row shows, no row counts.
- **The route:** where a side's plan lacks an operator the row names, the row says so beside its figure, which
  may then show nothing of what the row is there for.
- **What both sides share:** the perf lab, the runner and `.cargo/config.toml` come from the commit you
  submit from. So a head without this tool can be counted, if it is in your history.
- **One commit against itself** (`COUNT_BEFORE=X night.sh X`) checks the tool and shows the spread.
- **Hosts:** valgrind exactly as `job-parts.sh` pins it has to be in the host's package sources. Shown on Ubuntu
  24.04, with 6 and with 16 cores; a job takes an hour to an hour and a half.
- **The perf labs' features:** the lab is an example, so it is built with its side's dev-dependencies. What they
  turn on and a server doesn't have is counted too; the report names where the sides differ.
- **The size of the store:** how a query is prepared depends on it, and the step for `exists-ql` lies between 75 statements,
  its own, and some thousands. So it asks beside 200,000 that it doesn't touch, as in a user's store, and so does
  `exists-tiny`, without reasoning. The other small questions under OWL 2 QL have 5,000 of their own.
- **The result cache** keeps a part of a query only if it took 20 microseconds or more. Under the counter all
  takes longer, so the cached rows also count keeping what a server would let go. The row with another subject
  at each call holds the lab's own work for each query file too, about two fifths of it, so a change shows
  smaller there. The `kept-` rows empty the cache before each call, which is counted too. An ASK and a LIMIT
  with changing subjects aren't counted: equal runs lay too far apart.

**What reads as no more here and may be slower,** besides time, memory, disk, waiting and HTTP: what a process
does once (its start, the first execution, the first half of a load); copying more memory, which counts about a tenth of an
instruction a byte; parsing, in the rows of a repeated query;
work on more threads than one: equal runs lie too far apart there; a change of `.cargo/config.toml` or of a setting only
the server has; a wrong answer with the right number of rows where a row compares only that.
