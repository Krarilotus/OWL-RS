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
for lib in suite-python gate-key disk; do
  # shellcheck source=/dev/null
  . "$root/scripts/lib/$lib.sh"
done
fail() { echo "kept: $*" >&2; exit 1; }
[ $# -eq 2 ] || [ $# -eq 3 ] || { sed -n '4,9p' "$0" >&2; exit 2; }
version=$1 program=$2 profile=${3:-release} folder=
[ "$program" != ask ] || program=$root/benches/ask
if [ -f "$program/Cargo.toml" ]; then
  folder=$(cd "$program" && pwd) || exit 1
  [ -z "$(find "$folder" -type l -print -quit)" ] || fail "$program holds a symbolic link: what it names isn't in the key"
  program=${folder##*/}
fi
[[ $program =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]*$ && $profile =~ ^[a-z0-9_-]+$ ]] || fail "not a program's or a profile's name: '$program', '$profile'"
cd "$root" || exit 1
export NRESE_PYTHON=${NRESE_PYTHON:-python3} NRESE_TARGET_CPU=portable

read -r name commit tree < <("$NRESE_PYTHON" benches/count/night.py released "$version" | tr -d '\r')
[ -n "${tree:-}" ] || fail "$version is no release that benches/count/night.toml names: only what never changes is kept"
[ "$(git rev-parse -q --verify "$commit^{tree}")" = "$tree" ] || fail "$name's commit $commit isn't in this checkout with its tree"

# The release's own toolchain, whatever the job has set, for the key as for the build.
RUSTUP_TOOLCHAIN=$(git show "$commit:rust-toolchain.toml" | tr -d '\r' | sed -n 's/^channel *= *"\(.*\)"/\1/p')
export RUSTUP_TOOLCHAIN
if ! identity=$(gate_identity "$commit"); then
  suite_python_quiet rustup toolchain install "$RUSTUP_TOOLCHAIN" --no-self-update --profile minimal \
    && identity=$(gate_identity "$commit") || fail "no toolchain $RUSTUP_TOOLCHAIN"
fi
source=$program
[ -z "$folder" ] || source=$(cd "$folder" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum | cut -c1-64)
# What the program is made of. Another way to build it below is another number here.
key="kept 2
version $name $tree
program $source
profile $profile
$identity
cargo $(cat "$HOME"/.cargo/config{.toml,} "${CARGO_HOME:-$HOME/.cargo}"/config{.toml,} 2> /dev/null | sha256sum | cut -c1-64)
cpu $(gate_cpu)
cc $(cc --version | head -1)"

# ENTRY PROGRAM: the path of ENTRY's program, if it is the one that was built.
kept_has() {
  [ -f "$1/SHA256SUMS" ] || return 1
  (cd "$1" && sha256sum --quiet --strict -c SHA256SUMS) >&2 \
    || { echo "kept: $1 isn't what was kept" >&2; return 1; }
  echo "$1/$2"
}

# PART PROGRAM COMMIT PROFILE FOLDER KEY, in the checkout: the program, built at PART.
kept_make() {
  local build=${1%/*}/build began=$EPOCHSECONDS
  (require_free_gb "${NRESE_KEPT_FREE_GB:-20}" "a build of $2" "${1%/*}") || return 1
  # One path for every build, as it gets into the program; it is this lock's. What a killed one left goes.
  rm -rf -- "${build:?}" && mkdir -p "$build/src" "$build/tmp" || return 1
  # Nothing of the job's gets in but what the key holds: how many compilers run is no part of the program. RUSTFLAGS is set
  # even where it is empty: cargo would take the host's own.
  if ! env -i HOME="$HOME" PATH="$PATH" ${CARGO_HOME:+CARGO_HOME="$CARGO_HOME"} ${RUSTUP_HOME:+RUSTUP_HOME="$RUSTUP_HOME"} \
      ${CARGO_BUILD_JOBS:+CARGO_BUILD_JOBS="$CARGO_BUILD_JOBS"} NRESE_PYTHON="$NRESE_PYTHON" RUSTUP_TOOLCHAIN="$RUSTUP_TOOLCHAIN" \
      RUSTFLAGS="${RUSTFLAGS:-}" CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$build/target" TMPDIR="$build/tmp" \
      bash benches/kept/build.sh "$build" "${@:1:5}" > "$build/log" 2>&1; then
    { grep -A12 '^error\|panicked at' "$build/log" || tail -40 "$build/log"; } | head -80 >&2
    return 1
  fi
  printf '%s\n' "$6" > "$1/KEY" && (cd "$1" && sha256sum -- "$2" KEY > SHA256SUMS) || return 1
  echo "kept: built $2 in $((EPOCHSECONDS - began)) s$(sed -n 's/^test result: \(ok\. [0-9]* passed\).*/, its tests \1/p' "$build/log")" >&2
  rm -rf -- "${build:?}"
}

entry=${NRESE_GATE_CACHE:-$HOME/fleet/cache/owlrs-gate}/kept/$name-$program/$profile-$(printf '%s' "$key" | sha256sum | cut -c1-12)
suite_python_entry "$entry" kept_has kept_make "$program" "$commit" "$profile" "$folder" "$key"
