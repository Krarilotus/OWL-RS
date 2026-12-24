#!/usr/bin/env bash
# The night plan: the catalogue's cases on the last release and on one head (benches/count/README.md).
#
#   night.sh [HEAD] [--crates A,B]   submits the job for HEAD (default: this checkout's); only A's and B's rows
#   night.sh report JOB [--since LAST] [--json]   its table, what counted more first, or the same as JSON; with
#                                    what each row did since the job LAST: the line's last night, for a package too
#
# FLEET_OWNER is your own thread. COUNT_HOST names the hosts, comma-separated, else the private overlay's
# [fleet] list `night`; COUNT_BEFORE another commit than the release, or HEAD itself, to check the tool.
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 2
fleet_label=count
# shellcheck source=../../scripts/lib/fleet-job.sh
. scripts/lib/fleet-job.sh
fleet_ready || exit 2

if [ "${1:-}" = report ] && [ $# -ge 2 ]; then
  job=$2 last=-; shift 2
  if [ "${1:-}" = --since ] && [ $# -ge 2 ]; then last=$2; shift 2; fi
  # What the fleet knows of a job; it exits 1 with its answer on stdout where the job failed, and the report says so.
  known() { [ "$1" = - ] || timeout --kill-after=10 300 "$fleet_bin" results "$1" --json 2> /dev/null; }
  now=$(known "$job") then=$(known "$last")
  printf '[%s, %s]' "${now:-null}" "${then:-null}" | python benches/count/night.py report "$job" "$last" "$@"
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
tool=$(git rev-parse HEAD) && head=$(git rev-parse -q --verify "$head^{commit}") \
  && before=$(git rev-parse -q --verify "${COUNT_BEFORE:-$release}^{commit}") || { echo "count: no such commit" >&2; exit 2; }
[ "$before" != "$head" ] || [ -n "${COUNT_BEFORE:-}" ] || { echo "count: HEAD is the release; to check the tool, set COUNT_BEFORE to it" >&2; exit 2; }
# The job gets one checkout, this one's commit: both sides must be in its history.
for side in "$before" "$head"; do
  git merge-base --is-ancestor "$side" "$tool" || { echo "count: ${side:0:9} isn't in this checkout's history" >&2; exit 2; }
done
IFS=', ' read -ra hosts <<< "${COUNT_HOST:-$(python -I benches/suite/suitekit/hosts.py fleet night 2> /dev/null | tr -d '\r')}"
[ "${#hosts[@]}" -gt 0 ] || { echo "count: no host: set COUNT_HOST or the overlay's [fleet] night" >&2; exit 2; }
listed=$(for host in "${hosts[@]}"; do q "$host"; echo -n ', '; done)
job=$(mktemp)
trap 'rm -f "$job"' EXIT
{ echo "id = $(q "night-count-${before:0:9}-${head:0:9}-$(date +%s)")"
  echo 'group = "suite"'
  echo 'kind = "owlrs.any"'
  # A package waits for its rows, nobody for a night's.
  if [ "$crates" = all ]; then echo 'purpose = "background"'; else echo 'purpose = "builder"'; fi
  echo 'priority = 500'
  echo 'priority_reason = "instruction counts of the catalogue against the release"'
  echo 'est_min = 80'
  echo 'step_deadline_min = 200'
  echo 'start_deadline_min = 1440'
  echo 'notify = false'
  echo 'pin_reason = "the hosts these counts may use"'
  echo "steps = [[\"bash\", \"benches/count/night-job.sh\", $(q "$before"), $(q "$head"), $(q "$crates")]]"
  echo '[requires]'
  echo 'os = "linux"'
  echo "hosts = [${listed%, }]"
  echo 'cores = 4'
  echo 'ram_gb = 6'
  echo '[[inputs]]'
  echo 'name = "checkout"'
  echo "source = { git = $(q "$(fleet_repo)"), rev = $(q "$tool") }"; } > "$job"
fleet_submit "$job" || { echo "count: the fleet refused the job"; exit 1; }
echo "$fleet_id"
