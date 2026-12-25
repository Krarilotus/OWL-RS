#!/usr/bin/env bash
# The push tier as a fleet job, on its host: the step scripts/lib/fleet-gate.sh submits (kind
# owlrs.gate). Never run it by hand on a fleet host; only the fleet starts it.
#
#   scripts/lib/gate-job.sh MODE TREE LIST_HASH -- FILES...
#
# It runs the tree's own scripts/check.sh MODE in a worktree that stays from one gate to the next
# (~/fleet/cache/owlrs-gate/wt: only what changed gets new mtimes, so builds stay incremental),
# after checking that its checkout is TREE and its file list hashes to LIST_HASH. One gate at a
# time per host (a lock): gates share the host's one cache with /verify:
# a target directory of the gates' own per
# toolchain release (target-gate-<release>, kept within NRESE_GATE_BUDGET_GB by
# scripts/cargo-guarded.sh), each entry's last use recorded, one sweep for the whole cache
# (NRESE_HOST_CACHE_GB).
#
# MODE nightly (scripts/check.sh nightly) runs in push's entries and under its lock.
# MODE quick (scripts/check.sh quick) keeps what it uses in a directory of its own, quick/ (its lock,
# wt, files, target-quick-<release>, py-*), so it never waits behind a push gate, nor a push gate
# behind it, and no sweep of push's, an older runner's or /verify's (bin-*, target-*, py-*, node-*,
# wt/target at the cache's root) can match it: quick/ is swept by quick alone, under its lock.
# A second quick check beside it runs in quick-2/, the same again (its build up to 40 GB): the fleet, which
# knows no locks, sees one that waits use nothing, and so sent seven to one host, six to wait (24 Dec 2026). Where
# the disk hasn't room for it, or both run, a check waits for quick/.
#
# NRESE_GATE_BORROW (its submitter's, scripts/lib/fleet-gate.sh): a push gate or a quick check that finds
# its own directory's lock taken runs in the other's if that is free, all it writes there, and its record
# says `borrowed`; both taken, it waits for its own. Never the nightly run.
#
# Its tools: the tree's toolchain (rust-toolchain.toml), the pinned cargo-nextest and Miri
# nightly (scripts/lib/gate-tools.txt), the suite's Python packages and, for a push that changes
# the console, the pinned Node (scripts/lib/gate-node.sh). What one gate could change under another
# lies in the gate's own directory, under its lock: Python's, Node and the stand-in for `cargo
# +nightly` (shim/). Once per host: the toolchains and nextest, under the tools' lock
# (tools/lock), which both modes take, nextest one directory per version. No step reaches a
# Docker daemon.
#
# Results ($FLEET_OUT): gate.log, the run's output; check.log, check.sh's; attempt, this
# attempt's name; gate.json, what it was (scripts/lib/gate-record.py).
# Exit: check.sh's; 3 when the run couldn't be made (no verdict: the push waits).
set -u
mode=$1 tree=$2 list_hash=$3
shift 3
[ "${1:-}" = -- ] && shift
out=${FLEET_OUT:?a fleet job}
cache=${NRESE_GATE_CACHE:-$HOME/fleet/cache/owlrs-gate}
mkdir -p "$cache/tools"
exec > >(tee "$out/gate.log") 2>&1
# This attempt's own result only: what an earlier attempt of the job left goes, and the attempt is
# named (its job, step, start and pid), so its result can't be taken for another's.
rm -rf -- "$out/gate.json" "$out/check.log"
attempt="${FLEET_JOB:-none}:${FLEET_STEP:-0}:${EPOCHREALTIME/[.,]/}:$$"
echo "$attempt" > "$out/attempt"
export PATH="$HOME/.cargo/bin:$PATH"
# Nothing here may reach a Docker daemon (the shared host's volumes and images belong to others).
export DOCKER_HOST=unix:///nonexistent/owlrs-gate-has-no-docker.sock
infra() { echo "gate-job: $*" >&2; exit 3; }
# A tool's run, its output shown only when it fails.
quiet() {
  local log
  log=$(mktemp)
  "$@" > "$log" 2>&1 || { tail -20 "$log" >&2; rm -f "$log"; return 1; }
  rm -f "$log"
}

# Where this mode's entries live, each mode's under its own lock: push's at the cache's root, quick's
# under quick/ (above).
home=$cache tag=gate other=$cache/quick other_tag=quick lane=
[ "$mode" = quick ] && home=$cache/quick tag=quick other=$cache other_tag=gate
mkdir -p "$home"
# What this host keeps free for its owner, and what is free, in GiB of what `df` calls available (not the fleet's
# disk_free_gb, which counts the file system's reserve): sets keep, the number in the cache's keep-free-gb, at least the
# 20 that builds leave (cargo-guarded.sh), and free. Fails where either can't be told.
host_disk() {
  keep=20
  if [ -e "$cache/keep-free-gb" ]; then
    keep=$(cat "$cache/keep-free-gb") && [[ $keep =~ ^[1-9][0-9]{0,5}$ ]] || return 1
    [ "$keep" -ge 20 ] || keep=20
  fi
  free=$(df -Pk "$cache" | awk 'NR == 2 { print int($4 / 1048576) }') && [[ $free =~ ^[0-9]+$ ]]
}
# Whether the disk has room for quick-2/: what the host keeps free is free, and still is once its build has 40 GB, of
# which what this release's holds already counts.
second_fits() {
  local keep free held
  host_disk && [ "$free" -ge "$keep" ] || return 1
  held=$(du -sk "$cache/quick-2/target-quick-$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)" 2> /dev/null \
    | awk '{ print int($1 / 1048576) }')
  [ $((free + ${held:-0})) -ge $((keep + 40)) ]
}
exec 9> "$home/lock"
if ! flock -n 9; then
  if [ "$mode" = quick ] && second_fits \
      && mkdir -p "$cache/quick-2" && exec 6> "$cache/quick-2/lock" && flock -n 6; then
    home=$cache/quick-2  # its lock held, on 6, until the job ends (7 is the tools' below)
    echo "another quick check runs on this host: this one runs in $home"
  elif [ -n "${NRESE_GATE_BORROW:-}" ] && [ "$mode" != nightly ] && mkdir -p "$other" \
      && exec 8> "$other/lock" && flock -n 8; then
    echo "another gate runs on this host: this one runs in $other"
    home=$other tag=$other_tag lane=borrowed  # its lock held, on 8, until the job ends
  else
    echo "another gate runs on this host: waiting for it"
    flock 9 || infra "no lock"
  fi
fi

# The worktree, at the commit under test: the job's own checkout's (a worktree of the fleet's
# repository).
tool=$PWD
repo=$(git rev-parse --path-format=absolute --git-common-dir) || infra "not in the job's checkout"
sha=$(git rev-parse "HEAD^{commit}") || infra "no commit HEAD"
wt=$home/wt
if ! git -C "$wt" checkout -q -f --detach "$sha" 2> /dev/null; then
  rm -rf -- "$wt"
  git --git-dir="$repo" worktree prune
  git --git-dir="$repo" worktree add -q --detach "$wt" "$sha" || infra "no worktree at $sha"
fi
git -C "$wt" clean -q -fd
[ "$(git -C "$wt" rev-parse 'HEAD^{tree}')" = "$tree" ] || infra "the checkout isn't tree $tree"
files=$home/files
if [ $# -gt 0 ]; then
  printf '%s\n' "$@" > "$files"
else
  : > "$files"
fi
[ "$(git hash-object "$files")" = "$list_hash" ] || infra "the file list isn't $list_hash"
cd "$wt" || infra "no worktree"
# A cargo-nextest where cargo runs one first, before any on PATH, would stand in for the pinned one
# whatever its version says: no verdict, before anything is installed. Cargo's home here: the host's
# where it has rustup (a relative one from this worktree, as cargo resolves it), else the gate's own,
# made below. Decided once, here: the setup below takes the same home, whatever appears on PATH meanwhile.
host_rustup=""
command -v rustup > /dev/null && host_rustup=1
cargo_home=$cache/cargo
[ -z "$host_rustup" ] || cargo_home=${CARGO_HOME:-$HOME/.cargo}
[ ! -e "$cargo_home/bin/cargo-nextest" ] \
  || infra "a cargo-nextest in $cargo_home/bin would run in place of the pinned one: no verdict"

# Rust links through the system's C compiler: a host without one can't run a gate, and that is
# the host's failure, not the tree's (the development machine's WSL VM, 20 Oct 2026: every build script failed).
linker=${NRESE_GATE_CC:-cc}
command -v "$linker" > /dev/null || infra "no C compiler and linker ($linker) on this host: its owner installs one (build-essential)"
# ... and one that links: a tiny program, built.
printf 'int main(void) { return 0; }\n' > "$home/link-probe.c"
quiet "$linker" "$home/link-probe.c" -o "$home/link-probe" \
  || infra "the C compiler here ($linker) doesn't link a program: its owner repairs it (build-essential)"
rm -f -- "$home/link-probe.c" "$home/link-probe"
# The tools, made or changed by one job at a time (both modes take this lock).
exec 7> "$cache/tools/lock"
flock -w 1800 7 || infra "the tools' lock wasn't free within 30 minutes"
# A host without rustup (the development machine's WSL VM, 20 Oct 2026) gets one of the gate's own, under the cache:
# the host's own home and PATH stay as they are.
if [ -z "$host_rustup" ]; then
  export RUSTUP_HOME="$cache/rustup" CARGO_HOME="$cache/cargo"
  export PATH="$CARGO_HOME/bin:$PATH"
  if ! command -v rustup > /dev/null; then
    init=$(mktemp)
    curl -fsSL --max-time 300 https://sh.rustup.rs -o "$init" \
      && quiet sh "$init" -y --no-modify-path --profile minimal --default-toolchain none \
      || infra "no rustup (the gate's own, under $cache)"
    rm -f -- "$init"
  fi
fi
channel=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)
# Never rustup itself: the host's owners keep it (--no-self-update).
quiet rustup toolchain install "$channel" --no-self-update --profile minimal --component rustfmt,clippy \
  || infra "no toolchain $channel"
# The gate's pinned tools (scripts/lib/gate-tools.txt); check.sh checks them again.
pin() { sed -n "s/^$1 //p" "$tool/scripts/lib/gate-tools.txt" | tr -d '\r'; }
# cargo-nextest: the pinned build, by its archive's sha256 and its executable's (scripts/lib/gate-nextest.sh),
# first on PATH: each version and archive in an entry of its own, made aside and moved into place whole.
want=$(pin cargo-nextest)
# shellcheck source=gate-nextest.sh
. "$tool/scripts/lib/gate-nextest.sh"
nextest=$(gate_nextest "$cache" "$tool/scripts/lib/gate-tools.txt" linux) || infra "no cargo-nextest ${want:-pinned}"
export PATH="$nextest:$PATH"
nightly=$(pin miri)
# Miri, for the push tier's nrese-exec step (scripts/miri.sh, which builds under this worktree:
# its target directory stays where the next gate runs it).
if [ "$mode" = push ] && ! cargo "+$nightly" miri --version > /dev/null 2>&1; then
  quiet rustup toolchain install "$nightly" --no-self-update --profile minimal --component miri \
    || infra "no Miri on $nightly"
fi
# A tree whose miri.sh asks for plain `+nightly` (before the pin) gets the pinned one, the main
# PC's, not whatever nightly is today. Push's only: Miri runs in no other mode.
if [ "$mode" = push ] && grep -q 'cargo +nightly' scripts/miri.sh 2> /dev/null; then
  mkdir -p "$home/shim"
  printf '#!/bin/sh\nif [ "$1" = +nightly ]; then shift; exec %s "+%s" "$@"; fi\nexec %s "$@"\n' \
    "$(command -v cargo)" "$nightly" "$(command -v cargo)" > "$home/shim/cargo"
  chmod +x "$home/shim/cargo"
  export PATH="$home/shim:$PATH"
fi
# ... and the one the checks get: cargo looks for `cargo nextest` in $CARGO_HOME/bin before PATH, where a
# host's own cargo-nextest would stand in for the pinned one. A version command that fails counts as
# none, whatever it printed: check.sh would then fall back to cargo test.
runner=$(cargo nextest --version 2> /dev/null) || runner=
got=$(printf '%s\n' "$runner" | awk 'NR == 1 { print $2 }')
[ "$got" = "$want" ] || infra "cargo nextest is cargo-nextest ${got:-none}, not the pinned $want (\$CARGO_HOME/bin first)"
# cargo-deny, the pinned release, for the dependency checks (check.sh deny_steps): built once per host
# (cargo install --locked) into an entry of its own, made aside and moved into place whole; first on PATH.
# check.sh's deny_version checks the one cargo runs.
deny_want=$(pin cargo-deny)
[ -n "$deny_want" ] || infra "no cargo-deny pinned (scripts/lib/gate-tools.txt)"
deny=$cache/tools/cargo-deny-$deny_want
if [ ! -x "$deny/bin/cargo-deny" ]; then
  rm -rf -- "$deny" "$deny.part"
  quiet cargo install --locked --quiet cargo-deny --version "$deny_want" --root "$deny.part" \
    && mv -- "$deny.part" "$deny" || infra "no cargo-deny $deny_want"
fi
export PATH="$deny/bin:$PATH"
exec 7>&-
# The suite contracts' Python packages, in an environment of their own (scripts/lib/suite-python.sh).
# shellcheck source=suite-python.sh
. "$tool/scripts/lib/suite-python.sh"
pybin=$(suite_python "$home" "$tool/benches/suite/requirements.txt" python3) || infra "no Python for the suite"
export PATH="$pybin:$PATH"
# The console's Node (scripts/lib/gate-node.sh), first on PATH, where the push changes the console:
# its step runs with the pinned build, never the host's.
if [ "$mode" != nightly ] && grep -q '^apps/nrese-console/' "$files"; then
  # shellcheck source=gate-node.sh
  . "$tool/scripts/lib/gate-node.sh"
  nodebin=$(gate_node "$home" "$tool/scripts/lib/gate-tools.txt") || infra "no Node for the console"
  export PATH="$nodebin:$PATH"
fi

# shellcheck source=gate-key.sh
. "$tool/scripts/lib/gate-key.sh"
identity=$(gate_identity HEAD) || infra "no rustc"

# The host's one cache (shared with /verify): a
# target directory per toolchain release, each entry's last use recorded, one sweep for all, run
# after the work so it counts what the work added. The target is the gates' alone: cargo decides
# freshness by mtimes, so a build from another checkout in it (/verify's, which wrote
# target-<release> until 26 Oct 2026) could stand in for the tree's own code.
release=$(rustc -vV | sed -n 's/^release: //p')
export CARGO_TARGET_DIR="$home/target-$tag-$release"
export NRESE_TARGET_BUDGET_GB=${NRESE_GATE_BUDGET_GB:-40}
mkdir -p "$CARGO_TARGET_DIR" && echo "$EPOCHSECONDS" > "$CARGO_TARGET_DIR/.last-used"
# bin-* after 7 days unused, target-*, py-* and node-* after 14, then the least recently used targets until
# the root fits NRESE_HOST_CACHE_GB: never a tool for that, as a job without this lock may be using it and it
# relieves nothing; never this run's target (nor wt, bin, rustup, cargo, tools). Miri's build in the worktree
# (wt/target) is a target too. This mode's entries only (push's at the root,
# quick's in quick/), under its lock; the whole cache counts against the budget.
sweep() {
  python3 - "$cache" "$home" "${NRESE_HOST_CACHE_GB:-140}" "$CARGO_TARGET_DIR" << 'EOF'
import glob, os, shutil, sys, time
cache, home, budget, now = sys.argv[1], sys.argv[2], float(sys.argv[3]) * 2**30, time.time()
def size(path):
    seen, total = set(), 0
    for root, _, files in os.walk(path):
        for name in files:
            try:
                st = os.lstat(os.path.join(root, name))
            except OSError:
                continue
            if (st.st_dev, st.st_ino) not in seen:
                seen.add((st.st_dev, st.st_ino))
                total += st.st_blocks * 512
    return total
def used(path):
    try:
        return float(open(os.path.join(path, ".last-used")).read())
    except (OSError, ValueError):
        return os.stat(path).st_mtime
candidates = [p for pattern in ("bin-*", "target-*", "py-*", "node-*") for p in glob.glob(os.path.join(home, pattern))]
candidates.append(os.path.join(home, "wt", "target"))
entries = sorted((p for p in candidates if os.path.isdir(p) and p != sys.argv[4]), key=used)
total = size(cache)
for path in entries:
    days = 7 if os.path.basename(path).startswith("bin-") else 14
    over = total > budget and os.path.basename(path).startswith("target")
    why = "unused too long" if now - used(path) > days * 86400 else "over the host's cache budget" if over else None
    if why:
        freed = size(path)
        shutil.rmtree(path)
        total -= freed
        print(f"removed {path} ({why}, {freed / 2**30:.1f} GB)")
EOF
}

echo "=== gate $mode of tree $tree on $(hostname) ($identity)"
# The tests' stores in memory under a directory of this run's own, removed when the job ends, a
# killed test's included (scripts/lib/memory-root.sh).
# shellcheck source=memory-root.sh
. "$tool/scripts/lib/memory-root.sh"
memory_root_enter
began=$SECONDS
# check.sh's own output, whole: its summary is the gate's evidence, step by step. The tier runs its tests
# under the pinned version or ends with 3 (check.sh's nextest): no verdict, and nothing recorded.
NRESE_ON_BUILD_HOST=1 NRESE_FILES_FROM="$files" NRESE_NEXTEST_REQUIRED=$want bash scripts/check.sh "$mode" 2>&1 \
  | tee "$out/check.log"
code=${PIPESTATUS[0]}
[ "$code" -ne 3 ] || infra "cargo nextest wasn't the pinned $want inside the run: no verdict"
# The memory the step's slice (FLEET_SLICE) held at most: the gate's whole peak on this host.
peak=""
cgroup=/sys/fs/cgroup$(awk -F: '$1 == "0" { print $3 }' /proc/self/cgroup 2> /dev/null)
while [ -n "${FLEET_SLICE:-}" ] && [ "$cgroup" != /sys/fs/cgroup ] && [ "${cgroup##*/}" != "$FLEET_SLICE" ]; do
  cgroup=$(dirname "$cgroup")
done
[ -r "$cgroup/memory.peak" ] && peak=$(cat "$cgroup/memory.peak")

GATE_TIER=$mode GATE_TREE=$tree GATE_LIST=$list_hash GATE_IDENTITY=$identity GATE_CODE=$code \
  GATE_CPU=$(gate_cpu) GATE_HOST=$(hostname) GATE_NEXTEST=$(printf '%s\n' "$runner" | head -1) \
  GATE_CHANGED=$(git status --porcelain --untracked-files=no) GATE_SECONDS=$((SECONDS - began)) GATE_PEAK=$peak \
  GATE_JOB=${FLEET_JOB:-} GATE_FLEET_HOST=${FLEET_HOST:-} GATE_ATTEMPT=$attempt GATE_LANE=$lane \
  python3 "$tool/scripts/lib/gate-record.py" "$out"
sweep
# A host that is short of disk gets its second lane back, from whichever gate ends, one that ran there too: a host under
# its floor may get no further one. Never on a guess, nor for a lack of room for a new build alone. Each build goes by
# another name first, so that a gate stopped here leaves none that looks whole.
if [ -d "$cache/quick-2" ] && host_disk && [ "$free" -lt "$keep" ] && exec 6> "$cache/quick-2/lock" && flock -n 6; then
  for build in "$cache/quick-2"/target-*; do
    [ ! -d "$build" ] || { echo "removed $build ($free GB free, $keep to be kept)"; mv -- "$build" "$build.gone" && rm -rf -- "$build.gone"; }
  done
fi
exit $code
