#!/usr/bin/env bash
# Fails if a product build has a test-only feature: nrese-engine's `fault-points` (fault points
# for other crates' tests, DUR-4), `witness` (work counters for other crates' tests, REAS-3) and
# nrese-exec's `forced-order` (parallel parts in a test's order) are turned on only by
# dev-dependencies, and the workspace's resolver keeps dev-dependency
# features out of normal builds. This checks it on the
# server's normal dependency graph, for every target, from the lock file alone (no build).
#
#   scripts/check-features.sh
set -euo pipefail

# A native Windows path under Git Bash (`pwd -W`), as scripts/check-locks.sh.
ROOT="$(cd "$(dirname "$0")/.." && { pwd -W 2>/dev/null || pwd; })"
tree=$(cargo tree --locked --manifest-path "$ROOT/Cargo.toml" -p nrese-server -e normal,features \
  --target all --prefix none)
# Through a pipe with its reader, never a here-string: Git Bash never returns from a here-string
# of about 64 KiB (65,536 to 65,600 bytes), and this runs in the commit hook. awk reads all of it and
# answers 0 with or without a match, so under pipefail any failure, either side's, is an error.
found=$(printf '%s\n' "$tree" | awk '/fault-points|witness|forced-order/') ||
  { echo "could not read the server's dependency tree for test-only features" >&2; exit 2; }
if [ -n "$found" ]; then
  echo "the server's normal build has a test-only feature (fault-points, witness, forced-order):" >&2
  printf '%s\n' "$found" | sort -u >&2
  exit 1
fi
echo "no test-only feature in the server's normal build"
