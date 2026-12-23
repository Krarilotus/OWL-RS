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
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from suitekit import compare, report, standings, versus  # noqa: E402
from suitekit.schema import Result, Writer, read  # noqa: E402

READS = ("benches/",)


def run(directory: Path, times: dict[str, dict[str, float]], wrong: tuple = (), publish=None, prompt=None, refused=""):
    """A suite run of tier `c~plain`: per system and query a latency (three runs of five); `prompt`: the same as a client
    that acknowledges at once saw it, in prompt.csv, refused in the first run of the system `refused`."""
    if prompt:
        run(directory, prompt)
        (directory / "answers.json").rename(directory / "prompt-answers.json")
        rows = [r for r in read(directory / "results.csv") if r["task"] == "query"]
        (directory / "results.csv").unlink()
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
        self.assertEqual((found["verdict"], found["time"]["their_ms"], found["client"]), ("loss", 2.06, "prompt"))
        self.assertEqual(found["plain_client"], {"nrese_ms": 10.3, "their_ms": 45.32})
        self.assertEqual(found["load"], 0.5)

    def test_a_pair_without_both_prompt_views_is_judged_as_the_plain_client_saw_it_and_says_so(self):
        plain = {"nrese": {"q1": 10}, "qlever": {"q1": 40}, "jena": {"q1": 40}}
        self.assertEqual({(e["verdict"], e["client"]) for e in self.entries(plain).values()}, {("win", "plain")})
        # One side's view alone is never set against the other's plain times.
        found = self.entries(plain, prompt={"nrese": {"q1": 100}, "qlever": {"q1": 2}})
        self.assertEqual((found["jena"]["time"]["nrese_ms"], found["jena"]["client"]), (10.3, "plain"))
        self.assertEqual(found["qlever"]["verdict"], "loss")

    def test_a_refused_prompt_view_leaves_no_verdict(self):
        times = {"nrese": {"q1": 10}, "qlever": {"q1": 40}}
        found = self.entries(times, prompt=times, refused="qlever")["qlever"]
        self.assertEqual((found["verdict"], found["client"]), ("no-verdict", "prompt"))
        self.assertIn("repetitions: 2 of 3 (qlever)", found["answers"])

    def test_a_record_that_isn_t_whole_or_whose_origin_isn_t_certain_gives_no_verdict_and_says_why(self):
        times = {"nrese": {"q1": 1, "q2": 1}, "qlever": {"q1": 40, "q2": 40}}

        def rewrite(name, change):
            def of(d):
                rows = [r for r in map(change, read(d / name)) if r]
                (d / name).unlink()
                writer = Writer(d / name)
                for r in rows:
                    writer.write(Result(**r))
            return of

        def judged_wrong(d):
            record = json.loads((d / "prompt-answers.json").read_text(encoding="utf-8"))
            record["verdicts"] = [{**v, "verdict": "wrong"} if v["system"] == "nrese" else v for v in record["verdicts"]]
            (d / "prompt-answers.json").write_text(json.dumps(record), encoding="utf-8")

        def counts_only(d):
            for name in ("answers.json", "prompt-answers.json"):
                (d / name).unlink()
            rewrite("prompt.csv", lambda r: {**r, "rows": "0"} if r["system"] == "nrese" else r)(d)

        last = lambda r: (r["system"], r["run"], r["item"]) == ("nrese", "3", "q2")
        for what, why, both, change in (
                ("a wrong answer of the timed server", "q1 wrong (nrese)", True, judged_wrong),
                ("answers checked in the plain view alone", "unchecked", True, lambda d: (d / "prompt-answers.json").unlink()),
                ("counts that differ", "q1 0 rows (nrese), 1 (qlever)", True, counts_only),
                ("a run stopped within a query", "run 3 lacks 4 of 10 timed executions (nrese)", True,
                 rewrite("prompt.csv", lambda r: None if last(r) and int(r["repeat"]) > 1 else r)),
                ("a run stopped before a query", "run 3 lacks 5 of 10 timed executions (nrese)", False,
                 rewrite("results.csv", lambda r: None if last(r) else r)),
                ("a second attempt beside the first one's prompt view", "more than one attempt", True, lambda d: run(d, times)),
                ("several cases' queries in one run", "a merged run", False,
                 rewrite("results.csv", lambda r: {**r, "item": f"other--{r['item']}"} if r["item"] else r))):
            with self.subTest(what), tempfile.TemporaryDirectory() as tmp:
                run(Path(tmp), times, prompt=times if both else None)
                self.assertEqual(versus.versus(Path(tmp))[0]["verdict"], "win")
                change(Path(tmp))
                (found,) = versus.versus(Path(tmp))
                self.assertEqual(found["verdict"], "no-verdict")
                self.assertIn(why, found["answers"] + found.get("why", ""))

    def test_the_repeats_a_run_was_asked_for_are_all_there_or_nothing_is_judged(self):
        for order, asked, verdict in (("fixed", 5, "win"), ("fixed", 6, "no-verdict"), ("log", 6, "win"), ("-", 6, "win")):
            with self.subTest(order=order, asked=asked), tempfile.TemporaryDirectory() as tmp:
                run(Path(tmp), {"nrese": {"q1": 1}, "qlever": {"q1": 40}})
                rows = read(Path(tmp) / "results.csv")
                (Path(tmp) / "results.csv").unlink()
                writer = Writer(Path(tmp) / "results.csv")
                for r in rows:
                    writer.write(Result(**{**r, "order": order if r["task"] == "query" else "-"}))
                (Path(tmp) / "manifest.json").write_text(json.dumps(
                    {"invocations": [{"protocol": {"runs": 3, "query_runs": asked}}]}), encoding="utf-8")
                self.assertEqual(versus.versus(Path(tmp))[0]["verdict"], verdict)

    def test_no_reader_pools_or_compares_the_two_views(self):
        times = {"nrese": {"q1": 44}, "qlever": {"q1": 44}}
        with tempfile.TemporaryDirectory() as tmp:
            run(Path(tmp), times, prompt={"nrese": {"q1": 2}, "qlever": {"q1": 2}})
            plain, prompt = str(Path(tmp) / "results.csv"), str(Path(tmp) / "prompt.csv")
            for main, argv in ((report.main, [plain, prompt]), (compare.main, [plain, prompt]), (compare.main, [f"{plain},{prompt}", plain])):
                with self.subTest(argv), self.assertRaisesRegex(SystemExit, "two views"), contextlib.redirect_stdout(io.StringIO()):
                    main(argv)
            for path, said in ((plain, "plain client"), (prompt, "acknowledging at once")):
                script = subprocess.run([sys.executable, "-B", str(Path(versus.__file__).parents[1] / "summarise.py"), path],
                                        capture_output=True, text=True, check=True).stdout
                with contextlib.redirect_stdout(io.StringIO()) as shown:
                    report.main([path])
                self.assertEqual([said in shown.getvalue(), said in script], [True, True])

    def test_the_standings_never_count_a_plain_client_s_verdict_as_a_win(self):
        for prompt, cell, summary in (({"nrese": {"q1": 10}, "qlever": {"q1": 40}}, "| **win** |", "| 1 / 0 / 0 / 0 |"),
                                      (None, "| **win** (plain client) |", "| 0 / 0 / 0 / 0; plain client: 1 |")):
            with self.subTest(prompt=bool(prompt)):
                entry = self.entries({"nrese": {"q1": 10}, "qlever": {"q1": 40}}, prompt=prompt)["qlever"]
                record = {"id": "r", "started": "2026-12-23", "versus": [entry]}
                text = standings.render([record], {"nrese": {}, "qlever": {"runs": ["docker"]}}, Path("."))
                self.assertIn(cell, text)
                self.assertIn(summary, text)
                turf = "\n".join(standings.home_turf([record], {"qlever": {"runs": ["docker"]}},
                                                     [{"name": "c", "home_turf": "qlever", "cap_gb": 1, "check": {"q": 1}}]))
                self.assertEqual("c: win (plain client) 2026-12-23" in turf, not prompt)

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
                    (Path(tmp) / track / "manifest.json").write_text(json.dumps({"invocations": [
                        {"protocol": {"runs": 3}, "settings": {"QLEVER_SIMULTANEOUS_QUERIES": queries}}]}), encoding="utf-8")
                self.assertEqual(versus.versus(Path(tmp))[0]["verdict"], verdict)


if __name__ == "__main__":
    unittest.main()
