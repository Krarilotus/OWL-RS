#!/usr/bin/env bash
# kept.sh's build, which starts it in an environment of its own, in the checkout:
#
#   build.sh BUILD PART PROGRAM COMMIT PROFILE FOLDER     PROGRAM over COMMIT, built in BUILD, tested and laid in PART
set -uo pipefail
root=$PWD build=$1 part=$2 program=$3 commit=$4 profile=$5 folder=$6 says=$PWD/benches/kept/cargo_says.py
# shellcheck source=../../scripts/lib/source-at.sh
. scripts/lib/source-at.sh
source_at "$commit" "$build/src" && cd "$build/src" || exit 1
if [ -n "$folder" ]; then
  [ ! -e "$program" ] || { echo "error: the version has a $program of its own" >&2; exit 1; }
  cp -r -- "$folder" "$program" || exit 1
  # A workspace of its own, not a member of the version's.
  grep -q '^\[workspace\]' "$program/Cargo.toml" || printf '\n[workspace]\n' >> "$program/Cargo.toml"
  [ ! -f "$program/prepare.sh" ] || bash -e "$program/prepare.sh" || exit 1
  cd "$program" || exit 1
  if [ ! -f Cargo.lock ]; then
    cp ../Cargo.lock . && timeout -k 10 600 cargo metadata --format-version 1 > /dev/null \
      && "$NRESE_PYTHON" "$says" pinned ../Cargo.lock Cargo.lock || exit 1
  fi
  set --
else
  set -- "$program"
fi
target=$(cargo metadata --no-deps --format-version 1 | "$NRESE_PYTHON" "$says" target "$@" | tr -d '\r') || exit 1
read -r package kind name <<< "$target"
cargo build --locked --profile "$profile" -p "$package" "--$kind" "$name" --message-format json-render-diagnostics > "$build/messages" || exit 1
built=$("$NRESE_PYTHON" "$says" built < "$build/messages" | tr -d '\r') && cp -- "$built" "$part/$program" || exit 1
# A folder's own tests, over this very program.
if [ -n "$folder" ] && [ -d tests ]; then
  timeout -k 10 1800 bash "$root"/scripts/tests-ran.sh cargo test --locked --profile "$profile" -p "$package" --test '*' \
    && cmp -- "$built" "$part/$program" || exit 1
fi
