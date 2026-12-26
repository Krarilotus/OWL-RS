"""NRESE against a comparator (suitekit/versus.py) and the standings (suitekit/standings.py):
answers before time, compare's rule for the verdict, licensed systems kept out.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import contextlib
import io
import itertools
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from suitekit import compare, report, standings, versus  # noqa: E402
from suitekit.schema import Result, Writer, read  # noqa: E402

READS = ("benches/",)


def receipt(directory: Path, systems, complete=True, settings=None, runs=3, **plan):
    """What the driver writes of an attempt at `c~plain` on SYSTEMS: its journal, before the work, and once the whole
    protocol ran, each cell's receipt with what it was to do."""
    path, attempt = directory / "manifest.json", uuid.uuid4().hex
    earlier = json.loads(path.read_text(encoding="utf-8"))["invocations"] if path.exists() else []
    cells = {f"fast/c~plain/{s}": {"attempt": attempt, "complete": True, "settings": settings or {},
                                   "protocol": {"runs": runs, "query_runs": 5}} for s in systems}
    with open(directory / "attempts.jsonl", "a", encoding="utf-8") as f:
        f.writelines(json.dumps({"cell": cell, "attempt": attempt}) + "\n" for cell in cells)
    plans = {cell: {"queries": ["q1", "q2"], "repeats": 5, "views": ["plain", "prompt"], "answers": "captured", **plan} for cell in cells}
    path.write_text(json.dumps({"invocations": [*earlier, {"dataset_sha256": {}, **({"cells": cells, "plans": plans} if complete else {})}]}), encoding="utf-8")


def rewrite(path: Path, change):
    """A result file with CHANGE made to each row; None takes a row out."""
    rows = [r for r in map(change, read(path)) if r]
    path.unlink()
    writer = Writer(path)
    for r in rows:
        writer.write(Result(**r))


def run(directory: Path, times: dict[str, dict[str, float]], wrong: tuple = (), publish=None, prompt=None, plans=None):
    """A suite run of tier `c~plain`: per system and query a latency (three runs of five); `prompt`: the same as a client
    that acknowledges at once saw it, in prompt.csv, each system's receipt beside it (`plans`: what a system's says else)."""
    if prompt:
        run(directory, prompt)
        (directory / "answers.json").rename(directory / "prompt-answers.json")
        rows = [r for r in read(directory / "results.csv") if r["task"] == "query"]
        (directory / "results.csv").unlink()
        writer = Writer(directory / "prompt.csv")
        for r in rows:
            writer.write(Result(**r))
        for system, queries in times.items():
            receipt(directory, [system], **{"queries": sorted(queries), **(plans or {}).get(system, {})})
    writer = Writer(directory / "results.csv")
    for system, queries in times.items():
        for n in (1, 2, 3):
            base = dict(date="d", host="h", runtime="docker", system=system, version="-",
                        publish=(publish or {}).get(system, "free"), workload="fast", tier="c~plain",
                        regime="none", run=n, cache="off" if system == "nrese" else "-")
            writer.write(Result(**base, task="load", ms=1000.0 if system == "nrese" else 2000.0, note="load time: all"))
            for query, ms in queries.items():
                for repeat in range(1, 6):
                    writer.write(Result(**base, task="query", item=query, repeat=repeat, ms=ms * (1 + repeat / 100),
                                        rows=1))
    verdicts = [{"workload": "fast", "tier": "c~plain", "regime": "none", "query": f"{q}.rq", "system": s,
                 "verdict": "wrong" if (q, s) in wrong else "ok", "note": ""}
                for s, queries in times.items() for q in queries]
    (directory / "answers.json").write_text(json.dumps({"verdicts": verdicts}), encoding="utf-8")


class Versus(unittest.TestCase):
    def entries(self, times, **options):
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), times, **options)
            return {e["system"]: e for e in versus.versus(Path(tmp), {"c": "qlever"})}

    def test_faster_beyond_the_threshold_is_a_win_slower_a_loss_close_a_tie(self):
        found = self.entries({"nrese": {"q1": 10, "q2": 20}, "qlever": {"q1": 40, "q2": 80},
                              "jena": {"q1": 5, "q2": 10}, "oxigraph": {"q1": 10.5, "q2": 20.5}})
        self.assertEqual(found["qlever"]["verdict"], "win")
        self.assertAlmostEqual(found["qlever"]["time"]["ratio"], 0.25, places=2)
        self.assertEqual(found["jena"]["verdict"], "loss")
        self.assertEqual(found["oxigraph"]["verdict"], "tie")
        self.assertEqual(found["qlever"]["home_turf"], "qlever")
        self.assertEqual(found["qlever"]["load"], 0.5)

    def test_the_verdict_is_the_client_s_that_acknowledges_at_once(self):
        """A store that sends a small answer in two pieces waits about 40 ms for a plain client's acknowledgement: the
        time of the wait is no engine's. The plain client's times stand beside the verdict, without one of their own."""
        plain, prompt = {"nrese": {"q1": 10}, "qlever": {"q1": 44}}, {"nrese": {"q1": 10}, "qlever": {"q1": 2}}
        found = self.entries(plain, prompt=prompt)["qlever"]
        self.assertEqual((found["verdict"], found["time"]["their_ms"]), ("loss", 2.06))
        self.assertEqual(found["client"], "prompt")
        self.assertEqual(found["plain_client"], {"nrese_ms": 10.3, "their_ms": 45.32})
        self.assertEqual(found["load"], 0.5)

    def test_no_reader_pools_or_compares_the_two_views(self):
        times = {"nrese": {"q1": 44}, "qlever": {"q1": 44}}
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), times, prompt={"nrese": {"q1": 2}, "qlever": {"q1": 2}})
            plain, prompt = str(Path(tmp) / "results.csv"), str(Path(tmp) / "prompt.csv")
            for main, argv in ((report.main, [plain, prompt]), (compare.main, [plain, prompt]), (compare.main, [f"{plain},{prompt}", plain])):
                with self.subTest(argv), self.assertRaisesRegex(SystemExit, "two views"), contextlib.redirect_stdout(io.StringIO()):
                    main(argv)
            # Nobody compares two builds by that view; a plain one without answers says how it was checked.
            with self.assertRaisesRegex(SystemExit, "prompt.csv"), contextlib.redirect_stdout(io.StringIO()):
                compare.main([prompt, prompt])
            (Path(tmp) / "answers.json").unlink()
            with contextlib.redirect_stdout(io.StringIO()) as shown:
                compare.main([plain, plain])
            self.assertIn("checked by counts only", shown.getvalue())
            for path, said in ((plain, "plain client"), (prompt, "acknowledging at once")):
                script = subprocess.run([sys.executable, "-B", str(Path(versus.__file__).parents[1] / "summarise.py"), path],
                                        capture_output=True, text=True, check=True).stdout
                with contextlib.redirect_stdout(io.StringIO()) as shown:
                    report.main([path])
                self.assertEqual([said in shown.getvalue(), said in script], [True, True])

    def test_an_answer_with_no_verdict_captured_is_never_timed(self):
        """versus.py's spec: "only queries both answered right are timed"; an answer nobody checked
        is `unchecked`. D16-1635: a case with no verdict captured, while another case of the same
        batch has some, was timed on answer counts alone and read as checked by answers.json. (A
        query missing from a recorded case is `missing`, untimed already; a run that recorded no
        answers at all is timed by its counts: test_summary.OneVerdictPerQuery, PR #56.)"""
        plain = {"nrese": {"q1": 10, "q2": 20}, "qlever": {"q1": 40, "q2": 80}}
        # Query ids a problem's text once split wrongly ("q 1"), and a query file named reason.rq,
        # which is a query, not a rule engine's materialisation.
        odd = {"nrese": {"q 1": 10, "reason": 20, "(reason)": 30}, "qlever": {"q 1": 40, "reason": 80, "(reason)": 90}}
        for times, kept, timed, checked, verdict, problem in (
                (plain, {"q1"}, "1/2", "answers.json", "win", "q2 missing"),  # q2 left out of a recorded case
                (plain, set(), "0/2", "none: no verdict captured", "no-verdict",  # another case's verdicts only
                 "q2 unchecked: no verdict captured"),
                (odd, set(), "0/3", "none: no verdict captured", "no-verdict", "reason unchecked: no verdict captured")):
            with self.subTest(queries=sorted(times["nrese"]), kept=sorted(kept)), tempfile.TemporaryDirectory() as tmp:
                run(Path(tmp), times)
                answers = Path(tmp) / "answers.json"
                every = json.loads(answers.read_text(encoding="utf-8"))["verdicts"]
                other_case = [{**v, "tier": "d~plain"} for v in every]
                answers.write_text(json.dumps({"verdicts": [v for v in every if v["query"][:-3] in kept] + other_case}),
                                   encoding="utf-8")
                found = {e["system"]: e for e in versus.versus(Path(tmp), {"c": "qlever"})}["qlever"]
                self.assertEqual(found["timed"], timed)
                self.assertEqual(found["checked"], checked)
                self.assertEqual(found["verdict"], verdict)
                self.assertIn(problem, found["answers"])

    def test_a_rule_engine_s_failed_materialisation_is_never_timed(self):
        """versus.py's spec: for a rule engine, `reason` (its materialisation) is timed only where it
        ran and its relation counts passed. One failed run of NRESE's leaves nothing to time."""
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system, statuses in (("nrese", ("ok", "failed", "ok")), ("nemo", ("ok", "ok", "ok"))):
                for n, state in enumerate(statuses, start=1):
                    base = dict(date="d", host="h", runtime="native", system=system, version="-", publish="free",
                                workload="fast", tier="c~plain", regime="none", run=n)
                    writer.write(Result(**base, task="reason", status=state, ms=10.0 if system == "nrese" else 40.0))
                    writer.write(Result(**base, task="count", item="count:r", status="ok"))
            found = {e["system"]: e for e in versus.versus(Path(tmp))}["nemo"]
        self.assertEqual((found["timed"], found["verdict"]), ("0/1", "no-verdict"))
        self.assertIn("reason failed (nrese)", found["answers"])

    def test_a_query_id_holding_a_nul_is_refused(self):
        """No driver writes a NUL into a query id; a results.csv that holds one is malformed, and
        would pass for the materialisation's key (versus.REASON): refused, never read."""
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), {"nrese": {versus.REASON: 10}, "qlever": {versus.REASON: 40}})
            with self.assertRaises(ValueError):
                versus.versus(Path(tmp))

    def test_a_wrong_answer_is_never_timed(self):
        found = self.entries({"nrese": {"q1": 10, "q2": 20}, "qlever": {"q1": 40, "q2": 1}},
                             wrong=(("q2", "qlever"),))
        self.assertIn("q2.rq wrong (qlever)".replace(".rq", ""), found["qlever"]["answers"].replace(".rq", ""))
        self.assertEqual(found["qlever"]["timed"], "1/2")
        self.assertEqual(found["qlever"]["verdict"], "win")


# Every word an answer can be judged with, by its name: one the code no longer knows is still tried.
VERDICTS = ("ok", "reference", "integer-type", "wrong", "deviates", "unqualified", "incomplete", "unsupported", "unchecked", "missing")


def ahead_by(who: str, tie: bool = False) -> dict:
    return {s: {q: 1 if s == who or tie else 40 for q in ("q1", "q2")} for s in ("nrese", "qlever")}


def answer(who: str, verdict: str | None, note: str = ""):
    """The timed server's own answer of WHO to q2 judged VERDICT; None: nobody judged it."""
    def change(d: Path):
        path = d / "prompt-answers.json"
        kept = [v if (v["system"], v["query"]) != (who, "q2.rq") else verdict and {**v, "verdict": verdict, "note": note}
                for v in json.loads(path.read_text(encoding="utf-8"))["verdicts"]]
        path.write_text(json.dumps({"verdicts": [v for v in kept if v]}), encoding="utf-8")
    return change


def rows(who: str, change, item: str = "q2"):
    return lambda d: rewrite(d / "prompt.csv", lambda r: change(r) if (r["system"], r["item"]) == (who, item) else r)


def timed_out(r):
    return {**r, "status": "timeout", "ms": "", "rows": ""} if r["repeat"] == "1" else None


class Lead(unittest.TestCase):
    """Spec: a lead is claimed only where every one of versus.py's seven conditions is shown; anything else gives none."""

    def entry(self, times, change=None, plans=None):
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), times, prompt=times, plans=plans)
            (found,) = versus.versus(change and change(Path(tmp)) or Path(tmp))
        return found

    def test_one_condition_broken_leaves_no_lead(self):
        for ahead, behind in (("nrese", "qlever"), ("qlever", "nrese")):
            both = lambda **plan: {ahead: plan, behind: plan}
            of = lambda **plan: {behind: plan}
            for what, change, plans, why in (
                    ("nothing", None, None, None),
                    ("1: a batch", lambda d: shutil.copytree(shutil.copytree(d, d / "batch" / "one"), d / "batch" / "two").parent, None, "each folder by itself"),
                    ("2: a second attempt, stopped", lambda d: receipt(d, [behind], complete=False), None, "attempt"),
                    ("2: a second attempt, whole", lambda d: receipt(d, [ahead]), None, "attempt"),
                    ("2: no journal", lambda d: (d / "attempts.jsonl").unlink(), None, "attempt"),
                    ("2: a side without a plan", None, {behind: {"complete": False}}, "attempt"),
                    ("3: other settings", None, of(settings={"QLEVER_SIMULTANEOUS_QUERIES": "16"}), "differ"),
                    ("3: another protocol", None, of(runs=4), "differ"),
                    ("3: another plan", None, of(queries=["q1", "q2", "q3"]), "differ"),
                    ("4: one side seen by the plain client alone", None, of(views=["plain"]), "acknowledges at once"),
                    ("5: counts only", None, both(answers="counts"), "counts only"),
                    ("5: no answer file", lambda d: (d / "prompt-answers.json").unlink(), None, "q1, q2"),
                    ("6: a planned query nobody asked", None, both(queries=["q1", "q2", "q3"]), "q3"),
                    ("6: an execution missing", rows(ahead, lambda r: None if r["repeat"] == "3" else r), None, "q2"),
                    ("6: an execution twice", rows(ahead, lambda r: {**r, "repeat": "1"} if r["repeat"] == "2" else r), None, "q2"),
                    ("6: ok without a time", rows(ahead, lambda r: {**r, "ms": ""} if r["repeat"] == "3" else r), None, "q2"),
                    ("6: the other side's gap isn't on record", rows(behind, lambda r: None if r["run"] == "3" else r), None, "q2"),
                    ("6: the other side timed out in one run of three", rows(behind, lambda r: timed_out(r) if r["run"] == "3" else r), None, "q2"),
                    ("6: the other side's server didn't start once", rows(
                        behind, lambda r: r if r["run"] != "1" else {**r, "item": "*", "status": "failed", "ms": "", "rows": ""}, "q1"), None, "q1"),
                    ("a time-out that hides a missing count", lambda d: (rows(ahead, lambda r: {**r, "rows": ""})(d), rows(behind, timed_out)(d))[0],
                     both(answers="counts"), "counts only"),
                    ("7: an answer deviates", answer(behind, "deviates"), None, "q2")):
                with self.subTest(what, ahead=ahead):
                    found = self.entry(ahead_by(ahead), change, plans)
                    verdict = {"nrese": "win", "qlever": "loss"}[ahead]
                    self.assertEqual((found.get("lead"), found["verdict"]), (False, "no-verdict") if why else (True, verdict))
                    self.assertEqual("time" in found, not why)
                    self.assertIn(why or "", found.get("why", ""))

    def test_a_lead_by_every_verdict_and_every_outcome_of_a_query_s_runs(self):
        """NRESE is ahead. It leads where its own query succeeded in all three runs and its answer is right, its integers in whatever
        integer type; where the other side's succeeded in all three and its answer is right too; or where the other side's failed or timed out in all three and
        its answer is incomplete or unsupported. Nothing else leads: where the answers differ, nobody does."""
        def leads(who, outcomes, verdict):
            if set(outcomes) == {"ok"}:
                return verdict in ("ok", "reference", "integer-type")
            return who == "qlever" and set(outcomes) <= {"failed", "timeout"} and verdict in ("incomplete", "unsupported")

        for who in ("nrese", "qlever"):
            for outcomes in itertools.product(("ok", "wrong", "failed", "timeout"), repeat=3):
                def ended(r):
                    status = outcomes[int(r["run"]) - 1]
                    if status in ("ok", "wrong"):
                        return {**r, "status": status}
                    return {**r, "status": status, "ms": "", "rows": ""} if r["repeat"] == "1" else None

                with tempfile.TemporaryDirectory() as tmp:
                    run(Path(tmp), ahead_by("nrese"), prompt=ahead_by("nrese"))
                    rows(who, ended)(Path(tmp))
                    judged = (Path(tmp) / "prompt-answers.json").read_text(encoding="utf-8")
                    for verdict in (*VERDICTS, "a verdict of no name here", None):
                        with self.subTest(of=who, outcomes=outcomes, verdict=verdict):
                            (Path(tmp) / "prompt-answers.json").write_text(judged, encoding="utf-8")
                            answer(who, verdict)(Path(tmp))
                            self.assertEqual(versus.versus(Path(tmp))[0]["lead"], leads(who, outcomes, verdict))

    def test_answers_that_differ_are_all_a_pair_shows(self):
        for ahead, wrong in itertools.product(("nrese", "qlever"), repeat=2):
            with self.subTest(ahead=ahead, wrong=wrong):
                entry = self.entry(ahead_by(ahead), answer(wrong, "wrong"))
                self.assertEqual((entry["verdict"], entry["lead"], "time" in entry, entry["why"]), ("no-verdict", False, False, f"answers differ: q2 ({wrong})"))
                text = standings.render([{"id": "r", "started": "2026-12-23", "versus": [entry]}], {"nrese": {}, "qlever": {}}, Path("."))
                self.assertIn(f"| q2 wrong ({wrong}) | 1/2 | - | **no-verdict** |", text)

    def test_a_tie_leads_nowhere_and_hides_no_missing_check(self):
        for change, verdict in ((None, "tie"), (answer("qlever", None), "no-verdict")):
            found = self.entry(ahead_by("nrese", tie=True), change)
            self.assertEqual((found.get("lead"), found["verdict"]), (False, verdict))

    def test_a_failed_retry_inherits_no_win(self):
        """NRESE alone first, once; then both, twice, and NRESE's first load fails: its rows of the two attempts together
        are one time for each planned execution."""
        def retried(d):
            for name in ("results.csv", "prompt.csv"):
                rewrite(d / name, lambda r: r if r["run"] != "3" else None)
            Writer(d / "results.csv").write(Result(**{**read(d / "results.csv")[0], "status": "failed", "ms": "", "run": "1"}))
            receipt(d, ["nrese"], runs=2, answers="counts")
        plans = {"nrese": {"runs": 1, "answers": "counts"}, "qlever": {"runs": 2, "answers": "counts"}}
        found = self.entry(ahead_by("nrese"), retried, plans)
        self.assertEqual((found.get("lead"), found["verdict"]), (False, "no-verdict"))

    def test_another_folder_supplies_no_missing_check(self):
        times = ahead_by("nrese")
        with tempfile.TemporaryDirectory() as tmp:
            for name in ("stopped", "whole"):
                (Path(tmp) / name).mkdir()
                run(Path(tmp) / name, times, prompt=times)
            (Path(tmp) / "stopped" / "prompt-answers.json").unlink()
            self.assertEqual([versus.versus(d)[0]["verdict"] for d in (Path(tmp), Path(tmp) / "stopped", Path(tmp) / "whole")],
                             ["no-verdict", "no-verdict", "win"])

    def test_an_integer_type_that_differs_is_named_beside_the_lead(self):
        entry = self.entry(ahead_by("nrese"), answer("qlever", "integer-type", "xsd:int for xsd:integer"))
        self.assertEqual((entry["lead"], entry["timed"], entry["answers"]), (True, "2/2", "ok"))
        text = standings.render([{"id": "r", "started": "2026-12-23", "versus": [entry]}], {"nrese": {}, "qlever": {}}, Path("."))
        self.assertEqual(["**win** (xsd:int for xsd:integer: qlever) |" in text, "| 1 / 0 / 0 |" in text], [True, True])
        self.assertIn("with converted integers: qlever 1 of 1.", text.split("## Home turf")[0])
        plain = standings.render([{"id": "r", "started": "2026-12-23", "versus": [self.entry(ahead_by("nrese"))]}], {"nrese": {}, "qlever": {}}, Path("."))
        self.assertNotIn("with converted integers", plain)

    def test_a_stopped_attempt_gives_no_verdict_with_or_without_a_plan(self):
        """A run killed after its last warm-up has rows but no receipt, so no plan either. One whose receipts are from
        before the plans is judged as it was."""
        for complete, verdict in ((True, "win"), (False, "no-verdict")):
            with self.subTest(complete=complete), tempfile.TemporaryDirectory() as tmp:
                run(Path(tmp), ahead_by("nrese"))
                receipt(Path(tmp), ["nrese", "qlever"], complete=complete)
                manifest = json.loads((Path(tmp) / "manifest.json").read_text(encoding="utf-8"))
                manifest["invocations"][0].pop("plans", None)
                (Path(tmp) / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
                (found,) = versus.versus(Path(tmp))
                self.assertEqual((found["verdict"], found["lead"], "time" in found), (verdict, False, complete))
                self.assertEqual("did not run its whole protocol (nrese)" in found.get("why", ""), not complete)

    def test_the_standings_count_nothing_but_a_lead(self):
        """A record from before the plans is judged as it was and says so; a rule engine's materialisation has no plan; an
        entry stored without the field claims nothing, whoever's client its verdict names."""
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), ahead_by("nrese"))
            (old,) = versus.versus(Path(tmp))
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system, ms in (("nrese", 1.0), ("qlever", 10.0)):
                writer.write(Result(date="d", host="h", runtime="native", system=system, version="-", publish="free", workload="fast",
                                    tier="c~plain", regime="none", run=1, task="reason", ms=ms))
            (rules,) = versus.versus(Path(tmp))
        whole = self.entry(ahead_by("nrese"))
        stored = {k: v for k, v in whole.items() if k != "lead"}
        for entry, cell, summary in ((whole, "| **win** |", "| 1 / 0 / 0 |"), (old, "| **win** (plain client, no receipt) |", "| 0 / 0 / 1 |"),
                                     (rules, "| **win** (no receipt) |", "| 0 / 0 / 1 |"), (stored, "| **win** (no lead) |", "| 0 / 0 / 1 |")):
            with self.subTest(entry=entry):
                self.assertEqual(entry["verdict"], "win")
                text = standings.render([{"id": "r", "started": "2026-12-23", "versus": [entry]}], {"nrese": {}, "qlever": {"runs": ["docker"]}}, Path("."))
                self.assertIn(cell, text)
                self.assertIn(summary, text)


class Standings(unittest.TestCase):
    def test_the_newest_comparison_shows_and_a_licensed_system_only_that_it_ran(self):
        entry = {"case": "c", "semantics": "plain", "system": "qlever", "home_turf": "qlever", "answers": "ok",
                 "timed": "2/2", "client": "prompt", "verdict": "win", "lead": True, "time": {"ratio": 0.25, "ci": [0.2, 0.3]}}
        records = [
            {"id": "old", "started": "2026-10-01", "host": "shared-a", "commit": "a", "versus": [{**entry, "verdict": "loss"}]},
            {"id": "new", "started": "2026-10-10", "host": "shared-a", "commit": "b", "versus": [entry],
             "pairs": [{"system": "graphdb", "outcome": "restricted"}]},
        ]
        systems = {"nrese": {}, "qlever": {"publish": "free"}, "graphdb": {"publish": "permission"}, "jena": {}}
        text = standings.render(records, systems, Path("."))
        self.assertIn("| qlever | 1 / 0 / 0 | 1 / 0 / 0 | 0 |", text)
        self.assertIn("c ★", text)
        self.assertNotIn("loss", text.split("## qlever")[1])
        self.assertIn("| graphdb | restricted | restricted | - | ran in 1 runs; results stay local |", text)
        self.assertIn("| jena | - | - | - | not measured yet |", text)

    def test_a_result_from_before_the_reset_is_marked_never_shown_as_current(self):
        """STATUS and STANDINGS once showed 12 Oct's results with nothing saying
        they measured an engine engine-v2 no longer continues (the reset of 25 Oct 2026)."""
        entry = {"case": "c", "semantics": "plain", "system": "qlever", "answers": "ok", "timed": "2/2",
                 "verdict": "win", "time": {"ratio": 0.25, "ci": [0.2, 0.3]}}
        systems = {"nrese": {}, "qlever": {"publish": "free"}}
        for started, marked in (("2026-10-24T23:59", True), ("2026-10-25T00:00", False), ("", True)):
            with self.subTest(started=started):
                record = {"id": "r", "started": started, "host": "h", "commit": "a", "versus": [entry]}
                self.assertEqual(standings.pre_reset(record), marked)
                text = standings.render([record], systems, Path("."))
                summary, comparisons = text.split("## Home turf")[0], text.split("## qlever")[1]
                rows = [line for line in summary.splitlines() if line.startswith("| qlever |")] + \
                       [line for line in comparisons.splitlines() if line.startswith("| c |")]
                self.assertEqual([line.rstrip(" |").endswith("†") for line in rows], [marked, marked], rows)

    def test_every_contender_shows_its_home_turf_or_is_a_listed_gap(self):
        """The owner's bar, "Beat each competitor on its home turf": per contender its home-turf cases,
        whether they can run here, its newest verdict (marked before the reset); none is a gap, named."""
        entry = {"case": "c", "semantics": "plain", "system": "qlever", "answers": "ok", "timed": "2/2",
                 "client": "prompt", "verdict": "win", "lead": True, "time": {"ratio": 0.25, "ci": [0.2, 0.3]}}
        systems = {"nrese": {}, "qlever": {"publish": "free", "runs": ["docker"]},
                   "graphdb": {"publish": "permission", "runs": ["docker"]},
                   "rdfox": {"publish": "permission", "refused": "no licence"}, "jena": {"publish": "free", "runs": ["docker"]}}
        catalog = [{"name": "c", "home_turf": "qlever", "cap_gb": 6, "check": {"x": 1}},
                   {"name": "huge", "home_turf": "jena", "cap_gb": 64, "check": {"x": 1}}]
        rows = standings.home_turf([{"id": "r", "started": "2026-10-10", "versus": [entry]}], systems, catalog)
        by = {line.split(" | ")[0].lstrip("| "): line for line in rows if line.startswith("| ") and "---" not in line}
        self.assertIn("c: win 2026-10-10†", by["qlever"])
        self.assertIn("huge needs 64 GB", by["jena"])
        self.assertIn("gap: none defined", by["graphdb"])
        self.assertIn("licensed", by["graphdb"])
        self.assertIn("refused", by["rdfox"])
        self.assertIn("Gaps, no home-turf case defined (2 of 4): graphdb, rdfox.", rows)


class Refused(unittest.TestCase):
    def test_a_refused_system_shows_its_published_numbers_apart_never_as_measured(self):
        systems = {"nrese": {}, "rdfox": {"publish": "permission", "refused": "no evaluation licence"}}
        entry = {"system": "rdfox", "benchmark": "claros", "tier": "l", "metric": "materialisation", "value": 1.0,
                 "unit": "s", "hardware": "the paper's machine", "source": "a paper", "date": "2021"}
        from unittest.mock import patch
        from suitekit import reported
        with patch.object(reported, "load", lambda: [entry]):
            text = standings.render([], systems, Path("."))
        self.assertIn("| rdfox | refused | refused | - | no evaluation licence; 1 published numbers below |", text)
        self.assertIn("## rdfox: reported, not measured by us", text)
        self.assertIn("the paper's machine", text)
        self.assertEqual(reported.problems(systems, [{**entry, "hardware": ""}])[0][:22], "reported.toml entry 1:")



class Batch(unittest.TestCase):
    """A queue job's chunks, one system each, pooled: the comparator's chunk pairs with NRESE's,
    and the answers are classified together (the reference answered in another chunk)."""

    def test_chunks_of_a_job_are_one_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            batch = Path(tmp)
            for system, ms in (("qlever", 40), ("nrese", 10)):
                (batch / f"r1-{system}").mkdir()
                run(batch / f"r1-{system}", {system: {"q1": ms, "q2": ms * 2}})
            found = {e["system"]: e for e in versus.versus(batch, {"c": "qlever"})}
        self.assertEqual(found["qlever"]["verdict"], "win")
        self.assertEqual(found["qlever"]["timed"], "2/2")


if __name__ == "__main__":
    unittest.main()
