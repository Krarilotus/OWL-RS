#!/usr/bin/env bash
# The fleet job of benches/count/count.sh, in a checkout of AFTER: job.sh BEFORE AFTER (full ids).
# Only the fleet starts it. It builds AFTER's runner against each side and counts report.py's plan
# under callgrind; how it builds stands in job-parts.sh. It ends none of its processes itself and
# starts no container: the fleet stops the step and removes its directory.
#
# Results ($FLEET_OUT): pair.txt, host.txt, tools-SIDE.txt, sha256.txt, counts.tsv (side, case, calls,
# run, instructions, exit, answer), refused.txt (why the sides can't be compared), broken.txt (what
# of the runner's own checks failed), logs/, and last of all `complete`. Without it there is no count.
set -euo pipefail
before=$1 after=$2 out=$FLEET_OUT here=$PWD
# A landing lays nothing over its sides: each is counted as its commit has it.
overlay() { :; }
# shellcheck source=job-parts.sh
. benches/count/job-parts.sh
echo "$before $after" > "$out/pair.txt"
build after "$after"
build before "$before"
cmp -s "$out/tools-before.txt" "$out/tools-after.txt" || refuse "the sides' tools or build settings differ"
[ ! -s "$out/refused.txt" ] || finish
(cd "$work/bin" && sha256sum before after) > "$out/sha256.txt"

# count SIDE CASE CALLS RUN: a process of its own, of the binary whose hash is on record.
count() {
  local side=$1 log=$out/logs/$1-$2-$3-$4.log code=0 ir
  (cd "$work/bin" && grep " $side\$" "$out/sha256.txt" | sha256sum -c --quiet) || code=99
  [ "$code" -ne 0 ] || env -i RAYON_NUM_THREADS=1 GLIBC_TUNABLES="$copies" VALGRIND_LIB="$work/valgrind/usr/libexec/valgrind" \
    timeout -k 10 600 "$work/valgrind/usr/bin/valgrind" --tool=callgrind --callgrind-out-file=/dev/null \
    "$work/bin/$side" "$2" "$3" > "$log" 2>&1 || code=$?
  ir=$(sed -n 's/.*Collected : \([0-9]*\).*/\1/p' "$log" | head -1)
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$side" "$2" "$3" "$4" "${ir:-0}" "$code" \
    "$(sed -n 's/^answer //p' "$log")" >> "$out/counts.tsv"
}
# Four at once, the job's cores: a count doesn't depend on what runs beside it.
python3 benches/count/report.py plan > "$work/plan"
copies=$(python3 benches/count/report.py copies)
while read -r run case calls; do
  for side in before after; do
    while [ "$(jobs -rp | wc -l)" -ge 4 ]; do wait -n || true; done
    count "$side" "$case" "$calls" "$run" &
  done
done < "$work/plan"
wait
finish
