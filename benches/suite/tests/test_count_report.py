"""The report of an instruction count (benches/count/report.py): what may be read as a comparison.

Spec (benches/count/README.md): every report has its seven rows, says first what it can't see and how
many cases were compared; a case is compared only from every planned run of both sides, with one
answer, by two different programs, out of a job the fleet calls done, its result finished.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import importlib.util
import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

READS = ("benches/count/report.py",)

ROOT = Path(__file__).resolve().parents[3]
spec = importlib.util.spec_from_file_location("count_report", ROOT / "benches/count/report.py")
count = importlib.util.module_from_spec(spec)
spec.loader.exec_module(count)

SEVEN = ["commit", "request", "lookup", "lateral", "rebuild", "classify-horn", "classify-tableau"]
# The `state` in `fleet results JOB --json`'s `result`, from three real jobs, one for each way to end.
DONE, FAILED, CANCELLED = {"state": "done"}, {"state": "failed"}, {"state": "cancelled"}


class Copies(unittest.TestCase):
    def test_the_job_is_given_both_thresholds_above_any_block(self):
        with mock.patch("sys.stdout", io.StringIO()) as out:
            self.assertEqual(count.main(["copies"]), 0)
        given = dict(one.split("=") for one in out.getvalue().strip().split(":"))
        self.assertEqual(set(given), {"glibc.cpu.x86_rep_movsb_threshold", "glibc.cpu.x86_rep_stosb_threshold"})
        self.assertTrue(all(int(size) >= 2**30 for size in given.values()))


class Report(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.out = Path(self.scratch.name)
        self.write("pair.txt", "a" * 40 + " " + "b" * 40)
        self.write("sha256.txt", "1" * 64 + "  before\n" + "2" * 64 + "  after")
        self.write("host.txt", "host h")
        self.write("tools-after.txt", "release: 1")
        self.write("complete", "")
        # Each process costs 1,000,000 and the larger size 1,000,000 more, on both sides, in every run.
        self.rows = {(side, case, calls, run): [1_000_000 + 1_000_000 * (calls == max(sizes)), 0, f"calls {calls}"]
                     for side in ("before", "after") for case, sizes in count.CASES.items()
                     for calls in sizes for run in range(1, 6)}

    def write(self, name: str, text: str):
        (self.out / name).write_text(text + "\n", encoding="utf-8")

    def set(self, side: str, values: list[int], case="commit", calls=60):
        """CASE's five runs at SIDE and CALLS count VALUES."""
        for run, value in enumerate(values, 1):
            self.rows[side, case, calls, run][0] = value

    def report(self, result=DONE) -> tuple[str, dict[str, str]]:
        self.write("counts.tsv", "\n".join("\t".join(map(str, (*key, *row))) for key, row in self.rows.items()))
        text = count.report("j", {"result": result, "run_path": str(self.out)})
        return text, self.table(text)

    def table(self, text: str) -> dict[str, str]:
        table = [x.strip("| ").split(" | ") for x in text.splitlines() if x.startswith("| ")][1:]
        self.assertEqual([case for case, _ in table], SEVEN)
        return dict(table)

    def none(self, text: str, starts: str):
        """TEXT is a report without a count, each of its seven rows starting with STARTS."""
        for said in self.table(text).values():
            self.assertTrue(said.startswith(starts), said)
        self.assertIn("0 of 7 cases compared", text)

    def assert_none(self, starts: str, **given):
        self.none(self.report(**given)[0], starts)

    def test_its_first_lines_say_that_it_decides_nothing_and_what_it_cannot_see(self):
        for result in (DONE, FAILED):
            first = " ".join(self.report(result)[0].splitlines()[:3])
            for said in ("decides nothing", "time", "memory", "input and output", "waiting"):
                self.assertIn(said, first)

    def test_a_step_is_labelled_by_the_spread_first_and_then_the_threshold(self):
        # Hand-worked: the work before is 2,000,000 - 1,000,000. The spread leaves out the highest and the
        # lowest run: 1,998,000 to 2,002,000 is 0.4 % of the work, on one side.
        noisy = [1_990_000, 1_998_000, 2_000_000, 2_002_000, 2_050_000]
        table = [([2_010_000] * 5, None, "**a step**: +1.00 %"),
                 ([1_990_000] * 5, None, "**a step**: -1.00 %"),
                 ([2_002_500] * 5, None, "below the threshold: +0.25 %"),
                 ([2_003_000] * 5, noisy, "within the spread: +0.30 %"),
                 ([2_002_000] * 5, noisy, "within the spread: +0.20 %"),
                 ([2_005_000] * 5, noisy, "**a step**: +0.50 %"),
                 ([2_000_000] * 5, None, "within the spread: +0.00 %")]
        for after, before, said in table:
            with self.subTest(said):
                self.set("before", before or [2_000_000] * 5)
                self.set("after", after)
                text, rows = self.report()
                self.assertTrue(rows["commit"].startswith(said), rows["commit"])
                self.assertIn("7 of 7 cases compared", text)

    def test_both_classifications_have_a_threshold_of_1_percent_and_say_why(self):
        # Spec (README.md, "What a row says"): 15 equal runs of each differ by up to 0.8 % and 1.3 %.
        for case, why in (("classify-horn", "0.8 %"), ("classify-tableau", "1.3 %")):
            for after, label in ((2_009_000, "below the threshold: +0.90 %"), (2_011_000, "**a step**: +1.10 %")):
                with self.subTest(case, label=label):
                    self.set("after", [after] * 5, case, 1)
                    said = self.report()[1][case]
                    self.assertTrue(said.startswith(label), said)
                    self.assertTrue(said.endswith(f"threshold 1 %: 15 equal runs differed by up to {why}"), said)

    def test_a_case_with_a_failed_run_has_no_count_and_the_others_keep_theirs(self):
        key = ("after", "commit", 60, 3)
        good = {k: list(v) for k, v in self.rows.items()}
        for what, change in {"a run that failed": lambda: self.rows[key].__setitem__(1, 1),
                             "a run that counted nothing": lambda: self.rows[key].__setitem__(0, 0),
                             "a run without an answer": lambda: self.rows[key].__setitem__(2, ""),
                             "a run with another answer": lambda: self.rows[key].__setitem__(2, "calls 1"),
                             "no more for more calls": lambda: self.set("after", [1_000_000] * 5)}.items():
            with self.subTest(what):
                self.rows = {k: list(v) for k, v in good.items()}
                change()
                text, rows = self.report()
                self.assertTrue(rows["commit"].startswith("no count: after"), rows["commit"])
                self.assertIn("6 of 7 cases compared", text)

    def test_sides_that_answer_differently_are_not_comparable(self):
        for run in range(1, 6):
            self.rows["after", "rebuild", 100, run][2] = "inferred=1"
        text, rows = self.report()
        self.assertTrue(rows["rebuild"].startswith("not comparable"), rows["rebuild"])
        self.assertIn("6 of 7 cases compared", text)

    def test_one_program_on_both_sides_is_not_compared(self):
        # Two counts of one binary say "no difference" whatever the code.
        self.write("sha256.txt", "1" * 64 + "  before\n" + "1" * 64 + "  after")
        self.assert_none("not compared: both sides are one program")

    def test_sides_the_job_refused_are_not_comparable(self):
        self.write("refused.txt", "before: the runner doesn't build")
        self.assert_none("not comparable: before: the runner doesn't build")

    def test_a_runner_that_fails_its_own_checks_gives_no_count(self):
        self.write("broken.txt", "the runner's tests")
        self.assert_none("no count: failed on AFTER: the runner's tests")

    def test_only_a_job_the_fleet_calls_done_has_a_count_whatever_another_left(self):
        self.assertIn("7 of 7 cases compared", self.report(DONE)[0])
        # The last three: a word the fleet doesn't use for a state, no word, and no result at all.
        for result in (FAILED, CANCELLED, {**DONE, "state": "succeeded"}, {**DONE, "state": None}, None):
            with self.subTest(result=result):
                self.assert_none("no count: the job is", result=result)

    def test_a_result_that_is_not_whole_gives_seven_rows_without_a_count(self):
        # Spec (README.md, "What a row says"): no figure from a file that is missing, cut or damaged, however
        # good the rest is. Every file is whole again for the next line of the table.
        self.report()
        whole = {f.name: f.read_bytes() for f in self.out.iterdir()}
        counts, sums, pair = whole["counts.tsv"], whole["sha256.txt"], whole["pair.txt"]
        first = counts.split(b"\n")[0]
        for what, name, damaged in [
                ("no mark of a finished job", "complete", None), ("no counts", "counts.tsv", None),
                ("one program's hash cut", "sha256.txt", b"1" * 64 + b"  before\n" + b"1" * 10 + b"\n"),
                ("the hashes under other names", "sha256.txt", sums.replace(b"before", b"other")),
                ("the second commit cut", "pair.txt", pair[:42] + b"\n"), ("no text", "pair.txt", b"\xff\xfe"),
                ("a run missing", "counts.tsv", counts.replace(first + b"\n", b"")),
                ("a run twice", "counts.tsv", counts + first + b"\n"),
                ("a row cut", "counts.tsv", counts.replace(first, first[:20])),
                ("the last row cut", "counts.tsv", counts[:-3]),
                ("a count that is no number", "counts.tsv", counts.replace(first, first.replace(b"1000000", b"1e6")))]:
            with self.subTest(what):
                for file, content in whole.items():
                    (self.out / file).write_bytes(content)
                (self.out / name).unlink() if damaged is None else (self.out / name).write_bytes(damaged)
                self.assertNotEqual(damaged, whole[name])
                self.none(count.report("j", {"result": DONE, "run_path": str(self.out)}), "no count: ")

    def test_the_job_s_state_is_read_before_its_files_and_an_unreadable_answer_of_the_fleet_is_no_state(self):
        self.write("sha256.txt", "")
        (self.out / "pair.txt").write_bytes(b"\xff\xfe")
        self.none(count.report("j", {"result": FAILED, "run_path": str(self.out)}), "no count: the job is failed")
        for given in ("", '{"result": {"state": "do', "[]", '{"result": null}', '{"result": {"state": "done"}}'):
            with self.subTest(given), mock.patch("sys.stdin", io.StringIO(given)), \
                    mock.patch("sys.stdout", io.StringIO()) as said:
                self.assertEqual(count.main(["report", "j"]), 0)
                self.none(said.getvalue(), "no count: ")


if __name__ == "__main__":
    unittest.main()
