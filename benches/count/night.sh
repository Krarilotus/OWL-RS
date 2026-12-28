#!/usr/bin/env bash
# The night plan: the catalogue's cases on the last release and on one head (benches/count/README.md).
#
#   night.sh [HEAD] [--crates A,B]   submits the job for HEAD (default: this checkout's); only A's and B's rows
#   night.sh report JOB [--json] [--best TABLE.json ...]   its table, what counted more first, or the same as JSON,
#                                    each row held against its best in the earlier tables given (their --json)
#
# FLEET_OWNER is your own thread; COUNT_BEFORE another commit than the release, or HEAD itself, to check the tool.
set -uo pipefail
from=$PWD
cd "$(dirname "$0")/../.." || exit 2
fleet_label=count
# shellcheck source=../../scripts/lib/fleet-job.sh
. scripts/lib/fleet-job.sh
fleet_ready || exit 2

if [ "${1:-}" = report ] && [ $# -ge 2 ]; then
  job=$2 root=$PWD; shift 2
  state=$(fleet_job_now "$job")
  case $state in
    done | failed | cancelled | blocked | never | lost) ;;
    # What the fleet says itself: it knows no such job, or can't answer.
    "" | unknown) said=$(timeout --kill-after=10 30 "$fleet_bin" status "$job" 2>&1 | tr -d '\r' | head -1)
                  echo "count: ${said:-the fleet gives no answer}" >&2; exit 4 ;;
    *) echo "count: $job hasn't ended: it is $state" >&2; exit 3 ;;
  esac
  # The fleet exits 1 with its answer on stdout where the job failed, and the report says so. A TABLE is the caller's path.
  timeout --kill-after=10 300 "$fleet_bin" results "$job" --json 2> /dev/null \
    | (cd "$from" && python "$root/benches/count/night.py" report "$job" "$@")
  exit "${PIPESTATUS[1]}"
fi
head=HEAD crates=all
while [ $# -gt 0 ]; do
  case $1 in
    --crates) [ $# -ge 2 ] || { sed -n '4,6p' benches/count/night.sh >&2; exit 2; }; crates=$2; shift 2 ;;
    -*) sed -n '4,6p' benches/count/night.sh >&2; exit 2 ;;
    *) head=$1; shift ;;
  esac
done
python benches/count/night.py check "$crates" > /dev/null || exit 2
read -r release _ < <(python benches/count/night.py release)
head=$(git rev-parse -q --verify "$head^{commit}") \
  && before=$(git rev-parse -q --verify "${COUNT_BEFORE:-$release}^{commit}") || { echo "count: no such commit" >&2; exit 2; }
# A release's tag can be another commit than the one the list names, with the same tree: no night would take its table.
before=$(python benches/count/night.py named "$before" | tr -d '\r') head=$(python benches/count/night.py named "$head" | tr -d '\r')
[ "$before" != "$head" ] || [ -n "${COUNT_BEFORE:-}" ] || { echo "count: HEAD is the release; to check the tool, set COUNT_BEFORE to it" >&2; exit 2; }
tool=$(fleet_holding "$before" "$head") || exit 2
changed=$(git status --porcelain --untracked-files=no | wc -l)
[ "$changed" -eq 0 ] || echo "count: $((changed)) changed files here aren't committed and aren't counted: what is counted is ${head:0:9}" >&2
job=$(mktemp)
trap 'rm -f "$job"' EXIT
# A package waits for its rows, nobody for a night's.
if [ "$crates" = all ]; then purpose=background; else purpose=builder; fi
fleet_comparison "night-count-${before:0:9}-${head:0:9}-$(date +%s)" "$purpose" "instruction counts of the catalogue against the release" \
  90 7 "$tool" bash benches/count/night-job.sh "$before" "$head" "$crates" > "$job"
fleet_submit "$job" || { echo "count: the fleet refused the job"; exit 1; }
echo "$fleet_id"
echo "count: its table, once it has ended: bash $0 report $fleet_id" >&2
