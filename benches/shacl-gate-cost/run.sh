#!/usr/bin/env bash
# Run in a disposable Git checkout. Store setup and compilation run outside the write timer.
set -euo pipefail
phase=${1:?usage: run.sh short|full|controls|disk|0|50000|150000 BASE BUDGET_SECONDS SETUP_50K_SECONDS}
base=${2:?base commit}
budget=${3:?budget in seconds}
setup_50k=${4:?setup forecast in seconds}
out=${FLEET_OUT:?set FLEET_OUT to an existing output directory}
out=$(cd "$out" && pwd)
deadline=$((SECONDS + budget))
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
export RAYON_NUM_THREADS=${RAYON_NUM_THREADS:-$CARGO_BUILD_JOBS}
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d "$root/../shacl-gate-cost.XXXXXX")
bench=benches/shacl-gate-cost

case "$phase" in
  short) controls=3; members=2 ;;
  full|0|50000|150000) controls=20; members=20 ;;
  # The line's own member write can take minutes in the reasoner; this compares the gate on controls alone.
  controls) controls=20; members=0 ;;
  # The same on an on-disk store with the union default graph, three processes per cell.
  disk) controls=20; members=0 ;;
  *) echo "unknown phase: $phase" >&2; exit 2 ;;
esac

# The fleet checkout's Git input includes the base, an ancestor of the input commit.
git -C "$root" rev-parse HEAD 'HEAD^{tree}' > "$out/head-tree.txt"
git -C "$root" rev-parse "$base" "$base^{tree}" > "$out/line-tree.txt"
sha256sum "$root/$bench/src/main.rs" "$root/$bench/instrument.py" > "$out/fixture-source.sha256"
mkdir "$work/line"
git -C "$root" archive "$base" | tar -x -C "$work/line"
mkdir -p "$work/line/benches"
cp -R "$root/$bench" "$work/line/benches/"

build() {
  local side=$1 checkout=$2 started=$SECONDS
  local remaining=$((deadline - SECONDS)) result=0
  if (( remaining <= 0 )); then
    echo "$side build: budget exhausted" | tee -a "$out/outcomes.txt"
    return 124
  fi
  (
    export CARGO_TARGET_DIR="$work/target-$side"
    cd "$checkout" &&
      rustc -Vv &&
      uv run --no-project --offline python "$bench/instrument.py" . &&
      timeout --kill-after=10 "$remaining" cargo build --locked --release --manifest-path "$bench/Cargo.toml" &&
      cp "$CARGO_TARGET_DIR/release/shacl-gate-cost" "$work/bin-$side"
  ) > "$out/$side-build.log" 2>&1 || result=$?
  echo "$side build: exit=$result elapsed=$((SECONDS - started))s" | tee -a "$out/outcomes.txt"
  return "$result"
}

run_cell() {
  local side=$1 class=$2 rep=${3:-} remaining=$((deadline - SECONDS))
  local forecast=$setup_50k
  case "$class" in
    150000) forecast=$((3 * setup_50k)) ;;
  esac
  if (( remaining <= forecast )); then
    echo "$side $class: skipped, setup estimate ${forecast}s exceeds ${remaining}s remaining" | tee -a "$out/outcomes.txt"
    return
  fi
  local name="$side-$class${rep:+-r$rep}"
  local sample="$out/$name" result=0 started=$SECONDS
  if [[ $phase == disk ]]; then
    mkdir "$work/store-$name"
    export SHACL_GATE_COST_STORE="$work/store-$name"
  fi
  /usr/bin/time -f 'peak_rss_kib=%M' -o "$sample.memory" \
    timeout --kill-after=10 "$remaining" "$work/bin-$side" "$side" "$class" "$controls" "$members" \
    > "$sample.jsonl" 2> "$sample.log" || result=$?
  if [[ $phase == disk ]]; then
    unset SHACL_GATE_COST_STORE
    rm -rf "${work:?}/store-$name"
  fi
  echo "$name: exit=$result records=$(wc -l < "$sample.jsonl") elapsed=$((SECONDS - started))s" | tee -a "$out/outcomes.txt"
  if (( result != 0 )); then
    cat "$sample.log" >&2
    return "$result"
  fi
}

profile() {
  local remaining=$((deadline - SECONDS))
  if (( remaining <= setup_50k )); then
    echo "head profile: skipped, setup estimate ${setup_50k}s exceeds ${remaining}s remaining" | tee -a "$out/outcomes.txt"
    return
  fi
  local fifo="$work/perf"
  mkdir "$fifo"
  mkfifo "$fifo/control" "$fifo/ack"
  # Keep both FIFOs open so neither end waits for the other to open first.
  exec 3<>"$fifo/control" 4<>"$fifo/ack"
  local result=0
  if [[ $phase == disk ]]; then
    mkdir "$work/store-profile"
    export SHACL_GATE_COST_STORE="$work/store-profile"
  fi
  timeout --kill-after=10 "$remaining" perf record -e cpu-clock:u -F 999 -g --call-graph dwarf \
    --delay=-1 --control="fifo:$fifo/control,$fifo/ack" -o "$out/head-control.perf.data" \
    -- "$work/bin-head" head 50000 40 0 "$fifo" > "$out/head-profile.jsonl" 2> "$out/head-profile.log" || result=$?
  exec 3>&- 4>&-
  if [[ $phase == disk ]]; then
    unset SHACL_GATE_COST_STORE
    rm -rf "${work:?}/store-profile"
  fi
  echo "head profile: exit=$result" | tee -a "$out/outcomes.txt"
  if (( result != 0 )); then
    cat "$out/head-profile.log" >&2
    return "$result"
  fi
  perf report --stdio --no-children -i "$out/head-control.perf.data" > "$out/head-profile-self.txt"
  perf report --stdio -i "$out/head-control.perf.data" > "$out/head-profile-inclusive.txt"
}

if [[ $phase == disk ]]; then
  build line "$work/line"
  build head "$root"
  for rep in 1 2 3; do
    for class in 50000 0 150000; do
      if (( rep % 2 )); then
        run_cell line "$class" "$rep"; run_cell head "$class" "$rep"
      else
        run_cell head "$class" "$rep"; run_cell line "$class" "$rep"
      fi
    done
  done
  profile
  exit 0
fi
first_cell=$phase
if [[ $phase == short || $phase == full || $phase == controls ]]; then
  first_cell=50000
fi
build line "$work/line"
run_cell line "$first_cell"
build head "$root"
run_cell head "$first_cell"
if [[ $phase == full || $phase == controls ]]; then
  run_cell line 0
  run_cell head 0
  run_cell line 150000
  run_cell head 150000
  profile
fi
