"""The night plan of the instruction counts (benches/count/night.py): its list, and what its table may say.

Spec: benches/count/README.md, "The night plan".

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import hashlib
import io
import itertools
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

READS = ("benches/count/", "benches/cases/", "benches/fast/queries/", "benches/fast/updates/after-load/", "benches/fast/rules/", "crates/**/Cargo.toml",
         "benches/suite/tests/test_job_namespace.py", "benches/suite/suitekit/", "scripts/lib/fleet-job.sh")

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/count"))
import isolation  # noqa: E402
import night  # noqa: E402
import report  # noqa: E402
from test_job_namespace import BASH  # noqa: E402

DONE = {"state": "done"}


class List(unittest.TestCase):
    def test_every_row_stands_for_a_catalogued_case_that_asks_what_it_counts(self):
        cases = {case["name"]: case for file in (ROOT / "benches/cases").glob("*.toml")
                 for case in tomllib.loads(file.read_text(encoding="utf-8"))["case"]}
        crates = {file.parent.name for file in (ROOT / "crates").glob("**/Cargo.toml")}
        self.assertEqual({row["landing"] for row in night.listed().values() if "landing" in row}, set(report.CASES))
        for name, row in night.listed().items():
            with self.subTest(name):
                self.assertLessEqual(set(row["crates"]), crates)
                if "landing" in row:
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
                # A path among the args would be sought where the process starts, and its text not be known.
                self.assertNotIn("--rules", row.get("args", []))
                if "rules" in row:
                    self.assertIn("inferred", row, "a head that derives nothing would pass")
                    self.assertTrue((ROOT / f"benches/fast/rules/{row['rules']}.n3").is_file())
                    self.assertIn(f"/src/benches/fast/rules/{row['rules']}.n3", case["args"])

    def test_crates_take_only_their_rows_and_the_planted_pair(self):
        rows = night.listed("nrese-dl")
        self.assertEqual({name for name, row in rows.items() if "nrese-dl" not in row["crates"]}, {"star", "planted"})
        self.assertIn("classify-horn", rows)
        self.assertEqual(night.listed("nrese-dl,nrese-shacl"), rows)
        self.assertEqual(night.plan("nrese-dl,nrese-shacl")["without"], ["nrese-shacl"], "a crate that no row runs is named")
        self.assertEqual((night.plan("nrese-dl")["without"], night.plan("all")["without"]), ([], []))
        with self.assertRaisesRegex(ValueError, "nrese-none"):
            night.listed("nrese-dl,nrese-none")
        with self.assertRaisesRegex(ValueError, "the name is nrese-dl"):
            night.listed("dl")

    def test_a_release_is_told_where_the_count_stands_alone(self):
        # Scripts and small copies of the repository ask it only for a release's name (night.sh, release-diff/run.sh, kept/kept.sh).
        with tempfile.TemporaryDirectory() as alone:
            shutil.copytree(ROOT / "benches/count", Path(alone, "benches/count"), ignore=shutil.ignore_patterns("__pycache__"))
            done = subprocess.run([sys.executable, "-B", "benches/count/night.py", "release"], cwd=alone, capture_output=True, text=True, timeout=60, env=isolation.inherit())
        self.assertEqual((done.returncode, done.stdout.split()), (0, [night.release()["commit"], night.release()["tree"]]), done.stderr)

    def test_the_last_release_is_told_by_its_commit_first(self):
        # night.sh and the comparison of a candidate's answers (release-diff/run.sh) read the first word, night-job.sh both.
        named = tomllib.loads((ROOT / "benches/count/night.toml").read_text(encoding="utf-8"))["release"]
        with mock.patch("sys.stdout", io.StringIO()) as said:
            self.assertEqual(night.main(["release"]), 0)
        self.assertEqual(said.getvalue().split(), [named["commit"], named["tree"]])

    def test_a_job_s_plan_names_both_releases(self):
        listed = {"release": {"name": "v1"}, "first": {"name": "v0"}}
        with mock.patch.object(night, "release", lambda which="release": listed[which]):
            plan = night.plan("all")
        self.assertEqual((plan["release"], plan["first"]), (listed["release"], listed["first"]))

    def test_a_release_is_known_by_the_commit_that_the_list_names(self):
        # A tag has the tree of the commit that the list names, and is another commit.
        listed = {"release": {"commit": "a" * 40, "tree": "1" * 40}, "first": {"commit": "b" * 40, "tree": "2" * 40}}
        trees = {"tag^{tree}": "2" * 40 + "\n", "head^{tree}": "3" * 40 + "\n"}
        with mock.patch.object(night, "release", lambda which="release": listed[which]), mock.patch.object(night, "git", lambda _, what: trees.get(what)):
            self.assertEqual([night.named(x) for x in ("tag", "head", "unknown")], ["b" * 40, "head", "unknown"])

    def test_a_release_that_stepped_down_is_still_known_and_not_counted(self):
        """benches/kept/README.md: a program is kept over any release that night.toml names; the plan has its two."""
        listed = tomllib.loads((ROOT / "benches/count/night.toml").read_text(encoding="utf-8"))
        for name, one in listed["released"].items():
            with self.subTest(name), mock.patch.object(night, "git", lambda _, what: one["tree"] if what == f"{one['commit']}^{{tree}}" else None):
                self.assertEqual((one["name"], night.released(name), night.released(one["commit"])), (name, one, one))
        self.assertIn("v1.5.1", listed["released"])
        self.assertNotIn(listed["released"]["v1.5.1"]["commit"], json.dumps(night.plan("all")))

    def test_every_row_s_texts_and_the_catalogue_s_size_are_read_from_a_commit(self):
        files = night.texts("HEAD")
        self.assertEqual([], [name for name, row in night.listed().items() if night.made_of(row, files) is None])
        self.assertRegex(night.stands_for(night.listed(), "HEAD"), r"^\d+ of \d{3} catalogued cases$")


class Job(unittest.TestCase):
    def test_both_sides_get_the_same_arguments_and_none_names_a_place_of_the_host(self):
        # The length of a path among the arguments moves the count of a short query (by 0.6 %).
        row = {"query": "lookups/person", "subject": "u4711", "commits": ".ru", "after": "hundred", "rules": "tc", "data": "d", "sizes": (2, 4)}
        with tempfile.TemporaryDirectory() as scratch:
            work = Path(scratch)
            (work / "d.ru").write_text("one\ntwo\n", encoding="utf-8")
            for side in night.SIDES:
                (work / side).mkdir()
            before, after = (night.command("row", row, side, 2, {"d": work / "d"}, work) for side in night.SIDES)
            self.assertEqual(before, after)
            self.assertEqual([], [x for x in before if Path(x).is_absolute() or scratch in x])
            self.assertEqual(before[before.index("--rules") + 1], "../rules/tc.n3")
            # The sides run at the same time, so each has its own files, in the directory it is started in.
            for option in ("--commits", "--queries"):
                self.assertTrue(all((work / side / before[before.index(option) + 1]).exists() for side in night.SIDES), option)

    def test_a_blank_node_s_name_is_no_part_of_an_answer_and_all_else_is(self):
        """Each load names blank nodes anew, so by their names two sides would never answer alike."""
        one, other = (b'<a>\t_:bulk%dx7\t"5"^^<i>\t"_:x y"' % n for n in (1, 2))
        self.assertEqual(night.unnamed(one), night.unnamed(other))
        self.assertEqual(night.unnamed(b"_:a"), night.unnamed(b"_:b"))
        for wrong in (one.replace(b'"5"', b'"6"'), one.replace(b"_:x", b"_:z"), one.replace(b"_:bulk1x7", b"<b>"), one.replace(b"<a>", b"<_:c>")):
            self.assertNotEqual(night.unnamed(one), night.unnamed(wrong))

    def test_the_cache_is_emptied_only_where_the_same_query_may_not_hit(self):
        for cache, emptied in (({}, False), ({"cache": "all hits"}, False), ({"cache": "no hits"}, True), ({"cache": "no hits", "subject": "u4711"}, False)):
            with self.subTest(cache), tempfile.TemporaryDirectory() as scratch:
                args = night.command("row", {"query": "lookups/person", "data": "d", **cache}, "after", 2, {"d": Path(scratch) / "d"}, Path(scratch))
                self.assertEqual(("--cache-bytes" in args, "--empty-cache" in args), ("cache" in cache, emptied))

    def test_the_data_files_names_have_one_length_however_many_there_are(self):
        for rows in (night.listed(), {str(n): {"data": f"social people={n}"} for n in range(60)}):
            with mock.patch.object(night.subprocess, "run"):
                files = night.generate(rows, Path("work"))
            self.assertGreater(len(files), 10)
            self.assertEqual((len({file.stem for file in files.values()}), len({len(file.stem) for file in files.values()})), (len(files), 1))

    def test_a_load_says_how_many_statements_of_its_file_can_t_be_read(self):
        """night.toml: `quarantined` has at least so many in `data`, and twice as many in `twice`."""
        row, files = {"load": True, "data": "d", "twice": "t", "sizes": [1, 2]}, {"d": Path("d.nt"), "t": Path("t.nt")}
        for calls, bad in ((1, "500"), (2, "1000")):
            args = night.command("row", {**row, "quarantined": 500}, "after", calls, files, Path("work"))
            self.assertEqual(args[args.index("--quarantined") + 1], bad)
        self.assertNotIn("--quarantined", night.command("row", row, "after", 1, files, Path("work")))

    def test_a_counted_process_sees_nothing_of_where_its_job_stands(self):
        with tempfile.TemporaryDirectory() as scratch:
            work, out, started = Path(scratch) / "work", Path(scratch) / "out", []
            (out / "logs").mkdir(parents=True)

            def run(argv, log, env, place):
                started.append((argv, env, place))
                log.write_text("Collected : 5\n", encoding="utf-8")
                return 0

            for side, program in itertools.product(night.SIDES, ("lab", "runner")):
                (work / side).mkdir(parents=True, exist_ok=True)
                (work / side / program).write_bytes(b"program")
                hashes = dict.fromkeys((side, f"lab-{side}"), hashlib.sha256(b"program").hexdigest())
                with mock.patch.object(night, "run", run):
                    line = night.count((side, "row", 2, 1), [f"./{program}", "2"], [], hashes, work, out)
                self.assertTrue(line.startswith(f"{side}\trow\t2\t1\t5\t0"), line)
            self.assertEqual([place for *_, place in started], [work / side for side in night.SIDES for _ in range(2)])
            for argv, env, _ in started:
                self.assertEqual(set(env), {"RAYON_NUM_THREADS", "VALGRIND_LIB", "GLIBC_TUNABLES"})
                # A block that the library copies by the byte counts ten times as much.
                self.assertEqual(env["GLIBC_TUNABLES"], report.COPIES)
                # And a table tells by its START that another setting was there.
                self.assertIn(report.COPIES, night.START)
                self.assertEqual([], [x for x in (*argv, *env.values()) if Path(x).is_absolute() or scratch in str(x)])
            self.assertEqual(started[0][:2], started[2][:2])
            self.assertEqual(started[1][:2], started[3][:2])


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
        # How much two of the five larger runs count more: over 100,000, a row's spread.
        self.noise = {}
        self.pair, self.sums = "a" * 40 + " " + "b" * 40, "1" * 64 + "  before\n" + "2" * 64 + "  after"
        self.lab = "d" * 40
        self.lab_sums, self.features, self.crates = "3" * 64 + "  lab-before\n" + "4" * 64 + "  lab-after", ("one\ntwo", "two\nthree"), "all"
        self.start = "same"
        # The release that stays beside the last one, where there are two.
        self.first = None
        # Of a row that asks for it: the branches a call mispredicts on each side, and the code lines it misses.
        self.wrong, self.missed = (5000, 5000), (112, 112)
        # The instructions a call of it on the release, as its simulated runs count them.
        self.work = 1_000_000
        self.code = {"runs": 3, "more": 0.05, "least": 200, "per_thousand": 3}
        # How the last of its simulated runs ended, and its answer.
        self.last = "0\trows 7"
        # What git knows: each text at the tool's commit, and whether an earlier head is in this one's history.
        self.texts, self.history = {"fast/queries/s/q.rq": "1", "fast/queries/s/other.rq": "2", "fast/updates/after-load/hundred.ru": "3", "count/src/main.rs": "4", "fast/rules/tc.n3": "5"}, True
        # The tags on ccccccccc, an earlier head.
        self.tags = ""
        patch = mock.patch.object(night, "git", lambda asked, *rest: {
            "ls-tree": "".join(f"100644 blob {blob}\tbenches/{path}\n" for path, blob in self.texts.items()),
            "grep": "c:one.toml:5\nc:two.toml:4\n", "merge-base": "" if self.history else None, "tag": self.tags if rest == ("--points-at", "ccccccccc") else ""}[asked])
        patch.start()
        self.addCleanup(patch.stop)

    def kept(self, name: str) -> str:
        """The last report as the file that --json leaves."""
        file = self.out / f"{name}-table.json"
        file.write_text(json.dumps({**self.said, "job": name}), encoding="utf-8")
        return str(file)

    def write(self):
        counts = ["\t".join(map(str, (side, name, calls, run, 1_000_000 + round(calls * each) + (self.noise.get((side, name), 0) if calls == 200 and run < 3 else 0), 0, self.said_by.get((side, name, calls), "rows 7"))))
                  for (side, name), each in self.calls.items() for calls in (100, 200) for run in range(1, self.runs + 1)]
        for name, text in {"pair.txt": self.pair, "sha256.txt": self.sums, "host.txt": "host h", "tools-after.txt": "release: 1", "tool.txt": "c" * 40 + "\n" + self.lab,
                           "plan.json": json.dumps({"start": self.start, "code": self.code, "runs": self.runs, "release": {"name": "v0", "commit": "a" * 40}, "first": self.first, "crates": self.crates, "of": 9, "rows": self.rows}),
                           "lab-sha256.txt": self.lab_sums, "lab-features-before.txt": self.features[0], "lab-features-after.txt": self.features[1], "asked.json": json.dumps(self.asked), "counts.tsv": "\n".join(counts), "complete": ""}.items():
            (self.out / name).write_text(text + "\n", encoding="utf-8")
        (self.out / "logs").mkdir(exist_ok=True)
        simulated = []
        for name in (name for name, row in self.rows.items() if "code" in row):
            for (side, each, wrong), calls, run in itertools.product(zip(night.SIDES, self.missed, self.wrong), (100, 200), (6, 7, 8)):
                (self.out / f"logs/{side}-{name}-{calls}-{run}.log").write_text(
                    f"==7== Events    : Ir I1mr ILmr Bcm Bim\n==7== Collected : {calls * self.work} 9 {5000 + round(calls * each)} {calls * (wrong - 20)} {calls * 20}\n", encoding="utf-8")
                ended = self.last if run == 8 else "0\trows 7"
                simulated.append(f"{side}\t{name}\t{calls}\t{run}\t9\t{ended}\n")
        (self.out / "simulated.tsv").write_text("".join(simulated), encoding="utf-8")

    def report(self, result=DONE, write=True, best=()) -> dict[str, dict]:
        if write:
            self.write()
        self.said = night.night("j", {"result": result, "run_path": str(self.out)}, best)
        self.assertEqual({row["row"] for row in self.said["rows"]}, set(self.rows) if result == DONE and (self.out / "plan.json").exists() else set(night.listed()))
        return {row["row"]: row for row in self.said["rows"]}

    def test_a_run_whose_own_folder_is_gone_is_read_from_the_job_s_where_that_holds_the_same_run(self):
        self.write()
        ended = {"state": "done", "id": "j#one"}
        for given, says in (({"run_path": str(self.out)}, "no more"), ({"run_path": None, "path": str(self.out), "run": {"incarnation": "one"}}, "no more"),
                            ({"run_path": None, "path": str(self.out), "run": {"incarnation": "two"}}, "no count"), ({"run_path": None, "path": str(self.out)}, "no count"), ({"run_path": None, "path": None}, "no count")):
            with self.subTest(given):
                row = next(row for row in night.night("j", {"result": ended, **given})["rows"] if says == "no count" or row["row"] == "star")
                self.assertEqual(row["says"], says)
                self.assertEqual("this run's files aren't unpacked here" in "; ".join(row["why"]), says == "no count", row["why"])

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

    def test_a_row_above_its_best_stands_first_every_night_until_it_is_back_or_accepted(self):
        # 20 % cheaper than the release at its best, then 10 %: 0.9 over 0.8 is 12.5 % more.
        nights = []
        for after, rose, said in ((800, False, "no row has a best to compare with"), (900, True, "1 of the 3 rows with a best rose above it"),
                                  (900, True, "1 of the 3 rows with a best rose above it"), (800, False, "0 of the 3 rows with a best rose above it")):
            self.calls["after", "other"] = after
            row, lines = self.report(best=nights)["other"], [line for line in night.table(self.said).splitlines() if line.startswith(("| ", "**v0"))]
            self.assertEqual((row["says"], row.get("rose", False)), ("fewer", rose))
            self.assertEqual(lines[2].startswith("| other | fewer | -10.00 % | **+12.50 % (bbbbbbbbb)** |"), rose, lines[2])
            self.assertIn(f"0 counted more than their bound against v0 (aaaaaaaaa), {said};", lines[0])
            nights.append(self.kept(f"night-{len(nights)}"))
        # Accepted: the first night is no longer given.
        self.calls["after", "other"] = 900
        self.assertFalse(self.report(best=nights[1:3])["other"]["rose"])

    def test_a_row_with_a_wider_bound_says_in_words_that_it_rose_within_it(self):
        self.calls["after", "other"] = 800
        # And where it is beyond the bound, but by less than equal runs lie apart, it says that.
        for bound, after, noise, words in ((0.015, 810, 0, ["+1.25 % above its best, within its own bound of 1.5 %"]), (0.015, 803, 0, []), (0.015, 820, 0, []), (0.005, 803, 0, []),
                                           (0.015, 820, 1640, ["+2.50 % above its best, beyond its own bound of 1.5 %, but equal runs lie 2.00 % apart"])):
            with self.subTest(bound=bound, after=after, noise=noise):
                self.rows["other"], self.calls["after", "other"], self.noise = {**self.rows["other"], "bound": bound}, 800, {}
                self.report()
                best, self.calls["after", "other"], self.noise = self.kept("best"), after, {("after", "other"): noise}
                row = self.report(best=[best])["other"]
                self.assertEqual((row["says"], row["why"], row["rose"]), ("fewer", words, after == 820 and not noise))

    def test_an_unsteady_row_is_held_against_its_best_and_is_none(self):
        self.calls["after", "other"] = 800
        self.report()
        best = self.kept("best")
        # 0.4 % dearer than the release with a spread of 0.3 %, and 25.5 % above its best.
        self.calls["after", "other"], self.noise = 1004, {("before", "other"): 300}
        row = self.report(best=[best])["other"]
        self.assertEqual((row["says"], row.get("rose")), ("unsteady", True))
        self.assertAlmostEqual(row["above"], 0.255)
        self.assertNotIn("above", self.report(best=[self.kept("unsteady")])["other"])

    def test_a_row_that_was_not_comparable_is_no_best(self):
        self.said_by = {("before", "other", 200): "rows 8"}
        self.assertEqual(self.report()["other"]["says"], "not comparable")
        best, self.said_by = self.kept("best"), {}
        rows = self.report(best=[best])
        self.assertEqual([name for name in ("star", "other", "after") if "above" in rows[name]], ["star", "after"])

    def test_a_row_that_is_never_comparable_is_held_against_such_a_night(self):
        # The head rightly infers more than the release, every night: its best is all that shows a rise.
        self.rows["other"] = {"case": "c", "crates": ["nrese-store"], "landing": "rebuild", "bound": 0.005, "sizes": [100, 200]}
        self.asked.pop("other")
        self.said_by = {("before", "other", calls): "rows 6" for calls in (100, 200)}
        self.assertEqual(self.report()["other"]["says"], "not comparable")
        best, self.calls["after", "other"] = self.kept("best"), 1100
        row = self.report(best=[best])["other"]
        self.assertEqual((row["says"], row.get("rose")), ("not comparable", True))
        self.assertAlmostEqual(row["above"], 0.1)
        self.assertEqual(self.said["rows"][0]["row"], "other")
        # The head answers otherwise than that night.
        self.said_by |= {("after", "other", calls): "rows 8" for calls in (100, 200)}
        self.assertNotIn("above", self.report(best=[best])["other"])

    def test_a_noisy_best_hides_no_rise_against_another_night(self):
        nights = []
        for after, noise in ((800, 3200), (805, 80)):
            self.calls["after", "other"], self.noise = after, {("after", "other"): noise}
            self.report()
            nights.append(self.kept(f"night-{after}"))
        # 3.75 % above the lowest, which has a spread of 4 %, and 3.1 % above the other.
        self.calls["after", "other"], self.noise = 830, {}
        self.assertFalse(self.report(best=nights[:1])["other"]["rose"])
        row = self.report(best=nights)["other"]
        self.assertTrue(row["rose"])
        self.assertAlmostEqual(row["above"], 0.0375)

    def test_only_the_same_row_with_the_same_answer_has_a_best(self):
        self.rows["other"] = {**self.rows["other"], "query": "s/other"}
        self.rows["landing"] = {"case": "c", "crates": ["nrese-store"], "landing": "rebuild", "bound": 0.005, "sizes": [100, 200]}
        self.rows["rules"] = {**self.rows["star"], "rules": "tc"}
        self.asked["rules"] = self.asked["star"]
        self.calls |= {(side, name): 1000 for side in night.SIDES for name in ("landing", "rules")}
        self.report()
        best, every = [self.kept("best")], {"star", "other", "after", "landing", "rules"}
        digest = {side: {**self.asked["other"][side], "digest": "e"} for side in night.SIDES}
        for what, changed, lost in ((self.texts, {}, set()), (self.texts, {"fast/queries/s/other.rq": "9"}, {"other"}), (self.texts, {"fast/updates/after-load/hundred.ru": "9"}, {"after"}),
                                    (self.texts, {"count/src/main.rs": "9"}, {"landing"}), (self.texts, {"fast/rules/tc.n3": "9"}, {"rules"}), (self.asked, {"other": digest}, {"other"}),
                                    (self.said_by, {(side, "after", 200): "rows 8" for side in night.SIDES}, {"after"}),
                                    (self.rows, {"other": {**self.rows["other"], "args": ["--reason", "rdfs"]}}, {"other"})):
            with self.subTest(changed), mock.patch.dict(what, changed):
                rows = self.report(best=best)
                self.assertEqual({name for name in every if "above" not in rows[name]}, lost)
        self.lab = "e" * 40
        self.assertEqual(self.report(best=best)["star"]["best"], "bbbbbbbbb, another perf lab")
        self.texts.clear()
        self.assertFalse(any("above" in row for row in self.report(best=best).values()), "nobody knows the texts")

    def test_a_table_whose_processes_started_otherwise_is_no_best_and_the_first_one_after_it_says_so(self):
        # What a process sees at its start, and how it copies large blocks, moves any row, and not alike on both sides: a long one and a
        # landing row too.
        self.rows["landing"] = {"case": "c", "crates": ["nrese-store"], "landing": "rebuild", "bound": 0.005, "sizes": [100, 200]}
        self.calls |= {(side, name): 30_000 for side in night.SIDES for name in ("other", "landing")}
        changed = "the tool has changed since the earlier tables, so no row has a best to compare with"
        self.start = ""
        self.report()
        before, self.start = self.kept("before"), "same"
        self.assertEqual([], [name for name, row in self.report(best=[before]).items() if "above" in row])
        self.assertIn(changed, night.table(self.said).splitlines()[0])
        self.assertIn("; before started its processes otherwise", self.said["best"])
        now = self.kept("now")
        rows = self.report(best=[before, now])
        self.assertTrue(all("above" in rows[name] for name in ("star", "other", "after", "landing")))
        self.assertNotIn(changed, night.table(self.said))
        self.assertIn("; before started its processes otherwise", self.said["best"])
        # A job without a count has no start of its own to hold against theirs.
        self.report(result={"state": "failed"}, best=[now])
        self.assertNotIn(changed, night.table(self.said))

    def two(self, before: float, after: float, name: str = "tag") -> str:
        """From now on v0 is the last release and v-1 the first; the table counted at v0's tag, with "other" at BEFORE and AFTER a call."""
        self.first = {"name": "v-1", "commit": "9" * 40}
        with mock.patch.multiple(self, pair="9" * 40 + " " + "a" * 40, calls={**self.calls, ("before", "other"): before, ("after", "other"): after}):
            self.report()
            return self.kept(name)

    def tonight(self, before: float, after: float, *best: str) -> dict:
        self.calls |= {("before", "other"): before, ("after", "other"): after}
        return self.report(best=best)["other"]

    def test_a_row_is_judged_by_the_last_release_and_stays_open_against_the_first(self):
        tag = self.two(1000, 1060)
        # Level with v0, and 6 % above v-1 as v0 is: no cry, but a place above the quiet rows and in the first line.
        row = self.tonight(1060, 1060, tag)
        self.assertEqual((row["says"], row["first"]["says"], row["first"]["new"]), ("no more", "open", False))
        self.assertAlmostEqual(row["first"]["change"], 0.06)
        self.assertEqual(self.said["rows"][0]["row"], "other")
        lines = night.table(self.said).splitlines()
        self.assertIn("; against v-1: 1 open (other); ", lines[0])
        self.assertIn("| against v-1 |", next(line for line in lines if line.startswith("| row |")))
        self.assertIn("| +6.00 %, open |", next(line for line in lines if line.startswith("| other |")))
        # Once open, by the tag's table or a night's, it is open until it is within its bound (0.5 %).
        for after, says in ((1007.4, "open"), (1005.1, "open"), (1004.9, "no more"), (900, "no more")):
            with self.subTest(after):
                self.assertEqual(self.tonight(1060, after, tag)["first"]["says"], says)
        self.assertIn("; against v-1: 0 open; ", night.table(self.said).splitlines()[0])

    def test_a_row_that_became_dearer_than_the_first_release_stands_first_once(self):
        # v0 is 0.4 % above v-1 and tonight's head as much above v0: within its bound twice, and beyond it together.
        tag = self.two(1000, 1004)
        self.said_by = {("after", "after", 200): "rows 8"}
        row = self.tonight(1004, 1008, tag)
        self.assertEqual((row["says"], row["first"]["says"], row["first"]["new"], self.said["rows"][0]["row"]), ("more, within its bound", "open", True, "other"))
        self.assertIn("| **+0.80 %, open, new** |", night.table(self.said))
        again = self.tonight(1004, 1008, tag, self.kept("last"))
        self.assertEqual((again["first"]["new"], self.said["rows"][0]["row"]), (False, "after"))
        # Opened by a night, it doesn't leave by the margin either; one that never was open is at its limit there.
        self.assertEqual(self.tonight(1004, 1006, tag, self.kept("last"))["first"]["says"], "open")
        self.assertEqual(self.tonight(1004, 1006, tag)["first"]["says"], "at its limit")

    def test_where_the_product_s_spread_reaches_the_bound_a_row_is_at_its_limit_and_named(self):
        self.rows["other"] = {"case": "c", "crates": ["nrese-store"], "landing": "classify-horn", "bound": 0.01, "sizes": [100, 200]}
        self.asked.pop("other")
        # 1.6 % above v-1 at a bound of 1 %, by two counts whose equal runs lie 1.7 % apart each.
        for apart, says in ((1700, "at its limit"), (0, "open")):
            with self.subTest(apart), mock.patch.object(self, "noise", {("after", "other"): apart}):
                tag = self.two(1000, 1009)
                self.assertEqual(self.tonight(1009, 1016.1, tag)["first"]["says"], says)
        # Twice its bound above v-1 at the tag, but unsteady there, so never open; and tonight's head is level with v0.
        with mock.patch.object(self, "noise", {("after", "other"): 1700}):
            tag = self.two(1000, 1020)
        self.assertEqual(next(row for row in self.said["rows"] if row["row"] == "other")["says"], "unsteady")
        self.assertEqual(self.tonight(1020, 1020, tag)["says"], "no more")
        lines = night.table(self.said).splitlines()
        self.assertIn("; against v-1: 0 open, 1 at its limit (other); ", lines[0])
        self.assertIn("| +2.00 %, at its limit |", next(line for line in lines if line.startswith("| other |")))
        self.assertEqual(self.said["rows"][0]["row"], "other")

    def test_the_last_release_s_own_count_tells_where_the_tag_s_table_no_longer_holds(self):
        # The same program counts 1 % more than at the tag: what the row does has changed, and v-1 wasn't asked.
        tag = self.two(1000, 1060)
        row = self.tonight(1070.6, 1070.6, tag)
        self.assertEqual((row["says"], row["first"]), ("no more", {"says": "to be counted again"}))
        self.assertIn("; against v-1: 0 open, 1 to be counted again (other); ", night.table(self.said).splitlines()[0])
        self.assertEqual(self.said["rows"][0]["row"], "other")
        # Equal runs that lie as far apart don't tell it.
        with mock.patch.object(self, "noise", {("after", "other"): 1000}):
            tag = self.two(1000, 1060)
        self.assertEqual(self.tonight(1070.6, 1070.6, tag)["first"]["says"], "open")
        # A classification may differ by its whole bound from job to job.
        for landing, says in (("rebuild", "to be counted again"), ("classify-horn", "open")):
            with self.subTest(landing):
                self.rows["other"] = {"case": "c", "crates": ["nrese-store"], "landing": landing, "bound": 0.01, "sizes": [100, 200]}
                self.asked.pop("other", None)
                self.assertEqual(self.tonight(1068.5, 1068.5, self.two(1000, 1060))["first"]["says"], says)

    def test_what_is_not_known_against_the_first_release_is_named(self):
        tag = self.two(1000, 1060)
        self.assertEqual(self.tonight(1060, 1060, tag)["first"]["says"], "open")
        # An open row that is asked otherwise from now on doesn't leave the first line.
        self.rows["other"] = {**self.rows["other"], "query": "s/other"}
        self.assertEqual(self.tonight(1060, 1060, tag)["first"], {"says": "not counted"})
        self.assertIn("; against v-1: 0 open, 1 not counted (other); ", night.table(self.said).splitlines()[0])
        self.assertEqual(self.said["rows"][0]["row"], "other")
        # Nor is "0 open" said where there is nothing to say it by.
        for given in ({}, {"result": {"state": "failed"}, "best": [tag]}):
            with self.subTest(given):
                self.report(**given)
                self.assertIn("; against v-1: nothing is known; " if not given else "", night.table(self.said).splitlines()[0])
                self.assertNotIn("0 open", night.table(self.said))
        self.report()
        self.assertIn("no table of 999999999 to aaaaaaaaa was given", self.said["best"])
        self.report(best=[tag, self.two(1000, 1000, "newer")])
        self.assertIn("2 tables of 999999999 to aaaaaaaaa were given: tag, newer; the last one with a row counts", self.said["best"])

    def test_with_a_new_last_release_the_bests_begin_anew(self):
        with mock.patch.multiple(self, pair="9" * 40 + " " + "c" * 40, calls={**self.calls, ("after", "other"): 800}):
            self.report()
            old = self.kept("old")
        tag = self.two(1000, 947)
        row = self.tonight(947, 900, tag, old)
        self.assertEqual((row["says"], "above" in row), ("fewer", False))
        self.assertIn("old is against another release: 999999999, not aaaaaaaaa", self.said["best"])
        last = self.kept("last")
        self.assertAlmostEqual(self.tonight(947, 945, tag, last)["above"], 0.05)

    def test_a_row_that_a_release_answers_otherwise_has_no_figure_against_the_first(self):
        self.rows["other"] = {"case": "c", "crates": ["nrese-store"], "landing": "rebuild", "bound": 0.005, "sizes": [100, 200]}
        self.asked.pop("other")
        for side in night.SIDES:  # v-1 beside v0, then v0 beside tonight's head
            with self.subTest(side):
                self.said_by = {("before", "other", calls): "rows 6" for calls in (100, 200)} if side == "before" else {}
                tag, self.said_by = self.two(1000, 1000), {("after", "other", calls): "rows 6" for calls in (100, 200)} if side == "after" else {}
                row = self.tonight(1000, 1400, tag)
                self.assertEqual((row["says"], row["first"]), ("more" if side == "before" else "not comparable", {"says": "answers otherwise"}))
                self.assertIn("; against v-1: 0 open, 1 answers otherwise (other); ", night.table(self.said).splitlines()[0])

    def test_a_gain_that_has_to_stay_is_held_against_the_first_release_alone(self):
        self.rows["other"] = {**self.rows["other"], "bound": -0.5}
        tag = self.two(1000, 400)
        self.assertEqual(next(row for row in self.said["rows"] if row["row"] == "other")["says"], "fewer")
        # v0 has the gain already: level with it is no loss, and more than it is one by the usual bound.
        for after, says, first in ((400, "no more", "no more"), (404, "more", "no more"), (501, "more", "no more"), (510, "more", "open")):
            with self.subTest(after):
                row = self.tonight(400, after, tag)
                self.assertEqual((row["says"], row["first"]["says"]), (says, first), row)
        # A gain made since v0: a head that loses it is new above v-1's limit and stands on top, also over a row that isn't known.
        tag = self.two(1000, 1000)
        self.assertEqual(self.tonight(1000, 400, tag)["first"]["says"], "no more")
        self.said_by = {("after", "after", 200): "rows 8"}
        row = self.tonight(1000, 1000, tag)
        self.assertEqual((row["says"], row["first"]["says"], row["first"]["new"], self.said["rows"][0]["row"]), ("no more", "open", True, "other"))
        self.said_by = {}
        # Counted against v-1 itself, the row says so.
        self.two(1000, 510)
        self.assertEqual(next(row for row in self.said["rows"] if row["row"] == "other")["says"], "gain shrank")

    def test_a_table_that_is_no_basis_is_left_out_and_named(self):
        self.report()
        kept, self.crates = self.kept("whole"), "nrese-store"
        self.report()
        self.report(best=[kept, self.kept("part")])
        self.assertTrue(self.said["best"].startswith("3 of 5 rows have a best to compare with, from 2 earlier tables; part has only the rows for nrese-store"), self.said["best"])
        for self.history, self.pair, why in ((False, self.pair, "whole counted bbbbbbbbb, which isn't in this head's history"), (True, "c" * 40 + " " + "b" * 40, "whole is against another release")):
            self.assertFalse(any("above" in row for row in self.report(best=[kept]).values()))
            self.assertIn(why, night.table(self.said))
            self.assertIn("no row has a best to compare with", night.table(self.said))

    def test_a_release_s_own_table_is_a_best_for_every_head(self):
        # A patch release stands on a branch of its own: what a row cost there may not come back on any other.
        self.calls["after", "other"], self.history = 900, False
        with mock.patch.object(self, "pair", "a" * 40 + " " + "c" * 40):
            self.report()
            release = self.kept("release")
        self.calls["after", "other"] = 1000
        for self.tags in ("", "v0.1.0-pre.1\n", "v0-prototype\n"):
            with self.subTest(self.tags):
                self.assertNotIn("above", self.report(best=[release])["other"])
                self.assertIn("release counted ccccccccc, which isn't in this head's history and has no release's tag here", self.said["best"])
        self.tags = "kept\nv0.1.0\n"
        row = self.report(best=[release])["other"]
        self.assertEqual((row["says"], row["rose"], row["best"], self.said["rows"][0]["row"]), ("no more", True, "ccccccccc", "other"))

    def test_json_is_an_option_anywhere_and_a_best_that_is_no_table_stops_the_report(self):
        self.report()
        kept, other = self.kept("kept"), str(self.out / "none.json")
        for options, says in ((["--json", "--best", kept], 0), (["--best", kept, "--json"], 0), (["--best", kept, other], 2)):
            given = io.StringIO(json.dumps({"result": DONE, "run_path": str(self.out)}))
            with self.subTest(options), mock.patch("sys.stdin", given), mock.patch("sys.stdout", io.TextIOWrapper(io.BytesIO())) as out, mock.patch("sys.stderr", io.StringIO()) as err:
                self.assertEqual(night.main(["report", "j", *options]), says)
                out.flush()
                if says:
                    self.assertEqual((out.buffer.getvalue(), other in err.getvalue()), (b"", True))
                else:
                    self.assertTrue(json.loads(out.buffer.getvalue())["best"].startswith("3 of 5 rows have a best"))

    def test_the_first_line_says_what_was_asked_for_and_what_is_not_known(self):
        self.crates = "nrese-store"
        self.calls["after", "other"] = 1010
        self.asked["after"]["after"] = {"answer": "", "error": "refused"}
        self.report()
        self.assertIn("Only nrese-store: 5 of 9 rows for 1 of 9 catalogued cases. 1 counted more than their bound against v0 (aaaaaaaaa), "
                      "no row has a best to compare with; 0 more, within their bound; 1 not known.", night.table(self.said).splitlines()[0])
        self.assertIn("| after | **no count** |", night.table(self.said))
        self.assertIn("before alone one; after alone three", night.table(self.said))

    def test_a_row_is_unsteady_only_where_its_spread_leaves_the_bound_open(self):
        # Its runs lie 3 % of the work apart: 2 % may be nothing, 10 % can't be, and neither can 10 % fewer be a loss.
        for after, says in ((1020, "unsteady"), (1100, "more"), (900, "fewer")):
            with self.subTest(after):
                self.calls["after", "other"], self.noise = after, {("before", "other"): 3000}
                row = self.report()["other"]
                self.assertEqual((row["says"], row["compared"]), (says, says != "unsteady"))
                self.assertIn(f"{int(says == 'unsteady')} not known", night.table(self.said).splitlines()[0])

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

    def test_the_planted_loss_is_found_where_it_stands_on_its_own_bound(self):
        # Its twin is 1.5 % cheaper, so it is 0.5 % dearer than the release, give or take 0.1 %.
        self.calls["after", "star"], self.calls["after", "planted"], self.noise = 985, 1005, {("before", "planted"): 100}
        rows = self.report()
        self.assertEqual((self.said["planted"], rows["planted"]["says"], rows["other"]["compared"]), ("found", "planted", True))

    def test_a_wrong_answer_gives_no_count(self):
        for change, says, why in (({"digest": "e"}, "not comparable", "not the same ones"), ({"answer": "", "error": "refused"}, "no count", "refused")):
            with self.subTest(why):
                self.asked["other"]["after"] = {**self.asked["other"]["before"], **change}
                row = self.report()["other"]
                self.assertEqual((row["compared"], row["says"], row.get("failed", [])), (False, says, ["after"] if says == "no count" else []))
                self.assertIn(why, row["why"][0])
        self.asked["other"]["after"] = {**self.asked["other"]["before"], "digest": "e"}
        self.rows["other"] = {**self.rows["other"], "compare": "rows"}
        self.assertTrue(self.report()["other"]["compared"], "a choice the query leaves was taken for a wrong answer")
        for change, why in (({"rows": 8}, "not 8"), ({"cache": "all hits"}, "not all hits, 7")):
            self.rows["other"] = {**self.rows["star"], **change}
            self.assertIn(f"answered rows 7, {why}", self.report()["other"]["why"][0])

    def test_a_counted_run_that_fails_names_the_side_it_failed_on(self):
        for sides in (("before",), ("after",), night.SIDES):
            with self.subTest(sides):
                self.said_by = {(side, "other", 200): "" for side in sides}  # as a run that timed out leaves it
                row = self.report()["other"]
                self.assertEqual((row["says"], row["failed"], len(row["why"])), ("no count", list(sides), len(sides)))

    def test_an_answer_that_is_kept_no_longer_is_no_gain(self):
        for kept in (3, 0):
            said = {"queries": [{"rows": 7, "cache_entries": kept}], "cache": {"hits": 0}}
            self.assertEqual(night.answer(said), f"no hits, {kept} kept, rows 7")
        # The cache is emptied before each call of a row that may not hit and has no subject to change.
        self.rows["other"] = {**self.rows["other"], "cache": "no hits"}
        for before, after, says, why in (("3 kept, ", "3 kept, ", "no more", ""), ("3 kept, ", "0 kept, ", "no count", "after answered no hits, 0 kept, rows 7, not no hits, some kept, 7"),
                                         ("3 kept, ", "", "no count", "after answered no hits, rows 7, not no hits, some kept, 7"), ("3 kept, ", "1 kept, ", "not comparable", "before no hits, 3 kept, rows 7, after no hits, 1 kept, rows 7")):
            with self.subTest(after):
                said = {"before": f"no hits, {before}rows 7", "after": f"no hits, {after}rows 7"}
                self.asked["other"] = {side: {**self.asked["other"][side], "answer": said[side]} for side in night.SIDES}
                self.said_by = {(side, "other", calls): said[side] for side in night.SIDES for calls in (100, 200)}
                row = self.report()["other"]
                self.assertEqual(row["says"], says, row)
                self.assertIn(why, " ".join(row["why"]))

    def test_a_load_under_rules_counts_only_with_the_facts_they_derive(self):
        report = {"loaded": 7, "reason": {"inferred": 30}}
        self.assertEqual((night.answer({"loaded": 7}), night.answer(report)), ("loaded 7", "inferred 30, loaded 7"))
        self.rows["other"] = {**self.rows["other"], "inferred": 30}
        # A rule that derives nothing is no gain.
        for said, says in (("inferred 30, loaded 7", "no more"), ("inferred 0, loaded 7", "no count"), ("inferred 301, loaded 7", "no count"), ("loaded 7", "no count")):
            with self.subTest(said):
                self.asked["other"]["after"] = {**self.asked["other"]["before"], "answer": said}
                self.asked["other"]["before"] = {**self.asked["other"]["before"], "answer": "inferred 30, loaded 7"}
                self.said_by = {(side, "other", calls): "inferred 30, loaded 7" for side in night.SIDES for calls in (100, 200)}
                row = self.report()["other"]
                self.assertEqual(row["says"], says, row)
                if says == "no count":
                    self.assertIn(f"after answered {said}, not inferred 30, 7", row["why"])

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

    def test_mispredicted_branches_put_a_row_among_those_to_be_timed_and_judge_nothing(self):
        self.rows["other"] = {**self.rows["other"], "code": True}
        # By 5 % at least, and by 200 a call or 3 per 1,000 instructions, whichever is less: each limit, and just below it. And none,
        # though it misses ten times the code lines.
        for self.work, self.wrong, self.missed, timed in (
                (1_000_000, (3000, 3200), (112, 112), True), (1_000_000, (3000, 3199), (112, 112), False), (1_000_000, (10000, 10500), (112, 112), True),
                (1_000_000, (10000, 10499), (112, 112), False), (15_000, (100, 145), (112, 112), True), (15_000, (100, 144), (112, 112), False),
                (1_000_000, (5000, 5000), (-0.25, 1120), False)):
            with self.subTest(self.wrong):
                row = self.report()["other"]
                self.assertEqual((row["says"], row["lines"], row["branches"], row["time"].startswith("to be timed")), ("no more", list(self.missed), list(self.wrong), timed))
                self.assertIn(f"| {round(self.missed[0]):,} to {self.missed[1]:,} | {self.wrong[0]:,} to {self.wrong[1]:,} |", night.table(self.said))
        # A job counted before the second limit was there is judged by the first alone.
        self.work, self.wrong, self.code = 15_000, (100, 145), {x: y for x, y in self.code.items() if x != "per_thousand"}
        self.assertEqual(self.report()["other"]["time"], "no time here")
        # One of its simulated runs failed, answered otherwise or left no log: that is not known, and all else stands.
        for self.last, log in (("1\trows 7", True), ("0\trows 8", True), ("0\trows 7", False)):
            with self.subTest(self.last, log=log):
                self.write()
                if not log:
                    (self.out / "logs/after-other-200-8.log").unlink()
                rows = self.report(write=False)
                self.assertTrue(all(row["compared"] for row in rows.values()))
                self.assertEqual((rows["other"]["says"], rows["other"]["lines"], rows["other"]["time"]), ("no more", None, "no time here"))
                self.assertIn("| not known | not known | no time here |", night.table(self.said))

    def test_a_row_to_be_timed_is_named_in_the_first_line_and_stands_under_those_that_say_more(self):
        self.rows["other"], self.rows["after"] = {**self.rows["other"], "code": True}, {**self.rows["after"], "code": True}
        self.wrong, self.calls["after", "star"], self.calls["after", "planted"] = (5000, 5800), 1010, 1030
        self.asked["fits"]["after"] = {"answer": "", "error": "memory limit"}
        self.asked["after"]["after"] = {"answer": "", "error": "refused"}
        self.report()
        self.assertIn("; 1 of 1 simulated rows to be timed: other, not known: after; ", night.table(self.said).splitlines()[0])
        self.assertEqual([row["row"] for row in self.said["rows"]], ["star", "fits", "other", "after", "planted"])
        self.wrong = (5000, 5000)
        self.report()
        self.assertIn("; 0 of 1 simulated rows to be timed, not known: after; ", night.table(self.said).splitlines()[0])
        self.last = "1\trows 7"
        self.report()
        self.assertIn("; 0 of 0 simulated rows to be timed, not known: after, other; ", night.table(self.said).splitlines()[0])

    def test_another_route_stands_beside_the_figure(self):
        self.asked["other"]["after"]["operators"] = ["merge join"]
        self.asked["after"]["before"]["runs"] = 1
        rows = self.report()
        self.assertTrue(rows["other"]["compared"] and rows["after"]["compared"])
        for name, note in (("other", "after took another route: no index scan in merge join"), ("after", "before merged the commits into the load")):
            self.assertIn(note, rows[name]["why"])
            self.assertIn(note, rows[name]["doubt"])
        self.assertEqual(rows["star"]["doubt"], [])

    def test_a_read_that_no_longer_fits_its_limit_says_so(self):
        self.assertEqual(self.report()["fits"]["says"], "fits")
        self.asked["fits"]["after"] = {"answer": "", "error": "memory limit"}
        self.assertEqual(self.report()["fits"]["says"], "no longer fits")
        self.asked["fits"]["before"] = {"answer": "", "error": "memory limit"}
        self.assertEqual(self.report()["fits"]["says"], "no count")

    def test_a_row_that_a_side_was_not_asked_has_no_count(self):
        # A missing answer is no answer, for a read under a limit and for a counted row alike.
        for name in ("fits", "other", "after"):
            for sides in (("before",), ("after",), night.SIDES):
                with self.subTest(name, sides=sides), mock.patch.dict(self.asked, {name: {side: x for side, x in self.asked[name].items() if side not in sides}}):
                    row = self.report()[name]
                    self.assertEqual((row["compared"], row["says"], row["why"]), (False, "no count", [f"{side} wasn't asked" for side in sides]))
        with mock.patch.dict(self.asked):
            del self.asked["fits"]
            self.assertEqual(self.report()["fits"]["says"], "no count")
        self.assertEqual(self.report()["fits"]["says"], "fits")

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


@unittest.skipUnless(BASH, "needs bash")
class Command(unittest.TestCase):
    def test_a_job_that_has_not_ended_or_is_not_known_has_one_line_and_no_table(self):
        with tempfile.TemporaryDirectory() as scratch:
            fleet = Path(scratch) / "fleet"
            # As the fleet answers: below its sentence on a job it doesn't know stand suggestions.
            fleet.write_text('#!/bin/sh\n[ "$2" != gone ] || { echo "no job gone"; echo "  next: fleet status x"; exit 1; }\necho "{\\"state\\": \\"$2\\"}"\n', encoding="utf-8", newline="\n")
            fleet.chmod(0o755)
            for job, code, says in (("running", 3, "count: running hasn't ended: it is running\n"), ("gone", 4, "count: no job gone\n")):
                done = subprocess.run([BASH, (ROOT / "benches/count/night.sh").as_posix(), "report", job], capture_output=True, encoding="utf-8", timeout=120,
                                      stdin=subprocess.DEVNULL, env={**os.environ, "FLEET_OWNER": "t", "NRESE_FLEET_BIN": fleet.as_posix()})
                self.assertEqual((done.returncode, done.stdout, done.stderr), (code, "", says))


if __name__ == "__main__":
    unittest.main()
