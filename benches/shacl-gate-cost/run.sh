#!/usr/bin/env bash
# Run in a disposable Git checkout. Store setup and compilation run outside the write timer.
set -euo pipefail
phase=${1:?usage: run.sh short|full BASE BUDGET_SECONDS SETUP_50K_SECONDS}
base=${2:?base commit}
budget=${3:?budget in seconds}
setup_50k=${4:?setup forecast in seconds}
out=${FLEET_OUT:?set FLEET_OUT to an existing output directory}
out=$(cd "$out" && pwd)
deadline=$((SECONDS + budget))
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d "$root/../shacl-gate-cost.XXXXXX")
export CARGO_TARGET_DIR="$work/target"
bench=benches/shacl-gate-cost

case "$phase" in
  short) classes=(50000); controls=3; members=2 ;;
  full) classes=(0 50000 150000); controls=20; members=20 ;;
  *) echo "unknown phase: $phase" >&2; exit 2 ;;
esac

# The fleet checkout's Git input includes the base, an ancestor of the input commit.
git -C "$root" rev-parse HEAD 'HEAD^{tree}' > "$out/head-tree.txt"
git -C "$root" rev-parse "$base" "$base^{tree}" > "$out/line-tree.txt"
mkdir "$work/line"
git -C "$root" archive "$base" | tar -x -C "$work/line"
mkdir -p "$work/line/benches"
cp -R "$root/$bench" "$work/line/benches/"

build() {
  local side=$1 checkout=$2 started=$SECONDS
  (
    cd "$checkout"
    uv run --no-project --offline python "$bench/instrument.py" .
    timeout --kill-after=10 "$((deadline - SECONDS))" cargo build --locked --release --manifest-path "$bench/Cargo.toml"
    cp "$CARGO_TARGET_DIR/release/shacl-gate-cost" "$work/$side"
  ) > "$out/$side-build.log" 2>&1
  echo "$side build: $((SECONDS - started)) seconds" | tee -a "$out/outcomes.txt"
}

run_cell() {
  local side=$1 class=$2 remaining=$((deadline - SECONDS))
  local forecast=$setup_50k
  case "$class" in
    150000) forecast=$((3 * setup_50k)) ;;
  esac
  if (( remaining <= forecast )); then
    echo "$side $class: skipped, setup estimate ${forecast}s exceeds ${remaining}s remaining" | tee -a "$out/outcomes.txt"
    return
  fi
  local sample="$out/$side-$class" result=0 started=$SECONDS
  /usr/bin/time -f 'peak_rss_kib=%M' -o "$sample.memory" \
    timeout --kill-after=10 "$remaining" "$work/$side" "$side" "$class" "$controls" "$members" \
    > "$sample.jsonl" 2> "$sample.log" || result=$?
  echo "$side $class: exit=$result records=$(wc -l < "$sample.jsonl") elapsed=$((SECONDS - started))s" | tee -a "$out/outcomes.txt"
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
  timeout --kill-after=10 "$remaining" perf record -e cpu-clock:u -F 999 -g --call-graph dwarf \
    --delay=-1 --control="fifo:$fifo/control,$fifo/ack" -o "$out/head-control.perf.data" \
    -- "$work/head" head 50000 40 0 "$fifo" > "$out/head-profile.jsonl" 2> "$out/head-profile.log" || result=$?
  exec 3>&- 4>&-
  echo "head profile: exit=$result" | tee -a "$out/outcomes.txt"
  if (( result != 0 )); then
    cat "$out/head-profile.log" >&2
    return "$result"
  fi
  perf report --stdio --no-children -i "$out/head-control.perf.data" > "$out/head-profile-self.txt"
  perf report --stdio -i "$out/head-control.perf.data" > "$out/head-profile-inclusive.txt"
}

build line "$work/line"
for class in "${classes[@]}"; do
  run_cell line "$class"
done

build head "$root"
for class in "${classes[@]}"; do
  run_cell head "$class"
done
if [[ $phase == full ]]; then
  profile
fi
