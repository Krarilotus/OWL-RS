#!/usr/bin/env bash
# G-CARE's own estimators on its data and queries, by the paper's accuracy procedure
# (scripts/run-build.sh and run-accuracy-exps.sh at d603d2b): p = 0.03, seed 0; 30 trials for
# the sampling estimators (wj, cs, jsub, impr), one for the deterministic ones (cset, sumrdf,
# bsk with budget 4096, sumrdf with threshold 0.15). Runs the image of benches/sparql/images.sh
# gcare in a capped container (4 CPUs, 16 GB). Its estimation times are timings: run it inside
# scripts/quiet-slot.sh.
#
#   benches/sparql/gcare/run-gcare.sh OUT-DIR [DATASET...] [-- METHOD...]
#
# DATASET: aids human lubm80 yago (default all); METHOD default all seven. Reads the published
# archives unpacked under SPARQL_DATA/src/gcare (prepare.sh gcare); writes
# OUT-DIR/DATASET_METHOD_query_result.txt (per query: the mean estimate, time and variance, then
# every trial's estimate), beside it an .err file with the queries that got none (a time-out, a
# crash, the memory limit: G-CARE goes on, and their number is printed), and the build results.
# summarise.py turns them and NRESE's estimates.py output into q-error percentiles.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
. "$ROOT/scripts/lib/ns.sh"
OUTDIR=$(realpath -m "${1:?usage: run-gcare.sh OUT-DIR [DATASET...] [-- METHOD...]}"); shift
datasets=() methods=()
while [ $# -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; methods=("$@"); break; fi
  datasets+=("$1"); shift
done
[ ${#datasets[@]} -gt 0 ] || datasets=(aids human lubm80 yago)
[ ${#methods[@]} -gt 0 ] || methods=(wj cset cs jsub impr bsk sumrdf)
DATA=${SPARQL_DATA:-$HOME/owlrs/sparql-data}/src/gcare
mkdir -p "$OUTDIR"
# Its labels; in a fleet job that declares its container, the job's limits.
ns_maker_args "$(ns_name gcare "$ROOT")" "$ROOT" sparql --cpus 4 --memory 16g --memory-swap 16g
ns_docker run --rm "${NS_ARGS[@]}" --cpu-shares 2 -u "$(id -u):$(id -g)" -v "$DATA:/published:ro" -v "$OUTDIR:/out" \
  -e DATASETS="${datasets[*]}" -e METHODS="${methods[*]}" nrese-bench/gcare:d603d2b sh -c '
  set -e
  export GCARE_BSK_BUDGET=4096 GCARE_SUMRDF_THRESHOLD=0.15
  for d in $DATASETS; do
    mkdir -p /tmp/$d && cp /published/dataset/$d/$d.txt /tmp/$d/
    for m in $METHODS; do
      bin=gcare_graph; case $m in cs|bsk) bin=gcare_relation ;; esac
      repeat=30; case $m in cset|bsk|sumrdf) repeat=1 ;; esac
      echo "== $d $m (build, then $repeat trials per query)"
      $bin -b -m $m -i /tmp/$d/$d.txt -d /tmp/$d/$d -p 0.03 -s 0 -o /out/${d}_${m}_build_result.txt
      $bin -q -m $m -i /published/queryset/$d/ -d /tmp/$d/$d -p 0.03 -n $repeat -s 0 -o /out/${d}_${m}_query_result.txt
      echo "   $(cat /out/${d}_${m}_query_result.txt.err 2>/dev/null | wc -l) queries without an estimate"
    done
  done'
