# Instruction counts of a landing

How many instructions a change adds to or takes from seven store cases, counted under callgrind for two commits
in one fleet job. **It reports and decides nothing.** A merge page quotes it only as a count. It can't see time
(the same instructions can take longer: cache and TLB misses, layout), memory, input and output, or waiting.
It counts the whole process with a thread pool of one: no thread's work is lost, but a change that only takes
effect with more threads doesn't show. Such a change needs a run with several threads that reaches the changed
path, or a timed run.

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
price: no gate builds or lints the runner. A store call that changed shows as "not comparable" or "no
count" in the next count and is repaired then. Each job runs the runner's tests and clippy first.
