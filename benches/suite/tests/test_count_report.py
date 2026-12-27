"""What an instruction count's report rests on (benches/count/report.py).

Spec: a case has a figure only from every planned run of both sides, with one answer, by two different
programs, and out of files that are whole.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

READS = ("benches/count/report.py",)

ROOT = Path(__file__).resolve().parents[3]
spec = importlib.util.spec_from_file_location("count_report", ROOT / "benches/count/report.py")
count = importlib.util.module_from_spec(spec)
spec.loader.exec_module(count)


class Copies(unittest.TestCase):
    def test_the_job_is_given_both_thresholds_above_any_block(self):
        given = dict(one.split("=") for one in count.COPIES.split(":"))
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

    def finished(self) -> dict:
        """What each case's sides count, or what is said of the whole job."""
        return count.finished(self.out, count.CASES, 5, lambda counts, case: [count.work(counts, side, case, count.CASES, 5) for side in ("before", "after")])[1]

    def report(self) -> dict:
        self.write("counts.tsv", "\n".join("\t".join(map(str, (*key, *row))) for key, row in self.rows.items()))
        return self.finished()

    def assert_none(self, says: str):
        self.assertEqual(self.report(), dict.fromkeys(count.CASES, (False, says)))

    def test_a_case_s_spread_leaves_out_its_highest_and_its_lowest_run(self):
        # Hand-worked: the work is 2,000,000 - 1,000,000, and 1,998,000 to 2,002,000 is 0.4 % of it.
        self.set("before", [1_990_000, 1_998_000, 2_000_000, 2_002_000, 2_050_000])
        self.assertEqual(self.report()["commit"][0][:2], (1_000_000, 0.004))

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
                rows = self.report()
                self.assertTrue(rows["commit"][1].startswith("after"), rows["commit"])
                self.assertEqual([case for case, sides in rows.items() if isinstance(sides[1], str)], ["commit"])

    def test_one_program_on_both_sides_is_not_compared(self):
        # Two counts of one binary say "no difference" whatever the code.
        self.write("sha256.txt", "1" * 64 + "  before\n" + "1" * 64 + "  after")
        self.assert_none("not compared: both sides are one program")

    def test_sides_the_job_refused_are_not_comparable(self):
        self.write("refused.txt", "before: the runner doesn't build")
        self.assert_none("not comparable: before: the runner doesn't build")

    def test_a_runner_that_fails_its_own_checks_gives_no_count(self):
        self.write("broken.txt", "the runner's tests")
        self.assert_none("no count: the runner failed: the runner's tests")

    def test_a_result_that_is_not_whole_has_no_figures(self):
        # Spec: no figure from a file that is missing, cut or damaged, however good the rest is. Every file is whole again
        # for the next line of the table.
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
                with self.assertRaises((OSError, ValueError)):
                    self.finished()


if __name__ == "__main__":
    unittest.main()
