"""Case wall limits reach every tool and both runtimes without executing benchmarks."""
import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

READS = ("benches/fast/fast.py", "benches/hosts.toml", "benches/suite/suitekit/*", "rust-toolchain.toml")

spec = importlib.util.spec_from_file_location(
    "fast_timeout_contract", Path(__file__).resolve().parents[2] / "fast" / "fast.py")
fast = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fast)


class CaseTimeouts(unittest.TestCase):
    def measure(self, tool, timeout, runtime="docker", **extra):
        case = {**dict(name="timeout-contract", data="none", args=[], queries="", metric="load_s",
                       cap_gb=2, tool=tool), **extra}
        if timeout is not None:
            case["timeout_s"] = timeout
        with tempfile.TemporaryDirectory() as tmp:
            scratch = Path(tmp)

            def measured(*args, **kwargs):
                (scratch / "timeout-contract.json").write_text(json.dumps({"load_s": 1}))
                return 0, "", "", 1

            with patch.object(fast, "SCRATCH", scratch), patch.object(fast, "RUNTIME", runtime), \
                    patch.object(fast, "native", side_effect=lambda text: text), \
                    patch.object(fast, "container", side_effect=measured) as run:
                record = fast.measure(case, "contract", 1, {}, {}, "none")
            return record, run.call_args_list

    def test_declared_default_and_unlimited_limits_reach_every_tool(self):
        for tool in ("perf_lab", "tableau", "classify-el", "classify-horn"):
            for declared, expected in ((1800, 1800), (None, 900), (0, None)):
                for runtime in ("docker", "native"):
                    with self.subTest(tool=tool, timeout=declared, runtime=runtime):
                        _, calls = self.measure(tool, declared, runtime=runtime)
                        self.assertEqual(len(calls), 1)
                        # The tableau stops itself at the limit it is handed; the harness's kill
                        # is its backstop, fast.TOOL_GRACE_S later (test_tableau_limit_grace.py).
                        backstop = 1810 if (tool, declared) == ("tableau", 1800) else expected
                        self.assertEqual(calls[0].kwargs["timeout"], backstop)
                        if tool == "tableau":
                            command = calls[0].args[2]
                            self.assertEqual(command[command.index("--timeout") + 1],
                                             str(300 if declared is None else declared))

    def test_setup_repeats_and_sweeps_keep_coverage_and_the_declared_limit(self):
        _, calls = self.measure("perf_lab", 1800, setup=["--setup", "{scratch}"],
                                repeat=2, sweep=[["--runs", "1"], ["--runs", "2"]], env={"X": "1"})
        self.assertEqual(len(calls), 5)  # four measurements, then existing scratch cleanup
        for call in calls[:4]:
            self.assertEqual(call.kwargs["timeout"], 1800)
            self.assertEqual(call.args[3], {"X": "1"})
        self.assertIn("--setup", calls[0].args[2][-1])
        self.assertNotIn("--setup", calls[1].args[2][-1])
        self.assertNotIn("timeout", calls[-1].kwargs)

    def test_fresh_scratch_empties_the_scratch_before_every_process_and_removes_it_after(self):
        # Spec (benches/cases/README.md, `fresh_scratch`): a case that loads into a new store in its
        # scratch (`--store {scratch}/store`) starts each fresh process with an empty scratch, so a
        # repetition never loads into the store an earlier one filled; the scratch goes once the case
        # is measured.
        _, calls = self.measure("perf_lab", 1800, args=["--store", "{scratch}/store"], fresh_scratch=True,
                                repeat=3)
        scratch = f"{fast.VOLUME_SCRATCH}/timeout-contract"
        for call in calls[:3]:
            shell = call.args[2][-1]
            self.assertTrue(shell.startswith(f"rm -rf '{scratch}' && mkdir -p '{scratch}' && "), shell)
            self.assertIn(f"'{scratch}/store'", shell)
        self.assertEqual(len(calls), 4)  # three processes, then the scratch removed
        self.assertEqual(calls[-1].args[2], ["rm", "-rf", scratch])

    def test_a_sweep_s_entry_names_files_beside_the_data_as_args_do(self):
        # Spec (benches/cases/README.md, `sweep`): `{data}` stands for the data's path in an entry
        # too, and the entry's rows keep the name that the case gives them, on every machine.
        entry = ["--shapes", "{data}.active.ttl"]
        record, calls = self.measure("perf_lab", 1800, args=["--load", "{data}"], sweep=[entry, []])
        self.assertIn("'--load' 'none' '--shapes' 'none.active.ttl'", calls[0].args[2][-1])
        self.assertEqual([r["_sweep"] for r in record["repetitions"]], [" ".join(entry), ""])


class Repetitions(unittest.TestCase):
    def test_a_repeated_case_reports_every_process_s_phases(self):
        # Not only the last process's: each phase of a repeated case keeps its spread.
        case = dict(name="repeat-contract", data="none", args=[], queries="", metric="load_s",
                    cap_gb=2, repeat=3)
        times = iter([1, 2, 3])
        with tempfile.TemporaryDirectory() as tmp:
            scratch = Path(tmp)

            def measured(*args, **kwargs):
                report = {"load_s": 1, "phase": {"ms": next(times)}}
                (scratch / "repeat-contract.json").write_text(json.dumps(report))
                return 0, "", "", 1

            with patch.object(fast, "SCRATCH", scratch), patch.object(fast, "container", side_effect=measured):
                record = fast.measure(case, "contract", 1, {}, {}, "none")
        self.assertEqual([r["phase"]["ms"] for r in record["repetitions"]], [1, 2, 3])


class FreshProcesses(unittest.TestCase):
    """The release gate's `processes` (benches/fast/measure.toml): a DL tool's fresh processes,
    their times pooled (a process's memory layout moves its time, not its work)."""

    def test_a_dl_tool_runs_its_processes_and_pools_their_times(self):
        times = iter([10.0, 12.0, 11.0])

        def tableau(*args, **kwargs):
            return 0, f"none\tconsistent\twhole_ms={next(times)} expand_ms=1.5\n", "", 1

        case = dict(name="p", data="none", args=[], queries="", metric="whole_ms", cap_gb=2, tool="tableau",
                    processes=3)
        with patch.object(fast, "native", side_effect=lambda text: text), \
                patch.object(fast, "container", side_effect=tableau) as run:
            record = fast.measure(case, "contract", 1, {}, {}, "none")
        self.assertEqual(run.call_count, 3)
        self.assertEqual(record["result"]["whole_ms"], 11.0)
        self.assertEqual(record["observations"][0]["samples"]["expand"], [1.5, 1.5, 1.5])
        totals = iter([20.0, 24.0])

        def classify(*args, **kwargs):
            return 0, "abcd\n7\n", (f"profile read=1.0 owl=2.0 total={next(totals)} write=0.5\n"
                                    "fast-process-wall 100.000000 100.025000\n"), 1

        case = {**case, "tool": "classify-horn", "processes": 2}
        with patch.object(fast, "container", side_effect=classify) as run:
            record = fast.measure(case, "contract", 1, {}, {}, "none")
        self.assertEqual(run.call_count, 2)
        self.assertEqual(record["result"]["whole_ms"], 22.0)
        self.assertEqual(record["observations"][0]["samples"]["read"], [1.0, 1.0])

    def test_a_tableau_run_keeps_each_file_s_whole_run_as_its_wall_series(self):
        # Spec (release_gate.COVER, the below-resolution design): the tableau prints each
        # file's whole_ms, its clock from reading the file to the answer; that is the case's `wall`
        # series, one sample per file, beside its phases, the cover of a phase below the counter's
        # step. A file printing no whole_ms adds no sample.
        lines = iter(["none\tconsistent\tread_ms=0.101 blocking_ms=0.000 whole_ms=0.150\n",
                      "none\tconsistent\tread_ms=0.100 blocking_ms=0.000 whole_ms=0.152\n",
                      "none\tconsistent\tread_ms=0.102 blocking_ms=0.000\n"])

        def tableau(*args, **kwargs):
            return 0, next(lines), "", 1

        case = dict(name="p", data="none", args=[], queries="", metric="whole_ms", cap_gb=2, tool="tableau",
                    processes=3)
        with patch.object(fast, "native", side_effect=lambda text: text), \
                patch.object(fast, "container", side_effect=tableau):
            record = fast.measure(case, "contract", 1, {}, {}, "none")
        samples = record["observations"][0]["samples"]
        self.assertEqual(samples.get("wall"), [0.150, 0.152])
        self.assertEqual(samples["blocking"], [0.0, 0.0, 0.0])

    def test_a_later_repeat_s_other_answer_fails_the_case_and_is_no_sample(self):
        # Spec (the case's `check`, a timed run's answer is checked): every row the tableau prints
        # is checked as the first is. A later repeat that gives up at its limit, or answers
        # otherwise, while still printing its time, fails the case as a first row would (gave-up;
        # wrong), and its time is no sample of any series. Either file's rows count (the second
        # file, `alt`, as `alt.answer` checks it): a completed wrong answer in either is wrong even
        # beside a stop at a limit, which never hides it; a stop in either, with no wrong answer, is
        # gave-up. The result's figures are an accepted row's.
        right = ["none\tconsistent\texpand_ms=0.001 whole_ms=0.150\n",
                 "none\tconsistent\texpand_ms=0.001 whole_ms=0.152\n"]
        stop = "none\tgave-up\texpand_ms=0.900 whole_ms=300.000\n"
        wrong = "none\tinconsistent\texpand_ms=0.900 whole_ms=0.900\n"
        alt_stop = "alt\tgave-up\texpand_ms=0.900 whole_ms=300.000\n"
        alt_wrong = "alt\tconsistent\texpand_ms=0.900 whole_ms=0.900\n"
        main_only, both = {"answer": "consistent"}, {"answer": "consistent", "alt.answer": "inconsistent"}
        # Each subcase: the later rows, the case's checks, its status, and the checks that fail (each
        # file's wrong answer shown by its own check).
        for later, checks, status, failed in (([stop], main_only, "gave-up", []),
                                              ([wrong], main_only, "wrong", ["answer"]),
                                              ([stop, wrong], main_only, "wrong", ["answer"]),
                                              ([stop, alt_wrong], both, "wrong", ["alt.answer"]),
                                              ([wrong, alt_wrong], both, "wrong", ["answer", "alt.answer"]),
                                              ([alt_stop], main_only, "gave-up", [])):
            rows = " then ".join(":".join(line.split("\t")[:2]) for line in later)
            lines = iter([*right, *later])

            def tableau(*args, **kwargs):
                return 0, next(lines), "", 1

            case = dict(name="p", data="none", args=[], queries="", metric="whole_ms", cap_gb=2, tool="tableau",
                        processes=2 + len(later), check=checks)
            with self.subTest(later=rows), patch.object(fast, "native", side_effect=lambda text: text), \
                    patch.object(fast, "container", side_effect=tableau):
                record = fast.measure(case, "contract", 1, {}, {}, "none")
                self.assertEqual(record["status"], status)
                self.assertEqual([c["path"] for c in record["checks"] if c["ok"] is False], failed)
                samples = record["observations"][0]["samples"]
                self.assertEqual(samples.get("wall"), [0.150, 0.152])
                self.assertEqual(samples.get("expand"), [0.001, 0.001])
                self.assertEqual(record["result"].get("expand_ms"), 0.001)


class RuntimeTimeouts(unittest.TestCase):
    def test_scope_cleanup_failure_cannot_pass_or_hide_a_primary_failure(self):
        primary = ValueError("original failure")
        for outcome, expected in ((0, 1), (7, 7), (subprocess.TimeoutExpired("example", 1), 124),
                                  (primary, None)):
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                with patch.object(fast, "SCRATCH", root), patch.object(fast, "FAST_DATA", root), \
                        patch.object(fast, "native_dirs", return_value={}), \
                        patch.object(fast, "native", side_effect=lambda text, dirs: text), \
                        patch.object(fast, "end_scope", side_effect=RuntimeError("owned scope remains")), \
                        patch.object(fast.subprocess, "run") as process:
                    if isinstance(outcome, BaseException):
                        process.side_effect = outcome
                    else:
                        process.return_value = SimpleNamespace(returncode=outcome, stdout="answer", stderr="")
                    if expected is None:
                        with self.assertRaises(ValueError) as raised:
                            fast.process("cleanup-contract", 2, ["example"], timeout=1)
                        self.assertIs(raised.exception, primary)
                    else:
                        code, _, error, _ = fast.process("cleanup-contract", 2, ["example"], timeout=1)
                        self.assertEqual(code, expected)
                        self.assertIn("owned scope remains", error)

    def test_limits_reach_docker_and_native_subprocesses(self):
        for runtime in ("docker", "native"):
            for timeout in (1800, None):
                with self.subTest(runtime=runtime, timeout=timeout), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    done = SimpleNamespace(returncode=0, stdout="", stderr="")
                    with patch.object(fast, "RUNTIME", runtime), patch.object(fast, "SCRATCH", root), \
                            patch.object(fast, "FAST_DATA", root), patch.object(fast, "native_dirs", return_value={}), \
                            patch.object(fast, "native", side_effect=lambda text, dirs: text), \
                            patch.object(fast, "end_scope"), patch.object(fast, "docker", return_value=done) as docker, \
                            patch.object(fast, "pinned", side_effect=lambda tag: tag), \
                            patch.object(fast, "AnonKernelSampler", lambda where, **_: SimpleNamespace(
                                start=lambda: None, stop=lambda: 1 << 20, thp={})), \
                            patch.object(fast.subprocess, "run", return_value=done) as process:
                        self.assertEqual(fast.container("contract", 2, ["example"], timeout=timeout)[0], 0)
                    run = docker if runtime == "docker" else process
                    self.assertEqual(run.call_args.kwargs["timeout"], timeout)

    def test_timeout_status_and_cleanup_survive_forwarding(self):
        for runtime in ("docker", "native"):
            with self.subTest(runtime=runtime), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                with patch.object(fast, "RUNTIME", runtime), patch.object(fast, "SCRATCH", root), \
                        patch.object(fast, "FAST_DATA", root), patch.object(fast, "native_dirs", return_value={}), \
                        patch.object(fast, "native", side_effect=lambda text, dirs: text), \
                        patch.object(fast, "end_scope") as end, patch.object(fast, "pinned", side_effect=lambda tag: tag), \
                        patch.object(fast, "docker", side_effect=[subprocess.TimeoutExpired("example", 1800), None]) as docker, \
                        patch.object(fast.subprocess, "run", side_effect=subprocess.TimeoutExpired("example", 1800)):
                    code, _, err, _ = fast.container("contract", 2, ["example"], timeout=1800)
                self.assertEqual(fast.classify_failure(code, err, {}), "timeout")
                self.assertIn("1800", err)
                if runtime == "native":
                    end.assert_called_once()
                else:
                    self.assertEqual(docker.call_args.args[0], ["rm", "-f", fast.ns.name("fast-contract", fast.ROOT)])


if __name__ == "__main__":
    unittest.main()
