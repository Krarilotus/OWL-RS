"""NRESE against a comparator (suitekit/versus.py) and the standings (suitekit/standings.py):
answers before time, compare's rule for the verdict, licensed systems kept out.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import contextlib
import io
import json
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


def receipt(directory: Path, systems, complete=True, settings=None, **plan):
    """What the driver writes of an attempt at `c~plain` on SYSTEMS: its journal, before the work, and once the whole
    protocol ran, each cell's receipt with what it was to do."""
    path, attempt = directory / "manifest.json", uuid.uuid4().hex
    earlier = json.loads(path.read_text(encoding="utf-8"))["invocations"] if path.exists() else []
    cells = {f"fast/c~plain/{s}": {"attempt": attempt, "complete": True, "settings": settings or {},
                                   "protocol": {"runs": 3, "query_runs": 5}} for s in systems}
    with open(directory / "attempts.jsonl", "a", encoding="utf-8") as f:
        f.writelines(json.dumps({"cell": cell, "attempt": attempt}) + "\n" for cell in cells)
    plans = {cell: {"queries": ["q1", "q2"], "repeats": 5, "views": ["plain"], "answers": "captured", **plan} for cell in cells}
    path.write_text(json.dumps({"invocations": [*earlier, {"dataset_sha256": {}, **({"cells": cells, "plans": plans} if complete else {})}]}), encoding="utf-8")


def rewrite(path: Path, change):
    """A result file with CHANGE made to each row; None takes a row out."""
    rows = [r for r in map(change, read(path)) if r]
    path.unlink()
    writer = Writer(path)
    for r in rows:
        writer.write(Result(**r))


def run(directory: Path, times: dict[str, dict[str, float]], wrong: tuple = (), publish=None, prompt=None, refused=""):
    """A suite run of tier `c~plain`: per system and query a latency (three runs of five); `prompt`: the same as a client
    that acknowledges at once saw it, in prompt.csv, refused in the first run of the system `refused`."""
    if prompt:
        run(directory, prompt)
        (directory / "answers.json").rename(directory / "prompt-answers.json")
        rows = [r for r in read(directory / "results.csv") if r["task"] == "query"]
        (directory / "results.csv").unlink()
        receipt(directory, times, queries=sorted(next(iter(times.values()))), views=["plain", "prompt"])
        writer = Writer(directory / "prompt.csv")
        for r in rows:
            if (r["system"], r["run"]) != (refused, "1"):
                writer.write(Result(**r))
            elif (r["item"], r["repeat"]) == ("q1", "1"):
                writer.write(Result(**{**r, "item": "*", "repeat": "", "status": "failed", "ms": "", "rows": ""}))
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

    def test_a_pair_without_both_prompt_views_is_judged_as_the_plain_client_saw_it_and_says_so(self):
        plain = {"nrese": {"q1": 10}, "qlever": {"q1": 40}, "jena": {"q1": 40}}
        self.assertEqual([e["verdict"] for e in self.entries(plain).values()], ["win", "win"])
        # One side's view alone is never set against the other's plain times.
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), plain, prompt={"nrese": {"q1": 100}, "qlever": {"q1": 2}})
            receipt(Path(tmp), ["jena"], queries=["q1"])
            found = {e["system"]: e for e in versus.versus(Path(tmp))}
        self.assertEqual((found["jena"]["time"]["nrese_ms"], found["qlever"]["verdict"]), (10.3, "loss"))
        self.assertEqual((found["jena"]["client"], found["qlever"]["client"]), ("plain", "prompt"))

    def test_a_refused_prompt_view_leaves_no_verdict(self):
        times = {"nrese": {"q1": 10}, "qlever": {"q1": 40}}
        found = self.entries(times, prompt=times, refused="qlever")["qlever"]
        self.assertEqual(found["verdict"], "no-verdict")
        self.assertIn("run 1 was not measured (qlever)", found["why"])

    def test_only_a_whole_attempt_s_receipt_earns_a_verdict(self):
        times = {"nrese": {"q1": 1, "q2": 1}, "qlever": {"q1": 40, "q2": 40}}
        mine = lambda r, n: (r["system"], r["run"], r["item"]) == ("nrese", n, "q2")
        prompt = lambda change: lambda d: rewrite(d / "prompt.csv", change)

        def stopped_in_the_warm_up(d):
            rewrite(d / "prompt.csv", lambda r: None if r["system"] == "nrese" and r["run"] == "3" and (r["item"], r["repeat"]) != ("q1", "1")
                    else {**r, "repeat": "0"} if r["system"] == "nrese" and r["run"] == "3" else r)

        def wrong(d):
            record = json.loads((d / "prompt-answers.json").read_text(encoding="utf-8"))
            record["verdicts"] = [{**v, "verdict": "wrong"} if v["system"] == "nrese" else v for v in record["verdicts"]]
            (d / "prompt-answers.json").write_text(json.dumps(record), encoding="utf-8")

        def unanswered(d):
            for name in ("answers.json", "prompt-answers.json"):
                (d / name).unlink()

        def counted(rows):
            def of(d):
                unanswered(d)
                receipt(d, times, views=["plain", "prompt"], answers="counts")
                prompt(lambda r: {**r, "rows": rows(r)} if r["system"] == "nrese" else r)(d)
            return of

        for what, why, change in (
                ("nothing", None, lambda d: None), ("counts alone, equal", None, counted(lambda r: r["rows"])),
                ("stopped after the last run's warm-up", "did not run its whole protocol", lambda d: (
                    stopped_in_the_warm_up(d), receipt(d, times, complete=False))),
                ("such rows under a receipt", "5 of 30 planned executions", lambda d: prompt(lambda r: None if mine(r, "3") else r)(d)),
                ("a query no row names", "15 of 45 planned executions", lambda d: receipt(d, times, queries=["q1", "q2", "q3"], views=["plain", "prompt"])),
                ("an ok row without a time", "1 of 30 planned executions", prompt(lambda r: {**r, "ms": ""} if mine(r, "1") and r["repeat"] == "1" else r)),
                ("a retry stopped before its first load", "did not run its whole protocol", lambda d: receipt(d, times, complete=False)),
                ("two whole attempts in one directory", "30 of 30 planned executions", lambda d: (run(d, times, prompt=times))),
                ("stopped before the answer files", "unchecked", unanswered),
                ("a wrong answer of the timed server", "q1 wrong (nrese)", wrong),
                ("counts that differ", "q1 0 rows (nrese), 1 (qlever)", counted(lambda r: "0")),
                ("a count that is missing", "q1 no rows (nrese), 1 (qlever)", counted(lambda r: "")),
                ("counts that change", "q1 1/7 rows (nrese), 1 (qlever)", counted(lambda r: "7" if r["repeat"] == "2" else "1"))):
            with self.subTest(what), tempfile.TemporaryDirectory() as tmp:
                run(Path(tmp), times, prompt=times)
                change(Path(tmp))
                (found,) = versus.versus(Path(tmp))
                self.assertEqual(found["verdict"], "no-verdict" if why else "win")
                self.assertIn(why or "", found["answers"] + found.get("why", ""))

    def test_a_side_wins_only_with_a_time_for_every_planned_query(self):
        """A side's own time-outs keep it from winning, never the other; an answer nobody could check, or one of another
        datatype, keeps both from it."""
        times = {"nrese": {"q1": 1, "q2": 1}, "qlever": {"q1": 40, "q2": 40}}
        for who, verdict, wins in (("nrese", None, False), ("qlever", None, True), ("nrese", "deviates", False), ("qlever", "deviates", False),
                                   ("qlever", "unchecked", False), ("qlever", "wrong", True)):
            with self.subTest(who=who, verdict=verdict), tempfile.TemporaryDirectory() as tmp:
                run(Path(tmp), times, prompt=times)
                if verdict:
                    path = Path(tmp) / "prompt-answers.json"
                    record = json.loads(path.read_text(encoding="utf-8"))
                    record["verdicts"] = [{**v, "verdict": verdict} if (v["system"], v["query"]) == (who, "q2.rq") else v for v in record["verdicts"]]
                    path.write_text(json.dumps(record), encoding="utf-8")
                else:
                    rewrite(Path(tmp) / "prompt.csv", lambda r: r if (r["system"], r["item"]) != (who, "q2") else {
                        **r, "status": "timeout", "ms": "", "rows": ""} if r["repeat"] == "1" else None)
                (found,) = versus.versus(Path(tmp))
                self.assertEqual(found["verdict"], "win" if wins else "no-verdict")
                self.assertEqual(found["timed"], "1/2")
                self.assertIn("q2", found["answers"] + found.get("why", ""))

    def test_no_reader_pools_or_compares_the_two_views(self):
        times = {"nrese": {"q1": 44}, "qlever": {"q1": 44}}
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), times, prompt={"nrese": {"q1": 2}, "qlever": {"q1": 2}})
            plain, prompt = str(Path(tmp) / "results.csv"), str(Path(tmp) / "prompt.csv")
            for main, argv in ((report.main, [plain, prompt]), (compare.main, [plain, prompt]), (compare.main, [f"{plain},{prompt}", plain])):
                with self.subTest(argv), self.assertRaisesRegex(SystemExit, "two views"), contextlib.redirect_stdout(io.StringIO()):
                    main(argv)
            # A prompt view is compared by its own answers, never by the plain view's, or not at all.
            for name in ("a", "b"):
                (Path(tmp) / name).mkdir()
                run(Path(tmp) / name, times, prompt={"nrese": {"q1": 40 if name == "a" else 2}, "qlever": {"q1": 40}})
            sides = [str(Path(tmp) / name / "prompt.csv") for name in ("a", "b")]
            record = json.loads((Path(tmp) / "b" / "prompt-answers.json").read_text(encoding="utf-8"))
            record["verdicts"] = [{**v, "verdict": "wrong"} if v["system"] == "nrese" else v for v in record["verdicts"]]
            (Path(tmp) / "b" / "prompt-answers.json").write_text(json.dumps(record), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()) as shown:
                compare.main([*sides, "--systems", "nrese", "--allow-host-change"])
            self.assertIn("not timed, its answer wrong in the new run", shown.getvalue())
            (Path(tmp) / "b" / "answers.json").unlink()
            with contextlib.redirect_stdout(io.StringIO()) as shown:
                compare.main([str(Path(tmp) / "a"), str(Path(tmp) / "b"), "--allow-host-change"])
            self.assertIn("checked by counts only", shown.getvalue())
            (Path(tmp) / "b" / "prompt-answers.json").unlink()
            with self.assertRaisesRegex(SystemExit, "prompt-answers.json"), contextlib.redirect_stdout(io.StringIO()):
                compare.main([*sides, "--allow-host-change"])
            for path, said in ((plain, "plain client"), (prompt, "acknowledging at once")):
                script = subprocess.run([sys.executable, "-B", str(Path(versus.__file__).parents[1] / "summarise.py"), path],
                                        capture_output=True, text=True, check=True).stdout
                with contextlib.redirect_stdout(io.StringIO()) as shown:
                    report.main([path])
                self.assertEqual([said in shown.getvalue(), said in script], [True, True])

    def test_the_standings_never_count_a_plain_client_s_verdict_as_a_win(self):
        for prompt, cell, summary in (({"nrese": {"q1": 10}, "qlever": {"q1": 40}}, "| **win** |", "| 1 / 0 / 0 / 0 |"),
                                      (None, "| **win** (plain client, no receipt) |", "| 0 / 0 / 0 / 0; plain client: 1 |")):
            with self.subTest(prompt=bool(prompt)):
                entry = self.entries({"nrese": {"q1": 10}, "qlever": {"q1": 40}}, prompt=prompt)["qlever"]
                record = {"id": "r", "started": "2026-12-23", "versus": [entry]}
                text = standings.render([record], {"nrese": {}, "qlever": {"runs": ["docker"]}}, Path("."))
                self.assertIn(cell, text)
                self.assertIn(summary, text)
                turf = "\n".join(standings.home_turf([record], {"qlever": {"runs": ["docker"]}},
                                                     [{"name": "c", "home_turf": "qlever", "cap_gb": 1, "check": {"q": 1}}]))
                self.assertEqual("c: win (plain client, no receipt) 2026-12-23" in turf, not prompt)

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


class Standings(unittest.TestCase):
    def test_the_newest_comparison_shows_and_a_licensed_system_only_that_it_ran(self):
        entry = {"case": "c", "semantics": "plain", "system": "qlever", "home_turf": "qlever", "answers": "ok",
                 "timed": "2/2", "client": "prompt", "verdict": "win", "time": {"ratio": 0.25, "ci": [0.2, 0.3]}}
        records = [
            {"id": "old", "started": "2026-10-01", "host": "shared-a", "commit": "a", "versus": [{**entry, "verdict": "loss"}]},
            {"id": "new", "started": "2026-10-10", "host": "shared-a", "commit": "b", "versus": [entry],
             "pairs": [{"system": "graphdb", "outcome": "restricted"}]},
        ]
        systems = {"nrese": {}, "qlever": {"publish": "free"}, "graphdb": {"publish": "permission"}, "jena": {}}
        text = standings.render(records, systems, Path("."))
        self.assertIn("| qlever | 1 / 0 / 0 / 0 | 1 / 0 / 0 / 0 | 0 |", text)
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
                 "client": "prompt", "verdict": "win", "time": {"ratio": 0.25, "ci": [0.2, 0.3]}}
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

    def test_tracks_are_never_one_run(self):
        """A case's tracks run the same stores under other settings, each in a directory of the batch."""
        for best, verdict in (("1", "win"), ("16", "no-verdict")):
            with self.subTest(best=best), tempfile.TemporaryDirectory() as tmp:
                for track, queries in (("defaults", "1"), ("best", best)):
                    (Path(tmp) / track).mkdir()
                    run(Path(tmp) / track, {"nrese": {"q1": 1}, "qlever": {"q1": 40}})
                    receipt(Path(tmp) / track, ["nrese", "qlever"], queries=["q1"], settings={"QLEVER_SIMULTANEOUS_QUERIES": queries})
                self.assertEqual(versus.versus(Path(tmp))[0]["verdict"], verdict)

    def test_one_side_of_one_track_is_no_pair_with_the_other_side_of_another(self):
        for best, verdict in (("1", "win"), ("16", "no-verdict")):
            with self.subTest(best=best), tempfile.TemporaryDirectory() as tmp:
                for system, ms, queries in (("nrese", 1, "1"), ("qlever", 40, best)):
                    (Path(tmp) / system).mkdir()
                    run(Path(tmp) / system, {system: {"q1": ms}})
                    (Path(tmp) / system / "answers.json").unlink()
                    receipt(Path(tmp) / system, [system], queries=["q1"], answers="counts", settings={"QLEVER_SIMULTANEOUS_QUERIES": queries})
                (found,) = versus.versus(Path(tmp))
                self.assertEqual(found["verdict"], verdict)
                self.assertEqual("each track's folder by itself" in found.get("why", ""), best == "16")


if __name__ == "__main__":
    unittest.main()
