#!/usr/bin/env bash
# The answers to a questions file with the instructions of the questions that want a `count` (README.md):
#
#   count.sh ASK QUESTIONS.jsonl > ANSWERS.jsonl     ASK: the program, from benches/kept/kept.sh or built over a head
#
# In a fleet job, on Linux. One process and one thread: split a long file.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=../../scripts/lib/valgrind.sh
. "$root/scripts/lib/valgrind.sh"
[ $# -eq 2 ] || { sed -n '4p' "$0" >&2; exit 2; }
work=$(mktemp -d)
trap 'rm -rf -- "${work:?}"' EXIT
valgrind_at "$work/valgrind" > "$work/log" 2>&1 || { cat "$work/log" >&2; exit 1; }
# Large copies by vectors, as benches/count has them.
GLIBC_TUNABLES=$(python3 "$root/benches/count/report.py" copies) VALGRIND_LIB=$work/valgrind/usr/libexec/valgrind \
  "$work/valgrind/usr/bin/valgrind" --tool=callgrind --instr-atstart=no --compress-strings=no --compress-pos=no \
  --toggle-collect='*measured*' --callgrind-out-file="$work/counted" "$1" "$2" --counts "$work/counted"
