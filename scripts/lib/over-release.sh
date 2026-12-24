#!/usr/bin/env bash
# This tree's counting programs over the release they count against: benches/count's runner and the perf lab,
# compiled over the crates of the release that benches/count/night.toml names, checked and not built. Without
# it only a count finds that one no longer fits the release's crates (24 Dec 2026). check.sh runs it, in push
# and quick, where one of the programs changed; both are tried, and either's failure is its own.
set -euo pipefail
cd "$(dirname "$0")/../.."
release=$(sed -nE '/^\[release\]/,/^\[[a-z]+\]$/ s/^commit = "([0-9a-f]{40})"$/\1/p' benches/count/night.toml)
git cat-file -e "${release:-none}^{commit}" 2> /dev/null \
  || { echo "over-release.sh: benches/count/night.toml names no release commit that is here: '$release'" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
src=$work/src lab=crates/nrese-store/examples/perf_lab
mkdir "$src"
git archive "$release" | tar -x -C "$src"
rm -rf -- "$src/benches/count" "${src:?}/$lab"
git archive HEAD benches/count "$lab" | tar -x -C "$src"
# The runner is a member of the counted tree (benches/count/job.sh), whose lock then gains its entry alone.
sed -i 's|^members = \[$|&\n    "benches/count",|' "$src/Cargo.toml"
cargo metadata --manifest-path "$src/Cargo.toml" --format-version 1 > /dev/null
# Its own target: the release's crates under the gate's would push out this tree's. The release's warnings are its own.
export CARGO_TARGET_DIR=$work/target CARGO_BUILD_WARNINGS=allow
# A release without the type for a set of graphs keeps them in the access itself: the perf lab's older form.
form=()
grep -rqs 'pub struct GraphPatterns' "$src/crates/nrese-sparql/src" || form=(--cfg flat_graphs)
code=0
scripts/cargo-guarded.sh check --locked --manifest-path "$src/Cargo.toml" -p nrese-count || code=$?
scripts/cargo-guarded.sh rustc --locked --manifest-path "$src/Cargo.toml" -p nrese-store --example perf_lab \
  --profile check -- "${form[@]}" || code=$?
exit $code
