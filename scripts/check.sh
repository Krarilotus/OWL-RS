#!/usr/bin/env bash
# The gate, in three tiers. A test runs where it matters: each crate owns its tests, so a
# change runs the tests of the crates it touches, and the crates that depend on them run
# their fast tests (push). Slow suites (conformance, fuzz campaigns) are declared by their
# crate (`[package.metadata.nrese] slow-tests`) and run when that crate changed, or at a
# milestone. Benchmarks never run here.
#
# Usage: scripts/check.sh commit   pre-commit hook, here, in seconds: fmt; for the files
#                                  changed against HEAD (staged or not), their lock files
#                                  and Docker names. Nothing is built, linted or tested: a
#                                  branch may hold unchecked commits; a tree lands only
#                                  when its push tier passed for that exact tree, and its
#                                  Windows inputs passed the Windows check (below).
#        scripts/check.sh push     pre-push hook (.githooks/pre-push): the crates a pushed
#                                  commit changes in the pushed range (every crate when the
#                                  root manifest, lock file or toolchain changed:
#                                  changed_crates, below), on the fleet only
#                                  (scripts/lib/fleet-gate.sh). fmt; clippy on them; the
#                                  whole workspace's docs, as quick's; all the crates'
#                                  tests, the dependents' fast tests; random tests on fixed
#                                  seeds; the lock check; each of them and their dependents
#                                  compiled alone (crates_alone); nrese-exec's unsafe code under Miri
#                                  and its doc tests when it changed (scripts/miri.sh); the
#                                  tests that read files outside their crate, always
#                                  (scripts/lib/source-scans.txt: source_scans); the suite
#                                  contracts the files reach, by what each declares it
#                                  reads (benches/suite/tests/contracts.py), the crate scan its
#                                  own step; cargo-deny's licences, bans and sources where a
#                                  lockfile, a manifest or deny.toml changed (deny_steps); the
#                                  programs that count instructions, checked over the release they
#                                  count against, where one of them changed (scripts/lib/over-release.sh). By
#                                  hand: HEAD, from its upstream (else from where it left
#                                  origin's refactor/engine-v2), so a push then finds the pass;
#                                  NRESE_PUSH_REF names the ref it will go to, as the hook's
#                                  does (a merge check: refs/heads/refactor/engine-v2, or a
#                                  release branch refs/heads/release/<name>, which makes its
#                                  job a merge gate on the fleet). A value the
#                                  caller's environment already holds is that caller's word.
#        scripts/check.sh quick    what a package passes before it is filed, on the fleet only
#                                  (scripts/lib/fleet-gate.sh quick): one commit (NRESE_PUSH_COMMIT,
#                                  else HEAD) on its branch's files, from where it left origin's
#                                  refactor/engine-v2 (else NRESE_PUSH_BASE), the crates by
#                                  changed_crates as push. The push tier's own steps, fewer: fmt;
#                                  where a crate changed, clippy on every target of the workspace,
#                                  the workspace's docs without a warning (a link to a private or
#                                  missing item) and all their tests; the generated-views drift tests, always; one
#                                  seed of their random tests (push's first); the state explorer's
#                                  targets (scripts/lib/explorer-targets.txt); push's source scans,
#                                  always; the guards that need
#                                  no build; the suite contracts, the bench harness and the console by
#                                  push's rule; nrese-exec's doc tests when it changed; cargo-deny's
#                                  licences, bans and sources where a lockfile, a manifest or
#                                  deny.toml changed, and the counting programs over the release,
#                                  as push has them. Its pass is its own tier's (scripts/lib/gate-key.sh):
#                                  it never stands for a push pass, lands nothing, and says nothing
#                                  of the tests of the crates depending on them, nor of each of
#                                  those compiled alone. It says so where the line has moved past
#                                  the head: that pass is no longer the one to file with.
#                                  Before push and quick, here: a guarded count that grew needs its
#                                  reason in the change (scripts/ratchet.py).
#        scripts/check.sh windows [COMMIT]
#                                  the merge check's Windows part, on the fleet only
#                                  (scripts/lib/fleet-gate.sh windows): COMMIT (default HEAD)
#                                  built whole, clippy on it all, all its tests and doc tests,
#                                  the suite contracts its range reaches (from NRESE_PUSH_BASE,
#                                  else from where it left origin's refactor/engine-v2; all of
#                                  them without one: windows_contracts), the console, by its own
#                                  tier here, which its own scripts/lib/windows-job.sh runs on a
#                                  Windows host. A commit whose inputs (scripts/lib/gate-key.sh
#                                  windows_inputs) passed before with the same contracts or all
#                                  of them, under the Python runtime it declares (gate_runtime),
#                                  carries that pass: "carried from <commit>".
#                                  NRESE_PUSH_REF as for push: the merge check's Windows part
#                                  for refactor/engine-v2 or a release branch is a merge gate,
#                                  a package's isn't.
#        scripts/check.sh stack [COMMIT]
#                                  the stack guard on Windows, on the fleet only (scripts/lib/fleet-gate.sh
#                                  stack, through the Windows part's job): COMMIT's (default HEAD) stack
#                                  guard steps (stack_guard, below) in the release profile. Its pass is
#                                  its own tier's, for COMMIT's tree (scripts/lib/gate-key.sh), and a red
#                                  guard's summary names each shape over its allowance. The Linux nightly
#                                  runs the same steps.
#        scripts/check.sh nightly [COMMIT]
#                                  on the line's head after changes land, on the fleet only (scripts/lib/fleet-gate.sh
#                                  nightly): COMMIT (default HEAD) with every test in its full
#                                  form (NRESE_CHECK_TIER=nightly), the forms the other tiers
#                                  cut down, and a receipt of one outcome per test of the
#                                  tree's inventory (scripts/lib/nightly-receipt.py). Its steps
#                                  are listed, each with what it guards, where the tier runs
#                                  (below). A red nightly run on the line stays an open
#                                  blocker: no release is cut while one is open. The release
#                                  gate is to run these forms itself on the commit it
#                                  releases, never resting on another commit's nightly result
#                                  (a requirement it doesn't meet yet). Its pass is its own tier's
#                                  (scripts/lib/gate-key.sh): it never stands for a push pass,
#                                  nor a push pass for it, and it lands nothing. Beside it, a job of its
#                                  own runs `nightly-outside` (below): the outside reasoners' check,
#                                  which needs Docker; its verdict is its own job's.
#        scripts/check.sh [all]    milestones and CI: everything, both Cargo workspaces,
#                                  doc tests, cargo-deny, the console.
#        scripts/check.sh crates FILE...
#                                  the workspace crates the push tier lints and tests for
#                                  these changed files, one per line; nothing else runs.
#
# Tests run under cargo-nextest (every test of every binary in parallel, with the features of
# the crates the run selects): the fleet's gate jobs install the pinned one
# (scripts/lib/gate-tools.txt; scripts/lib/gate-job.sh, scripts/lib/windows-job.sh), and the
# gate jobs give no verdict without it (NRESE_NEXTEST_REQUIRED). A run without it elsewhere
# uses cargo test, crate by crate. So the push tier checks that each crate it tests compiles
# alone, with its own features (crates_alone).
# Builds go through scripts/cargo-guarded.sh. Every step runs; the summary lists
# each one's exit code.
#
# Exit: 0 passed, 1 failed; 75 no verdict: the fleet gave none (push, windows), or the PC's
# guard held or stopped a build (scripts/cargo-guarded.sh's 75), which isn't the tree's
# failure; 2 a usage error, or nothing to check; 3 no verdict: cargo didn't run the required
# cargo-nextest.
#
# The W3C suites run with their test data required (NRESE_W3C_REQUIRED=1, the data fetched
# first by scripts/fetch-w3c-tests.sh): a suite without its data fails instead of passing by
# skipping. NRESE_W3C_OPTIONAL=1 opts out for a local run without the data; such a pass isn't
# remembered as the tier's.
set -u
cd "$(dirname "$0")/.."
mode=${1:-all}
# Warnings fail the gate through Cargo (build.warnings), not through a lint flag: a flag
# changes the build's fingerprint, so the gate and plain clippy runs would not share
# artifacts.
export CARGO_BUILD_WARNINGS=deny
[ "$mode" = --changed ] && mode=commit
guarded=scripts/cargo-guarded.sh
declare -a results=()
# The temporary files and directories this run made, removed however it ends (an `exit` deep in a step too).
declare -a temps=()
trap 'rm -rf -- "${temps[@]}"' EXIT
step() {
  local name=$1
  shift
  echo "=== $name"
  local start=$SECONDS
  "$@"
  local code=$?
  results+=("$code  $name ($((SECONDS - start)) s)")
  echo "=== $name: exit $code"
}
# Where the run's job requires a version (NRESE_NEXTEST_REQUIRED, scripts/lib/gate-job.sh and
# scripts/lib/windows-job.sh), cargo
# must run exactly that one, asked right before the tests; any other, or none, ends the run with 3, no
# verdict: never cargo test or another runner in its place. Elsewhere (a developer's run) any
# cargo-nextest whose version command succeeds is used.
nextest() {
  local got
  [ -n "${NRESE_NEXTEST_REQUIRED:-}" ] || { cargo nextest --version > /dev/null 2>&1; return; }
  got=$(cargo nextest --version 2> /dev/null) || got=""
  [ "$(printf '%s\n' "$got" | tr -d '\r' | awk 'NR == 1 { print $2 }')" = "$NRESE_NEXTEST_REQUIRED" ] && return 0
  echo "cargo-nextest $NRESE_NEXTEST_REQUIRED is required here; cargo runs ${got:-none}: no verdict" >&2
  exit 3
}
# Python under either name: Windows has `python`, some Linux hosts only `python3`. A missing
# interpreter fails the gate; it must never shrink the gate to nothing.
python() {
  if type -P python > /dev/null; then command python "$@"
  elif type -P python3 > /dev/null; then command python3 "$@"
  else echo "the gate needs python (or python3)" >&2; return 127; fi
}

# The workspace crates a change reaches, which the push tier lints and tests
# (benches/suite/tests/test_changed_crates.py). A file under a crate's directory (crates/) reaches
# that crate. The root manifest (its [workspace.package], [workspace.dependencies], profiles and
# lints), the root lock file, the toolchain file, Cargo's build configuration and clippy's
# configuration reach every crate of the workspace: a change to one of them is every crate
# changed. (D16-637: a version bump changed only such files, and the push tier printed "changed:
# none" and ran no crate's clippy or tests.) The lock files of the other Cargo projects (fuzz/,
# benches/*) pin only those projects' builds. It stays in this file: check.sh needs no other file
# to start, and the suite's fixtures copy it alone or stub the scripts it names.
EVERY_CRATE='^(Cargo\.toml|Cargo\.lock|rust-toolchain(\.toml)?|\.cargo/config(\.toml)?|clippy\.toml)$'

changed_crates() {
  if printf '%s\n' "$@" | grep -qE "$EVERY_CRATE"; then
    workspace_packages
  else
    crates_of "$@"
  fi
}

# Whether `changed` (changed_crates of `files`) can be right: a workspace-wide file with no crate found is a lookup
# that failed (cargo metadata), never "none".
crates_told() {
  [ ${#changed[@]} -gt 0 ] || ! printf '%s\n' "${files[@]}" | grep -qE "$EVERY_CRATE" && return
  echo "a workspace-wide file changed and no crate was found: cargo metadata failed" >&2
  return 2
}

# Whether none of the files can reach a workspace crate in changed_crates (nothing under crates/,
# no workspace-wide file): added to a push tier's files, they leave its workspace builds, lints and
# tests as they were (one cargo run over the same crates; cargo resolves features across the crates
# a run selects, so a run over more crates isn't the same check of each) and only add steps of
# their own (side_steps). A pass covers a narrower push of its commit only across such files
# (scripts/lib/gate-key.sh gate_covering; benches/suite/tests/test_push_tier_monotone.py).
reaches_no_crate() { ! printf '%s\n' "$@" | grep -qE "$EVERY_CRATE|^crates/"; }

# The workspace crates (directories with a Cargo.toml under crates/) that `files` touch.
crates_of() {
  local file dir name
  declare -A seen=()
  for file in "$@"; do
    dir=$(dirname "$file")
    while [ "$dir" != . ] && [ "$dir" != / ]; do
      if [ -f "$dir/Cargo.toml" ] && [[ "$dir" == crates/* ]]; then
        name=$(sed -n 's/^name = "\(.*\)"/\1/p' "$dir/Cargo.toml" | head -1)
        [ -n "$name" ] && [ -z "${seen[$name]:-}" ] && { seen[$name]=1; echo "$name"; }
        break
      fi
      dir=$(dirname "$dir")
    done
  done
}

# The workspace's packages, by name.
workspace_packages() {
  cargo metadata --no-deps --format-version 1 --offline \
    | python -c "import json,sys; print('\n'.join(p['name'] for p in json.load(sys.stdin)['packages']))" \
    | tr -d '\r'
}

if [ "$mode" = crates ]; then shift; changed_crates "$@"; exit; fi

# The workspace crates depending on any of the given ones (directly or not, dev-
# dependencies included: their tests must still compile), the given ones excluded. Prints every one
# found, then fails (2) where cargo couldn't tell for one of them: never "none" for a lookup that
# failed (quick fails on it; push runs the ones found).
dependents_of() {
  local name found="" tree code=0
  declare -A given=()
  for name in "$@"; do given[$name]=1; done
  for name in "$@"; do
    if tree=$(cargo tree -i "$name" --workspace --prefix none -e normal,build,dev --offline 2>/dev/null); then
      found+=$tree$'\n'
    else
      echo "cargo tree can't tell what depends on $name" >&2
      code=2
    fi
  done
  printf '%s' "$found" | sed 's/ (\*)//; s/ .*//' | sort -u | while read -r dep; do
    [ -n "$dep" ] && [ -z "${given[$dep]:-}" ] && echo "$dep"
  done
  return $code
}

package_args() { local name; for name in "$@"; do printf -- '-p %s ' "$name"; done; }

# Clippy on every target of the given crates: the push tier's one line. A dependent's code
# didn't change, so its lints can't either.
lint() {
  # shellcheck disable=SC2046
  "$guarded" clippy --locked $(package_args "$@") --all-targets
}

# Tests of `all` crates, with the slow binaries of `fast_only` left out. Python's output is
# read without carriage returns: Windows writes them, and cargo rejects names with them.
# The quick tier's options, named first: `--in TARGET
# FILTER`, the tests of their test binary TARGET whose names hold FILTER. A run of no test
# fails, but with `--empty none-there` where the crates hold none.
run_tests() {
  local -a all=() fast_only=()
  local into=all arg target="" name="" empty="" none=""
  while :; do
    case ${1:-} in
      --in) target=$2 name=$3; shift 3 ;;
      --empty) empty=$2; shift 2 ;;
      *) break ;;
    esac
  done
  for arg in "$@"; do
    if [ "$arg" = -- ]; then into=fast_only; continue; fi
    if [ $into = all ]; then all+=("$arg"); else fast_only+=("$arg"); fi
  done
  [ ${#all[@]} -eq 0 ] && return 0
  [ "$empty" != none-there ] || none=none-there empty=pass
  if nextest; then
    local filter=""
    [ ${#fast_only[@]} -gt 0 ] && filter=$(python scripts/lib/test-targets.py exclude "${fast_only[@]}" | tr -d '\r')
    if [ -n "$target" ]; then
      local -a binaries=()
      for arg in "${all[@]}"; do binaries+=("binary_id($arg::$target)"); done
      filter="($(IFS='|'; echo "${binaries[*]}")) & test($name)"
    fi
    # shellcheck disable=SC2046
    NRESE_NO_TESTS=$none "$guarded" nextest run --locked --no-fail-fast ${empty:+--no-tests=$empty} $(package_args "${all[@]}") \
      ${filter:+-E "$filter"}
  else
    local code=0 line
    declare -A fast=()
    for arg in "${fast_only[@]}"; do fast[$arg]=1; done
    for arg in "${all[@]}"; do
      if [ -n "$target" ]; then
        "$guarded" test --locked --no-fail-fast -p "$arg" --test "$target" -- "$name" || code=$?
      elif [ -n "${fast[$arg]:-}" ]; then
        line=$(python scripts/lib/test-targets.py fast "$arg") || return 2
        line=$(printf '%s' "$line" | tr -d '\r')
        [ -n "$line" ] || continue
        # shellcheck disable=SC2086
        NRESE_NO_TESTS=$none "$guarded" test --locked --no-fail-fast $line || code=$?
      else
        NRESE_NO_TESTS=$none "$guarded" test --locked --no-fail-fast -p "$arg" --lib --bins --tests || code=$?
      fi
    done
    return $code
  fi
}

# The nightly tier's steps (below), under nextest only: its receipt (scripts/lib/nightly-receipt.py)
# needs nextest's inventory and reports. Each run uses nextest's `nightly` profile (.config/nextest.toml:
# no retries, no fail-fast, a JUnit report), with the check tier NRESE_CHECK_TIER=nightly, which gives
# every test its full form; the inventory, the receipt and the reports go to $receipts.
#
# The inventory, pinned before any filter: every test of the given crates, #[ignore]d ones marked.
inventory() {
  nextest || { echo "the nightly tier runs under cargo-nextest only (its inventory and reports)" >&2; return 2; }
  # shellcheck disable=SC2046
  "$guarded" nextest list --locked --ignore-default-filter --run-ignored all --message-format json \
    $(package_args "$@") > "$receipts/inventory.json"
}
# STEP: the nightly profile's JUnit report removed before STEP runs, its path printed; where it can't
# be removed, STEP fails before running, as an earlier step's report left there would stand for its.
fresh_report() {
  local junit
  # nextest's store is the workspace's target/nextest, wherever CARGO_TARGET_DIR puts the builds.
  junit=$(set -o pipefail; cargo metadata --format-version 1 --no-deps --offline \
    | python -c "import json,sys; print(json.load(sys.stdin)['workspace_root'])" | tr -d '\r') || return 2
  [ -n "$junit" ] || { echo "$1: no workspace root for the report" >&2; return 2; }
  junit=$junit/target/nextest/nightly/junit.xml
  rm -f -- "$junit" && [ ! -e "$junit" ] || { echo "$1: the earlier report $junit can't be removed" >&2; return 2; }
  printf '%s\n' "$junit"
}
# STEP CMD...: CMD in the nightly profile and tier, its JUnit report kept as $receipts/STEP.junit.xml.
reported() {
  local name=$1 junit code
  shift
  junit=$(fresh_report "$name") || return 2
  (export NEXTEST_PROFILE=nightly NRESE_CHECK_TIER=nightly; "$@")
  code=$?
  cp -- "$junit" "$receipts/$name.junit.xml" || { [ $code -ne 0 ] || code=2; }
  return $code
}
# CRATE TARGET NAME: the #[ignore]d test NAME (its path in the binary) of CRATE's test binary TARGET,
# alone; a run that selects no test fails.
ignored_test() {
  "$guarded" nextest run --locked --no-fail-fast --no-tests=fail --run-ignored only -p "$1" \
    -E "binary_id($1::$2) & test(=$3)"
}
# The stack guard (nrese-server's query_threads_tests, nrese_server::threads): the product's routes
# answer at the deepest nesting the parser accepts, and each shape's stack stays within its allowance.
# Release only: the test profile ignores them, its frames not the release's.
stack_tests=(
  the_command_line_answers_the_deepest_queries_the_parser_accepts
  the_server_answers_them_whatever_stack_its_environment_sets
  the_server_validates_a_commit_whatever_stack_its_environment_sets
  the_server_starts_on_a_small_first_thread_from_its_deepest_inputs
  the_stack_figures_hold
)
# The stack guard's one release build: its test binary and the product's executable, which the
# tests run, at the job's build jobs (CARGO_BUILD_JOBS). Each test then runs what it built.
stack_build() {
  "$guarded" nextest run --locked --cargo-profile release --no-run -p nrese-server --test it 2>&1 \
    | tee "$stack_logs/build.txt"
  return "${PIPESTATUS[0]}"
}
# The build in the nightly: it stops before building, as its tests would, where the earlier report
# can't be removed.
stack_build_reported() {
  fresh_report stack-build > /dev/null && stack_build
}
# NAME: the stack guard's test NAME in the release profile, alone; its output also in $stack_logs.
stack_test() {
  "$guarded" nextest run --locked --cargo-profile release --no-fail-fast --no-tests=fail -p nrese-server \
    --test it -E "binary_id(nrese-server::it) & test(=query_threads_tests::$1)" 2>&1 | tee "$stack_logs/$1.log"
  return "${PIPESTATUS[0]}"
}
# [reported]: each of the stack guard's tests as a step (reported: with its JUnit report, for the
# nightly's receipt). A red guard's lines, each shape over its allowance with its need, go into the
# summary, so its reader sees them without opening a log.
stack_guard() {
  local name line
  nextest || { echo "the stack guard runs under cargo-nextest" >&2; results+=("2  stack guard"); return; }
  stack_logs=${FLEET_OUT:+$FLEET_OUT/stack-guard}
  stack_logs=${stack_logs:-$(mktemp -d)}
  mkdir -p "$stack_logs" || { results+=("2  stack guard: no $stack_logs"); return; }
  if [ "${1:-}" = reported ]; then
    step "stack guard: build" stack_build_reported
  else
    step "stack guard: build" stack_build
  fi
  # A failed build fails the guard once: its tests would only build again.
  [ "${results[-1]%% *}" = 0 ] || return
  for name in "${stack_tests[@]}"; do
    if [ "${1:-}" = reported ]; then
      step "stack guard: $name" reported "stack-$name" stack_test "$name"
    else
      step "stack guard: $name" stack_test "$name"
    fi
  done
  # nextest indents a test's output.
  while IFS= read -r line; do
    results+=("1  stack guard: $line")
  done < <(cat "$stack_logs"/*.log 2> /dev/null | tr -d '\r' \
    | sed -nE 's/^ *([a-z-]+: [0-9]+ KiB.*, over [0-9]+ KiB.*)$/\1/p' | sort -u)
}
# The known open faults (scripts/lib/known-faults.tsv), alone: each listed #[ignore]d test by its exact
# name. Its exit is 0 or nextest's 100 (tests ran, some failed): the receipt judges each outcome. Anything
# else (no build, no test selected) fails the step.
known_faults() {
  local filter code=0
  filter=$(awk -F'\t' '!/^#/ && NF { split($1, t, " "); f = f (f ? " | " : "") "(binary_id(" t[1] ") & test(=" t[2] "))" }
    END { print f }' scripts/lib/known-faults.tsv) || return 2
  "$guarded" nextest run --locked --no-fail-fast --no-tests=fail --run-ignored only --workspace -E "$filter" || code=$?
  [ $code -eq 0 ] || [ $code -eq 100 ]
}
# NAME FIRST CASES BY: benches/reasoning/dl/outside.sh over seeds FIRST.. (CASES of them) into
# $out/NAME, its exit kept in $out/NAME/exit for the counts (scripts/lib/outside-counts.py), which judge
# it. Within what is left until the block's end, BY (in $SECONDS): the run, its 20 s kill grace and the
# removal of the containers it leaves (labelled with the job, removed by that label alone, 25 s each,
# and 5 s more to kill, for the listing and the removal) all end 10 s before it. No time left is exit
# 124, as a timeout's.
outside_block() {
  local left=$(($4 - SECONDS)) code=0 left_over
  mkdir -p "$out/$1"
  if [ $left -gt 120 ]; then
    NRESE_FUZZ_SEED=$2 NRESE_FUZZ_CASES=$3 NRESE_DL_WORKERS=3 DL_OUTSIDE_LABEL=fleet.job=${FLEET_JOB:-none} \
      timeout --kill-after=20 $((left - 90)) sh benches/reasoning/dl/outside.sh "$out/$1" || code=$?
  else
    code=124
  fi
  echo "$code" > "$out/$1/exit"
  [ $code -ne 124 ] && [ $code -ne 137 ] || echo "$1: over its block's end" >&2
  [ ! -f "$out/$1/counts.txt" ] || sed 's/^/  /' "$out/$1/counts.txt"
  left_over=$(timeout -k 5 25 docker ps -aq --filter "label=fleet.job=${FLEET_JOB:-none}")
  # shellcheck disable=SC2086
  [ -z "$left_over" ] || { echo "$1: removing its containers left: $left_over"; timeout -k 5 25 docker rm -f $left_over > /dev/null; }
  return 0
}
# STEP=SELECTION...: the receipt of the run (scripts/lib/nightly-receipt.py), with the gate's own
# fields: the commit, its tree, tracked changes, the build identity (scripts/lib/gate-key.sh), the host,
# the job and its attempt (scripts/lib/gate-job.sh).
receipt() {
  # shellcheck source=lib/gate-key.sh
  . scripts/lib/gate-key.sh
  RECEIPT_COMMIT=$(git rev-parse HEAD) RECEIPT_TREE=$(git rev-parse 'HEAD^{tree}') \
    RECEIPT_DIRTY=$(git status --porcelain --untracked-files=no) RECEIPT_IDENTITY=$(gate_identity HEAD) \
    RECEIPT_HOST=${FLEET_HOST:-$(hostname)} RECEIPT_JOB=${FLEET_JOB:-} \
    RECEIPT_ATTEMPT=$(cat "${FLEET_OUT:-/nonexistent}/attempt" 2> /dev/null) \
    python scripts/lib/nightly-receipt.py "$receipts" "$@"
}

# The random tests of the given crates (scripts/lib/fuzz-targets.txt) with COUNT more seeds than the one they run
# with otherwise, the same for every commit (push 3; quick 1, the first of push's; the nightly push's 3 for every
# crate). A new seed can happen on an old fault of the line and stop a sound change (in 14 days to 24 Dec 2026 the
# seeds step alone stopped three gates of 324, each so), so new seeds are the nightly's (fresh_seeds) and the sweeps'.
run_seeds() {
  local count=$1 seeds
  shift
  seeds=$(seq -s ' ' 1000 $((999 + count))) && [ -n "$seeds" ] || return 2
  run_targets "random tests" scripts/lib/fuzz-targets.txt "$seeds" "$@"
}
# The same tests with COUNT new seeds, drawn from the commit and the run's day (NRESE_GATE_DAY, its submitter's: a
# confirming run on another host draws the same), clear of the fixed ones and 1,000 apart, as a test may take its
# seed as the start of a range: the nightly's. One that fails has found a fault. The next commit's run draws
# others, so the finding is kept by hand that day: the fault mended, or its witness put into
# scripts/lib/known-faults.tsv.
fresh_seeds() {
  local count=$1 first seeds
  shift
  first=$(git rev-parse HEAD) && first=$(printf '%s %s' "$first" "${NRESE_GATE_DAY:-$(date -u +%F)}" | sha256sum)
  [[ $first =~ ^[0-9a-f]{6} ]] || { echo "random tests: no new seeds drawn" >&2; return 2; }
  first=$((1000000 + 16#${first:0:6}))
  seeds=$(seq -s ' ' $first 1000 $((first + 1000 * (count - 1)))) && [ -n "$seeds" ] || return 2
  run_targets "random tests" scripts/lib/fuzz-targets.txt "$seeds" "$@"
}

# The tests a target list names (LIST, read by its one parser, scripts/lib/target_list.py: crate:target:filter,
# target `lib` for the unit tests) of the given crates: once for each seed of SEEDS, or once as they are for
# none. WHAT names them in a failure. A list the parser refuses or can't read fails (2): it never selects
# nothing. Before any seed, each line must select a test its binary runs, by the compiled inventory (nextest's
# list; without nextest, the line's own run must run one): an ignored test, one a `cfg` leaves out, a target
# Cargo no longer builds fail here, the line named. The list is read once, into a copy both the check and the
# runs read: the lines checked are the lines run, whatever changes the file meanwhile.
run_targets() {
  local what=$1 list=$2 seeds=$3
  shift 3
  [ $# -gt 0 ] || return 0
  snapshot_of "$list" || { echo "$what: the list $list is refused (can't read it)" >&2; return 2; }
  listed_targets "$what" "$list" "$snapshot" "$seeds" "$@"
}

# A private copy of LIST, read once, at $snapshot (its own directory, the same file name). A reader runs on
# a checkout nothing else edits; the copy keeps what a step checks and what it runs one read of the list even
# so. It goes with the run (temps).
snapshot_of() {
  local dir
  dir=$(mktemp -d) || return 2
  temps+=("$dir")
  snapshot=$dir/${1##*/}
  cat -- "$1" > "$snapshot"
}

# run_targets on its copy (COPY) of the list LIST.
listed_targets() {
  local what=$1 list=$2 copy=$3 seeds=$4
  shift 4
  local -a crates=() targets=() filters=() exprs=()
  local crate target filter memory seed binary code=0 expr out i how lines inventory
  lines=$(python scripts/lib/target_list.py lines "$copy" "$@") || { echo "$what: the list $list is refused" >&2; return 2; }
  # The parser's checked output, read here in the shell, then an end mark no list line can be: a read that
  # failed (the loop ends early, or never starts) never reaches the mark, and the step fails having run
  # nothing, never a pass on fewer lines than were checked.
  local whole=""
  while IFS=$'\t' read -r crate target filter memory; do
    [ "$crate" != "#end" ] || { whole=1; break; }
    [ -n "$crate" ] || continue
    crates+=("$crate") targets+=("$target") filters+=("$filter")
    binary=$crate
    [ "$target" = lib ] || binary="$crate::$target"
    exprs+=("(binary_id($binary) & test($filter))")
  done <<< "${lines//$'\r'/}"$'\n#end'
  [ -n "$whole" ] || { echo "$what: the list $list wasn't read whole" >&2; return 2; }
  [ ${#exprs[@]} -gt 0 ] || return 0
  expr=$(IFS='|'; echo "${exprs[*]}")
  # The runner, chosen once for the whole list: the one whose inventory checked the lines is the one that
  # runs them (a second probe could pick nextest after the inventory was skipped).
  local runner=cargo
  if nextest; then runner=nextest; fi
  if [ $runner = nextest ]; then
    inventory=$(mktemp) || return 2
    # shellcheck disable=SC2046
    if ! "$guarded" nextest list --locked --message-format json $(package_args "${crates[@]}") > "$inventory" \
        || ! python scripts/lib/target_list.py runnable "$copy" --nextest "$inventory" "$@"; then
      echo "$what: a line of $list selects no test that runs (above), or the inventory failed"
      rm -f -- "$inventory"
      return 1
    fi
    rm -f -- "$inventory"
  fi
  for seed in ${seeds:-none}; do
    local -a with=()
    how=""
    [ "$seed" = none ] || { with=("NRESE_FUZZ_SEED=$seed"); how="NRESE_FUZZ_SEED=$seed "; }
    if [ $runner = nextest ]; then
      # The pinned nextest asked again right before each run: another version there now ends the run with
      # 3, no verdict (nextest()); one gone since the inventory fails the list, never a run by cargo test.
      nextest || { echo "$what: cargo-nextest is gone since it checked $list" >&2; return 2; }
      # One run per seed: every listed test of every given crate in parallel.
      # shellcheck disable=SC2046
      if ! out=$(env "${with[@]}" "$guarded" nextest run --locked --no-fail-fast \
          $(package_args "${crates[@]}") -E "$expr" 2>&1); then
        echo "$what fail${how:+ with ${how% }}:"
        # A test that ends by a signal or at a limit isn't a FAIL to nextest; the whole output is kept.
        printf '%s\n' "$out" | grep -E '^ +(FAIL|SIG[A-Z]+|ABORT|TIMEOUT) |panicked at' -A1 | grep -v '^--' | sort -u | head -20
        [ -z "${FLEET_OUT:-}" ] || { mkdir -p "$FLEET_OUT/seeds" && printf '%s\n' "$out" > "$FLEET_OUT/seeds/${what// /-}-$seed.log"; }
        code=1
      fi
      printf '%s\n' "$out" | sed -n "s/^TESTS RUN:/$how&/p"
      continue
    fi
    for i in "${!crates[@]}"; do
      local kind=(--test "${targets[i]}")
      [ "${targets[i]}" = lib ] && kind=(--lib)
      # shellcheck disable=SC2086
      if ! out=$(env "${with[@]}" "$guarded" test --locked -q -p "${crates[i]}" "${kind[@]}" -- ${filters[i]} 2>&1); then
        echo "$what fail: ${list}: ${crates[i]}:${targets[i]}:${filters[i]}: ${how}cargo test -p ${crates[i]} ${kind[*]} -- ${filters[i]}"
        code=1
      fi
      printf '%s\n' "$out" | sed -n "s/^TESTS RUN:/$how&/p"
    done
  done
  return $code
}

# The crates whose state-explorer targets (LIST: quick's copy of scripts/lib/explorer-targets.txt, which
# its run then reads too) a change of the given crates runs: each listed crate that is one of them or
# depends on one (dependents_of). Fails (2) where the list is refused (its one parser,
# scripts/lib/target_list.py) or the dependents can't be told.
explorer_crates() {
  local list=$1 dependents lines
  shift
  local -a listed=()
  lines=$(python scripts/lib/target_list.py lines "$list") || { echo "the list $list is refused" >&2; return 2; }
  mapfile -t listed < <(printf '%s\n' "$lines" | cut -f1 | grep . | sort -u)
  [ ${#listed[@]} -gt 0 ] || return 0
  dependents=$(dependents_of "$@") || return 2
  printf '%s\n' "$@" "$dependents" | sort -u | grep -Fx -f <(printf '%s\n' "${listed[@]}")
  return 0
}

# The tests that read files outside their own crate (scripts/lib/source-scans.txt), every one on every run,
# whatever crates changed: the crate selection follows a crate's own files and what it depends on, never what its
# tests read (20 Dec 2026: a store change broke nrese-engine's scan of the store's sources, and the store's push
# tier ran no engine test). Their measured cost is in the list's header. A list refused or unreadable fails the
# step.
source_scans() {
  if snapshot_of scripts/lib/source-scans.txt; then
    step "source scans" listed_targets "source scans" scripts/lib/source-scans.txt "$snapshot" ""
  else
    step "source scans" false
  fi
}

# The W3C suites' data, required unless NRESE_W3C_OPTIONAL (the release gate's first W3C part,
# 13 Oct 2026, skipped every suite for want of it and passed).
w3c_data() {
  if [ -n "${NRESE_W3C_OPTIONAL:-}" ]; then
    unset NRESE_W3C_REQUIRED
    echo "=== W3C suites optional (NRESE_W3C_OPTIONAL): a suite without its data skips"
  else
    export NRESE_W3C_REQUIRED=1
    step "W3C data" bash scripts/fetch-w3c-tests.sh
  fi
}

# A private bench host's names (the overlay NRESE_BENCH_PRIVATE names, benches/hosts.toml's header) are refused where
# they would be published, and so are new marks of internal records: by the commit tier for the staged change, and on
# the submitting machine for the commits of a quick check and those a push publishes, before the fleet's tier, whose
# remembered pass knows neither the overlay nor the messages (scripts/lib/private_terms.py). With no overlay there is
# nothing to check and nothing is read.
private_terms() {
  if [ -z "${NRESE_BENCH_PRIVATE:-}" ]; then
    echo "private terms: no overlay configured (NRESE_BENCH_PRIVATE), nothing to check"
    return 0
  fi
  python scripts/lib/private_terms.py "$@"
}

# A guarded count that grew needs its reason in the same change (scripts/ratchet.py): asked on the submitting
# machine, which has the history, before a remembered pass, which knows no base. A landing is a push with a landing
# ref and a given base; leads run a package's tier with the ref alone. Never push_base: by hand that is the upstream.
ratchet() {
  local -a landing=()
  # shellcheck source=lib/gate-key.sh
  . scripts/lib/gate-key.sh
  if [ "$mode" = push ] && [ -n "${NRESE_PUSH_BASE:-}" ] && landing_ref "${NRESE_PUSH_REF:-}"; then
    landing=(--landing "$NRESE_PUSH_BASE")
  fi
  python scripts/ratchet.py "$push_commit" "${landing[@]}"
}

# The steps for files outside the Rust workspace: the guards, then what tests them.
side_steps() {
  local files=("$@")
  guards "${files[@]}"
  # The suite contracts these files reach, by what each declares it reads (the gate's own scripts
  # and hooks too: test_push_gate, test_full_gate, test_commit_tier, ...).
  local -a reached
  mapfile -t reached < <(printf '%s\n' "${files[@]}" | reached_contracts)
  suite_contracts "${reached[@]}"
  if printf '%s\n' "${files[@]}" | grep -qE '^benches/nrese-bench-harness/'; then
    harness
  fi
  if printf '%s\n' "${files[@]}" | grep -qE '^apps/nrese-console/'; then
    console
  fi
  if printf '%s\n' "${files[@]}" | grep -qE "$OVER_RELEASE"; then
    step "counting programs over the release" bash scripts/lib/over-release.sh
  fi
}
# What can break the counting programs' build over the release: their own files, the release they name and this
# tree's build settings, which the count lays over it. Never a crate's or the toolchain's: the release has its own.
OVER_RELEASE='^(crates/nrese-store/examples/perf_lab/|benches/count/(src/|Cargo\.toml$|night\.toml$)|\.cargo/|scripts/lib/over-release\.sh$)'
# The suite contracts of the given module names, the crate scan (crate_scan) its own step: every
# contract when none is given, none for `none` (benches/suite/tests/contracts.py select's answers). As many test
# classes at a time as a gate's job tells its Rust tests; one by one elsewhere.
suite_contracts() {
  local -x SUITE_BESIDE=${NEXTEST_TEST_THREADS:-1}
  local name
  local -a rest=()
  if [ $# -eq 0 ]; then
    step "crate scan" python benches/suite/tests/isolation.py crate_scan
    step "suite contracts" python benches/suite/tests/isolation.py discover -s benches/suite/tests
    return
  fi
  for name in "$@"; do
    case $name in
      none) ;;
      crate_scan) step "crate scan" python benches/suite/tests/isolation.py crate_scan ;;
      *) rest+=("$name") ;;
    esac
  done
  [ ${#rest[@]} -eq 0 ] || step "suite contracts" python benches/suite/tests/isolation.py "${rest[@]}"
}
# The suite contracts the files on stdin (one per line) reach, one per line, by what each declares it
# reads (benches/suite/tests/contracts.py; with COMMIT, COMMIT's own declarations): nothing for every
# contract, which is also the answer where the selector fails.
reached_contracts() {
  local out
  out=$(python benches/suite/tests/contracts.py select ${1:+--commit "$1"}) || return 0
  printf '%s\n' "$out" | tr -d '\r' | grep .
  return 0
}
# The suite contracts the Windows part of COMMIT runs: those its range reaches, by COMMIT's own
# selector and declarations, from NRESE_PUSH_BASE, else from where it left origin's
# refactor/engine-v2 (as push). Nothing, so every contract, without a base, where COMMIT has no
# selector, or where the range or the selector fails.
windows_contracts() {
  local commit=$1 base files selector out
  base=${NRESE_PUSH_BASE:-$(git merge-base "$commit" refs/remotes/origin/refactor/engine-v2 2> /dev/null)}
  [ -n "$base" ] && files=$(gate_files diff --no-renames --name-only "$base" "$commit" 2> /dev/null) || return 0
  selector=$(mktemp) || return 0
  if git show "$commit:benches/suite/tests/contracts.py" > "$selector" 2> /dev/null \
      && out=$(printf '%s\n' "$files" | python "$selector" select --commit "$commit"); then
    printf '%s\n' "$out" | tr -d '\r' | grep .
  fi
  rm -f -- "$selector"
  return 0
}
# Of those, the guards that build nothing (the quick tier's too).
guards() {
  local files=("$@")
  if printf '%s\n' "${files[@]}" | grep -qE '^(crates/nrese-(server/src/|store/src/mutation/)|scripts/(check|check-effect)\.sh$)'; then
    step "effectful work" bash scripts/check-effect.sh
  fi
  if printf '%s\n' "${files[@]}" | grep -qE '^"?(crates/nrese-(engine|exec|vector)/src/|scripts/check-lock-span\.py$)'; then
    step "lock span" python scripts/check-lock-span.py
  fi
  if printf '%s\n' "${files[@]}" | grep -qE '(^|/)Cargo\.(toml|lock)$'; then
    step locks bash scripts/check-locks.sh
    # No test-only feature in a product build (scripts/check-features.sh, DUR-4).
    step features bash scripts/check-features.sh
  fi
  # Names the changed Python can't resolve, which a test replacing a whole function never runs
  # (scripts/check-python-names.py).
  local py
  mapfile -t py < <(printf '%s\n' "${files[@]}" | grep -E '^(benches|scripts)/.*\.py$')
  if [ ${#py[@]} -gt 0 ]; then
    step "python names" python scripts/check-python-names.py "${py[@]}"
  fi
  # Docker names only from the job namespace (scripts/check-names.sh).
  if printf '%s\n' "${files[@]}" | grep -qE '^(benches|scripts)/'; then
    step names bash scripts/check-names.sh
  fi
}
# No run of spaces inside a product string: a string continued on the next line without its `\`
# keeps that line's indentation, and the message reaches its reader with it.
message_strings() { ! git grep -n -E "^\s*\"[^\"]*[a-z,;:)] {6,}[a-z(]" -- "crates/*/src/*.rs" ":!*tests*"; }
harness() {
  local manifest=benches/nrese-bench-harness/Cargo.toml
  step "fmt (bench harness)" cargo fmt --manifest-path $manifest --all --check
  step "clippy (bench harness)" "$guarded" clippy --locked --manifest-path $manifest \
    --all-targets
  step "test (bench harness)" "$guarded" test --locked --manifest-path $manifest --no-fail-fast
}
# The console's typecheck and tests, wherever the tier runs. The dependencies come from the
# console's lockfile first, every time (`npm ci` replaces node_modules: the Linux gate's worktree
# keeps an earlier tree's), and a host that can't install them fails that step by
# name; the console is never passed unchecked (benches/suite/tests/test_console_step.py).
console() {
  echo "console: node $(node --version 2> /dev/null || echo none), npm at $(type -P npm || echo none)"
  step "console dependencies" npm --prefix apps/nrese-console ci --no-audit --no-fund
  [ "${results[-1]%% *}" = 0 ] || return 0
  step "console typecheck" npm --prefix apps/nrese-console run typecheck
  step "console tests" npx --prefix apps/nrese-console vitest run --root apps/nrese-console
}

# A full tier uses the declared cargo-deny release; installing it belongs to prerequisites.
deny_version() {
  local want got
  want=$(sed -n 's/^cargo-deny //p' scripts/lib/gate-tools.txt | tr -d '\r')
  got=$(cargo deny --version 2> /dev/null) || {
    echo "cargo-deny unavailable; required ${want:-missing pin} (scripts/lib/gate-tools.txt)" >&2
    return 1
  }
  got=$(printf '%s\n' "$got" | awk 'NR == 1 { print $2 }' | tr -d '\r')
  if [ -z "$want" ] || [ "$got" != "$want" ]; then
    echo "cargo-deny version ${got:-unknown}; required ${want:-missing pin} (scripts/lib/gate-tools.txt)" >&2
    return 1
  fi
}

# cargo-deny's checks CHECKS... (deny.toml) of the workspace, then of the bench harness, a workspace of its own
# under the root's deny.toml: red where either is.
# --locked: the graph the lockfile holds, never one cargo-deny would refresh (the lock check judges the file).
# --color never: its verdict lines plain, whatever CARGO_TERM_COLOR says (advisories_reported reads them).
deny_both() {
  local code=0
  cargo deny --locked --color never --all-features check "$@" || code=1
  cargo deny --manifest-path benches/nrese-bench-harness/Cargo.toml --config deny.toml --locked --color never \
    --all-features check "$@" || code=1
  return $code
}

# Whether the files change what cargo-deny's licences, bans and sources read: a lockfile, a manifest or
# deny.toml. Only our own changes move these, so a red step is always the change's to fix.
deny_reached() { printf '%s\n' "$@" | grep -qE '(^|/)Cargo\.(toml|lock)$|^deny\.toml$'; }

# The dependency checks the landing tiers run where a change reaches them (deny_reached): the pinned
# cargo-deny, then the licences, bans and sources, blocking. Never the advisories: a new one appears with no
# change of ours, so they are the nightly's (advisories_reported).
deny_steps() {
  step "cargo-deny version" deny_version
  step "deny (licences, bans, sources)" deny_both bans licenses sources
}

# The advisories (RustSec) of both workspaces, the nightly's alone. Red names each crate and advisory. A red
# step here is a report to the orchestrator, not "the line is broken": no landing gate runs it, so it stops
# no lead's landing (a red nightly still holds a release, as any does). Until the day in
# scripts/lib/advisories-block-from (YYYY-MM-DD, UTC; the orchestrator moves it), what it finds is printed
# and the step passes; from that day it is red. No day there: red.
# A pass or the grace rests on what shows the scan whole: both workspaces ended in their verdict line, and
# every diagnostic is a finding or the note of a configured ignore, by the codes of the pinned cargo-deny
# (0.20.2, src/advisories/diags.rs, enum Code). Any other diagnostic (a crate's index entry unread, no index
# cache, an ignore that names no advisory or matched none), one without a code, or a code the pin doesn't
# know is red whatever the day and whatever the exit status. So is a warning or error in its log (stderr,
# "YYYY-MM-DD HH:MM:SS [WARN]"): it logs, and goes on, when it can't read an entry of the advisory database.
# A failed scan with no finding is red.
deny_findings='vulnerability|notice|unmaintained|unsound|yanked'
deny_notes='advisory-ignored|yanked-ignored'
deny_codes() { sed -nE 's/^(error|warning|note|help)(\[([^]]*)\])?:.*/[\3]/p' "$1"; }
advisories_reported() {
  local from out code verdicts found other logged
  out=$(mktemp) || return 1
  deny_both advisories 2>&1 | tee "$out"
  code=${PIPESTATUS[0]}
  verdicts=$(grep -cE '^advisories (ok|FAILED)' "$out")
  found=$(deny_codes "$out" | grep -cxE "\[($deny_findings)\]")
  other=$(deny_codes "$out" | grep -cvxE "\[($deny_findings|$deny_notes)\]")
  logged=$(grep -cE '^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} \[(WARN|ERROR)\]' "$out")
  rm -f -- "${out:?}"
  [ "$verdicts" -eq 2 ] && [ "$other" -eq 0 ] && [ "$logged" -eq 0 ] || return 1
  [ "$code" -ne 0 ] || return 0
  [ "$found" -gt 0 ] || return 1
  from=$(tr -d '\r\n ' < scripts/lib/advisories-block-from 2> /dev/null)
  if [ -n "$from" ] && [[ "$(date -u +%F)" < "$from" ]]; then
    echo "advisories above reported; red from $from (scripts/lib/advisories-block-from)" >&2
    return 0
  fi
  return 1
}

# Each crate compiled alone, with only the features it and its dev-dependencies turn on: a crate's
# tests run in one run with other crates' (nextest), which unifies features, so a crate that compiles
# only because another turns a feature on would pass there and fail `cargo test -p` for its developer.
crates_alone() {
  local name code=0 got
  for name in "$@"; do
    "$guarded" check --locked -p "$name" --lib --bins --tests && continue
    got=$?
    # The guard's 75 (no verdict) stands over a later crate's failure, as in the summary.
    [ $code -eq 75 ] || code=$got
  done
  return $code
}

# Whether the push changes nrese-exec (Miri's step): whether FILES, the gate's list of the pushed
# range (push_base..push_commit), name a file under it, as git lists it or quoted (git quotes a path
# with a tab, a quote or a backslash even with core.quotePath=false). Never from where the job's
# checkout left its origin's refactor/engine-v2, which may be behind the base the push is from. The
# list is the gate's (a push tier without one is refused): an empty list changed no file.
exec_changed() {
  local file
  for file in "$@"; do
    case $file in crates/nrese-exec/* | \"crates/nrese-exec/*) return 0 ;; esac
  done
  return 1
}

# The files a commit or push changes. A merge commit: a file the same as on one side was
# tested on that side; new is what differs from both (resolved conflicts, files both sides
# changed). A push: the pushed range, from the base the remote has to the pushed commit
# (push_base, push_commit); never the work tree, which a push doesn't send. Without a range it
# fails: an empty list would gate nothing. A rename is listed by both its names (what was read
# from where it left changed too), and a path as it is, not quoted (gate_files).

gate_files() { GIT_NO_REPLACE_OBJECTS=1 git -c core.quotePath=false "$@"; }
changed_files() {
  if [ "$1" = commit ] && git rev-parse -q --verify MERGE_HEAD > /dev/null; then
    comm -12 <(gate_files diff --no-renames --name-only --cached HEAD | sort) \
      <(gate_files diff --no-renames --name-only --cached MERGE_HEAD | sort)
  elif [ "$1" = commit ]; then
    gate_files diff --no-renames --name-only HEAD
  else
    [ -n "${push_base:-}" ] && [ -n "${push_commit:-}" ] || return 2
    gate_files diff --no-renames -O/dev/null --name-only "$push_base" "$push_commit"  # git's order, as the host's
    return
  fi
  gate_files ls-files --others --exclude-standard
}

# A push gates one commit, from the base the remote has: .githooks/pre-push names both
# (NRESE_PUSH_COMMIT, NRESE_PUSH_BASE); by hand, HEAD from its upstream, else from where it left
# origin's refactor/engine-v2. Never the last commit alone.
if [ "$mode" = push ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  push_commit=$(git rev-parse -q --verify "${NRESE_PUSH_COMMIT:-HEAD}^{commit}") \
    || { echo "no commit ${NRESE_PUSH_COMMIT:-HEAD} to gate" >&2; exit 2; }
  push_base=${NRESE_PUSH_BASE:-$(git rev-parse -q --verify '@{upstream}' 2> /dev/null \
    || git merge-base "$push_commit" refs/remotes/origin/refactor/engine-v2 2> /dev/null)}
  [ -n "$push_base" ] || { echo "no base for the push range: no upstream, and no origin/refactor/engine-v2" >&2; exit 2; }
  # What this push publishes, checked here on every push before the fleet's tier, whose remembered pass
  # knows neither the overlay nor the messages (private_terms): the range's commits and the branch.
  # To main on the project's own repository, less what its refactor/engine-v2 shows now; no answer, nothing less.
  shown=""
  if [ "${NRESE_PUSH_REF:-}" = refs/heads/main ]; then
    # shellcheck source=lib/gate-key.sh
    . scripts/lib/gate-key.sh
    shown=$(own_repository "${NRESE_PUSH_REMOTE:-}" && engine_v2_at "$NRESE_PUSH_REMOTE") || shown=unknown
  fi
  private_terms push "$push_base" "$push_commit" "${NRESE_PUSH_REF:-}" ${shown:+"$shown"} || exit $?
  # A measurement commit (refs/measure/*, benches/PROTOCOL.md §5) is a commit on an old side's tree,
  # which this tier isn't for: its one check is the measurement rule against the declared sides, the
  # side on a branch of the remote the push goes to (NRESE_PUSH_REMOTE, from the hook).
  if [[ ${NRESE_PUSH_REF:-} == refs/measure/* ]]; then
    python -B benches/fast/release_gate.py measurement-ref "$NRESE_PUSH_REF" "$push_commit" \
      --remote "${NRESE_PUSH_REMOTE:-}"
    exit $?
  fi
  ratchet || exit $?
  # A package that took in the line since its published head: its files are what it changes against the line, as
  # for its tier by hand and a landing on that line, not the line's too. The files only: the names check above
  # read the whole range. Never a push that lands or goes to main (may_borrow), and only where the remote the
  # push goes to tells its line; the commits as stored, no replace ref or graft.
  if may_borrow "${NRESE_PUSH_REF:-}" && line=$(engine_v2_at "${NRESE_PUSH_REMOTE:-}") \
    && left=$(export GIT_NO_REPLACE_OBJECTS=1 GIT_GRAFT_FILE=/dev/null
      left=$(git merge-base "$push_commit" "$line" 2> /dev/null) \
        && [ -n "$(git rev-list -1 "$left" --not "$push_base" 2> /dev/null)" ] && echo "$left"); then
    push_base=$left
  fi
fi
# The quick check checks one commit too (NRESE_PUSH_COMMIT, else HEAD), on its branch's files: from
# NRESE_PUSH_BASE, else from where it left origin's refactor/engine-v2, never from its upstream: a
# review reads the branch's earlier commits too, pushed or not.
if [ "$mode" = quick ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  push_commit=$(git rev-parse -q --verify "${NRESE_PUSH_COMMIT:-HEAD}^{commit}") \
    || { echo "no commit ${NRESE_PUSH_COMMIT:-HEAD} to check" >&2; exit 2; }
  push_base=${NRESE_PUSH_BASE:-$(git merge-base "$push_commit" refs/remotes/origin/refactor/engine-v2 2> /dev/null)}
  [ -n "$push_base" ] || { echo "no base for the branch: no origin/refactor/engine-v2 (fetch it)" >&2; exit 2; }
  git merge-base --is-ancestor refs/remotes/origin/refactor/engine-v2 "$push_commit" 2> /dev/null \
    || echo "=== quick: origin's refactor/engine-v2 isn't merged into $(git rev-parse --short "$push_commit"): not the check to file it with"
  # What the landing would refuse to publish is told now, before a review and a job.
  private_terms quick "$push_base" "$push_commit" \
    "$([ "$push_commit" != "$(git rev-parse HEAD)" ] || git symbolic-ref -q HEAD)" || exit $?
  ratchet || exit $?
  # Its job runs the commit's own gate-job.sh: one from before its quick mode (its entries under the
  # cache's quick/, out of every older sweep) would run push's in its place, or have them swept.
  git show "$push_commit:scripts/lib/gate-job.sh" 2> /dev/null | grep -qF 'home=$cache/quick' \
    || { echo "$(git rev-parse --short "$push_commit") has no quick check (scripts/lib/gate-job.sh): it can't be checked" >&2
         exit 2; }
fi
# The Windows part checks one commit, whole: COMMIT, else HEAD, by its own tier, so a commit from
# before the tier can't be checked.
if [ "$mode" = windows ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  push_commit=$(git rev-parse -q --verify "${2:-HEAD}^{commit}") || { echo "no commit ${2:-HEAD} to check" >&2; exit 2; }
  git cat-file -e "$push_commit:scripts/lib/windows-job.ps1" 2> /dev/null \
    || { echo "$(git rev-parse --short "$push_commit") has no Windows tier (scripts/lib/windows-job.ps1): it can't be checked" >&2; exit 2; }
fi
# The nightly run's outside check runs in its own fleet job only (scripts/lib/fleet-gate.sh nightly).
if [ "$mode" = nightly-outside ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  echo "nightly-outside runs in its fleet job only: scripts/check.sh nightly submits it" >&2
  exit 2
fi
# The nightly run checks one commit, whole, by its own check.sh, so a commit from before the tier
# can't be checked.
if [ "$mode" = nightly ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  push_commit=$(git rev-parse -q --verify "${2:-HEAD}^{commit}") || { echo "no commit ${2:-HEAD} to check" >&2; exit 2; }
  git show "$push_commit:scripts/check.sh" 2> /dev/null | grep -qx '  nightly)' \
    || { echo "$(git rev-parse --short "$push_commit") has no nightly tier (scripts/check.sh): it can't be checked" >&2; exit 2; }
fi
# The stack guard on Windows likewise, by the commit's own tier.
if [ "$mode" = stack ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  push_commit=$(git rev-parse -q --verify "${2:-HEAD}^{commit}") || { echo "no commit ${2:-HEAD} to check" >&2; exit 2; }
  git show "$push_commit:scripts/check.sh" 2> /dev/null | grep -qx '  stack)' \
    || { echo "$(git rev-parse --short "$push_commit") has no stack tier (scripts/check.sh): it can't be checked" >&2; exit 2; }
fi

# The push tier, the quick check, the Windows part and the nightly run run on the fleet only
# (scripts/lib/fleet-gate.sh), for the commit's own tree and the range's files (Windows: the suite
# contracts it runs, none listed, all, and everything else runs; nightly: none, everything runs, in
# its full form). A pass is a verified fleet result, remembered by content
# (scripts/lib/gate-key.sh: the tier, the tree, the files, the toolchain), and only check.sh writes
# it. No verdict, no pass (no push): nothing runs here instead.
if [[ $mode =~ ^(windows|stack|push|quick|nightly)$ ]] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  # shellcheck source=lib/gate-key.sh
  . scripts/lib/gate-key.sh
  list=$(mktemp)
  where=$(mktemp)
  temps+=("$list" "$where")
  if [ "$mode" = push ] || [ "$mode" = quick ]; then
    changed_files push > "$list" || { echo "the range $push_base..$push_commit isn't all here: fetch first" >&2; exit 2; }
  elif [ "$mode" = windows ]; then
    # The Windows part's list is the suite contracts it runs (windows_contracts): none listed, all.
    # The nightly run's stays empty: nothing selects what it runs.
    windows_contracts "$push_commit" > "$list"
  fi
  tree=$(git rev-parse "$push_commit^{tree}")
  list_hash=$(git hash-object "$list")
  identity=$(gate_identity "$push_commit") || { echo "the gate can't name its toolchain and flags (above): no $mode pass" >&2; exit 2; }
  # The Windows part's pass belongs to the commit's inputs, not its tree: a later commit with the
  # same inputs carries it (scripts/lib/gate-key.sh windows_inputs).
  keyed=$tree
  if [ "$mode" = windows ]; then
    keyed=inputs-$(windows_inputs "$push_commit") || { echo "no inputs of $push_commit to key its pass" >&2; exit 2; }
  fi
  # A Windows job's: the Python runtime the commit declares for the suite (the stack guard runs in the
  # Windows part's job, which brings it): a pass under another, or one from before the tier declared
  # one, is never carried (scripts/lib/gate-key.sh gate_runtime).
  if [ "$mode" = windows ] || [ "$mode" = stack ]; then
    runtime=$(gate_runtime "$push_commit") \
      || { echo "$(git rev-parse --short "$push_commit") declares no Python runtime for the suite" \
             "(scripts/lib/gate-tools.txt python-windows): it can't be checked" >&2; exit 2; }
    identity="$identity $(gate_python "$runtime")"
  fi
  # A nightly pass is its day's (UTC): the advisories it reads change with no change of ours, so a later
  # day's nightly of the same tree runs again and reads them (advisories_reported); the same day's carries.
  day=""
  # Its job is told the day (fleet-gate.sh), so a run that ends after midnight, or its confirmation, is that day's.
  [ "$mode" != nightly ] || { export NRESE_GATE_DAY=$(date -u +%F); day=" day=$NRESE_GATE_DAY"; }
  key=$(gate_key "$mode" "$keyed" "$list_hash" "$identity$day")
  # A pass recorded here is taken without asking the fleet, so it stays in force when a later rerun of the
  # same gate fails. A Windows pass that ran every suite contract (its list empty) stands for any selection.
  if record=$(gate_pass "$key") || { [ "$mode" = windows ] && [ -s "$list" ] \
      && record=$(gate_pass "$(gate_key "$mode" "$keyed" "$(git hash-object --stdin < /dev/null)" "$identity")"); }; then
    if [ "$mode" = windows ]; then
      echo "=== windows: $(git rev-parse --short "$push_commit") carried from $record (the same inputs)"
    else
      echo "=== $mode: $(git rev-parse --short "$push_commit") passed on the fleet before (its tree, these files)"
    fi
    exit 0
  fi
  # A pass of this commit on more files covers these when its other files reach no crate: its
  # workspace builds, lints and tests were these files' own, and the other files only added steps
  # (scripts/lib/gate-key.sh gate_covering, reaches_no_crate above).
  if [ "$mode" = push ] && record=$(gate_covering "$mode" "$keyed" "$list" "$identity" "$push_commit" reaches_no_crate); then
    echo "=== $mode: $(git rev-parse --short "$push_commit") passed on the fleet before (this commit, these files and others reaching no crate)"
    exit 0
  fi
  bash scripts/lib/fleet-gate.sh "$mode" "$list" "$tree" "$list_hash" "$identity" "$where" "$push_commit" "${push_base:-}"
  case $? in
    0) { IFS= read -r ran && IFS= read -r on; } < "$where" && [ -n "$ran" ] && [ -n "$on" ] \
         || { echo "where the gate ran can't be read whole: no $mode pass" >&2; exit 75; }
       [ "$mode" != push ] || gate_list_keep "$list" "$list_hash"
       [[ $ran != *" lane=borrowed"* ]] || key="$key borrowed"  # marked (scripts/lib/gate-key.sh)
       gate_record "$key" "$on $ran"; exit 0 ;;  # the commit it ran on, which may be another of this tree
    1) exit 1 ;;
    *) echo "no fleet verdict for $(git rev-parse --short "$push_commit") (tree $tree): no $mode pass; the $mode" \
         "tier runs on the fleet only" >&2
       # What to do next, where the gate knows it (fleet-gate.sh elsewhere), as the last line.
       cat "$where" >&2
       exit 75 ;;
  esac
fi

# The commit tier runs here, always: it builds nothing, so no build host or guard applies to it.
# For the other tiers this machine selects the changed files. With a build host
# (scripts/lib/remote.sh), the host runs every step on a snapshot of this working tree; without
# one, or with NRESE_BUILD_HOST=local, this script runs them here. Either way a passed tier is
# remembered.
if [ "$mode" != commit ] && [ -z "${NRESE_ON_BUILD_HOST:-}" ]; then
  build_host=${NRESE_BUILD_HOST:-$(git config --get nrese.buildHost)}
  # A machine's guard marks it busy (low memory or disk); then a local build goes to the build host.
  if [ "$build_host" = local ] && [ -f "${NRESE_GUARD_BUSY:-$HOME/owlrs-guard/BUSY}" ]; then
    echo "this machine is busy ($(cat "${NRESE_GUARD_BUSY:-$HOME/owlrs-guard/BUSY}")); building on the build host" >&2
    build_host=$(git config --get nrese.buildHost)
  fi
  list=$(mktemp)
  [ "$mode" = all ] || changed_files "$mode" > "$list"
  # A tier that passed for this exact tree and file list doesn't run again. So the gate can
  # run before `git push`, whose hook then needn't hold the remote's connection open for it.
  key="$mode${NRESE_W3C_OPTIONAL:+ w3c-optional} $(bash scripts/lib/remote.sh tree) $(git hash-object "$list")"
  passed="$(git rev-parse --git-common-dir)/nrese-gate-passed"
  if grep -qxF "$key" "$passed" 2> /dev/null; then
    echo "=== $mode: passed before for this tree and these files"
    rm -f "$list"
    exit 0
  fi
  if [ -n "$build_host" ] && [ "$build_host" != local ]; then
    bash scripts/lib/remote.sh check "$mode" "$list"
  else
    NRESE_ON_BUILD_HOST=1 NRESE_FILES_FROM="$list" bash scripts/check.sh "$mode"
  fi
  code=$?
  [ $code -eq 0 ] && echo "$key" >> "$passed"
  rm -f "$list"
  exit $code
fi

case "$mode" in
  commit)
    # Checks of a few seconds, with no build: rustfmt, and for the files changed against HEAD
    # their lock files, Docker names and the bench harness's format. The compile, the lints and
    # the tests run on the fleet before anything lands: the push tier for the pushed commit's exact
    # tree, the merge check's Windows part for its Windows inputs (scripts/lib/gate-key.sh
    # windows_inputs; process review 20 Oct 2026, §3A).
    mapfile -t files < <(changed_files commit)
    step "private terms" private_terms commit
    # A refusal ends the tier: a later step's output (rustfmt's diff) could show the line it refused.
    [ "${results[-1]%% *}" = 0 ] || exit "${results[-1]%% *}"
    step fmt cargo fmt --all --check
    step "message strings" message_strings
    if printf '%s\n' "${files[@]}" | grep -qE '(^|/)Cargo\.(toml|lock)$'; then
      step locks bash scripts/check-locks.sh
      step features bash scripts/check-features.sh
    fi
    # Docker names only from the job namespace (scripts/check-names.sh).
    if printf '%s\n' "${files[@]}" | grep -qE '^(benches|scripts)/'; then
      step names bash scripts/check-names.sh
    fi
    if printf '%s\n' "${files[@]}" | grep -qE '^benches/nrese-bench-harness/'; then
      step "fmt (bench harness)" cargo fmt --manifest-path benches/nrese-bench-harness/Cargo.toml --all --check
    fi
    ;;
  push)
    # A push tier on a build host runs the list its gate sent (gate-job.sh, remote.sh), never one
    # it selects itself: here it has no pushed range.
    if [ -z "${NRESE_FILES_FROM:-}" ]; then
      echo "check.sh push on a build host needs the gate's file list (NRESE_FILES_FROM): not run" >&2
      exit 2
    fi
    # A list it can't read is no list: an empty one would skip every step a file asks for. Read whole
    # first (a directory opens, then fails to read; mapfile would take that for no file).
    list_text=$(cat -- "$NRESE_FILES_FROM") ||
      { echo "check.sh push: the gate's file list ($NRESE_FILES_FROM) can't be read: not run" >&2; exit 2; }
    mapfile -t files < <(printf '%s' "$list_text")
    mapfile -t changed < <(changed_crates "${files[@]}")
    crates_told || exit 2
    mapfile -t dependents < <([ ${#changed[@]} -gt 0 ] && dependents_of "${changed[@]}")
    echo "=== changed: ${changed[*]:-none}; depending on them: ${dependents[*]:-none}"
    step fmt cargo fmt --all --check
    if [ ${#changed[@]} -gt 0 ]; then
      # Lints where code changed: every target of the changed crates. What can break in a
      # dependent is compiling against the new API, and the dependents' tests are built and run,
      # which checks every target of theirs.
      step clippy lint "${changed[@]}"
      # Quick's step on the landed tree: a package's own quick may be older than the step, and two packages can
      # break a link together.
      step docs "$guarded" doc --locked --workspace --no-deps
      w3c_data
      step test run_tests --empty none-there "${changed[@]}" "${dependents[@]}" -- "${dependents[@]}"
      step seeds run_seeds 3 "${changed[@]}"
      step locks bash scripts/check-locks.sh
      step features bash scripts/check-features.sh
      step "crates alone" crates_alone "${changed[@]}" "${dependents[@]}"
    fi
    # nrese-exec's unsafe primitives under Miri (scripts/miri.sh), and its doc tests: the
    # compile-fail rows that keep their misuse unwritable (a settled region grows).
    if exec_changed "${files[@]}"; then
      step miri bash scripts/miri.sh
      step "doc tests (nrese-exec)" "$guarded" test --locked --doc -p nrese-exec
    fi
    if deny_reached "${files[@]}"; then deny_steps; fi
    source_scans
    side_steps "${files[@]}"
    ;;
  quick)
    # The push tier's own steps on the gate's file list, fewer (the header), but clippy over the whole
    # workspace: a package's one job before it is filed; its landing's push tier runs the rest: the
    # dependents' tests, each dependent compiled alone, Miri.
    if [ -z "${NRESE_FILES_FROM:-}" ]; then
      echo "check.sh quick on a build host needs the gate's file list (NRESE_FILES_FROM): not run" >&2
      exit 2
    fi
    mapfile -t files < "$NRESE_FILES_FROM"
    mapfile -t changed < <(changed_crates "${files[@]}")
    crates_told || exit 2
    echo "=== changed: ${changed[*]:-none}"
    step fmt cargo fmt --all --check
    step "message strings" message_strings
    # Changed crates that hold no test pass that step; a build or test failure fails it.
    if [ ${#changed[@]} -gt 0 ]; then
      step clippy "$guarded" clippy --locked --workspace --all-targets
      # The whole workspace, as clippy: a link breaks in the crate that points at the changed one.
      step docs "$guarded" doc --locked --workspace --no-deps
      w3c_data
      step test run_tests --empty none-there "${changed[@]}"
    fi
    # The committed generated views against the code that generates them (nrese-server's
    # generated_views_tests.rs): always, as a changed document can drift as well as the code; and
    # failing where that test is gone.
    step "generated views" run_tests --empty fail --in it generated_views nrese-server
    if [ ${#changed[@]} -gt 0 ]; then
      step seeds run_seeds 1 "${changed[@]}"
      # One read of the explorer list: the crates found and the lines run come from the same copy.
      if ! snapshot_of scripts/lib/explorer-targets.txt || ! found=$(explorer_crates "$snapshot" "${changed[@]}"); then
        step explorer false  # its targets couldn't be told (above): never a pass that ran none
      elif [ -n "$found" ]; then
        mapfile -t explored <<< "$found"
        step explorer listed_targets "explorer tests" scripts/lib/explorer-targets.txt "$snapshot" "" "${explored[@]}"
      fi
      # Push's checks that build no test, on every crate change as push has them: the lock files, the
      # test-only features, and each changed crate compiled on its own (push's dependents are built by
      # its test step, which quick doesn't run).
      step locks bash scripts/check-locks.sh
      step features bash scripts/check-features.sh
      step "crates alone" crates_alone "${changed[@]}"
    fi
    # Its compile-fail rows, which no other step here runs.
    if exec_changed "${files[@]}"; then
      step "doc tests (nrese-exec)" "$guarded" test --locked --doc -p nrese-exec
    fi
    if deny_reached "${files[@]}"; then deny_steps; fi
    source_scans
    side_steps "${files[@]}"
    ;;
  windows)
    # Inside its fleet job only, which readies the Windows host (scripts/lib/windows-job.sh).
    [ -n "${FLEET_OUT:-}" ] || { echo "check.sh windows runs inside its fleet job only (scripts/lib/windows-job.sh): not run" >&2; exit 2; }
    mapfile -t everything < <(workspace_packages)
    [ ${#everything[@]} -gt 0 ] || { echo "no workspace packages found" >&2; exit 2; }
    w3c_data
    step build "$guarded" build --locked --workspace --all-targets
    # Lints of the code only Windows compiles (cfg(windows)), which no Linux tier sees: the push
    # tier lints the changed crates on Linux alone (PR #68).
    step clippy "$guarded" clippy --locked --workspace --all-targets
    step test run_tests "${everything[@]}"
    step "doc tests" "$guarded" test --locked --workspace --doc --no-fail-fast
    # The suite contracts its range reaches, as its gate sent them (NRESE_CONTRACTS, from
    # windows_contracts; scripts/lib/gate-key.sh gate_contracts_list); none sent: all of them.
    # shellcheck source=lib/gate-key.sh
    . scripts/lib/gate-key.sh
    mapfile -t reached < <(gate_contracts_list)
    suite_contracts "${reached[@]}"
    # The console's typecheck and tests, with the gate's own Node (scripts/lib/windows-job.sh).
    console
    ;;
  stack)
    # Inside its fleet job only, the Windows part's (scripts/lib/windows-job.sh): the stack guard.
    [ -n "${FLEET_OUT:-}" ] || { echo "check.sh stack runs inside its fleet job only (scripts/lib/windows-job.sh): not run" >&2; exit 2; }
    stack_guard
    ;;
  nightly)
    # Inside its fleet job (scripts/lib/fleet-gate.sh nightly): the runs too long for a landing, one
    # job for all of them, under nextest (the helpers above). Each step guards:
    # - inventory: every workspace test, #[ignore]d ones marked, listed before anything is filtered:
    #   what the receipt holds each step to.
    # - test (full forms): every workspace crate's tests not #[ignore]d, unselected, each in its full
    #   form (NRESE_CHECK_TIER=nightly): the cases, sweeps and sizes the default forms cut down, so a
    #   fault that shows only beyond them is still found. No retries and no fail-fast, so the log names
    #   every failing test. The W3C data is required, as for push.
    # - count past 64 bits: a COUNT past 2^64 (the n³ statements of 2.7 M equal identities) fails as
    #   the engine's range limit and never answers a wrapped number (nrese-sparql's
    #   a_count_past_64_bits_fails_as_a_range_limit, #[ignore]d for its size: alone, by its exact name).
    # - fixed seeds: push's three (run_seeds), for every crate: push runs them for the changed crates only, so
    #   a change that breaks another crate's random test at one of them is found here, not by the next change
    #   to that crate.
    # - fresh seeds: ten new seeds of every random test (fresh_seeds), so an old fault of the line is found
    #   here, where it stops nobody's landing.
    # - stack guard: the product's routes at the deepest nesting the parser accepts, and each shape's
    #   stack within its allowance (stack_guard), in the release profile, one build and then each test
    #   alone by its exact name; a red guard names each shape over its allowance in the summary.
    # - known open faults: the tests of scripts/lib/known-faults.tsv, each #[ignore]d and failing while
    #   its fault is there: alone, by exact name, after the other steps; none listed, no step.
    # - receipt: one outcome per test of the inventory, each step's selection whole: no test it
    #   selected without an outcome, none with two, none outside the inventory; a known open fault
    #   that fails counted and named apart, one that passes red.
    # - docs: the workspace's, without a warning, as in quick and push, which build none where no crate changed.
    # - crate scan and suite contracts: every contract of the suite, unselected (suite_contracts with no
    #   names). Push, quick and the Windows gate run only those a change reaches, so this is where every
    #   tree the nightly runs gets them whole (a tree it passed before is carried, as for its other
    #   steps); a contract no change reaches would otherwise never run again.
    # - dependency checks: cargo-deny's licences, bans and sources, and the advisories, which only this
    #   tier reads (advisories_reported: red from the day scripts/lib/advisories-block-from names).
    # A later full run (the status sweep's) is a step here, not a job, with its selection in the receipt.
    mapfile -t everything < <(workspace_packages)
    [ ${#everything[@]} -gt 0 ] || { echo "no workspace packages found" >&2; exit 2; }
    out=${FLEET_OUT:-$(mktemp -d)} && [ -n "$out" ] || exit 2
    receipts=$out/receipt
    # Emptied at each attempt's start: an earlier attempt's reports never stand for this one's steps.
    rm -rf -- "${receipts:?}" && mkdir -p "$receipts" || exit 2
    w3c_data
    step inventory inventory "${everything[@]}"
    step "test (full forms)" reported full-forms run_tests "${everything[@]}"
    count=equality_answer_tests::a_count_past_64_bits_fails_as_a_range_limit
    step "count past 64 bits" reported count ignored_test nrese-sparql it "$count"
    step "fixed seeds" run_seeds 3 "${everything[@]}"
    step "fresh seeds" fresh_seeds 10 "${everything[@]}"
    stack_guard reported
    stack=()
    for name in "${stack_tests[@]}"; do stack+=("stack-$name=exact:nrese-server::it/query_threads_tests::$name"); done
    step docs "$guarded" doc --locked --workspace --no-deps
    known=()
    if grep -q '^[^#]' scripts/lib/known-faults.tsv; then
      step "known open faults" reported known known_faults
      known=(known=known)
    fi
    suite_contracts
    # Every dependency check, the advisories too: the one tier that reads them regularly.
    deny_steps
    step "deny (advisories)" advisories_reported
    step receipt receipt full-forms=not-ignored "count=exact:nrese-sparql::it/$count" "${known[@]}" "${stack[@]}"
    ;;
  nightly-outside)
    # The nightly run's outside check, a fleet job of its own beside it (scripts/lib/fleet-gate.sh
    # nightly submits it; its references run in Docker, which the gate's job never reaches): the store's
    # owl2-dl answers against HermiT and Openllet (benches/reasoning/dl/outside.sh, its planted faults
    # first) on generated OWL 2 DL, in two blocks, each run to its end; the last step judges both:
    # - outside build: the test binary, as outside.sh builds it, so its own build finds nothing left to do.
    # - outside (fixed seeds): seeds 0..1999, the same every night.
    # - outside (fresh seeds): 1,000 more, from the commit and the day, clear of 0..4999.
    # - outside counts (scripts/lib/outside-counts.py): each block's cases compared and dropped by reason.
    #   It fails on a block whose run didn't end cleanly (a seed missing, a planted fault missed, a crash,
    #   a timeout); on a fixed seed's difference both references hold against the store; and on an empty
    #   run, fewer than half the fixed block's cases compared. A fresh seed's difference is listed for a
    #   reader (outside/outside.json, new_disagreements), never a failure. Left out of the comparison,
    #   counted: a key over a property that isn't simple (outside the references' OWL 2 DL), cases where
    #   the references split, on a row or a key control (neither is an oracle then), or give no answer,
    #   writes the store declines as undecided.
    # Budget: the build, a cold one in release, 30 minutes in a step of its own, as a full host's slow build
    # says nothing about the answers. From its end each block has its own, its cleanup included, or it fails:
    # the fixed block within 30 minutes, the fresh one within 45. Measured over the fourteen runs of 23 to 26 Dec
    # 2026 on its host: the build 371 to 979 s; the fixed block after it 502 to 864 s in the eleven that ended,
    # while three were cut 783 to 869 s after a build of 14 to 16 minutes.
    out=${FLEET_OUT:-$(mktemp -d)}/outside
    mkdir -p "$out" || exit 2
    step "outside build" timeout --kill-after=20 1800 cargo test --locked --release -p nrese-store --test it --no-run
    began=$SECONDS
    first=$(printf '%s %s' "$(git rev-parse HEAD)" "$(date -u +%F)" | sha256sum | cut -c1-6)
    first=$((5000 + 1000 * (16#$first % 1000000)))
    step "outside (fixed seeds)" outside_block fixed 0 2000 $((began + 1800))
    step "outside (fresh seeds)" outside_block fresh "$first" 1000 $((began + 2700))
    step "outside counts" python scripts/lib/outside-counts.py "$out" 2000 "$first" 1000
    ;;
  all)
    step fmt cargo fmt --all --check
    step clippy "$guarded" clippy --locked --workspace --all-targets
    mapfile -t everything < <(workspace_packages)
    [ ${#everything[@]} -gt 0 ] || { echo "no workspace packages found" >&2; exit 2; }
    w3c_data
    step test run_tests "${everything[@]}"
    step "doc tests" "$guarded" test --locked --workspace --doc
    harness
    step locks bash scripts/check-locks.sh
    step features bash scripts/check-features.sh
    suite_contracts
    step names bash scripts/check-names.sh
    step "cargo-deny version" deny_version
    step deny cargo deny --all-features check
    step "deny (bench harness)" cargo deny --manifest-path benches/nrese-bench-harness/Cargo.toml \
      --config deny.toml --all-features check
    console
    ;;
  *)
    echo "usage: scripts/check.sh commit|push|quick|windows [COMMIT]|stack [COMMIT]|nightly [COMMIT]|nightly-outside|all" >&2
    exit 2
    ;;
esac

echo
echo "=== summary"
failed=0
for result in "${results[@]}"; do
  echo "  $result"
  case ${result%% *} in
    0) ;;
    75) failed=75 ;;
    *) [ $failed -eq 75 ] || failed=1 ;;
  esac
done
[ $failed -ne 75 ] || echo "the PC's guard held or stopped a build (exit 75): no verdict, not the tree's failure"
exit $failed
