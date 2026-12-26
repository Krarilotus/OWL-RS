#!/usr/bin/env bash
# Instruction counts of two commits, report only (benches/count/README.md).
#
#   count.sh BEFORE AFTER   submits the job; prints the lines the merge page starts with
#   count.sh report JOB     the job's report, or why it has no count
#
# FLEET_OWNER is your own thread, as for every fleet job (scripts/lib/fleet-job.sh). The job is
# background work, as nothing waits for it; COUNT_PURPOSE names another of the fleet's purposes.
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 2
fleet_label=count
# shellcheck source=../../scripts/lib/fleet-job.sh
. scripts/lib/fleet-job.sh
fleet_ready || exit 2

if [ "${1:-}" = report ] && [ $# -eq 2 ]; then
  # Exit 1 with its answer on stdout where the job failed: the report says so.
  timeout --kill-after=10 300 "$fleet_bin" results "$2" --json 2> /dev/null | python benches/count/report.py report "$2"
  exit "${PIPESTATUS[1]}"
fi
[ $# -eq 2 ] || { sed -n '4,5p' benches/count/count.sh >&2; exit 2; }
before=$(git rev-parse -q --verify "$1^{commit}") && after=$(git rev-parse -q --verify "$2^{commit}") \
  || { echo "count: no such commit" >&2; exit 2; }
git merge-base --is-ancestor "$before" "$after" || { echo "count: BEFORE isn't an ancestor of AFTER" >&2; exit 2; }
git cat-file -e "$after:benches/count/job.sh" 2> /dev/null || { echo "count: AFTER has no benches/count" >&2; exit 2; }
if git diff --quiet "$before" "$after" -- . ':(exclude)docs' ':(exclude,glob)*.md'; then
  echo "Instruction counts, ${before:0:9} to ${after:0:9}: skipped, only documentation changed."
  exit 0
fi
# The one host these counts run on: COUNT_HOST, else the private overlay's [fleet] list `count`.
host=${COUNT_HOST:-$(python -I benches/suite/suitekit/hosts.py fleet count 2> /dev/null)} host=${host%$'\r'}
[[ $host =~ ^[A-Za-z0-9_.-]+$ ]] || { echo "count: no host: set COUNT_HOST or the overlay's [fleet] count" >&2; exit 2; }
job=$(mktemp)
trap 'rm -f "$job"' EXIT
{ echo "id = $(q "count-${before:0:9}-${after:0:9}-$(date +%s)")"
  echo 'group = "suite"'
  echo 'kind = "owlrs.any"'
  echo "purpose = $(q "${COUNT_PURPOSE:-background}")"
  echo 'priority = 500'
  echo 'priority_reason = "instruction counts of a landing, report only: nothing waits for them"'
  echo 'est_min = 20'
  echo 'step_deadline_min = 60'
  echo 'start_deadline_min = 1440'
  echo 'notify = false'
  echo 'pin_reason = "the one host these counts may use"'
  echo "steps = [[\"bash\", \"benches/count/job.sh\", $(q "$before"), $(q "$after")]]"
  echo '[requires]'
  echo 'os = "linux"'
  echo "hosts = [$(q "$host")]"
  echo 'cores = 4'
  # The step's peak, 4.1 GiB measured on 22 Dec 2026, and a margin.
  echo 'ram_gb = 5'
  echo '[[inputs]]'
  echo 'name = "checkout"'
  echo "source = { git = $(q "$(fleet_repo)"), rev = $(q "$after") }"; } > "$job"
if fleet_submit "$job"; then state="no count yet, job $fleet_id"; else state="no count, the fleet refused the job"; fi
echo "Instruction counts, ${before:0:9} to ${after:0:9}: $state."
[ -n "$fleet_id" ]
