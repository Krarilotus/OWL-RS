#!/usr/bin/env bash
# Fails if any crate clippy.toml drifts from the root clippy.toml's disallowed-methods prefix.
# Clippy reads only the nearest clippy.toml, so crate-local configs must keep every root entry.
#
#   scripts/check-clippy-toml.sh [--self-test]
set -euo pipefail

entries() {
    local file="$1"
    tr -d '\r' < "$file" | awk '
        BEGIN {
            in_table = 0
            in_array = 0
            seen = 0
            closed = 0
        }
        {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            sub(/[[:space:]]+$/, "", line)
            if (line == "" || line ~ /^#/) next
            if (!in_array) {
                if (line ~ /^\[/) {
                    in_table = 1
                    next
                }
                if (!in_table && line ~ /^disallowed-methods[[:space:]]*=[[:space:]]*\[/) {
                    seen++
                    sub(/^disallowed-methods[[:space:]]*=[[:space:]]*\[/, "", line)
                    sub(/^[[:space:]]+/, "", line)
                    if (line == "" || line ~ /^#/) {
                        in_array = 1
                        next
                    }
                    if (line ~ /^\]/) {
                        closed = 1
                        next
                    }
                    in_array = 1
                } else {
                    next
                }
            }
            if (in_array) {
                if (line ~ /^\]/) {
                    in_array = 0
                    closed = 1
                    next
                }
                if (line ~ /^\{/) {
                    sub(/,[[:space:]]*(#.*)?$/, "", line)
                    print line
                    next
                }
                print "invalid line inside disallowed-methods: " line > "/dev/stderr"
                exit 2
            }
        }
        END {
            if (seen != 1 || in_array != 0 || closed != 1) {
                print "missing or malformed top-level disallowed-methods array" > "/dev/stderr"
                exit 2
            }
        }
    '
}

check_pair() {
    local root_file="$1"
    shift
    local root_out
    if ! root_out=$(entries "$root_file"); then
        echo "$root_file failed disallowed-methods extraction" >&2
        return 1
    fi
    local -a root_entries=()
    local line
    while IFS= read -r line; do
        [ -n "$line" ] && root_entries+=("$line")
    done <<< "$root_out"

    if [ "${#root_entries[@]}" -eq 0 ]; then
        echo "$root_file lists no disallowed-methods entries" >&2
        return 1
    fi

    local failed=0
    local file
    for file in "$@"; do
        [ -f "$file" ] || continue
        local child_out
        if ! child_out=$(entries "$file"); then
            echo "$file failed disallowed-methods extraction" >&2
            failed=1
            continue
        fi
        local -a child_entries=()
        while IFS= read -r line; do
            [ -n "$line" ] && child_entries+=("$line")
        done <<< "$child_out"
        if [ "${#child_entries[@]}" -lt "${#root_entries[@]}" ]; then
            echo "$file has fewer entries (${#child_entries[@]}) than $root_file (${#root_entries[@]})" >&2
            failed=1
            continue
        fi
        local i
        for i in "${!root_entries[@]}"; do
            if [ "${child_entries[$i]}" != "${root_entries[$i]}" ]; then
                echo "$file entry $((i + 1)) differs from $root_file:" >&2
                echo "  root:  ${root_entries[$i]}" >&2
                echo "  crate: ${child_entries[$i]}" >&2
                failed=1
            fi
        done
    done
    if [ "$failed" -ne 0 ]; then
        return 1
    fi
    echo "crate clippy.toml files match root clippy.toml prefix (${#root_entries[@]} entries)"
}

self_test() {
    local tmp
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' RETURN

    cat > "$tmp/root.toml" <<'EOF'
disallowed-methods = [
    { path = "crate::a", reason = "first" },
    { path = "crate::b", reason = "second" },
]
EOF

    cat > "$tmp/good.toml" <<'EOF'
disallowed-methods = [
    { path = "crate::a", reason = "first" },
    { path = "crate::b", reason = "second" },
    { path = "crate::c", reason = "extra" },
]
EOF

    cat > "$tmp/renamed-key.toml" <<'EOF'
disallowed-types = [
    { path = "crate::a", reason = "first" },
    { path = "crate::b", reason = "second" },
]
EOF

    cat > "$tmp/table-nested.toml" <<'EOF'
[other]
disallowed-methods = [
    { path = "crate::a", reason = "first" },
    { path = "crate::b", reason = "second" },
]
EOF

    cat > "$tmp/reordered.toml" <<'EOF'
disallowed-methods = [
    { path = "crate::b", reason = "second" },
    { path = "crate::a", reason = "first" },
]
EOF

    cat > "$tmp/unclosed.toml" <<'EOF'
disallowed-methods = [
    { path = "crate::a", reason = "first" },
    { path = "crate::b", reason = "second" },
EOF

    check_pair "$tmp/root.toml" "$tmp/good.toml" > /dev/null
    if check_pair "$tmp/root.toml" "$tmp/renamed-key.toml" >/dev/null 2>&1; then
        echo "self-test failed: renamed key (disallowed-types) was accepted" >&2
        return 1
    fi
    if check_pair "$tmp/root.toml" "$tmp/table-nested.toml" >/dev/null 2>&1; then
        echo "self-test failed: table-nested disallowed-methods was accepted" >&2
        return 1
    fi
    if check_pair "$tmp/root.toml" "$tmp/reordered.toml" >/dev/null 2>&1; then
        echo "self-test failed: reordered prefix was accepted" >&2
        return 1
    fi
    if check_pair "$tmp/root.toml" "$tmp/unclosed.toml" >/dev/null 2>&1; then
        echo "self-test failed: unclosed array was accepted" >&2
        return 1
    fi
    echo "check-clippy-toml.sh self-test passed (5 cases)"
}

if [ "${1:-}" = "--self-test" ]; then
    self_test
    exit 0
fi

cd "$(dirname "$0")/.."
check_pair clippy.toml crates/*/clippy.toml
