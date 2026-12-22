"""What a comparison's record says (benches/fast/compete.py, compete.json): a statement for each comparator, or
exactly why there is none.

Spec: benches/PROTOCOL.md §2 (a time counts only when its answer has been checked), §3 (a system with a result cache
runs with it off and on, both reported) and §4 (independent repetitions, interleaved)."""
import contextlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "fast"))
import isolation  # noqa: E402,F401
import compete  # noqa: E402
import fast  # noqa: E402
from suitekit import driver, runtime, versus  # noqa: E402
from suitekit.adapters import Step  # noqa: E402
from suitekit.schema import Result, Writer, read  # noqa: E402
from suitekit.workloads import Plan  # noqa: E402

READS = ("benches/",)


def competed(case: dict, runs: int, run_case=None, docker=None) -> tuple[dict, list[list[str]]]:
    """`fast.py compete` on CASE alone: its entry in compete.json, and the argv of every suite run it starts. Nothing
    runs: NRESE's own runs are `run_case`'s records, its containers `docker`'s answers, a suite run leaves no rows."""
    done = subprocess.CompletedProcess([], 0, "", "")
    suites = []

    def launch(start, command, **kwargs):
        if any(str(part).endswith("suite.py") for part in command):
            suites.append(command)
        return done

    args = SimpleNamespace(cases=case["name"], areas=None, systems=None, runs=runs, licensed=False, merge=False,
                           counts_only=False)
    with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as patched:
        root = Path(tmp).resolve()
        for target, name, value in (
                (fast, "load_cases", lambda: [case]), (fast, "ensure_data", lambda spec: {}),
                (fast.manifest, "git", lambda root: {}),
                (fast, "pin_images", lambda tags: None), (fast, "pinned", lambda tag: tag),
                (fast, "quiet_slot", lambda what: contextlib.nullcontext({})), (fast, "SCRATCH", root / "scratch"),
                (fast, "run_case", run_case), (fast, "docker", docker or (lambda argv, **kwargs: done)),
                (fast.hosts, "launch", launch), (compete, "results_home", lambda: root)):
            patched.enter_context(patch.object(target, name, value))
        (root / "scratch").mkdir()
        compete.compete(args)
        report = json.loads(next(root.glob("*/compete.json")).read_text(encoding="utf-8"))
    return report["cases"][case["name"]], suites


class FailedStart(unittest.TestCase):
    def test_a_container_docker_refuses_to_start_keeps_docker_s_whole_error(self):
        # A store's load failed at every start and its record held the head of the command line, cut, so the
        # cause was lost. The whole error, and never the command: it carries the container's environment.
        why = ("docker: Error response from daemon: failed to create task for container: " + "the reason, at length; " * 20
               + "no space left on device")

        def docker(argv, check=False, text=False, **kwargs):
            if check:
                raise subprocess.CalledProcessError(125, argv, stderr=why if text else why.encode())
            return subprocess.CompletedProcess(argv, 125, "" if text else b"", why if text else why.encode())

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            suite = driver.Suite(driver.arguments(["--runtime", "process", "--data", tmp, "--results", str(root / "r")]),
                                 {}, {}, root)
            suite.say = Mock()
            suite.runtime = rt = runtime.DockerRuntime(suite.scratch, 1, echo=Mock())
            rt.by_id = False  # images by tag: the pins are test_job_namespace's
            spec = runtime.Spec("loader", "image", ["load"], {"PASSWORD": "never-log-this"})
            system = SimpleNamespace(load=lambda ctx, *_: Step(rt.run(spec, ctx.logs / "load.log", 5)),
                                     stop=lambda ctx: None)
            with patch.object(rt, "new_store", return_value="store"), patch.object(rt, "names", return_value=[]), \
                    patch.object(runtime, "run_quiet", return_value=subprocess.CompletedProcess([], 0, "", "")), \
                    patch.object(runtime.subprocess, "run", side_effect=docker):
                suite.cycle(Plan("fast", "case~plain"), "jena", system, "none", 1)
            rows = read(suite.results / "results.csv")
        notes = compete.summarise_suite(rows)["jena"]["notes"]
        self.assertEqual(len(notes), 1, notes)
        self.assertIn(why, notes[0])
        self.assertNotIn("never-log-this", notes[0])


class CacheModes(unittest.TestCase):
    def test_every_suite_run_measures_the_result_caches_off_then_on(self):
        # PROTOCOL.md section 3: a system with a result cache runs twice, off, then on after a restart. The driver
        # does so for each system that has one when it is asked for both modes.
        case = {"name": "lookups", "semantics": "none", "data": "social people=10", "queries": "lookups", "cap_gb": 4,
                "tracks": {"defaults": {}, "best": {"QLEVER_SIMULTANEOUS_QUERIES": "16"}},
                "systems": ["qlever:plain", "oxigraph:plain"]}
        _, suites = competed(case, 3)
        self.assertEqual([driver.arguments(argv[argv.index("run") + 1:]).cache for argv in suites], [["off", "on"]] * 2)

    def test_memory_is_compared_in_the_cache_mode_the_times_are(self):
        # versus.py: cache modes are compared like with like, NRESE's off against a system without a cache. The peak
        # of the server that filled its result cache is another mode's.
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system, peaks in (("nrese", {"off": 300, "on": 900}), ("oxigraph", {"-": 600})):
                base = dict(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                            workload="fast", tier="c~plain", regime="none", run=1)
                writer.write(Result(**base, task="load", ms=1000.0))
                for cache, peak in peaks.items():
                    writer.write(Result(**base, cache=cache, task="query", item="q1", repeat=1, ms=10.0, rows=1))
                    writer.write(Result(**base, cache=cache, task="serve", peak_mib=peak, memory_kind="anon-kernel"))
            (entry,) = versus.versus(Path(tmp))
        self.assertEqual(entry["memory"]["ratio"], 0.5)


if __name__ == "__main__":
    unittest.main()
