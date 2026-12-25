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
# It sets the script's EXIT, INT and TERM traps (none where /dev/shm can't be used). While the
# directory is made (mktemp -d, in a
# child that ignores INT and TERM, so it ends having made the directory and named it, or
# without either), the shell holds an INT or TERM back; once the name is recorded, the traps
# are set and a held-back signal ends the script, whose exit removes the directory. The removal
# (memory_root_leave) ignores INT and TERM, so a signal can't stop it part way; it removes only
# the directory this run made, never a root the script was given, and keeps the script's exit
# status. A script that sets its own traps calls memory_root_leave in them.

_memory_root=""

memory_root_leave() {
  local status=$?
  trap '' INT TERM
  [ -z "$_memory_root" ] || rm -rf -- "$_memory_root"
  return "$status"
}

memory_root_enter() {
  unset NRESE_TEST_MEMORY_ROOT
  [ -d /dev/shm ] && [ -w /dev/shm ] || return 0
  local pending="" root
  trap 'pending=130' INT
  trap 'pending=143' TERM
  root=$(
    trap '' INT TERM
    exec mktemp -d /dev/shm/nrese-gate-XXXXXX
  ) || root=""
  if [ -n "$root" ]; then
    _memory_root=$root
    export NRESE_TEST_MEMORY_ROOT=$root
  fi
  trap memory_root_leave EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  [ -z "$pending" ] || exit "$pending"
}
