#!/usr/bin/env bash
# This tree's counting programs over the releases they count against: benches/count's runner and the perf lab,
# compiled over the crates of the last release that benches/count/night.toml names, then of the first one where it
# names one, checked and not built, as benches/count/night-job.sh builds them. Without it only a count finds that
# one no longer fits a release's crates (24 Dec 2026). check.sh runs it, in push and quick, where one of the
# programs changed. All are tried.
# The runner's own tests and lints, and whether its features are the server's, are its count's (benches/count/job-parts.sh).
set -euo pipefail
cd "$(dirname "$0")/../.."
root=$PWD lab=crates/nrese-store/examples/perf_lab
fail() { echo "over-release.sh: $*" >&2; exit 1; }
named() { sed -nE '/^\['"$1"'\]/,/^\[[a-z]+\]$/ s/^'"$2"' = "([0-9a-f]{40})"$/\1/p' benches/count/night.toml; }
others() { awk -v RS= -v ORS='\n\n' '!/name = "nrese-count"/' "$1"; }
# The guard's 75 (no verdict) stands, as in check.sh.
failed() { [ $code -eq 75 ] || code=$1; }
# In the gate's target directory, whose disk the build admission's space is and which the gate's sweep covers, by
# one name: what a killed run left goes with the next.
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target"
work=$(cd "$target" && pwd)/over-release
rm -rf -- "$work"
trap 'cd "$root" && rm -rf -- "$work"' EXIT
# Their own target: a release's crates in the gate's would push out this tree's. A release's warnings are its own.
export CARGO_TARGET_DIR=$work/target CARGO_BUILD_WARNINGS=allow
code=0
for which in release first; do
  cd "$root"
  [ "$which" = release ] || grep -q "^\[$which\]" benches/count/night.toml || continue
  release=$(named "$which" commit) tree=$(named "$which" tree)
  [ -n "$tree" ] && [ "$(git rev-parse -q --verify "${release:-none}^{tree}")" = "$tree" ] \
    || fail "benches/count/night.toml names no $which commit with its tree here: '$release', '$tree'"
  # One place for both: their crates have different versions, by which cargo keeps them apart.
  src=$work/src
  rm -rf -- "$src"
  mkdir -p "$src"
  git archive "$release" | tar -x -C "$src"
  rm -rf -- "$src/benches/count" "${src:?}/$lab" "$src/.cargo"
  git archive HEAD benches/count "$lab" .cargo | tar -x -C "$src"
  # From here in the release's source, so with its toolchain.
  cd "$src"
  cp Cargo.lock "$work/lock"
  sed -i 's|^members = \[$|&\n    "benches/count",|' Cargo.toml
  timeout -k 10 600 cargo metadata --format-version 1 > /dev/null
  [ "$(others Cargo.lock)" = "$(others "$work/lock")" ] || fail "the runner changes the $which's lock file: no count would take it"
  # A release without the type for a set of graphs keeps them in the access itself: the perf lab's older form.
  form=()
  grep -rqs 'pub struct GraphPatterns' crates/nrese-sparql/src || form=(--cfg flat_graphs)
  "$root/scripts/cargo-guarded.sh" check --locked -p nrese-count || failed $?
  "$root/scripts/cargo-guarded.sh" rustc --locked -p nrese-store --example perf_lab --profile check -- "${form[@]}" || failed $?
done
exit $code
