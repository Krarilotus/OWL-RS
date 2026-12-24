"""The night plan of the instruction counts (benches/count/night.py): its list, and what its table may say.

Spec: benches/count/README.md, "The night plan".

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import json
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

READS = ("benches/count/", "benches/cases/", "benches/fast/queries/", "benches/fast/updates/after-load/", "crates/**/Cargo.toml")

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/count"))
import night  # noqa: E402
import report  # noqa: E402

DONE = {"state": "done"}


class List(unittest.TestCase):
    def test_every_row_stands_for_a_catalogued_case_that_asks_what_it_counts(self):
        cases = {case["name"]: case for file in (ROOT / "benches/cases").glob("*.toml")
                 for case in tomllib.loads(file.read_text(encoding="utf-8"))["case"]}
        crates = {file.parent.name for file in (ROOT / "crates").glob("**/Cargo.toml")}
        for name, row in night.listed().items():
            with self.subTest(name):
                self.assertLessEqual(set(row["crates"]), crates)
                if "landing" in row:
                    self.assertIn(row["landing"], report.CASES)
                    continue
                case = cases[row["case"]]
                if "query" in row:
                    self.assertEqual(row["query"].split("/")[0], case["queries"])
                    text = (ROOT / "benches/fast/queries" / f"{row['query']}.rq").read_text(encoding="utf-8")
                    self.assertEqual(text.count(f":{row['subject']} "), 1) if "subject" in row else None
                    self.assertTrue("rows" in row and ("route" in row) != ("cache" in row), "a query without its rows, or its route or hits")
                    self.assertIn(row["compare"], ("answers", "bag", "rows") if "ORDER BY" in text else ("bag", "rows"))
                if "after" in row:
                    self.assertTrue((ROOT / "benches/fast/updates/after-load" / f"{row['after']}.ru").is_file())
                if "commits" in row:
                    self.assertIn("{data}" + row["commits"], case["args"])

    def test_crates_take_only_their_rows_and_the_planted_pair(self):
        rows = night.listed("nrese-dl")
        self.assertEqual({name for name, row in rows.items() if "nrese-dl" not in row["crates"]}, {"star", "planted"})
        self.assertIn("classify-horn", rows)
        with self.assertRaisesRegex(ValueError, "nrese-none"):
            night.listed("nrese-dl,nrese-none")


class Job(unittest.TestCase):
    def test_no_side_reads_a_file_that_is_written_for_the_other(self):
        # The sides run at the same time, and a command writes its files when it is made.
        row = {"query": "lookups/person", "subject": "u4711", "commits": ".ru", "data": "d", "sizes": (2, 4)}
        with tempfile.TemporaryDirectory() as scratch:
            work = Path(scratch)
            (work / "d.ru").write_text("one\ntwo\n", encoding="utf-8")
            before, after = (night.command("row", row, side, 2, {"d": work / "d"}, work) for side in night.SIDES)
        for option in ("--commits", "--queries"):
            self.assertNotEqual(before[before.index(option) + 1], after[after.index(option) + 1])


class Report(unittest.TestCase):
    """A finished job of five rows. Every process costs 1,000,000 and each of its calls 1,000."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.out = Path(scratch.name)
        row = {"case": "c", "crates": ["nrese-store"], "query": "s/q", "bound": 0.005, "sizes": [100, 200], "rows": 7, "route": ["index scan"], "compare": "bag"}
        self.rows = {"star": row, "planted": {**row, "planted": "star"}, "other": row, "after": {**row, "after": "hundred"},
                     "fits": {k: v for k, v in row.items() if k != "sizes"} | {"fits": 5000}}
        self.calls = {(side, name): 1000 for side in night.SIDES for name in self.rows if name != "fits"}
        self.calls["after", "planted"] = 1020
        self.asked = {name: {side: {"answer": "rows 7", "digest": "d", "operators": ["index scan", "limit"], "runs": 2} for side in night.SIDES} for name in self.rows}
        # What a counted run answers, where it isn't "rows 7".
        self.runs, self.said_by = 5, {}
        self.pair, self.sums = "a" * 40 + " " + "b" * 40, "1" * 64 + "  before\n" + "2" * 64 + "  after"
        self.lab = "d" * 40
        self.lab_sums, self.features, self.crates = "3" * 64 + "  lab-before\n" + "4" * 64 + "  lab-after", ("one\ntwo", "two\nthree"), "all"

    def write(self):
        counts = ["\t".join(map(str, (side, name, calls, run, 1_000_000 + calls * each, 0, self.said_by.get((side, name, calls), "rows 7"))))
                  for (side, name), each in self.calls.items() for calls in (100, 200) for run in range(1, self.runs + 1)]
        for name, text in {"pair.txt": self.pair, "sha256.txt": self.sums, "host.txt": "host h", "tools-after.txt": "release: 1", "tool.txt": "c" * 40 + "\n" + self.lab,
                           "plan.json": json.dumps({"runs": self.runs, "release": {"name": "v0", "commit": "a" * 40}, "crates": self.crates, "of": 9, "rows": self.rows}),
                           "lab-sha256.txt": self.lab_sums, "lab-features-before.txt": self.features[0], "lab-features-after.txt": self.features[1], "asked.json": json.dumps(self.asked), "counts.tsv": "\n".join(counts), "complete": ""}.items():
            (self.out / name).write_text(text + "\n", encoding="utf-8")

    def report(self, result=DONE, write=True, last=None) -> dict[str, dict]:
        if write:
            self.write()
        self.said = night.night("j", {"result": result, "run_path": str(self.out)}, last)
        self.assertEqual({row["row"] for row in self.said["rows"]}, set(self.rows) if result == DONE and (self.out / "plan.json").exists() else set(night.listed()))
        return {row["row"]: row for row in self.said["rows"]}

    def assert_none(self, why: str, **given):
        for row in self.report(**given).values():
            self.assertFalse(row["compared"], row)
            self.assertIn(why, "; ".join(row["why"]))

    def test_a_row_is_judged_by_its_spread_and_its_bound_and_what_got_worse_stands_first(self):
        # Hand-worked: 1,000 instructions a call before.
        for after, says in ((1010, "more"), (990, "fewer"), (1004, "more, within its bound"), (996, "no more"), (1000, "no more")):
            with self.subTest(after):
                self.calls["after", "other"] = after
                row = self.report()["other"]
                self.assertEqual((row["says"], row["before"], row["after"]), (says, 1000, after))
        self.calls["after", "other"] = 1010
        self.report()
        first = [line for line in night.table(self.said).splitlines() if line.startswith("| ")][1]
        self.assertTrue(first.startswith("| other | **more** | +1.00 % |"), first)

    def test_a_row_that_rose_since_the_last_count_stands_first_though_it_counts_fewer_than_the_release(self):
        # 20 % cheaper than the release at the last count, 10 % now: 0.9 over 0.8 is 12.5 % more.
        self.calls["after", "other"], self.calls["after", "after"] = 800, 800
        self.report()
        last, self.calls["after", "other"] = self.said, 900
        rows = self.report(last=last)
        self.assertEqual((rows["other"]["says"], rows["other"]["rose"], rows["after"]["rose"]), ("fewer", True, False))
        self.assertAlmostEqual(rows["other"]["since"], 0.125)
        first = [line for line in night.table(self.said).splitlines() if line.startswith("| ")][1]
        self.assertTrue(first.startswith("| other | fewer | -10.00 % | **+12.50 %** |"), first)
        self.assertIn("1 counted more than their bound", night.table(self.said).splitlines()[0])
        self.assertNotIn("another perf lab", night.table(self.said))
        # Another query, an expected answer of another one's, or another answer of the head's: not the same row any more.
        # Another release: not one row. Another lab: the rows stand, and the table says so.
        self.rows["other"], self.rows["fits"] = {**self.rows["other"], "query": "s/other"}, self.rows["star"]
        self.rows["later"], self.asked["later"] = {**self.rows["star"], "value": "2"}, {side: {**self.asked["star"][side], "value": "2"} for side in night.SIDES}
        self.calls |= {(side, name): 1000 for side in night.SIDES for name in ("later", "fits")}
        self.said_by = {(side, "after", 200): "rows 8" for side in night.SIDES}
        last["rows"].append({**next(row for row in last["rows"] if row["row"] == "star"), "row": "later"})
        self.lab = "e" * 40
        rows = self.report(last=last)
        self.assertFalse(any("since" in rows[name] for name in ("other", "later", "after")))
        self.assertIn("another perf lab", night.table(self.said))
        self.assertIn("since", rows["star"])
        self.assertFalse(any("since" in row for row in self.report(last={**last, "pair": "ccccccccc to bbbbbbbbb"}).values()))

    def test_the_first_line_says_what_was_asked_for_and_what_is_not_known(self):
        self.crates = "nrese-store"
        self.calls["after", "other"] = 1010
        self.asked["after"]["after"] = {"answer": "", "error": "refused"}
        self.report()
        self.assertIn("Only nrese-store: 5 of 9 rows. 1 counted more than their bound, 1 not known.", night.table(self.said).splitlines()[0])
        self.assertIn("| after | **no count** |", night.table(self.said))
        self.assertIn("before alone one; after alone three", night.table(self.said))

    def test_a_row_whose_equal_runs_lie_further_apart_than_its_bound_has_no_verdict(self):
        # 2 % and 10 % dearer, with runs that lie 3 % of the work apart.
        for after in (1020, 1100):
            self.calls["after", "other"] = after
            self.write()
            text = (self.out / "counts.tsv").read_text(encoding="utf-8")
            for run in (1, 2):
                text = text.replace(f"before\tother\t200\t{run}\t1200000", f"before\tother\t200\t{run}\t1203000")
            (self.out / "counts.tsv").write_text(text, encoding="utf-8")
            row = self.report(write=False)["other"]
            self.assertEqual((row["says"], row["compared"]), ("unsteady", False))
            self.assertIn("1 not known", night.table(self.said).splitlines()[0])

    def test_a_job_is_reported_with_the_plan_it_was_counted_with(self):
        # Not one of these rows, their three runs or their release is in today's list.
        self.runs = 3
        self.assertTrue(all(row["compared"] for row in self.report().values()))
        self.assertIn("v0 (aaaaaaaaa) to bbbbbbbbb", night.table(self.said))

    def test_a_row_that_guards_a_gain_says_so_as_soon_as_the_gain_shrinks(self):
        self.rows["other"] = {**self.rows["other"], "bound": -0.95}
        for after, says in ((14, "fewer"), (60, "gain shrank"), (1000, "gain shrank"), (1100, "gain shrank")):
            with self.subTest(after):
                self.calls["after", "other"] = after
                self.assertEqual(self.report()["other"]["says"], says)
                self.assertEqual(self.said["rows"][0]["row"] == "other", says == "gain shrank")

    def test_without_the_planted_loss_nothing_counts(self):
        for planted in (1000, 1004, 1040, 980):
            with self.subTest(planted):
                self.calls["after", "planted"] = planted
                self.assert_none("the planted loss came out as")
        # Its twin has no count: every row says why.
        self.asked["star"]["after"] = {"answer": "", "error": "refused"}
        self.assert_none("star: after: refused")

    def test_the_planted_loss_is_found_where_the_head_made_its_query_cheaper(self):
        # 15 % cheaper, and 2 % planted on that.
        self.calls["after", "star"], self.calls["after", "planted"] = 850, 867
        rows = self.report()
        self.assertEqual((rows["star"]["says"], rows["planted"]["says"], self.said["planted"]), ("fewer", "planted", "found"))

    def test_a_wrong_answer_gives_no_count(self):
        for change, says, why in (({"digest": "e"}, "not comparable", "not the same ones"), ({"answer": "", "error": "refused"}, "no count", "refused")):
            with self.subTest(why):
                self.asked["other"]["after"] = {**self.asked["other"]["before"], **change}
                row = self.report()["other"]
                self.assertEqual((row["compared"], row["says"]), (False, says))
                self.assertIn(why, row["why"][0])
        self.asked["other"]["after"] = {**self.asked["other"]["before"], "digest": "e"}
        self.rows["other"] = {**self.rows["other"], "compare": "rows"}
        self.assertTrue(self.report()["other"]["compared"], "a choice the query leaves was taken for a wrong answer")
        for change, why in (({"rows": 8}, "not 8"), ({"cache": "all hits"}, "not all hits, 7")):
            self.rows["other"] = {**self.rows["star"], **change}
            self.assertIn(f"answered rows 7, {why}", self.report()["other"]["why"][0])

    def test_sides_whose_counted_runs_answer_differently_are_not_comparable(self):
        # A landing row expects no answer of its own, and no row knows the one of its larger size.
        self.rows["other"] = {"case": "c", "crates": ["nrese-store"], "landing": "rebuild", "bound": 0.005, "sizes": [100, 200]}
        self.asked.pop("other")
        for name, calls in (("other", 100), ("other", 200), ("after", 200)):
            with self.subTest(name, calls=calls):
                self.said_by = {("after", name, calls): "inferred 8"}
                row = self.report()[name]
                self.assertEqual((row["compared"], row["says"]), (False, "not comparable"))
                self.assertIn("rows 7", row["why"][0])
                self.assertIn("inferred 8", row["why"][0])

    def test_a_read_that_fits_with_other_rows_is_not_comparable(self):
        self.asked["fits"]["after"] = {**self.asked["fits"]["before"], "digest": "e"}
        self.assertEqual(self.report()["fits"]["says"], "not comparable")

    def test_another_route_stands_beside_the_figure(self):
        self.asked["other"]["after"]["operators"] = ["merge join"]
        self.asked["after"]["before"]["runs"] = 1
        rows = self.report()
        self.assertTrue(rows["other"]["compared"] and rows["after"]["compared"])
        self.assertIn("after took another route: no index scan in merge join", rows["other"]["why"])
        self.assertIn("before merged the commits into the load", rows["after"]["why"])

    def test_a_read_that_no_longer_fits_its_limit_says_so(self):
        self.assertEqual(self.report()["fits"]["says"], "fits")
        self.asked["fits"]["after"] = {"answer": "", "error": "memory limit"}
        self.assertEqual(self.report()["fits"]["says"], "no longer fits")
        self.asked["fits"]["before"] = {"answer": "", "error": "memory limit"}
        self.assertEqual(self.report()["fits"]["says"], "no count")

    def test_one_program_is_compared_only_where_one_commit_was_asked_for_twice(self):
        self.sums = "1" * 64 + "  before\n" + "1" * 64 + "  after"
        self.assertEqual(self.report()["star"]["says"], "no more", "the labs aren't one program")
        self.lab_sums = "3" * 64 + "  lab-before\n" + "3" * 64 + "  lab-after"
        self.assertEqual(self.report()["star"]["says"], "not compared")
        self.pair = "a" * 40 + " " + "a" * 40
        self.assertEqual(self.report()["star"]["says"], "no more")
        self.assertTrue(night.table(self.said).startswith("**A check of the tool, one commit against itself, no comparison: v0 (aaaaaaaaa) to v0 (aaaaaaaaa)"))

    def test_no_row_counts_from_a_job_that_failed_or_left_a_file_out(self):
        self.assert_none("the job is failed", result={"state": "failed"})
        for name in ("complete", "plan.json", "asked.json", "counts.tsv", "sha256.txt"):
            with self.subTest(name):
                self.write()
                (self.out / name).unlink()
                self.assert_none("isn't complete", write=False)
        self.write()
        text = (self.out / "counts.tsv").read_text(encoding="utf-8")
        (self.out / "counts.tsv").write_text(text.partition("\n")[2], encoding="utf-8")
        self.assert_none("isn't complete", write=False)
        # A side that doesn't build ends the job before it counts, plans or asks anything.
        self.write()
        for name in ("plan.json", "asked.json", "counts.tsv", "sha256.txt", "lab-sha256.txt", "lab-features-before.txt"):
            (self.out / name).unlink()
        (self.out / "refused.txt").write_text("before: the perf lab doesn't build\n", encoding="utf-8")
        self.assert_none("the perf lab doesn't build", write=False)


if __name__ == "__main__":
    unittest.main()
