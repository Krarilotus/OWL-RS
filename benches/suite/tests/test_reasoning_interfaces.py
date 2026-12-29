"""The reasoning kits in the framework: the `driver` plan kind, regime `custom`, relation
counts (`count:REL`) checked before the materialisation is timed, reported rows in the
standings, and a timed step only inside the quiet slot.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/reasoning/datalog"))

import datalog  # noqa: E402
from suitekit import quiet, reported, versus, workloads  # noqa: E402
from suitekit.driver import Suite  # noqa: E402
from suitekit.runtime import Measured  # noqa: E402
from suitekit.schema import Result, Writer, read  # noqa: E402

READS = ("benches/",)


def row(system, run, task, **fields):
    return Result(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                  workload="claros", tier="l", regime="custom", run=run, task=task, **fields)


class DriverKind(unittest.TestCase):
    def test_the_kits_rows_join_the_run_and_a_silent_kit_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            results = Path(tmp)
            writes = ("import csv, pathlib, sys; from suitekit.schema import Result, Writer; "
                      "Writer(pathlib.Path(sys.argv[1]) / 'results.csv').write(Result(date='d', host='h', "
                      "runtime='docker', system='souffle', version='-', publish='free', workload='claros', tier='l', "
                      "regime='custom', run=1, task='reason', ms=5.0))")
            plan = workloads.Plan("claros", "l", kind="driver",
                                  driver=[[sys.executable, "-c", f"import sys; sys.path.insert(0, 'benches/suite'); {writes}",
                                           "{results}/timed"]])
            suite = SimpleNamespace(results=results, stamp="s", date="d", host="h", say=lambda *a: None, written=[],
                                    args=SimpleNamespace(dry_run=False, runs=3), root=ROOT, publish=lambda k: "free")
            suite.writer = Writer(results / "results.csv")
            suite.host_command = lambda command, log=None, **kw: Suite.host_command(suite, command, log, **kw)
            suite.emit = lambda base, **fields: Suite.emit(suite, base, **fields)
            (results / "driver/claros-l/timed").mkdir(parents=True)
            Suite.driver(suite, plan, ["souffle"])
            rows = read(results / "results.csv")
            self.assertEqual([(r["system"], r["task"], r["regime"]) for r in rows], [("souffle", "reason", "custom")])
            # A kit that writes nothing leaves a failed row per system, not silence.
            plan.driver = [[sys.executable, "-c", "pass"]]
            plan.tier = "le"
            Suite.driver(suite, plan, ["souffle", "nrese"])
            failed = [r for r in read(results / "results.csv") if r["status"] == "failed"]
            self.assertEqual(sorted(r["system"] for r in failed), ["nrese", "souffle"])

    def test_a_second_run_into_the_same_results_imports_only_its_own_rows(self):
        """Spec: suitekit/schema.py, a row per measured step: a run's results.csv holds each
        run's rows once (kits append to their results.csv)."""
        with tempfile.TemporaryDirectory() as tmp:
            results = Path(tmp)
            writes = ("import pathlib, sys; from suitekit.schema import Result, Writer; "
                      "Writer(pathlib.Path(sys.argv[1]) / 'results.csv').write(Result(date='d', host='h', "
                      "runtime='docker', system='souffle', version='-', publish='free', workload='claros', tier='l', "
                      "regime='custom', run=1, task='reason', ms=5.0))")
            plan = workloads.Plan("claros", "l", kind="driver",
                                  driver=[[sys.executable, "-c", f"import sys; sys.path.insert(0, 'benches/suite'); {writes}",
                                           "{results}"]])
            for stamp in ("run-1", "run-2"):
                suite = SimpleNamespace(results=results, stamp=stamp, date="d", host="h", say=lambda *a: None,
                                        written=[], args=SimpleNamespace(dry_run=False, runs=1), root=ROOT,
                                        publish=lambda k: "free")
                suite.writer = Writer(results / "results.csv")
                suite.host_command = lambda command, log=None, suite=suite, **kw: Suite.host_command(suite, command, log, **kw)
                suite.emit = lambda base, suite=suite, **fields: Suite.emit(suite, base, **fields)
                Suite.driver(suite, plan, ["souffle"])
            self.assertEqual(len(read(results / "results.csv")), 2)

    def test_a_qualifying_run_gives_its_counts_and_no_time(self):
        """Two engines may both be `ok` and count differently, which only the kit sees and fails: a time of that run would
        be set beside the other's. A run that passed was untimed too, outside the machine's quiet slot."""
        writes = ("import pathlib, sys; sys.path.insert(0, 'benches/suite'); from suitekit.schema import Result, Writer; "
                  "[Writer(pathlib.Path(sys.argv[1]) / 'results.csv').write(Result(date='d', host='h', runtime='docker', system=s, version='-', "
                  "publish='free', workload='datalog-graphs', tier='g', regime='custom', run=1, task=task, item=item, ms=ms, rows=rows)) "
                  "for s, n in (('nrese', 5), ('vlog', 4)) for task, item, ms, rows in "
                  "(('load', '', 9.0, ''), ('reason', '', 7.0, n), ('count', 'count:Tc', '', n))]; sys.exit(int(sys.argv[2]))")
        for ends, timed in ((1, []), (0, [("load", "nrese"), ("load", "vlog"), ("reason", "nrese"), ("reason", "vlog")])):
            with self.subTest(qualifying_run_ends=ends), tempfile.TemporaryDirectory() as tmp:
                results = Path(tmp)
                plan = workloads.Plan("datalog-graphs", "g", kind="driver", driver=[
                    [sys.executable, "-c", writes, "{results}/qualify", str(ends)], [sys.executable, "-c", writes, "{results}/timed", "0"]])
                suite = SimpleNamespace(results=results, stamp="run-1", date="d", host="h", say=lambda *a: None, written=[],
                                        args=SimpleNamespace(dry_run=False, runs=1), root=ROOT, publish=lambda k: "free")
                suite.writer = Writer(results / "results.csv")
                suite.host_command = lambda command, log=None, suite=suite, **kw: Suite.host_command(suite, command, log, **kw)
                suite.emit = lambda base, suite=suite, **fields: Suite.emit(suite, base, **fields)
                Suite.driver(suite, plan, ["nrese", "vlog"])
                rows = read(results / "results.csv")
                self.assertEqual(sorted((r["task"], r["system"]) for r in rows if r["task"] in ("load", "reason")), timed)
                self.assertIn(("count:Tc", "4"), {(r["item"], r["rows"]) for r in rows})

    def test_a_wrong_total_of_a_qualifying_run_keeps_its_row_without_its_time(self):
        """Every relation's count can be right and the engine's own total not: the run fails, and its record has to say why."""
        writes = ("import pathlib, sys; sys.path.insert(0, 'benches/suite'); from suitekit.schema import Result, Writer; "
                  "Writer(pathlib.Path(sys.argv[1]) / 'results.csv').write(Result(date='d', host='h', runtime='docker', system='vlog', version='-', publish='free', "
                  "workload='datalog-graphs', tier='g', regime='custom', run=1, task='reason', status='wrong', ms=7.0, rows=4, note='derived 4, expected 5')); sys.exit(1)")
        with tempfile.TemporaryDirectory() as tmp:
            results = Path(tmp)
            suite = SimpleNamespace(results=results, stamp="run-1", date="d", host="h", say=lambda *a: None, written=[],
                                    args=SimpleNamespace(dry_run=False, runs=1), root=ROOT, publish=lambda k: "free", writer=Writer(results / "results.csv"))
            suite.host_command = lambda command, log=None, **kw: Suite.host_command(suite, command, log, **kw)
            suite.emit = lambda base, **fields: Suite.emit(suite, base, **fields)
            Suite.driver(suite, workloads.Plan("datalog-graphs", "g", kind="driver", driver=[[sys.executable, "-c", writes, "{results}/qualify"]]), ["vlog"])
            (row,) = [r for r in read(results / "results.csv") if r["task"] == "reason"]
        self.assertEqual((row["status"], row["ms"], row["note"]), ("wrong", "", "derived 4, expected 5"))

    def test_the_reasoning_workloads_have_driver_plans(self):
        plans = {name: workloads.plans(ROOT, name, None, {}) for name in ("claros", "datalog-graphs", "commit-latency")}
        for name, found in plans.items():
            with self.subTest(name=name):
                self.assertTrue(found and all(p.kind == "driver" and p.driver for p in found))
        claros = plans["claros"][0]
        # Qualify, untimed, before the timed step reads the qualified totals.
        self.assertIn("--qualify", claros.driver[1])
        self.assertIn("{results}/qualify/qualified.json", claros.driver[2])
        # The suite names every engine for every program: one that can't express it is a row, no failure.
        self.assertTrue(all("--able" in step for step in claros.driver[1:]))
        # lubm keeps its suite cycle; RDFox's programs on it go to the kit.
        self.assertEqual(workloads.plans(ROOT, "lubm", ["1"], {})[0].kind, "cycle")
        self.assertEqual(workloads.plans(ROOT, "lubm", ["rdfox-l-125"], {})[0].kind, "driver")


class Engines:
    """A runtime whose engines all derive three facts, each leaving them where the real one does: Soufflé's and FlowLog's
    printed sizes with FlowLog's timer, VLog's and GLog's stored relation."""
    __init__ = pin = cleanup = lambda *_: None

    def run(self, spec, log, timeout_s):
        work = next(Path(m.source) for m in spec.mounts if m.target == "/work")
        (work / "out" / "Tc.csv").write_text("1,2\n1,3\n2,3\n", encoding="utf-8")
        log.write_text("Tc\t3\n[size][Tc]  t=()  size=3\n12.5ms:\tDataflow assembled\n1.5s:\tDataflow executed\n", encoding="utf-8")
        return Measured(2000.0, None, 0)


class RuleKit(unittest.TestCase):
    """benches/reasoning/datalog/datalog.py run: answers before time, and no system asked for goes missing in silence."""
    CASES = {name: {"name": name, "program": f"programs/flowlog/{name}.dl", "data": "d"} for name in ("tc", "sg")}

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        for patched in (mock.patch.dict(os.environ, {"DATALOG_SCRATCH": str(self.root / "scratch"), "DATALOG_DATA": str(self.root)}),
                        mock.patch.object(datalog, "cases", return_value=self.CASES), mock.patch.object(datalog, "Manifest"),
                        mock.patch.object(datalog, "DockerRuntime", Engines), mock.patch.object(datalog.quiet, "wait_memory"),
                        mock.patch.object(datalog.quiet, "step", lambda *_, **__: contextlib.nullcontext())):
            patched.start()
            self.addCleanup(patched.stop)

    def kit(self, results, *options, case="tc"):
        said = io.StringIO()
        with contextlib.redirect_stdout(said), self.assertRaises(SystemExit) as end:
            datalog.main(["run", "--cases", case, "--runs", "1", "--results", str(self.root / results), *options])
        return end.exception.code, read(self.root / results / "results.csv"), said.getvalue().splitlines()[-1]

    def test_every_engine_that_qualified_is_timed(self):
        for system in ("souffle", "vlog", "glog", "flowlog"):
            with self.subTest(system):
                self.assertEqual(self.kit(f"{system}-q", "--systems", system, "--qualify")[0], 0)
                totals = self.root / f"{system}-q" / "qualified.json"
                self.assertEqual(json.loads(totals.read_text(encoding="utf-8")), {f"tc/{system}": 3})
                code, rows, _ = self.kit(system, "--systems", system, "--qualified", str(totals))
                self.assertEqual((code, [(r["task"], r["status"]) for r in rows]), (0, [("load", "ok"), ("reason", "ok")]))
        # FlowLog's timer starts before it reads its data: no time of its reasoning alone, as Soufflé has none.
        self.assertEqual([r["ms"] for r in rows], ["2000.00", ""])

    def test_two_engines_that_count_a_relation_differently_fail_the_run_and_none_is_called_right(self):
        """Two of three can share a mistake: every engine's count is named, and none of the three keeps a total to be timed by."""
        def short(engines, spec, log, timeout_s, run=Engines.run):
            measured = run(engines, spec, log, timeout_s)
            if "vlog" in spec.image:
                next(Path(m.source) for m in spec.mounts if m.target == "/work").joinpath("out/Tc.csv").write_text("1,2\n1,3\n", encoding="utf-8")
            return measured
        with mock.patch.object(Engines, "run", short):
            code, rows, last = self.kit("differ", "--systems", "souffle,vlog,flowlog", "--qualify")
            self.assertEqual((code, {r["status"] for r in rows}), (1, {"ok"}))
            self.assertRegex(last, "counted differently: Tc on tc: souffle 3, vlog 2, flowlog 3")
            self.assertEqual(json.loads((self.root / "differ/qualified.json").read_text(encoding="utf-8")), {})
            # One at a time into the same results: the second is held against the first.
            self.assertEqual(self.kit("one-by-one", "--systems", "souffle", "--qualify")[0], 0)
            self.assertEqual(self.kit("one-by-one", "--systems", "vlog", "--qualify")[0], 1)

    def test_a_system_without_a_checked_total_fails_the_run_by_name(self):
        totals = self.root / "qualified.json"
        totals.write_text('{"tc/souffle": 3}', encoding="utf-8")
        for able in ((), ("--able",)):
            code, rows, last = self.kit(f"r{len(able)}", "--systems", "souffle,vlog", "--qualified", str(totals), *able)
            self.assertEqual((code, {(r["system"], r["status"]) for r in rows}), (1, {("souffle", "ok"), ("vlog", "skipped")}))
            self.assertRegex(last, "vlog on tc: not qualified")

    def test_a_system_asked_for_that_can_t_run_the_program_fails_the_run_by_name(self):
        code, rows, last = self.kit("asked", "--systems", "vlog", "--qualify", case="sg")
        self.assertEqual((code, [r["status"] for r in rows]), (1, ["skipped"]))
        self.assertRegex(last, "vlog on sg: not expressible")
        with mock.patch.dict(self.CASES["tc"], systems=["nrese"]):
            self.assertRegex(self.kit("left-out", "--systems", "vlog", "--qualify")[2], "vlog on tc: ")
        # Asked for whatever can run it, as the suite does: the reason in its row, the run whole.
        code, rows, _ = self.kit("able", "--systems", "vlog", "--able", "--qualify", case="sg")
        self.assertEqual((code, [r["status"] for r in rows]), (0, ["skipped"]))


class ReasonVerdict(unittest.TestCase):
    def entries(self, nrese_counts="ok"):
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system, ms in (("nrese", 100.0), ("souffle", 400.0)):
                for run in (1, 2, 3):
                    writer.write(row(system, run, "reason", ms=ms * (1 + run / 100), rows=89))
                writer.write(row(system, 1, "count", item="count:sameAs", rows=5,
                                 status=nrese_counts if system == "nrese" else "ok"))
            return {e["system"]: e for e in versus.versus(Path(tmp))}

    def test_the_materialisation_is_timed_when_the_counts_passed(self):
        found = self.entries()
        self.assertEqual(found["souffle"]["verdict"], "win")
        self.assertEqual(found["souffle"]["timed"], "1/1")

    def test_a_failed_count_leaves_the_materialisation_untimed(self):
        found = self.entries("wrong")
        self.assertEqual(found["souffle"]["verdict"], "no-verdict")
        self.assertIn("count:sameAs wrong (nrese)", found["souffle"]["answers"])


class ReportedRows(unittest.TestCase):
    def test_a_kits_reported_rows_are_entries_with_their_hardware_and_source(self):
        entries = [e for e in reported.load() if e["system"] == "rdfox"]
        self.assertTrue(entries)
        for e in entries:
            self.assertTrue(e["hardware"] and e["source"] and e["date"])
        self.assertIn("timeout", {e["value"] for e in entries})


class QuietSlot(unittest.TestCase):
    def test_a_timed_step_runs_only_inside_the_slot(self):
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NRESE_QUIET_TOKEN", None)
            with self.assertRaises(RuntimeError):
                with quiet.step("timed", timed=True):
                    pass
            with quiet.step("untimed", timed=False):
                pass
            os.environ["NRESE_QUIET_TOKEN"] = "t"
            with quiet.step("timed", timed=True):
                pass

    def test_sizes(self):
        self.assertEqual(quiet.gib("28g"), 28.0)
        self.assertEqual(quiet.gib("512m"), 0.5)
        self.assertEqual(quiet.gib("0"), 0.0)


if __name__ == "__main__":
    unittest.main()
