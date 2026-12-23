#!/usr/bin/env bash
# tests-ran.sh CMD...: runs CMD, a run of Rust tests, passes its output on (both streams as one) and says how
# many tests ran, by libtest's and cargo-nextest's own result lines: `TESTS RUN: n (m left out)`. Its exit is
# CMD's; where that is 0 and no test ran, or no count could be read, 4. scripts/cargo-guarded.sh runs tests
# through it; a job that runs cargo or a built test program itself puts it in front. Zero passes only by
# nextest's --no-tests=pass, or, with NRESE_NO_TESTS=none-there in front of the one call, where nothing was
# left out either: there are no tests, not a selection that missed them.
set -u
allow=${NRESE_NO_TESTS:-}
unset NRESE_NO_TESTS
exec 3>&1
# sed passes each line on as it comes, its colours too; the counts alone (ran, failed, ignored, filtered out) go into `counts`.
# It ends with its input: a stop signal is CMD's to answer, and CMD's last words still arrive.
counts=$("$@" 2>&1 3>&- | (trap '' HUP INT TERM; LC_ALL=C exec stdbuf -oL sed -nE -e p -e 's/\x1b\[[0-9;]*m//g' \
  -e 's/^test result: [A-Za-z]+\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored; [0-9]+ measured; ([0-9]+) filtered out(; finished in [0-9.]+s)?\r?$/\1 \2 \3 \4/w /dev/stderr' \
  -e 's/^ +Summary \[ *[0-9.]+s\] ([0-9]+)(\/[0-9]+)? tests? run: .*, ([0-9]+) skipped\r?$/\1 0 0 \3/w /dev/stderr' 2>&1 >&3 3>&-)
  exit "${PIPESTATUS[0]}")
code=$? ran=0 left=0 bad=0
while read -r a b c d; do ran=$((ran + a + b)) left=$((left + c + d)); done <<< "$counts"
said="$ran ($left left out)"
if ! [[ $counts =~ ^[0-9][0-9\ $'\n']*$ ]]; then
  said="no count could be read, so this run fails" bad=4
elif [ $ran -eq 0 ]; then
  case "$allow:$left: $* " in
    none-there:0:* | :*" --no-tests=pass "*) said+=", as its caller allows" ;;
    *) said+=": none ran, so this run fails" bad=4 ;;
  esac
fi
echo "TESTS RUN: $said"
exit $((code ? code : bad))
