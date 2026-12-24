#!/usr/bin/env bash
# The fleet job of benches/count/night.sh: night-job.sh BEFORE HEAD CRATES (full ids), in a checkout of
# the tool's own commit, which has both in its history. Only the fleet starts it.
#
# The sides lie far apart, and neither need know this tool. So the tool's commit lends both its runner,
# its perf lab and its build settings (.cargo/config.toml): they differ by their product alone.
#
# Results ($FLEET_OUT): job.sh's, with the lab's hashes in lab-sha256.txt, the tool's commit in tool.txt,
# and night.py's asked.json and plan.json.
set -euo pipefail
before=$1 head=$2 crates=$3 out=$FLEET_OUT here=$PWD
# Where `build` takes the runner from.
after=$(git rev-parse HEAD)
# shellcheck source=job-parts.sh
. benches/count/job-parts.sh
echo "$before $head" > "$out/pair.txt"
echo "$after" > "$out/tool.txt"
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
  if cargo build --release --locked -p nrese-store --example perf_lab > "$out/logs/build-lab-$1.log" 2>&1; then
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
