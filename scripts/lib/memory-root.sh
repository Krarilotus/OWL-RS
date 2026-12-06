# shellcheck shell=bash
# The tests' memory root, for scripts/lib/gate-job.sh:
#
#   memory_root_enter
#       makes a directory of this run's own under /dev/shm (nrese-gate-XXXXXX), exports it as
#       NRESE_TEST_MEMORY_ROOT, where the tests that keep their stores in memory make them
#       (crates/nrese-server/tests/it/support, store_dir), and removes it when the script ends:
#       on its exit, and on INT or TERM, which end it. A test killed before its drop leaves its
#       store there, and the run's end takes it with the rest. Where /dev/shm is missing or not
#       writable, or the directory can't be made, it exports nothing (and unsets a root the
#       script was given), and the tests use what they use without a root.
#
# It sets the script's EXIT, INT and TERM traps, first, before anything is made: a signal at any
# point finds either nothing of this run's or the run's own directory to remove. The name is
# chosen without making anything (mktemp -u) and recorded before mkdir makes it. Only that
# record is removed (memory_root_leave), never a root the script was given. A script that sets
# its own traps calls memory_root_leave in them.

memory_root_made=""

memory_root_leave() {
  [ -z "$memory_root_made" ] || rm -rf -- "$memory_root_made"
}

memory_root_enter() {
  unset NRESE_TEST_MEMORY_ROOT
  trap memory_root_leave EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  [ -d /dev/shm ] && [ -w /dev/shm ] || return 0
  local root
  for _ in 1 2 3 4 5; do
    root=$(mktemp -u /dev/shm/nrese-gate-XXXXXX) || return 0
    [ -e "$root" ] && continue
    memory_root_made=$root
    if mkdir -m 700 -- "$root" 2> /dev/null; then
      export NRESE_TEST_MEMORY_ROOT=$root
      return 0
    fi
    memory_root_made=""
  done
}
