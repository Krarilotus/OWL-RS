#!/usr/bin/env bash
# Fails if any crate clippy.toml drifts from the root clippy.toml's disallowed-methods prefix.
# Clippy reads only the nearest clippy.toml, so crate-local configs must keep every root entry.
#
#   scripts/check-clippy-toml.sh
set -euo pipefail
cd "$(dirname "$0")/.."

entries() {
    tr -d '\r' < "$1" | awk '
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*\{/ {
            gsub(/^[[:space:]]+|[[:space:]]+$/, "")
            print
        }
    '
}

mapfile -t root_entries < <(entries clippy.toml)
if [ "${#root_entries[@]}" -eq 0 ]; then
    echo "clippy.toml lists no disallowed-methods entries" >&2
    exit 1
fi

failed=0
for file in crates/*/clippy.toml; do
    [ -f "$file" ] || continue
    mapfile -t child_entries < <(entries "$file")
    if [ "${#child_entries[@]}" -lt "${#root_entries[@]}" ]; then
        echo "$file has fewer entries (${#child_entries[@]}) than clippy.toml (${#root_entries[@]})" >&2
        failed=1
        continue
    fi
    for i in "${!root_entries[@]}"; do
        if [ "${child_entries[$i]}" != "${root_entries[$i]}" ]; then
            echo "$file entry $((i + 1)) differs from clippy.toml:" >&2
            echo "  root:  ${root_entries[$i]}" >&2
            echo "  crate: ${child_entries[$i]}" >&2
            failed=1
        fi
    done
done

if [ "$failed" -ne 0 ]; then
    exit 1
fi
echo "crate clippy.toml files match root clippy.toml prefix (${#root_entries[@]} entries)"
