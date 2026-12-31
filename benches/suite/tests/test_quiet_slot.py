"""Linux quiet-slot contracts, without observing or waiting for real compilers.

Run: python3 -m unittest discover -s benches/suite/tests -p test_quiet_slot.py
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

READS = ("scripts/lib/quiet-watch.py", "scripts/quiet-slot.sh")


GUARD = Path(__file__).resolve().parents[3] / "scripts" / "quiet-slot.sh"


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux process-probe contract")
class QuietSlot(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="nrese-quiet-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        # A private PATH excludes tasklist and any host-specific process wrappers.
        for name in ("mkdir", "rm", "cat", "date", "grep"):
            (self.bin / name).symlink_to(shutil.which(name))
        self.bash = shutil.which("bash")
        self.script("pgrep", """
case $(cat "$PROBE_STATE") in
  quiet) [ "$1" != -c ] || echo 0; exit 1 ;;
  busy) echo 1; exit 0 ;;
  error) exit 2 ;;
esac
""")
        self.script("sleep", 'echo quiet > "$PROBE_STATE"; echo slept > "$SLEPT"')
        self.lock = self.root / "slot"
        self.marker = self.root / "measurement"
        self.state = self.root / "probe-state"

    def script(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(0o755)

    def run_guard(self, state, drain=0, command_exit=0):
        self.state.write_text(state)
        result = subprocess.run(
            [self.bash, str(GUARD), "/bin/sh", "-c",
             'printf %s "$NRESE_QUIET_HOLDER" > "$MARKER"; exit "$COMMAND_EXIT"'],
            env={**os.environ, "PATH": str(self.bin), "PROBE_STATE": str(self.state),
                 "SLEPT": str(self.root / "slept"), "MARKER": str(self.marker),
                 "COMMAND_EXIT": str(command_exit), "NRESE_QUIET_DIR": str(self.lock),
                 "NRESE_QUIET_DRAIN_S": str(drain)},
            capture_output=True, text=True, timeout=5,
        )
        self.assertFalse(self.lock.exists(), "quiet slot must be released")
        return result

    def test_a_dead_holders_unresolved_suspensions_keep_the_lock_and_stop_the_measurement(self):
        """COT-14 (20 Oct 2026): a taken-over lock's record of suspensions was removed whether or
        not they were resumed. One that can't be settled now keeps the lock."""
        (self.bin / "python3").symlink_to(shutil.which("python3"))
        self.lock.mkdir()
        (self.lock / "pid").write_text("999999")  # a holder that is gone
        (self.lock / "frozen").write_text("pid 51\n")  # no start time: which process is unknown
        self.state.write_text("quiet")
        result = subprocess.run(
            [self.bash, str(GUARD), "/bin/sh", "-c", 'echo ran > "$MARKER"'],
            env={**os.environ, "PATH": str(self.bin), "PROBE_STATE": str(self.state), "SLEPT": str(self.root / "slept"),
                 "MARKER": str(self.marker), "NRESE_QUIET_DIR": str(self.lock), "NRESE_QUIET_DRAIN_S": "0"},
            capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("couldn't be resumed", result.stderr)
        self.assertEqual((self.lock / "frozen").read_text(), "pid 51\n")
        self.assertFalse(self.marker.exists())

    def test_no_compilers_runs_without_count_warning(self):
        result = self.run_guard("quiet")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertEqual(self.marker.read_text(), "1")

    def test_drain_timeout_never_starts_measurement(self):
        result = self.run_guard("busy")
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertIn("measurement not started", result.stderr)
        self.assertFalse(self.marker.exists())
        self.assertFalse((self.root / "slept").exists())

    def test_compilers_can_drain_before_measurement(self):
        result = self.run_guard("busy", drain=600)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertTrue((self.root / "slept").exists())
        self.assertEqual(self.marker.read_text(), "1")

    def test_inspection_error_never_starts_measurement(self):
        result = self.run_guard("error")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("cannot inspect", result.stderr)
        self.assertFalse(self.marker.exists())

    def test_the_slots_verdict_is_kept_where_nrese_quiet_verdict_names(self):
        """Spec (timing-guard proposal §2, `fast run`): the slot's watcher wrote its verdict into the
        lock, and the lock's removal deleted it: a measurement under the slot kept no record of its
        watch. With NRESE_QUIET_VERDICT set, the verdict is copied there before the lock goes. The
        watcher is a stub: it writes its verdict when stopped, as the real one does."""
        (self.bin / "cp").symlink_to(shutil.which("cp"))
        self.script("python3", f"""state=$2
stop() {{ kill $! 2>/dev/null; echo '{{"verdict": "disturbed", "watcher": 2, "samples": 7}}' > "$state/verdict.json"; exit 0; }}
trap stop TERM
{shutil.which("sleep")} 30 > /dev/null 2>&1 &
: > "$state/ready"
wait $!""")  # a sleep that outlives its stop holds no output open
        kept = self.root / "kept" / "verdict.json"
        kept.parent.mkdir()
        self.state.write_text("quiet")
        # The measurement lasts until the stub can be stopped (before its trap a stop would only kill it), 20 s at most.
        result = subprocess.run(
            [self.bash, str(GUARD), self.bash, "-c",
             'until [ -e "$NRESE_QUIET_DIR/ready" ] || [ "$SECONDS" -ge 20 ]; do :; done'],
            env={**os.environ, "PATH": str(self.bin), "PROBE_STATE": str(self.state), "SLEPT": str(self.root / "slept"),
                 "NRESE_QUIET_DIR": str(self.lock), "NRESE_QUIET_DRAIN_S": "0", "NRESE_QUIET_VERDICT": str(kept)},
            capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.lock.exists(), "quiet slot must be released")
        self.assertEqual(json.loads(kept.read_text()) if kept.exists() else None,
                         {"verdict": "disturbed", "watcher": 2, "samples": 7})

    def test_measurement_exit_status_is_preserved(self):
        result = self.run_guard("quiet", command_exit=37)
        self.assertEqual(result.returncode, 37, result.stderr)
        self.assertEqual(self.marker.read_text(), "1")
