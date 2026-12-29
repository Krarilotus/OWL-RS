#!/usr/bin/env bash
# The fleet job of benches/release-diff/run.sh: job.sh RELEASE CANDIDATE INPUTS (full ids; INPUTS or `all`), in a
# checkout of the tool's own commit, which has both in its history and makes the cases. Only the fleet starts it.
# Results ($FLEET_OUT): report.txt, differences.tsv, answers.jsonl.gz, cases.jsonl.gz, asked.json, builds.txt, logs/.
set -uo pipefail
release=$1 candidate=$2 inputs=$3 out=$FLEET_OUT here=$PWD
work=$(mktemp -d "$here/../release-diff.XXXXXX") && work=$(cd "$work" && pwd) && mkdir -p "$out/logs" "$work/bin" || exit 75
trap 'rm -rf -- "${work:?}"' EXIT
no_verdict() { echo "NO VERDICT: $*" | tee -a "$out/report.txt"; exit 75; }
export PATH=$HOME/.cargo/bin:$PATH CARGO_TARGET_DIR=$work/target CARGO_BUILD_JOBS=4 PYTHONDONTWRITEBYTECODE=1 LC_ALL=C.UTF-8
# Empty and not unset, as the keeper has it: unset, cargo would take the host's own flags.
export RUSTFLAGS=
unset CARGO_ENCODED_RUSTFLAGS NRESE_FUZZ_SEED NRESE_FUZZ_CASES

# SIDE COMMIT [WORD]: what bin/SIDE is, for the record.
built() { echo "$1 $2 tree $(git rev-parse "$2^{tree}") sha256 $(sha256sum < "$work/bin/$1" | cut -c1-16)${3:-}" >> "$out/builds.txt"; }

# From an empty target folder: `git archive` dates files by their commit, older than the other side's build, so cargo could
# keep that side's crates for this one.
build() { # SIDE COMMIT: that commit's release build, as bin/SIDE
  rm -rf -- "${CARGO_TARGET_DIR:?}" && mkdir "$work/$1" && git archive "$2" | tar -x -C "$work/$1" || no_verdict "$1: no source of $2"
  (cd "$work/$1" && timeout -k 15 2700 cargo build --release --locked -p nrese-server) > "$out/logs/build-$1.log" 2>&1 \
    && mv "$CARGO_TARGET_DIR/release/nrese-server" "$work/bin/$1" || no_verdict "$1 doesn't build"
  built "$1" "$2"
}
# The release's program: the one this host keeps where night.toml names the release (benches/kept), any other is built here.
last() {
  local kept
  [ -n "$named" ] || { build last "$release"; return; }
  kept=$(timeout -k 15 2700 bash benches/kept/kept.sh "$release" nrese-server 2> "$out/logs/build-last.log") && cp "$kept" "$work/bin/last" \
    || no_verdict "no kept program of $release (logs/build-last.log)"
  built last "$release" " kept"
}
# The release's name in night.toml, empty for any other commit; an error is no answer.
named=$(python3 benches/count/night.py released "$release" 2> "$out/logs/released.log" | cut -d' ' -f1)
[ ! -s "$out/logs/released.log" ] || no_verdict "night.py can't say which release $release is (logs/released.log)"
last && build candidate "$candidate"

tests=native_differential_tests all=$work/all.rdf drawn='dump|service|replayed|shipped'
asked() { [ "$inputs" = all ] || [[ $inputs =~ /($1) ]]; } # SOURCE|SOURCE...: only what is asked is written
cp benches/release-diff/ontologies.rs crates/nrese-owl/examples/release_diff.rs
! asked random || timeout -k 15 1200 cargo run --locked -p nrese-owl --example release_diff > "$work/ontologies" 2> "$out/logs/ontologies.log" \
  || no_verdict "the random ontologies weren't written"
! asked "$drawn" || NRESE_ORACLE_DUMP=$work/dump timeout -k 15 2700 bash scripts/tests-ran.sh cargo test --locked -p nrese-sparql --test it -- --exact \
  $tests::seeded_native_results_equal_the_reference_on_random_queries $tests::seeded_pushed_filters_equal_the_reference \
  $tests::seeded_computed_values_equal_the_reference > "$out/logs/dump.log" 2>&1 || no_verdict "the random queries weren't written"
# Each test writes a folder of its own. tests-ran.sh passes where one was renamed and another ran.
! asked "$drawn" || [ "$(ls "$work/dump" | wc -l)" = 3 ] || no_verdict "random queries of three tests expected, written: $(ls "$work/dump" | tr '\n' ' ')"
! asked w3c || { curl -sSfL --max-time 300 -o "$all" https://www.w3.org/2009/11/owl-test/all.rdf \
  && echo "$(sed -n 's/^OWL_TESTS_SHA256=//p' scripts/fetch-w3c-tests.sh)  $all" | sha256sum -c --quiet -; } \
  || no_verdict "the W3C OWL 2 test cases don't match their pin"

python3 benches/release-diff/cases.py "$work/dump" "$all" "$work/ontologies" "$work" "$inputs" "$named" 2>&1 || no_verdict "no cases"
cp "$work/asked.json" "$out/" && gzip -c "$work/cases.jsonl" > "$out/cases.jsonl.gz"
timeout -k 60 7200 python3 benches/release-diff/ask.py "$work/cases.jsonl" "$work/bin/last" "$work/bin/candidate" "$work/run" \
  "$out/answers.jsonl.gz" 2>&1 | tee "$out/logs/ask.log"
end=${PIPESTATUS[0]}
for log in "$work"/run/*/*.log; do # SETTINGS/ARM.log
  arm=${log#"$work/run/"} arm=${arm//[\/ ]/-} && tail -n 200 "$log" > "$out/logs/server-$arm"
done
[ "$end" = 0 ] || no_verdict "a server or the driver failed (logs/ask.log)"
awk '{ printf "peak %d MiB\n", $1 / 1048576 }' "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.peak" >> "$out/builds.txt"
{ grep '^left out, ' "$out/logs/ask.log"; python3 benches/release-diff/verdict.py "$out/answers.jsonl.gz" "$out/asked.json" "$release" "$candidate"; } > "$out/report.txt" 2> "$out/logs/verdict.log"
end=$?
[ -s "$out/logs/verdict.log" ] && no_verdict "the comparison failed: $(tail -1 "$out/logs/verdict.log")"
case $end in 0 | 1 | 75) ;; *) no_verdict "the comparison ended with $end" ;; esac
head -c 20000 "$out/report.txt"
exit $end
