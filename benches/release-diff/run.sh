#!/usr/bin/env bash
# What a candidate answers differently from the last release (README.md), as one fleet job.
#
#   run.sh [CANDIDATE [RELEASE [INPUT,INPUT...]]]
#
# By default this checkout's HEAD, the release benches/count/night.toml names, and every input. A part, such as
# owl2-dl/grid, never ends with 0. FLEET_OWNER is your own thread. RELEASE_DIFF_HOST names the hosts,
# comma-separated, else the private overlay's [fleet] list `night`.
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 2
fleet_label=release-diff
# shellcheck source=../../scripts/lib/fleet-job.sh
. scripts/lib/fleet-job.sh
fleet_ready || exit 2
read -r release _ < <(python benches/count/night.py release)
tool=$(git rev-parse HEAD) && candidate=$(git rev-parse -q --verify "${1:-HEAD}^{commit}") \
  && release=$(git rev-parse -q --verify "${2:-$release}^{commit}") || { fleet_say "no such commit"; exit 2; }
[ -z "$(git status --porcelain -- benches/release-diff)" ] || fleet_say "changes here that aren't committed don't run"
# The job gets one checkout. A side that isn't in its history comes with a commit of no branch, which has this tree.
if ! { git merge-base --is-ancestor "$candidate" "$tool" && git merge-base --is-ancestor "$release" "$tool"; }; then
  tool=$(git commit-tree "$tool^{tree}" -p "$tool" -p "$release" -p "$candidate" -m "proof: ${candidate:0:9} against ${release:0:9}") \
    && git update-ref "refs/proofs/release-diff-${tool:0:9}" "$tool" || exit 2
  fleet_say "both sides are in refs/proofs/release-diff-${tool:0:9}: git update-ref -d it after the job"
fi
IFS=', ' read -ra hosts <<< "${RELEASE_DIFF_HOST:-$(python -I benches/suite/suitekit/hosts.py fleet night 2> /dev/null | tr -d '\r')}"
[ "${#hosts[@]}" -gt 0 ] || { fleet_say "no host: set RELEASE_DIFF_HOST or the overlay's [fleet] night"; exit 2; }
listed=$(for host in "${hosts[@]}"; do q "$host"; echo -n ', '; done)
job=$(mktemp)
trap 'rm -f "$job"' EXIT
cat > "$job" << END
id = "release-diff-${candidate:0:9}-${release:0:9}-$(date +%s)"
group = "suite"
kind = "owlrs.any"
class = "shareable"
purpose = "release"
priority = 650
priority_reason = "what a release candidate answers differently, before it is timed"
est_min = 75
step_deadline_min = 240
notify = false
pin_reason = "the shared Linux hosts these answers may use"
steps = [["bash", "benches/release-diff/job.sh", "$release", "$candidate", $(q "${3:-all}")]]
requires = { os = "linux", hosts = [${listed%, }], cores = 4, ram_gb = 8, disk_gb = 40 }
inputs = [{ name = "checkout", source = { git = $(q "$(fleet_repo)"), rev = "$tool" } }]
END
fleet_submit "$job" || exit 1
echo "$fleet_id"
fleet_say "its report, once it has ended: report.txt in what \`fleet results $fleet_id\` names"
