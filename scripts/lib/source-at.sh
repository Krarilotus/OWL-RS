# shellcheck shell=bash
# source_at COMMIT DIR: COMMIT's files in DIR, an empty directory, and nothing else: they are checked against its tree.
# Run in a checkout that has COMMIT. For programs built over another commit than the checkout's (benches/count, benches/kept).
source_at() (
  git=$(git rev-parse --absolute-git-dir) && tree=$(git rev-parse "$1^{tree}") && index=$(mktemp -d) || exit 1
  trap 'rm -rf -- "$index"' EXIT
  git archive "$1" | tar -x -C "$2" && cd "$2" || exit 1
  export GIT_DIR=$git GIT_WORK_TREE=$PWD GIT_INDEX_FILE=$index/index
  git add -A -f . && [ "$(git write-tree)" = "$tree" ] || { echo "$2 isn't the tree of $1" >&2; exit 1; }
)
