# Programs over the released versions, built once

A released version never changes, so a program over it is compiled once on each host and kept.

    program=$(bash benches/kept/kept.sh v1.5.1 perf_lab) || exit 1
    "$program" ...

It runs in a fleet job, from the job's checkout, and prints the program's path; what it did stands on stderr. The first job
on a host builds the program with its own cores and memory: ask for a release build's. **Never for a timed job.**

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

## What is kept

`~/fleet/cache/owlrs-gate/kept/VERSION-PROGRAM/PROFILE-KEY/`: the program, `KEY` and their hashes. The key is the version's tree,
the program's files, the profile, the toolchain, `RUSTFLAGS`, the CPU and the C compiler. Another one of them is another
entry. The hashes are checked at each use, and a program that fails is built again. Two jobs that ask at once build it once. An entry
that nobody used for 14 days goes with the gates' sweep.
