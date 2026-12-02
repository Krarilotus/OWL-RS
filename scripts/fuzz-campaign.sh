#!/usr/bin/env bash
# A bug hunt over many seeds: the random differential and property tests (SPARQL against
# the reference evaluator, reasoner closures, index models, the inferred stack, compact
# equality, incremental SHACL, the parsers of untrusted input, random HTTP requests) run
# again and again, each run with another NRESE_FUZZ_SEED, until the time budget is
# spent. A failing run's output is kept with its seed, which replays it:
#
#   NRESE_FUZZ_SEED=<seed> cargo test --release -p <crate> --test <target> -- <test>
#
#   scripts/fuzz-campaign.sh [HOURS] [OUT_DIR]     (default 2 hours, a new directory under $TMPDIR)
#
# Runs niced; the release test binaries are built once through cargo-guarded.sh. A campaign runs on a
# checkout nothing else edits, with an output directory of its own: OUT_DIR lies outside the checkout
# and is empty or new, and the campaign claims it before writing anything (exit 2 otherwise).
set -u
cd "$(dirname "$0")/.."
hours="${1:-2}"
if [ $# -ge 2 ]; then
  out=$2
  mkdir -p -- "$out" || exit 2
else
  out=$(mktemp -d "${TMPDIR:-/tmp}/fuzz-out.XXXXXX") || exit 2
  echo "output directory: $out"
fi
whole=$(cd -- "$out" && pwd -P) || exit 2
case "$whole/" in "$(pwd -P)"/*) echo "the output directory $out lies inside the checkout: give one outside it" >&2; exit 2 ;; esac
[ -z "$(ls -A -- "$out")" ] || { echo "the output directory $out isn't empty: give a new one" >&2; exit 2; }
( set -C; : > "$out/campaign.claim" ) 2> /dev/null || { echo "another campaign claimed $out first" >&2; exit 2; }
deadline=$(( $(date +%s) + ${hours%.*} * 3600 ))

# The test binaries (crate:target) and, per binary, the tests in it that draw random cases (one a
# line of the list, read by its one parser, scripts/lib/target_list.py, which refuses a malformed list
# before anything is built): each binary is built and run once a seed. The list is read once, into the
# campaign's own OUT/fuzz-targets.txt, which the check below reads too: the lines checked are the lines run.
python=${NRESE_PYTHON:-$(command -v python3 || command -v python)}
list=$out/fuzz-targets.txt
cat -- scripts/lib/fuzz-targets.txt > "$list" || { echo "the list scripts/lib/fuzz-targets.txt is refused (can't read it)" >&2; exit 2; }
lines=$("$python" scripts/lib/target_list.py lines "$list") || { echo "the list $list is refused" >&2; exit 2; }
declare -A filters
targets=()
while IFS=$'\t' read -r crate target filter memory; do
  [ -n "${filters[$crate:$target]+set}" ] || targets+=("$crate:$target")
  filters[$crate:$target]+=" $filter"
done < <(printf '%s\n' "$lines" | tr -d '\r' | grep .)

# A build's test harness: the one executable cargo built for the requested target (an
# integration test by its name, or the library) in the test profile. The build of an
# integration test also gives its crate's program, and a warm build listed it last: on
# 12 November every server run of a campaign was the program refusing the test filter.
# Dependencies are never built in the test profile; -p names the crate.
harness() {  # CARGO_JSON TARGET: its path, or why there isn't exactly one
  "$python" - "$1" "$2" <<'EOF'
import json, sys
path, target = sys.argv[1:]
found = []
for line in open(path, encoding="utf-8"):
    try:
        message = json.loads(line)
    except ValueError:
        continue
    kinds = (message.get("target") or {}).get("kind") or []
    if target == "lib":
        wanted = any(k in ("lib", "rlib", "dylib", "proc-macro") for k in kinds)
    else:
        wanted = kinds == ["test"] and message["target"].get("name") == target
    if (message.get("reason") == "compiler-artifact" and message.get("executable") and wanted
            and (message.get("profile") or {}).get("test")):
        found.append(message["executable"])
if len(found) != 1:
    sys.exit(f"{len(found)} test harnesses for target {target} in {path}, not one: {found}")
print(found[0])
EOF
}

# Cargo's JSON stays beside each build log, and binaries.txt says which executable ran.
declare -A binary
: >"$out/binaries.txt"
for entry in "${targets[@]}"; do
  IFS=: read -r crate target <<<"$entry"
  if [ "$target" = lib ]; then kind=(--lib); else kind=(--test "$target"); fi
  build_log="$out/build-$crate-$target.log"
  build_json="$out/build-$crate-$target.json"
  # A failed build stops the campaign, even when the harness was built before what failed.
  if ! nice scripts/cargo-guarded.sh test --release --locked -p "$crate" "${kind[@]}" --no-run \
         --message-format=json >"$build_json" 2>"$build_log" \
     || ! path=$(harness "$build_json" "$target" 2>>"$build_log"); then
    cat "$build_log" >&2
    echo "no test binary for $crate $target" >&2
    exit 1
  fi
  binary["$crate:$target"]="$path"
  echo "$crate:$target $path" >>"$out/binaries.txt"
  # The harness's own inventory: the tests it lists, and those of them it ignores.
  mkdir -p "$out/inventory"
  if ! "$path" --list >"$out/inventory/$crate@$target.all" 2>>"$build_log" \
     || ! "$path" --list --ignored >"$out/inventory/$crate@$target.ignored" 2>>"$build_log"; then
    cat "$build_log" >&2
    echo "the test binary for $crate $target can't list its tests" >&2
    exit 1
  fi
done

# Each line selects a test its harness runs (not ignored, not left out of the build), or nothing runs.
if ! "$python" scripts/lib/target_list.py runnable "$list" --libtest "$out/inventory"; then
  echo "a line of $list selects no test that runs (above)" >&2
  exit 1
fi

seed=${NRESE_FUZZ_FIRST:-1}
runs=0
failures=0
while [ "$(date +%s)" -lt "$deadline" ]; do
  for entry in "${targets[@]}"; do
    IFS=: read -r crate target <<<"$entry"
    log="$out/$crate-$target-$seed.log"
    # shellcheck disable=SC2086  # one word a filter
    if NRESE_FUZZ_SEED=$seed nice "${binary[$entry]}" ${filters[$entry]} -q >"$log" 2>&1; then
      rm -f "$log"
    else
      failures=$((failures + 1))
      echo "FAIL seed=$seed $crate $target ($log)"
    fi
    runs=$((runs + 1))
  done
  seed=$((seed + 1))
done
echo "DONE runs=$runs seeds=$((seed - ${NRESE_FUZZ_FIRST:-1})) failures=$failures"
