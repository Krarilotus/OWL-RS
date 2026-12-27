"""A DL tool handed the case's time limit stops itself there and says so; the harness's kill is
only the backstop, so the engine's own answer is what the record keeps.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import sys
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/fast"))

import fast  # noqa: E402
from suitekit import cases  # noqa: E402

READS = ("benches/cases/core.toml", "benches/cases/sparql.toml", "benches/fast/compete.py",
         "benches/fast/fast.py", "benches/fast/release_gate.py", "benches/hosts.toml",
         "benches/suite/suitekit/*")

DATA = "dl-transitive-400.owl"
# The tableau's own stop on this case, measured from its process start, reading and normalising
# included: 30.21 s to 31.65 s on its 30 s limit (benches/baselines/fast/2026-10-06-*.json and
# 2026-10-12-ab-pooled-*.json, all `gave-up`). The largest is the run modelled here.
OWN_STOP_S = 31.65


def process_ending_at(seconds: float):
    """fast.container() for a tableau process that prints its answer after `seconds`: the
    harness's kill (exit 124) comes first when its limit is shorter."""
    def run(name, cap_gb, command, env=None, timeout=None):
        if timeout is not None and timeout < seconds:
            return 124, "", f"timed out after {timeout} s", timeout
        return 0, f"{DATA}\tgave-up\twhole_ms={seconds * 1000}\tdl.timeout\n", "", seconds
    return run


def measured(case: dict, ends: float) -> dict:
    with patch.object(fast, "native", side_effect=lambda text: text), \
            patch.object(fast, "container", side_effect=process_ending_at(ends)):
        return fast.measure(case, "contract", 1, {}, {}, DATA)


class ToolLimit(unittest.TestCase):
    """Spec: dl-transitive-400 (benches/cases/core.toml) declares `outcome = "gave-up"`: the
    engine stops itself at the case's limit and says so (fast.py: the tool's answer `gave-up`).
    The harness hands the tool that limit; its own kill is a backstop after it, so a tool that
    honours its limit records `gave-up`, and one that doesn't still ends as `timeout`."""

    def test_the_engine_s_own_stop_is_recorded(self):
        case = next(c for c in cases.load() if c["name"] == "dl-transitive-400")
        self.assertEqual((case["outcome"], case["timeout_s"]), ("gave-up", 30))
        record = measured(case, OWN_STOP_S)
        self.assertEqual(record["status"], "gave-up")
        self.assertEqual(fast.not_as_expected([{**record, "expected_outcome": "gave-up"}]), [])

    def test_a_tool_that_ignores_its_limit_is_a_timeout(self):
        case = next(c for c in cases.load() if c["name"] == "dl-transitive-400")
        record = measured(case, float("inf"))
        self.assertEqual(record["status"], "timeout")
        self.assertNotEqual(fast.not_as_expected([{**record, "expected_outcome": "gave-up"}]), [])


class RepeatedFiles(unittest.TestCase):
    """Spec: a tableau case's `repeat` hands one process its file that many times, and `--timeout`
    is each file's time (tableau_consistency.rs). dl-keys-2400: 12 files of 120 s each."""

    def case(self) -> dict:
        case = next(c for c in cases.load() if c["name"] == "dl-keys-2400")
        self.assertEqual((case["repeat"], case["timeout_s"]), (12, 120))
        return case

    def test_files_each_inside_the_limit_are_all_answered(self):
        # 12 files of 119 s: each inside its 120 s, together 1,428 s.
        def run(name, cap_gb, command, env=None, timeout=None):
            files = command.count(DATA)
            if timeout is not None and timeout < 119 * files:
                return 124, "", f"timed out after {timeout} s", timeout
            return 0, f"{DATA}\tinconsistent\twhole_ms=119000\n" * files, "", 119 * files

        with patch.object(fast, "native", side_effect=lambda text: text), \
                patch.object(fast, "container", side_effect=run):
            record = fast.measure(self.case(), "contract", 1, {"answer": "inconsistent"}, {}, DATA)
        self.assertEqual(record["status"], "ok")
        self.assertEqual(len(record["samples"][cases.WHOLE_RUN]), 12)

    def test_a_tool_that_ignores_every_limit_is_still_killed(self):
        self.assertEqual(measured(self.case(), float("inf"))["status"], "timeout")

    def killed_after(self, case: dict) -> float:
        with patch.object(fast, "native", side_effect=lambda text: text), \
                patch.object(fast, "container", return_value=(124, "", "timed out", 1)) as run:
            fast.measure(case, "contract", 1, {}, {}, DATA)
        return run.call_args.kwargs["timeout"]

    def test_many_files_are_killed_after_an_hour_at_most(self):
        # dl-datatypes hands over 600 files of 300 s each: 50 hours, if every one used its limit.
        case = next(c for c in cases.load() if c["name"] == "dl-datatypes")
        self.assertEqual((case["repeat"], "data_alt" in case, "timeout_s" in case), (300, True, False))
        self.assertEqual(self.killed_after(case), 3600)

    def test_a_file_s_own_limit_is_never_cut_by_the_hour(self):
        for repeat in (1, 12):
            with self.subTest(files=repeat):
                case = {**self.case(), "timeout_s": 7200, "repeat": repeat}
                self.assertEqual(self.killed_after(case), 7200 + fast.TOOL_GRACE_S)


if __name__ == "__main__":
    unittest.main()
