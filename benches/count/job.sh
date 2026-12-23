#!/usr/bin/env bash
# The fleet job of benches/count/count.sh, in a checkout of AFTER: job.sh BEFORE AFTER (full ids).
# Only the fleet starts it. It builds AFTER's runner against each side and counts report.py's plan
# under callgrind. It ends none of its processes itself and starts no container: the fleet stops the
# step and removes its directory.
#
# Results ($FLEET_OUT): pair.txt, host.txt, tools-SIDE.txt, sha256.txt, counts.tsv (side, case, calls,
# run, instructions, exit, answer), refused.txt (why the sides can't be compared), broken.txt (what
# of the runner's own checks failed), logs/, and last of all `complete`. Without it there is no count.
set -euo pipefail
before=$1 after=$2 out=$FLEET_OUT here=$PWD
work=$(mktemp -d "$here/../count.XXXXXX")
work=$(cd "$work" && pwd)
mkdir -p "$out/logs" "$work/bin" "$work/deb" "$work/valgrind"
echo "$before $after" > "$out/pair.txt"
export PATH=$HOME/.cargo/bin:$PATH TMPDIR=$work CARGO_TARGET_DIR=$work/target CARGO_INCREMENTAL=0
# The shipped recipe and nothing of the host's or the job's: no CPU flags, no compiler wrapper.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER

finish() { touch "$out/complete"; exit 0; }
refuse() { echo "$*" >> "$out/refused.txt"; }

# One exact package, unpacked here; no other version stands in for it.
VALGRIND=1:3.22.0-0ubuntu3 VALGRIND_SHA256=744e081e5cf3d5c598b499dbb7d2250ea3f2869dde4a4d7b231fe6114f347d7d
(cd "$work/deb" && timeout -k 10 120 apt-get download "valgrind=$VALGRIND") > "$out/logs/valgrind.log" 2>&1
echo "$VALGRIND_SHA256  $(echo "$work"/deb/*.deb)" | sha256sum -c - >> "$out/logs/valgrind.log"
dpkg -x "$work"/deb/*.deb "$work/valgrind"
{ echo "host ${FLEET_HOST:-$(hostname)}"
  echo "cpu $(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1)"
  echo "libc $(ldd --version | head -1)"
  echo "valgrind $VALGRIND"
  echo "flags none (the architecture's baseline CPU)"; } > "$out/host.txt"

# features PACKAGE: our own crates in its normal build and their features, in $work/features-PACKAGE. By
# files, so that a cargo tree that fails stops the job.
features() {
  cargo tree --locked -e normal,features --prefix none -p "$1" > "$work/tree"
  grep -oE '^nrese-[a-z0-9-]+ (v|feature "[^"]+")' "$work/tree" | sort -u > "$work/features-$1"
}
# The features that only the runner or only the server turns on, of the crates both have.
apart() {
  awk '{ of = FILENAME == ARGV[1] ? "r" : "s"; crate[$1] = crate[$1] of; if ($2 == "feature") on[$0] = on[$0] of }
    END { for (f in on) { split(f, word, " "); if (length(on[f]) == 1 && crate[word[1]] ~ /rs/)
      print (on[f] == "r" ? "runner only: " : "server only: ") f } }' "$work/features-nrese-count" "$work/features-nrese-server"
}
# A lock file without the runner's own entry.
others() { awk -v RS= -v ORS='\n\n' '!/name = "nrese-count"/' "$1"; }

# build SIDE COMMIT: SIDE's source from its own commit, checked against its tree, with AFTER's runner
# as one more member; both sides at one path, each from nothing.
build() {
  local side=$1 commit=$2 src=$work/src git
  git=$(git rev-parse --absolute-git-dir)
  rm -rf -- "${src:?}" "${CARGO_TARGET_DIR:?}" "$work/index"
  mkdir "$src"
  git archive "$commit" | tar -x -C "$src"
  cd "$src"
  GIT_DIR=$git GIT_WORK_TREE=$src GIT_INDEX_FILE=$work/index git add -A -f .
  [ "$(GIT_DIR=$git GIT_INDEX_FILE=$work/index git write-tree)" = "$(git -C "$here" rev-parse "$commit^{tree}")" ]
  cp Cargo.lock "$work/lock"
  rm -rf -- benches/count
  git -C "$here" archive "$after" benches/count | tar -x
  sed -i 's|^members = \[$|&\n    "benches/count",|' Cargo.toml
  [ "$(grep -c '^    "benches/count",$' Cargo.toml)" = 1 ]
  # Resolves the runner's entry; every other line of the lock stays the side's own.
  timeout -k 10 600 cargo metadata --format-version 1 > /dev/null 2> "$out/logs/lock-$side.log"
  [ "$(others Cargo.lock)" = "$(others "$work/lock")" ] || refuse "$side: the runner changes its lock file"
  { rustc -vV; cargo -V; cc --version | head -1; cat .cargo/config.toml
    # The release profile with its overrides, without comments.
    awk '/^\[/ { on = /^\[profile\.release/ } on && !/^(#|$)/' Cargo.toml; } > "$out/tools-$side.txt"
  features nrese-count
  features nrese-server
  apart | sort > "$work/apart"
  [ ! -s "$work/apart" ] || refuse "$side: the runner's features aren't its server's: $(paste -sd ',' "$work/apart")"
  # No gate builds the runner: its tests and lints run here, in a target of their own.
  if [ "$side" = after ]; then
    CARGO_TARGET_DIR=$work/check cargo clippy --locked -p nrese-count --all-targets -- -D warnings \
      > "$out/logs/clippy.log" 2>&1 || echo "the runner's clippy" >> "$out/broken.txt"
    CARGO_TARGET_DIR=$work/check cargo test --locked -p nrese-count > "$out/logs/test.log" 2>&1 \
      || echo "the runner's tests" >> "$out/broken.txt"
    [ ! -s "$out/broken.txt" ] || finish
  fi
  if cargo build --release --locked -p nrese-count > "$out/logs/build-$side.log" 2>&1; then
    cp "$CARGO_TARGET_DIR/release/nrese-count" "$work/bin/$side"
    grep -aoE 'Linker: LLD [0-9.]+' "$work/bin/$side" | head -1 >> "$out/tools-$side.txt" || true
  else
    refuse "$side: the runner doesn't build"
  fi
  cd "$here"
}
build after "$after"
build before "$before"
cmp -s "$out/tools-before.txt" "$out/tools-after.txt" || refuse "the sides' tools or build settings differ"
[ ! -s "$out/refused.txt" ] || finish
(cd "$work/bin" && sha256sum before after) > "$out/sha256.txt"

# count SIDE CASE CALLS RUN: a process of its own, of the binary whose hash is on record.
count() {
  local side=$1 log=$out/logs/$1-$2-$3-$4.log code=0 ir
  (cd "$work/bin" && grep " $side\$" "$out/sha256.txt" | sha256sum -c --quiet) || code=99
  [ "$code" -ne 0 ] || env -i RAYON_NUM_THREADS=1 VALGRIND_LIB="$work/valgrind/usr/libexec/valgrind" \
    timeout -k 10 600 "$work/valgrind/usr/bin/valgrind" --tool=callgrind --callgrind-out-file=/dev/null \
    "$work/bin/$side" "$2" "$3" > "$log" 2>&1 || code=$?
  ir=$(sed -n 's/.*Collected : \([0-9]*\).*/\1/p' "$log" | head -1)
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$side" "$2" "$3" "$4" "${ir:-0}" "$code" \
    "$(sed -n 's/^answer //p' "$log")" >> "$out/counts.tsv"
}
# Four at once, the job's cores: a count doesn't depend on what runs beside it.
python3 benches/count/report.py plan > "$work/plan"
while read -r run case calls; do
  for side in before after; do
    while [ "$(jobs -rp | wc -l)" -ge 4 ]; do wait -n || true; done
    count "$side" "$case" "$calls" "$run" &
  done
done < "$work/plan"
wait
finish
