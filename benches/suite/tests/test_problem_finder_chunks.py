"""A command under a memory cap and a time budget (scripts/capped-chunk.py).

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import importlib.util
import io
import itertools
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import ExitStack, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

READS = ("benches/suite/suitekit/__init__.py", "benches/suite/suitekit/lock.py",
         "benches/suite/suitekit/ns.py", "benches/suite/suitekit/runtime.py", "scripts/capped-chunk.py")

ROOT = Path(__file__).resolve().parents[3]


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


chunk = load("capped_chunk", ROOT / "scripts/capped-chunk.py")


# No systemd scope: whether the host has a usable one is the cap test's question (below), not the
# runner's. A path lookup doesn't answer it (a container has systemd-run without a user manager).
NO_SCOPE = SimpleNamespace(which=lambda name: None)
# The same for capped-chunk.py run as its own process: `python -c NO_SCOPE_CHUNK capped-chunk.py ARGS...`.
NO_SCOPE_CHUNK = ("import runpy, shutil, sys; shutil.which = lambda name: None; sys.argv = sys.argv[1:]; "
                  "runpy.run_path(sys.argv[0], run_name='__main__')")
# The kernel's cap needs a working user scope and memory controller: required where they are
# promised, a fleet step on Linux (its slice, FLEET_SLICE), or the native lifecycle checks.
SCOPES = sys.platform == "linux" and bool(os.environ.get("FLEET_SLICE")
                                          or os.environ.get("NRESE_TEST_NATIVE_CLEANUP") == "1")


class CappedChunk(unittest.TestCase):
    def run_chunk(self, *argv):
        output = io.StringIO()
        with patch.object(sys, "argv", ["capped-chunk.py", "--memory-mib", "512", *argv]), \
                patch.object(chunk, "shutil", NO_SCOPE), redirect_stdout(output):
            return chunk.main(), output.getvalue()

    def test_the_commands_exit_status_and_the_budget_ending_a_chunk(self):
        code, output = self.run_chunk("--budget-min", "1", "--", sys.executable, "-c", "raise SystemExit(3)")
        self.assertEqual(code, 3, output)
        # The budget ends on a clock the test moves (20 s a reading, 60 s of budget), and each
        # timed wait for the real child reports its poll interval over at once; the child,
        # asleep for 30 s, is stopped and reaped for real.
        children = []

        class Child(subprocess.Popen):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, **kwargs)
                children.append(self)

            def wait(self, timeout=None):
                if timeout is not None:
                    raise subprocess.TimeoutExpired(self.args, timeout)
                return super().wait()

        clock = itertools.count(0, 20)
        argv = ["capped-chunk.py", "--memory-mib", "512", "--budget-min", "1", "--",
                sys.executable, "-c", "import time; time.sleep(30)"]
        output, ended = io.StringIO(), []
        with ExitStack() as patched:
            patched.enter_context(patch.object(sys, "argv", argv))
            patched.enter_context(patch.object(chunk, "shutil", NO_SCOPE))
            patched.enter_context(patch.object(chunk, "subprocess",
                                               SimpleNamespace(**{**vars(subprocess), "Popen": Child})))
            patched.enter_context(patch.object(chunk, "time", SimpleNamespace(monotonic=lambda: next(clock))))
            patched.enter_context(redirect_stdout(output))
            runner = threading.Thread(target=lambda: ended.append(chunk.main()), daemon=True)
            runner.start()
            runner.join(60)  # contains a stop that never happens
        for child in children:
            if child.poll() is None:
                child.kill()
        self.assertFalse(runner.is_alive(), "the budget didn't stop the chunk")
        # Defect 4 (audit, 18 Oct 2026): a budget kill exited 0, which a sweep recorded as ok.
        self.assertEqual(ended, [chunk.BUDGET_ENDED], output.getvalue())
        self.assertIn("the next chunk resumes", output.getvalue())
        [child] = children
        self.assertNotIn(child.returncode, (None, 0), "the child was stopped and reaped")

    def test_a_resumable_chunk_may_end_at_its_budget_with_zero_when_it_says_so(self):
        code, output = self.run_chunk("--budget-min", "0.05", "--budget-ok", "--", sys.executable, "-c",
                                      "import time; time.sleep(30)")
        self.assertEqual(code, 0, output)

    def test_the_cap_is_the_kernels_oom_kill_not_a_peak_reading(self):
        # Defect 4: on Linux the peak read as 0, so an OOM kill became FAILED(137).
        self.assertEqual(chunk.outcome(137, oom_kills=1, peak_mib=None, cap_mib=4000), chunk.CAP_REACHED)
        self.assertEqual(chunk.outcome(137, oom_kills=0, peak_mib=None, cap_mib=4000), 137)
        self.assertEqual(chunk.outcome(0, oom_kills=1, peak_mib=4000, cap_mib=4000), 0)
        self.assertEqual(chunk.outcome(1, oom_kills=None, peak_mib=3990, cap_mib=4000), chunk.CAP_REACHED)  # Windows job
        self.assertEqual(chunk.outcome(1, oom_kills=None, peak_mib=1000, cap_mib=4000), 1)

    @unittest.skipUnless(SCOPES, "systemd user scopes are promised in a Linux fleet step or the native lifecycle checks")
    def test_a_linux_command_past_its_cap_is_cap_reached(self):
        done = subprocess.run([sys.executable, str(ROOT / "scripts/capped-chunk.py"), "--memory-mib", "64",
                               "--budget-min", "1", "--", sys.executable, "-c",
                               "x = [bytearray(2**20) for _ in range(512)]"],
                              capture_output=True, text=True, timeout=120)
        self.assertEqual(done.returncode, chunk.CAP_REACHED, done.stdout + done.stderr)


if __name__ == "__main__":
    unittest.main()
