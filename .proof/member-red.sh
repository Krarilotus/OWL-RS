#!/usr/bin/env bash
# A fleet step, run from the checkout's root: builds nrese-store's integration tests and runs
# each test of ql_scope_member_tests alone, its full output kept. Each test's verdict is in
# summary.txt: red (the stores tell the reader differently) or green.
# Exit 0: every test ran; 7: the build failed or a test didn't run; 3: no cargo.
set -uo pipefail
export PATH=$HOME/.cargo/bin:$PATH CARGO_TARGET_DIR=$PWD/../target-job
export CARGO_BUILD_JOBS=${FLEET_CORES:-4} RUST_TEST_THREADS=1
command -v cargo > /dev/null || exit 3
out=$FLEET_OUT
{ git rev-parse HEAD 'HEAD^{tree}'; rustc -Vv; } > "$out/tree.txt" 2>&1
timeout 3000 cargo test --locked -p nrese-store --test it --no-run > "$out/build.log" 2>&1 \
  || { tail -80 "$out/build.log"; exit 7; }
status=0
for name in \
  the_load_order_of_a_hidden_graph_changes_no_member_the_reader_is_told \
  a_hidden_earlier_member_changes_nothing_the_reader_is_told \
  a_deleted_hidden_earlier_member_changes_nothing_the_reader_is_told \
  a_hidden_mention_of_a_member_changes_no_axiom_the_reader_is_told; do
  log="$out/$name.log"
  timeout 1800 cargo test --locked -p nrese-store --test it -- --exact \
    "ql_scope_member_tests::$name" --nocapture > "$log" 2>&1
  s=$?
  if ! grep -q '^running 1 test' "$log"; then
    echo "$name: no test ran (exit $s)" | tee -a "$out/summary.txt"
    status=7
  elif [ $s -eq 0 ]; then
    echo "$name: green" | tee -a "$out/summary.txt"
  else
    echo "$name: red (exit $s)" | tee -a "$out/summary.txt"
    sed -n '/panicked at/,/^note:/p' "$log" >> "$out/summary.txt"
  fi
done
exit $status
