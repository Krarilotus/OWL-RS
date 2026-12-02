"""The problem-finders' chunk tools (13 Oct 2026, the development machine's staged load test): a command under
a memory cap and a time budget (scripts/capped-chunk.py), a seed sweep's order and resumption
(scripts/seed-sweep.py).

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

READS = ("scripts/lib/fuzz-targets.txt", "benches/suite/suitekit/__init__.py", "benches/suite/suitekit/lock.py",
         "benches/suite/suitekit/ns.py", "benches/suite/suitekit/runtime.py", "scripts/capped-chunk.py",
         "scripts/seed-sweep.py", "scripts/lib/target_list.py")

ROOT = Path(__file__).resolve().parents[3]


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sweep = load("seed_sweep", ROOT / "scripts/seed-sweep.py")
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


class SeedSweep(unittest.TestCase):
    def test_first_seeds_then_the_range_each_once(self):
        self.assertEqual(sweep.seeds("1-5", "52580,3"), [52580, 3, 1, 2, 4, 5])

    def test_every_target_names_a_crate_and_its_seeded_tests(self):
        targets = sweep.targets(ROOT / "scripts/lib/fuzz-targets.txt")
        self.assertGreaterEqual(len(targets), 13)
        for t in targets:
            with self.subTest(target=sweep.name(t)):
                self.assertTrue(t.get("lib") or t.get("test"))
                self.assertTrue(t["filters"])
                self.assertIn("--release", sweep.cargo(t, []))

    def test_each_target_runs_under_its_own_cap(self):
        # 14 Oct 2026: tableau_fuzz's seed 600026 needs 6 GB, every answer right.
        targets = {sweep.name(t): t for t in sweep.targets(ROOT / "scripts/lib/fuzz-targets.txt")}
        fuzz = sweep.capped(targets["nrese-dl:tableau_fuzz"], ["--", "x"], 4000, 20)
        self.assertEqual(fuzz[fuzz.index("--memory-mib") + 1], "8192")
        self.assertEqual(fuzz[fuzz.index("--") + 1:][:2], ["cargo", "test"])
        plain = sweep.capped(targets["nrese-dl:islands"], [], 4000, 20)
        self.assertEqual(plain[plain.index("--memory-mib") + 1], "4000")

    def test_a_run_at_its_cap_or_without_a_build_is_not_a_finding(self):
        self.assertEqual(sweep.status_of(0, ""), "ok")
        self.assertEqual(sweep.status_of(sweep.CAP_REACHED, "memory allocation of 3489660944 bytes failed"),
                         "CAP-REACHED")
        self.assertEqual(sweep.status_of(101, "error: could not compile `nrese-server`"), "BUILD-FAILED")
        self.assertEqual(sweep.status_of(101, "only 47 of 240 decided incrementally"), "FAILED(101)")
        self.assertEqual(sweep.status_of(chunk.BUDGET_ENDED, ""), "INTERRUPTED")


# What cargo prints for a test binary whose filters matched one test that passed.
PASSED = "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 98 filtered out; finished in 0.50s')"


class SweepResume(unittest.TestCase):
    """Defect 4 (audit, 18 Oct 2026): a timeout kill was recorded as ok, and a resumed sweep
    skipped every seed already in its table, its failures vanishing from the summary."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.out = Path(self.tmp.name)
        targets = self.out / "targets.txt"
        targets.write_text("c:t:f memory_mib=8192\n", encoding="utf-8")
        self.args = SimpleNamespace(out=str(self.out), targets=targets, seeds="1-4", first="", budget_min=5,
                                    memory_mib=4000)
        # The harness's own lists: f, which runs (a test below gives other answers).
        self.listed = ("f: test\n", "")
        inventory = patch.object(sweep, "inventory", lambda t: self.listed, create=True)
        inventory.start()
        self.addCleanup(inventory.stop)
        # The rows the tests write are this selection's, as a sweep under it records them.
        (self.out / "selection.txt").write_text("c:t:f = f\n", encoding="utf-8")

    def sweep_with(self, commands):
        """The sweep, each seed's test a capped chunk (budget 1.2 s) of the given command; by
        default one test passing, as cargo reports it."""
        dispatch = (f"import os; exec({commands!r}.get(int(os.environ['NRESE_FUZZ_SEED']), {PASSED!r}))")

        def capped(t, extra, default_mib, budget_min):
            return [sys.executable, "-c", NO_SCOPE_CHUNK, str(ROOT / "scripts/capped-chunk.py"), "--memory-mib", "512",
                    "--budget-min", "0.02", "--", sys.executable, "-c", dispatch]
        with patch.object(sweep, "capped", capped):
            return sweep.run(self.args)

    def rows(self):
        return [line.split("\t") for line in (self.out / "results.tsv").read_text(encoding="utf-8").splitlines()]

    def test_a_budget_kill_is_interrupted_and_runs_again(self):
        self.sweep_with({2: "import time; time.sleep(30)", 3: "raise SystemExit(101)"})
        statuses = {row[0]: row[2] for row in self.rows()}
        self.assertEqual(statuses, {"1": "ok", "2": "INTERRUPTED", "3": "FAILED(101)", "4": "ok"})
        out = io.StringIO()
        with redirect_stdout(out):
            self.sweep_with({})
        latest = {}
        for row in self.rows():
            latest[row[0]] = row[2]
        self.assertEqual(latest["2"], "ok")
        self.assertEqual(sum(row[0] == "1" for row in self.rows()), 1)  # a final seed isn't run again
        self.assertEqual(sum(row[0] == "3" for row in self.rows()), 1)
        # The earlier chunk's failure is still the sweep's.
        self.assertIn("1 failure", out.getvalue())
        self.assertIn("seed 3", out.getvalue())

    def test_a_run_in_which_no_test_ran_is_not_ok_and_each_run_keeps_its_result_line(self):
        """D16-516 (a sweep read on 11 Nov 2026): a test filter that matches nothing
        exits 0, so a renamed or mistyped test gave a pass with no test run. Seed 2 runs none: not
        ok. Every row keeps cargo's result line, so a pass shows the tests it ran."""
        nothing = "print('test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 99 filtered out; finished in 0.00s')"
        out = io.StringIO()
        with redirect_stdout(out):
            self.sweep_with({2: nothing})
        rows = {row[0]: row for row in self.rows()}
        self.assertEqual({seed: row[2] for seed, row in rows.items()},
                         {"1": "ok", "2": "NO-TESTS", "3": "ok", "4": "ok"})
        self.assertEqual(rows["1"][5], "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 98 filtered out; finished in 0.50s")
        self.assertIn("seed 2", out.getvalue())
        self.assertIn("no test", out.getvalue())

    def test_a_cap_reached_runs_again_only_under_a_larger_cap(self):
        (self.out / "results.tsv").write_text("1\tc:t\tCAP-REACHED\t3.0\t4000\n2\tc:t\tCAP-REACHED\t3.0\t8192\n"
                                              "3\tc:t\tBUILD-FAILED\t1.0\t8192\n4\tc:t\tok\t1.0\t8192\n",
                                              encoding="utf-8")
        ran = []
        real = sweep.subprocess.run

        def run(argv, env=None, **kwargs):
            ran.append(env["NRESE_FUZZ_SEED"])
            return real([sys.executable, "-c", "pass"], env=env, **kwargs)
        with patch.object(sweep.subprocess, "run", run):
            sweep.run(self.args)
        self.assertEqual(sorted(ran), ["1", "3"])

    def test_a_chunks_verdict_is_red_for_a_finding_or_a_seed_not_passed(self):
        """18 Nov 2026: a sweep's job found six failing seeds and ended done, its chunks exiting 0 by
        design. A chunk's verdict, the job's last step, exits 1 then, and 0 only when every seed passed
        (a cap reached at the target's cap is the sweep's setting, not a finding)."""
        def verdict(rows, chosen="1-2"):
            (self.out / "results.tsv").write_text(rows, encoding="utf-8")
            return self.verdict_of(chosen).returncode
        self.assertEqual(verdict("1\tc:t\tok\t1.0\t8192\n2\tc:t\tFAILED(101)\t1.0\t8192\n"), 1)
        self.assertEqual(verdict("1\tc:t\tok\t1.0\t8192\n2\tc:t\tINTERRUPTED\t1.0\t8192\n"), 1)
        self.assertEqual(verdict("1\tc:t\tok\t1.0\t8192\n"), 1)  # seed 2 never ran
        self.assertEqual(verdict("1\tc:t\tok\t1.0\t8192\n", "2-1"), 1)  # no seed: nothing judged
        self.assertEqual(verdict("1\tc:t\tok\t1.0\t8192\n2\tc:t\tCAP-REACHED\t3.0\t8192\n"), 0)

    def verdict_of(self, chosen="1-4") -> SimpleNamespace:
        """The chunk's verdict, in process: its inventory is the harness's stand-in (self.listed)."""
        out = io.StringIO()
        with redirect_stdout(out):
            code = sweep.verdict(SimpleNamespace(out=str(self.out), targets=self.args.targets, seeds=chosen, first="",
                                                 memory_mib=self.args.memory_mib))
        return SimpleNamespace(returncode=code, stdout=out.getvalue())

    def no_seed_runs(self):
        """A sweep chunk that must stop before its first seed: the capped run fails the test if it starts."""
        def capped(*args):
            raise AssertionError("a seed ran")
        out = io.StringIO()
        with patch.object(sweep, "capped", capped), redirect_stdout(out):
            code = sweep.run(self.args)
        return code, out.getvalue()

    def test_rows_made_under_another_selection_never_stand_for_this_one(self):
        """Sol's review of 2 Dec 2026 (B4): a target that gained a line kept its old ok rows, which satisfied
        run and verdict though the new test never saw those seeds. Spec: a sweep's directory records its
        selection; one made under another, or with rows and no record, runs no seed and its verdict is red."""
        rows = "".join(f"{seed}\tc:t\tok\t1.0\t8192\n" for seed in range(1, 5))
        (self.out / "results.tsv").write_text(rows, encoding="utf-8")
        self.assertEqual(self.verdict_of().returncode, 0, "the rows stand for their own selection")
        self.args.targets.write_text("c:t:f memory_mib=8192\nc:t:g\n", encoding="utf-8")
        self.listed = ("f: test\ng: test\n", "")
        code, out = self.no_seed_runs()
        self.assertEqual(code, 2, "SPEC another selection")
        self.assertIn("another selection (now added: c:t:g = g; gone: none)", out)
        done = self.verdict_of()
        self.assertEqual(done.returncode, 1, "SPEC another selection's verdict")
        self.assertIn("another selection", done.stdout)
        (self.out / "selection.txt").unlink()
        code, out = self.no_seed_runs()
        self.assertEqual(code, 2, "SPEC rows with no record")
        self.assertIn("no record of what they ran", out)
        self.assertEqual(self.verdict_of().returncode, 1, "SPEC rows with no record")

    def test_a_new_directory_records_its_selection(self):
        recorded = self.out / "selection.txt"
        recorded.unlink()
        self.sweep_with({})
        self.assertTrue(recorded.is_file(), "SPEC recorded")
        self.assertEqual(recorded.read_text(encoding="utf-8"), "c:t:f = f\n", "SPEC recorded")

    def test_a_filter_that_now_matches_another_test_is_another_selection(self):
        """2 Dec 2026: the record held each filter's text; a resumed sweep in a checkout where
        the same prefix matched one more test kept the old rows, ran no seed, and its verdict passed. Spec: the
        record holds the tests each line resolves to; a resume that now resolves another runs no seed, and its
        verdict is red."""
        (self.out / "selection.txt").unlink()
        self.sweep_with({})  # seeds 1-4 pass, f alone
        self.listed = ("f: test\nf_too: test\n", "")
        code, out = self.no_seed_runs()
        self.assertEqual(code, 2, f"SPEC another selection\n{out}")
        self.assertIn("another selection", out)
        self.assertEqual(self.verdict_of().returncode, 1, "SPEC its verdict")

    def test_a_record_is_never_seen_half_written(self):
        """2 Dec 2026: the record was created, then written; a sweep reading it in between saw an empty record,
        and one stopped in between left it empty. Spec: a record that can't be written whole leaves none."""
        recorded = self.out / "selection.txt"
        recorded.unlink()
        real = open

        def stops_writing(path, mode="r", *args, **kwargs):
            opened = real(path, mode, *args, **kwargs)
            if set(mode) & set("wxa"):  # any file the sweep opens to write
                opened.close()
                raise OSError("stopped before the record was written")
            return opened
        with patch.object(sweep, "open", stops_writing, create=True), self.assertRaises(OSError):
            self.no_seed_runs()
        self.assertFalse(recorded.exists(), "SPEC no half record")

    def test_of_two_sweeps_starting_on_one_directory_the_first_record_decides(self):
        """Sol's fix check of 2 Dec 2026: two sweeps under different selections started on one empty directory;
        both found no record, the first recorded its own and ran a seed, the second overwrote the record and took
        that seed's row as its own. Spec: the record is created exclusively; the later sweep compares against the
        first's and runs no seed."""
        recorded = self.out / "selection.txt"
        recorded.unlink()
        real, looked = Path.exists, []

        def exists(path):
            # This sweep looked for a record before the other sweep wrote it.
            if path.name == "selection.txt" and not looked:
                looked.append(path)
                recorded.write_text("c:t:g\n", encoding="utf-8")
                return False
            return real(path)
        with patch.object(Path, "exists", exists):
            code, out = self.no_seed_runs()
        self.assertEqual(code, 2, "SPEC the first record decides")
        self.assertIn("another selection", out)
        self.assertEqual(recorded.read_text(encoding="utf-8"), "c:t:g\n", "SPEC the first record stays")

    def test_a_line_selecting_no_test_its_harness_runs_runs_no_seed(self):
        """Sol's review (B2): a line on a test that is ignored, or left out of the build, ran nothing while the
        target's other lines kept it green. Spec: by the harness's own lists, before the first seed."""
        for listed, why in ((("f: test\n", "f: test\n"), "ignored"), (("g: test\n", ""), "not listed")):
            with self.subTest(why=why):
                self.listed = listed
                code, out = self.no_seed_runs()
                self.assertEqual(code, 2, "SPEC runnable")
                self.assertIn("c:t:f: selects no test c::t runs", out)

    def test_a_malformed_list_is_refused_before_anything_runs(self):
        """Sol's review (B3): the same line read four ways. Spec: the one parser's refusals, here too."""
        for text in (" c:t:f\n", "c:t:f memory_mib=8GiB\n"):
            with self.subTest(text=text):
                self.args.targets.write_text(text, encoding="utf-8")
                with self.assertRaises(SystemExit, msg="SPEC refused") as refused:
                    self.no_seed_runs()
                self.assertIn("targets.txt:1:", str(refused.exception))


if __name__ == "__main__":
    unittest.main()
