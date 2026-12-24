#!/usr/bin/env bash
# tests-ran.sh CMD...: runs CMD (cargo, or a built test program), passes its output on (both streams as one) and says
# how many Rust tests ran, by libtest's and cargo-nextest's own result lines: `TESTS RUN: n (m left out)`. Its exit is
# CMD's; where that is 0 and no test ran, or no count could be read, 4. Zero passes only by nextest's --no-tests=pass,
# or, with NRESE_NO_TESTS=none-there in front of the one call, where nothing was left out: there are no tests.
set -u
[[ $(sed --version 2> /dev/null) == *"(GNU sed)"* && ${BASH_VERSINFO[0]} -ge 5 ]] \
  || { echo "tests-ran.sh: it needs GNU sed (as \`sed\`) and bash 5 to count the tests; not run: $*" >&2; exit 4; }
allow=${NRESE_NO_TESTS:-}
unset NRESE_NO_TESTS
exec 3>&1
# sed writes the log to its error output, which it doesn't hold back, and the counts into `counts`. It ends at the mark
# behind CMD's last words, not at the pipe's end, which a process left behind may hold off. A stop is CMD's to answer.
mark="tests-ran.sh $$: CMD has ended"
counts=$({ trap : HUP INT TERM; "$@" 2>&1 3>&-; code=$?; trap '' PIPE; echo "$mark" 2> /dev/null; exit $code; } \
  | (trap '' HUP INT TERM; LC_ALL=C exec sed -nE -e "/$mark\$/{s///;x;s/^/end/;x;/^\$/q}" -e 'w /dev/stderr' -e 's/\x1b\[[0-9;]*m//g' \
    -e 's/^test result: [A-Za-z]+\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored; [0-9]+ measured; ([0-9]+) filtered out(; finished in [0-9.]+s)?\r?$/\1 \2 \3 \4/p' \
    -e 's/^ +Summary \[ *[0-9.]+s\] ([0-9]+)(\/[0-9]+)? tests? run: .*, ([0-9]+) skipped\r?$/\1 0 0 \3/p' \
    -e 'x;/end/q;x' 2>&3 3>&-)
  exit "${PIPESTATUS[0]}")
code=$? ran="" left=0 bad=4 said="no count could be read${counts:+ from $counts}"
if [[ $counts =~ ^[0-9][0-9\ $'\n']*$ ]]; then
  while read -r a b c d; do ran=$((ran + a + b)) left=$((left + c + d)); done <<< "$counts"
  said="$ran ($left left out)"
fi
case "$ran:$allow:$left: $* " in
  [1-9]*) bad=0 ;;
  0:none-there:0:* | 0::*" --no-tests=pass "*) said+=", as its caller allows" bad=0 ;;
  0:*) said+=": none ran, so this run fails" ;;
  *) said+=", so this run fails" ;;
esac
trap '' PIPE  # a reader that has gone, here as at the mark, takes nothing from the exit
echo "TESTS RUN: $said" 2> /dev/null
exit $((code ? code : bad))
