#!/usr/bin/env bash
# Does a head lose anything against the last release: rows, completeness, an answer at all, or work (README.md)?
#
#   run.sh [HEAD [RELEASE [INPUT,INPUT...]]]     sends the answers job and the count job as one set; prints its name
#   run.sh report SET [LINE...] [--cut]          one page, once both have ended; LINE: the line's newest results, an answers
#                                                job's differences.tsv and a count's JSON (night.sh report JOB --json)
#
# By default this checkout's HEAD and the release night.toml names. The answers are asked whole, or by the inputs named; counted
# are the rows of the crates that HEAD changes on the line, or all where it is on it. FLEET_OWNER is your own thread. A
# lead's exit code follows what is new with the head; --cut, for a release, takes what the line has lost already too.
set -uo pipefail
from=$PWD
cd "$(dirname "$0")/../.." || exit 2
root=$PWD fleet_label=release-diff
# shellcheck source=../../scripts/lib/fleet-job.sh
. scripts/lib/fleet-job.sh
fleet_ready || exit 2
tmp=$(mktemp -d)
trap 'rm -rf -- "${tmp:?}"' EXIT
if [ "${1:-}" = report ] && [ $# -ge 2 ]; then
  set=${2#set:}; shift 2
  for file; do [ "$file" = --cut ] || (cd "$from" && [ -f "$file" ]) || { fleet_say "no such file: $file"; exit 2; }; done
  state=$(fleet_job_now "$set-answers")
  case $state in done | failed | never | lost | cancelled) ;; *) fleet_say "$set-answers hasn't ended: it is ${state:-not known}"; exit 3 ;; esac
  answers=$(timeout --kill-after=10 300 "$fleet_bin" results "$set-answers" --json 2> /dev/null | fleet_field path)
  cd "$from" || exit 2
  bash "$root/benches/count/night.sh" report "$set-count" --json > "$tmp/count.json" || exit
  python "$root/benches/release-diff/verdict.py" page "${answers:-$tmp}/report.txt" "$tmp/count.json" "$@"
  exit
fi
read -r release _ < <(python benches/count/night.py release)
head=$(git rev-parse -q --verify "${1:-HEAD}^{commit}") && release=$(git rev-parse -q --verify "${2:-$release}^{commit}") \
  && line=$(git merge-base "$head" refs/remotes/origin/refactor/engine-v2) || { fleet_say "no such commit, or no line to compare with"; exit 2; }
for input in ${3:+${3//,/ }}; do
  [ "$input" = all ] || grep -q "^\"$input\" = " benches/release-diff/known.toml || { fleet_say "no such input: $input (known.toml has them)"; exit 2; }
done
made() { { git show "$1:rust-toolchain.toml"; git show "$1:Cargo.toml" | awk '/^\[/ { on = /^\[profile\.release/ } on && !/^(#|$)/'; } 2> /dev/null; }
[ "$(made "$release")" = "$(made "$head")" ] || fleet_say "another compiler or release profile than the release's: the count refuses such a pair, so there will be no verdict on it"
crates=all
if [ "$line" != "$head" ]; then
  crates=$(git diff --name-only "$line" "$head" -- crates | sed -nE 's#^crates/(rdf/)?(nrese-[^/]+)/(src/|Cargo).*#\2#p' | sort -u | paste -sd,)
  # A dependency, a build setting or another compiler can change every row.
  git diff --quiet "$line" "$head" -- Cargo.toml Cargo.lock .cargo rust-toolchain.toml || crates=all
  [ -n "$crates" ] || { fleet_say "${head:0:9} changes nothing on the line that the product is built from: nothing was compared"; exit 0; }
fi
[ -z "$(git status --porcelain -- benches/release-diff benches/count)" ] || fleet_say "changes here that aren't committed don't run"
tool=$(fleet_holding "$release" "$head") || exit 2
set=held-${head:0:9}-${release:0:9}-$(date +%s)
{ printf '[set]\nid = "%s"\n\n[[job]]\n' "$set"
  fleet_comparison "$set-answers" builder "what a head answers less than the last release" 75 9 "$tool" bash benches/release-diff/job.sh "$release" "$head" "${3:-all}"
  printf '\n[[job]]\n'
  fleet_comparison "$set-count" builder "what a head does more work for than the last release" 90 7 "$tool" bash benches/count/night-job.sh "$release" "$head" "$crates"
} > "$tmp/set.toml"
fleet_submit "$tmp/set.toml" || exit 1
echo "$set"
fleet_say "its page, once both have ended: bash benches/release-diff/run.sh report $set"
