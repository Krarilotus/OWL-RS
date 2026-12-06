# shellcheck shell=bash
# The tests' memory root, for scripts/lib/gate-job.sh:
#
#   memory_root_enter
#       makes a directory of this run's own under /dev/shm (nrese-gate-XXXXXX), exports it as
#       NRESE_TEST_MEMORY_ROOT, where the tests that keep their stores in memory make them
#       (crates/nrese-server/tests/it/support, store_dir), and removes it when the script ends:
#       on its exit, and on INT or TERM, which end it. A test killed before its drop leaves its
#       store there, and the run's end takes it with the rest. Where /dev/shm is missing or not
#       writable it exports nothing, and the tests use what they use without a root.
#
# It sets the script's EXIT, INT and TERM traps: a script that sets its own calls it first and
# removes the root in its own.

memory_root_enter() {
  [ -d /dev/shm ] && [ -w /dev/shm ] || return 0
  local root
  root=$(mktemp -d /dev/shm/nrese-gate-XXXXXX) || return 0
  export NRESE_TEST_MEMORY_ROOT=$root
  # shellcheck disable=SC2064 # the root is fixed now
  trap "rm -rf -- '$root'" EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
}
