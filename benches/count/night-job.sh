#!/usr/bin/env bash
# The fleet job of benches/count/night.sh: night-job.sh BEFORE HEAD CRATES (full ids), in a checkout of
# the tool's own commit, which has both in its history. Only the fleet starts it.
#
# The tool's commit lends both sides its runner, its perf lab and its build settings. The lab is an example, so
# it also turns on what its side's dev-dependencies name: lab-features-SIDE.txt holds that for the report.
# Results ($FLEET_OUT): pair.txt, host.txt, tools-SIDE.txt, sha256.txt, lab-sha256.txt, tool.txt, counts.tsv (side, row, calls,
# run, instructions, exit, answer), refused.txt (why the sides can't be compared), broken.txt (what of the runner's own checks
# failed), night.py's asked.json and plan.json, logs/, and last of all `complete`. Without it there is no count.
set -euo pipefail
before=$1 head=$2 crates=$3 out=$FLEET_OUT here=$PWD
# Where `build` takes the runner from.
after=$(git rev-parse HEAD)
# shellcheck source=job-parts.sh
. benches/count/job-parts.sh
echo "$before $head" > "$out/pair.txt"
git rev-parse "$after" "$after:crates/nrese-store/examples/perf_lab" > "$out/tool.txt"
# The release is counted as a commit of this line: it must be the release's tree.
python3 benches/count/night.py release > "$work/release"
read -r release tree < "$work/release"
[ "$before" != "$release" ] || [ "$(git rev-parse "$before^{tree}")" = "$tree" ] || refuse "before: not the release's tree"

lab=crates/nrese-store/examples/perf_lab
overlay() {
  rm -rf -- "$lab" .cargo
  git -C "$here" archive "$after" "$lab" .cargo | tar -x
}
# lab SIDE: the perf lab over the source that `build SIDE` left, as bin/lab-SIDE.
lab() {
  cd "$work/src"
  cargo tree --locked -e normal,dev,features --prefix none -p nrese-store > "$work/tree"
  grep -oE '^nrese-[a-z0-9-]+ feature "[^"]+"' "$work/tree" | sort -u > "$out/lab-features-$1.txt"
  # A release without the type for a set of graphs keeps them in the access itself (perf_lab/support.rs);
  # scripts/lib/over-release.sh repeats this test.
  local flat=()
  grep -rqs 'pub struct GraphPatterns' crates/nrese-sparql/src \
    || { flat=(--cfg flat_graphs); echo "perf_lab built with ${flat[*]}" >> "$out/lab-features-$1.txt"; }
  if cargo rustc --release --locked -p nrese-store --example perf_lab -- "${flat[@]}" > "$out/logs/build-lab-$1.log" 2>&1; then
    cp "$CARGO_TARGET_DIR/release/examples/perf_lab" "$work/bin/lab-$1"
  else
    refuse "$1: the perf lab doesn't build"
  fi
  cd "$here"
}
build after "$head"
lab after
build before "$before"
lab before
cmp -s "$out/tools-before.txt" "$out/tools-after.txt" || refuse "the sides' tools or build settings differ"
[ ! -s "$out/refused.txt" ] || finish
(cd "$work/bin" && sha256sum before after) > "$out/sha256.txt"
(cd "$work/bin" && sha256sum lab-before lab-after) > "$out/lab-sha256.txt"
python3 benches/count/night.py run "$crates" "$work" "$out"
# The job's own peak, for the next one's ask.
awk '{ printf "peak %d MiB\n", $1 / 1048576 }' "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.peak" >> "$out/host.txt" || true
finish
