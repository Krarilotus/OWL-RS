#!/usr/bin/env bash
# A finished program over a released version, built once on this host and kept (README.md).
#
#   kept.sh VERSION PROGRAM [PROFILE]     prints the program's path; what it did goes to stderr
#
# VERSION: a release that benches/count/night.toml names, by its name or by a commit with its tree.
# PROGRAM: `ask` (benches/ask), one of the version's own programs or examples, by its name, or a folder with a
# Cargo.toml, laid beside the version's crates. PROFILE: `release`, or another profile of the version's, or of the folder's, Cargo.toml.
# In a fleet job, from its checkout. Never for a timed job.
set -uo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd) || exit 1
for lib in suite-python gate-key source-at disk; do
  # shellcheck source=/dev/null
  . "$root/scripts/lib/$lib.sh"
done
fail() { echo "kept: $*" >&2; exit 1; }
[ $# -eq 2 ] || [ $# -eq 3 ] || { sed -n '4,9p' "$0" >&2; exit 2; }
version=$1 program=$2 profile=${3:-release} folder=
[ "$program" != ask ] || program=$root/benches/ask
if [ -f "$program/Cargo.toml" ]; then
  folder=$(cd "$program" && pwd) || exit 1
  program=${folder##*/}
fi
[[ $program =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]*$ && $profile =~ ^[a-z0-9_-]+$ ]] || fail "not a program's or a profile's name: '$program', '$profile'"
cd "$root" || exit 1
export NRESE_PYTHON=${NRESE_PYTHON:-python3}

# Nothing of the job's gets into a program but RUSTFLAGS, which is in its key.
unset CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_BUILD_TARGET RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER "${!CARGO_PROFILE_@}"
export NRESE_TARGET_CPU=portable CARGO_INCREMENTAL=0

read -r name commit tree < <("$NRESE_PYTHON" benches/count/night.py released "$version" | tr -d '\r')
[ -n "${tree:-}" ] || fail "$version is no release that benches/count/night.toml names: only what never changes is kept"
[ "$(git rev-parse -q --verify "$commit^{tree}")" = "$tree" ] || fail "$name's commit $commit isn't in this checkout with its tree"

if ! identity=$(gate_identity "$commit"); then
  channel=$(git show "$commit:rust-toolchain.toml" | sed -n 's/^channel *= *"\(.*\)"/\1/p')
  suite_python_quiet rustup toolchain install "$channel" --no-self-update --profile minimal \
    && identity=$(gate_identity "$commit") || fail "no toolchain $channel"
fi
source=$program
[ -z "$folder" ] || source=$(cd "$folder" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -c1-64)
# What the program is made of. Another way to build it below is another number here.
key="kept 1
version $name $tree
program $source
profile $profile
$identity
cpu $(gate_cpu)
cc $(cc --version | head -1)"

# ENTRY PROGRAM: the path of ENTRY's program, if it is the one that was built.
kept_has() {
  [ -f "$1/SHA256SUMS" ] || return 1
  (cd "$1" && sha256sum --quiet --strict -c SHA256SUMS) >&2 && [ -x "$1/$2" ] \
    || { echo "kept: $1 isn't the program that was built" >&2; return 1; }
  echo "$1/$2"
}

# PART PROGRAM COMMIT PROFILE FOLDER KEY ROOT, in the checkout ROOT: the program, built at PART.
kept_make() {
  local build=${1%/*}/build began=$EPOCHSECONDS
  (require_free_gb "${NRESE_KEPT_FREE_GB:-20}" "a build of $2" "${1%/*}") || return 1
  # One path for every build, as it gets into the program; it is this lock's. What a killed one left goes.
  rm -rf -- "${build:?}" && mkdir -p "$build/src" || return 1
  if ! kept_build "$build" "$@" > "$build/log" 2>&1; then
    { grep -A12 '^error' "$build/log" || tail -40 "$build/log"; } | head -80 >&2
    return 1
  fi
  printf '%s\n' "$6" > "$1/KEY" && (cd "$1" && sha256sum -- "$2" KEY > SHA256SUMS) || return 1
  rm -rf -- "${build:?}"
  echo "kept: built $2 in $((EPOCHSECONDS - began)) s" >&2
}

# BUILD and kept_make's. Its own pipefail: where the lock is Python's, this runs in a shell of its own.
kept_build() (
  set -o pipefail
  build=$1 part=$2 program=$3 commit=$4 profile=$5 folder=$6 says=$8/benches/kept/cargo_says.py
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
  CARGO_TARGET_DIR=$build/target cargo build --locked --profile "$profile" -p "$package" "--$kind" "$name" \
    --message-format json-render-diagnostics > "$build/messages" || exit 1
  built=$("$NRESE_PYTHON" "$says" built < "$build/messages" | tr -d '\r') && cp -- "$built" "$part/$program"
)

entry=${NRESE_GATE_CACHE:-$HOME/fleet/cache/owlrs-gate}/kept/$name-$program/$profile-$(printf '%s' "$key" | sha256sum | cut -c1-12)
suite_python_entry "$entry" kept_has kept_make "$program" "$commit" "$profile" "$folder" "$key" "$root"
