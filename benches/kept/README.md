# Programs over the released versions, built once

A released version never changes, so a program over it is compiled once on each host and kept.

    program=$(bash benches/kept/kept.sh v1.5.1 perf_lab) || exit 1
    "$program" ...

It runs in a fleet job, from the job's checkout, and prints the program's path; what it did stands on stderr. The first job
on a host builds the program with its own cores and memory. For `ask` that took two to five minutes, and 694 s on a busy host:
give the job 4 GB and a time limit that allows for 12 minutes. **Never for a timed job.**

- **The version** is a release that [night.toml](../count/night.toml) names, by its name or by a commit with its tree. Any
  other commit is refused: a head under test is built in its own job.
- **The program** is one of the version's own, by its name (`nrese-server`, `perf_lab`, `dl_classify`,
  `tableau_consistency`, `context_classify`, any other example), or a folder: [`ask`](../ask/README.md), which answers
  questions from a file, or one of your own.
- **The profile** is `release` unless a third argument names another.

## A folder

A folder with a `Cargo.toml` and one program is laid beside the version's `crates/`, so it names them as
`../crates/nrese-store`. It is a workspace of its own, by a line `[workspace]` that it has or gets, and is built with its
own profile settings.

- Without a `Cargo.lock` it takes the version's, and is refused where that doesn't pin all it needs.
- A `prepare.sh` in it runs first, in the version's source: for a program that needs a crate changed.
- Every file in it is in the key, so keep scripts that only read results elsewhere.

## Answers

    answers=$(bash benches/kept/kept.sh v1.5.1 ask --answers questions.jsonl) || exit 1

prints the path of [`ask`](../ask/README.md)'s answers to the file, asked the first time and kept: they are the same as long as the
questions, the data files they name and the program are. Only on request, so nobody gets a kept answer unawares.

- Not kept: a file with a `count`, and a run that ended badly.
- A query with `NOW()`, `RAND()` or `UUID()` comes back with the values of its first run.
- Files over one version are asked one after another on a host.

## What is kept

`~/fleet/cache/owlrs-gate/kept/VERSION-PROGRAM/PROFILE-KEY/`: the program, `KEY` and their hashes; answers in
`VERSION-ask-answers/KEY/`, whose key has the hashes of the questions and the data too. The key is the version's tree,
the program's files, the profile, the toolchain, `RUSTFLAGS`, the CPU and the C compiler. Another one of them is another
entry. The hashes are checked at each use, and a program that fails is built again. Two jobs that ask at once build it once. An entry
that nobody used for 14 days goes with the gates' sweep.
