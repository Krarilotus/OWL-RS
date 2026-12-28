"""The outside check's certification counts (benches/reasoning/dl/outside.sh, its counts.txt): a wrong
answer the store didn't mark unsound is a breach, counted on the line that must stay empty, where the
references agree on it. A row set aside, where the two references differ, is no evidence of agreement
and is read by hand, so its wrong verdict is counted on a line of its own, never with the breaches,
and neither count hides the other.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_dl_outside_marks.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import isolation

READS = ("benches/reasoning/dl/outside.sh",)
SH = shutil.which("sh")

# Stand-ins for what outside.sh runs before it counts: git and docker answer, cargo names the test
# binary, and the binary passes its planted faults, then writes the fixed summary and ends as told.
STUBS = {
    "git": "#!/bin/sh\necho stand-in\n",
    "docker": "#!/bin/sh\necho stand-in\n",
    "cargo": "#!/bin/sh\nprintf '{\"executable\":\"%s\"}\\n' \"$STUB_TEST\"\n",
    "it": "#!/bin/sh\n"
          "case \"$*\" in *planted_*) echo 'test result: ok. 3 passed; 0 failed'; exit 0 ;; esac\n"
          "cp \"$STUB_SUMMARY\" \"$NRESE_DL_OUT/summary.tsv\" && : > \"$NRESE_DL_OUT/unwritten.tsv\"\n"
          "exit \"$STUB_EXIT\"\n",
}


def row(seed, name, verdict, outcome):
    """A summary.tsv row of outside.sh's shape: seed, shape, tags, name, the store's verdict, outcome, detail."""
    return f"{seed}\tshape\ttags\t{name}\t{verdict}\t{outcome}\tdetail\n"


@unittest.skipUnless(SH, "outside.sh is a sh script")
class OutsideMarks(unittest.TestCase):
    def counts(self, rows, cases, code):
        """outside.sh over ROWS (CASES seeds) as the test binary's summary, ending with CODE: counts.txt's
        lines and the script's exit."""
        with tempfile.TemporaryDirectory(prefix="nrese-outside-marks-") as tmp:
            tmp = Path(tmp)
            repo = isolation.checkout(tmp / "repo", *READS)
            stubs = tmp / "bin"
            stubs.mkdir()
            for name, text in STUBS.items():
                (stubs / name).write_text(text, newline="\n")
                (stubs / name).chmod(0o755)
            (tmp / "summary.tsv").write_text("".join(rows), newline="\n")
            done = subprocess.run(
                [SH, "benches/reasoning/dl/outside.sh", str(tmp / "out")], cwd=repo, capture_output=True, text=True,
                timeout=60, stdin=subprocess.DEVNULL,
                env=isolation.environment(PATH=f"{stubs}{os.pathsep}{os.environ['PATH']}", STUB_TEST=str(stubs / "it"),
                                          STUB_SUMMARY=str(tmp / "summary.tsv"), STUB_EXIT=str(code),
                                          NRESE_FUZZ_CASES=str(cases)))
            counts = tmp / "out" / "counts.txt"
            self.assertTrue(counts.is_file(), f"no counts.txt: {done.stdout}{done.stderr}")
            return counts.read_text().splitlines(), done.returncode

    def test_a_wrong_answer_set_aside_is_counted_apart_from_the_breaches(self):
        # Spec (outside.sh: rows set aside, where the references differ, are no evidence of agreement and
        # are read by hand; an unmarked wrong answer is the certification's breach): a wrong verdict on a
        # row set aside counts on its own line, not with the breaches; one where the references agree
        # counts with the breaches and not on that line. Worked by hand over each fixed summary.
        set_aside = [row(0, "q", "wrong", "set-aside"), row(0, "r", "agree", "pass")]
        breach = [row(1, "q", "wrong", "FAIL")]
        for rows, cases, code, breaches, by_hand in ((set_aside, 1, 0, 0, 1), (set_aside + breach, 2, 101, 1, 1)):
            with self.subTest(breaches=breaches):
                lines, exit_code = self.counts(rows, cases, code)
                self.assertIn(f"not marked and wrong (must be 0) {breaches}", lines, f"SPEC must-be-zero: {lines}")
                self.assertIn(f"set aside and wrong, read by hand {by_hand}", lines, f"SPEC set-aside-wrong: {lines}")
                self.assertEqual(exit_code, code, "SPEC outside-exit: the test binary's, the counts never change it")

    def test_a_run_in_which_nothing_was_compared_is_not_clean(self):
        # Spec (outside.sh: rows without a reference's answer are no evidence of agreement): where no reference answered, of
        # however few cases, the run doesn't end as clean; a judged write, a case's only row, is a comparison; a failure
        # it found keeps its own exit.
        refused = [row(0, "q", "reference-undecided", "reference-undecided"), row(1, "q", "reference-gap", "reference-gap")]
        writes = [row(0, "write", "agree", "pass"), row(1, "write", "agree", "pass")]
        for what, rows, code, ends in (("every query refused", refused, 0, 7), ("one judged beside them", [*refused, row(1, "r", "agree", "pass")], 0, 0),
                                       ("writes alone judged", writes, 0, 0),
                                       ("refused, and a failure found", refused, 101, 101)):
            with self.subTest(what):
                self.assertEqual(self.counts(rows, 2, code)[1], ends, "SPEC outside-nothing-compared")


if __name__ == "__main__":
    unittest.main()
