"""A target list's one parser (scripts/lib/target_list.py), which the contract, the push and quick tiers, the
fuzz campaign and the seed sweep all read a list through.

Spec (the seeds list, the orchestrator's ruling of 2 Dec 2026 on its review): one grammar, one set of
refusals for every reader, so a line one reader drops or misreads can't run under another; and before a reader
runs anything, each line selects a test its binary runs, by the compiled inventory, so a line on an ignored
test, a test a `cfg` leaves out, or a target Cargo no longer builds fails instead of running nothing.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_target_list.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
READS = ("scripts/lib/target_list.py", "scripts/lib/source-scans.txt")
SCRIPT = ROOT / "scripts" / "lib" / "target_list.py"
sys.path.insert(0, str(SCRIPT.parent))
import target_list  # noqa: E402


def refusal(text: str) -> str:
    try:
        target_list.parse(text, "list")
    except target_list.Refused as refused:
        return str(refused)
    return ""


class Grammar(unittest.TestCase):
    def test_a_list_reads_its_lines_its_caps_and_its_tests_not_run(self):
        run, not_run = target_list.parse(
            "# a comment\n\na:lib:m::t\r\nb:it:x::y memory_mib=8192\n# not run: c:it:z - fixed cases\n", "list")
        self.assertEqual([(line.key, line.memory_mib, line.number) for line in run],
                         [(("a", "lib", "m::t"), None, 3), (("b", "it", "x::y"), 8192, 4)], "SPEC lines")
        self.assertEqual(not_run, {("c", "it", "z"): "fixed cases"}, "SPEC not-run")
        self.assertEqual([line.binary for line in run], ["a", "b::it"], "SPEC binary ids, as nextest names them")

    def test_every_malformed_line_is_refused_with_its_file_and_line(self):
        # Each the review's or a near case: a reader that dropped, cut or passed it on ran something else.
        cases = {
            " a:lib:t": "list:1: whitespace at the start or end of the line",
            "a:lib:t ": "list:1: whitespace at the start or end of the line",
            "a:lib:t memory_mib=8GiB": "list:1: a line is crate:target:filter",
            "a:lib:t memory_mib=0": "list:1: a line is crate:target:filter",
            "a:lib:t\tmemory_mib=1": "list:1: a line is crate:target:filter",
            "a:lib:t memory_mib=1 memory_mib=2": "list:1: a line is crate:target:filter",
            "a:lib:t other=1": "list:1: a line is crate:target:filter",
            "a:lib:": "list:1: a line is crate:target:filter",
            "a:lib": "list:1: a line is crate:target:filter",
            "# not run: a:lib:t": "list:1: a not-run line is",
            "# not run a:lib:t - why": "list:1: a not-run line is",
            "a:lib:t\na:lib:t": "list:2: a:lib:t again (line 1)",
            "a:lib:t\n# not run: a:lib:t - why": "list:2: a:lib:t again (line 1)",
        }
        for text, message in cases.items():
            with self.subTest(text=text):
                self.assertIn(message, refusal(text), "SPEC refused")
        self.assertEqual(refusal(" a:lib:t\nb:lib:u memory_mib=x").count("\n"), 1, "SPEC every refusal named")

    def test_an_unreadable_list_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaises(target_list.Refused, msg="SPEC unreadable"):
                target_list.read(Path(directory) / "missing.txt")
            bad = Path(directory) / "bad.txt"
            bad.write_bytes(b"a:lib:\xff\n")
            with self.assertRaises(target_list.Refused, msg="SPEC undecodable"):
                target_list.read(bad)

    def test_the_checked_in_lists_parse(self):
        for name in ("fuzz-targets.txt", "explorer-targets.txt", "source-scans.txt"):
            with self.subTest(name=name):
                target_list.read(ROOT / "scripts" / "lib" / name)


class Runnable(unittest.TestCase):
    LINES = "a:lib:m::run\na:lib:m::ignored\nb:it:gone\nc:lib:left_out\n"

    def nextest_json(self) -> str:
        # `cargo nextest list --message-format json`, cut to what the parser reads: a crate's ignored test is
        # listed and marked; a test a `cfg` left out isn't listed; a target no longer built has no suite.
        return json.dumps({"rust-suites": {
            "a": {"testcases": {"m::run_one": {"ignored": False, "filter-match": {"status": "matches"}},
                                "m::ignored_one": {"ignored": True,
                                                   "filter-match": {"status": "mismatch", "reason": "ignored"}}}},
            "c": {"testcases": {"other": {"ignored": False, "filter-match": {"status": "matches"}}}},
        }})

    def test_a_line_selecting_no_test_its_binary_runs_is_named_by_nextest_s_inventory(self):
        run, _ = target_list.parse(self.LINES, "list")
        bad = target_list.runnable(run, target_list.nextest_inventory(self.nextest_json()))
        self.assertEqual([m.split(": selects")[0] for m in bad], ["a:lib:m::ignored", "b:it:gone", "c:lib:left_out"],
                         "SPEC named")

    def test_a_test_the_profile_s_default_filter_leaves_out_runs_nothing(self):
        """Sol's fix check of 2 Dec 2026: a nextest profile's default filter leaves a test listed and not ignored,
        its `filter-match` a mismatch; the run skips it while another line of the same binary keeps the step
        green. Spec: such a line selects no test that runs (pinned nextest's list schema, gate-tools.txt)."""
        inventory = json.dumps({"rust-suites": {"a": {"testcases": {
            "m::run_one": {"ignored": False, "filter-match": {"status": "matches"}},
            "m::filtered_one": {"ignored": False, "filter-match": {"status": "mismatch", "reason": "default-filter"}},
        }}}})
        run, _ = target_list.parse("a:lib:m::run\na:lib:m::filtered\n", "list")
        bad = target_list.runnable(run, target_list.nextest_inventory(inventory))
        self.assertEqual([m.split(": selects")[0] for m in bad], ["a:lib:m::filtered"], "SPEC the filtered line")

    def test_libtest_s_lists_give_the_same_answer(self):
        with tempfile.TemporaryDirectory() as directory:
            inventory = Path(directory)
            (inventory / "a@lib.all").write_text("m::run_one: test\nm::ignored_one: test\nm::bench: benchmark\n")
            (inventory / "a@lib.ignored").write_text("m::ignored_one: test\n")
            (inventory / "c@lib.all").write_text("other: test\n")
            (inventory / "c@lib.ignored").write_text("")
            run, _ = target_list.parse(self.LINES, "list")
            bad = target_list.runnable(run, target_list.libtest_inventory(inventory, run))
        self.assertEqual([m.split(": selects")[0] for m in bad], ["a:lib:m::ignored", "b:it:gone", "c:lib:left_out"],
                         "SPEC named")


class Command(unittest.TestCase):
    def run_it(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, "-I", "-B", str(SCRIPT), *args], capture_output=True, text=True)

    def test_lines_prints_the_given_crates_lines_and_a_refused_list_exits_2(self):
        with tempfile.TemporaryDirectory() as directory:
            good, bad = Path(directory) / "good.txt", Path(directory) / "bad.txt"
            good.write_text("a:lib:t memory_mib=8\nb:it:u\n")
            bad.write_text("a:lib:t\n b:it:u\n")
            done = self.run_it("lines", str(good), "b")
            self.assertEqual((done.returncode, done.stdout), (0, "b\tit\tu\t-\n"), "SPEC lines")
            self.assertEqual(self.run_it("lines", str(good)).stdout, "a\tlib\tt\t8\nb\tit\tu\t-\n", "SPEC lines")
            done = self.run_it("lines", str(bad), "a")
            self.assertEqual(done.returncode, 2, "SPEC refused whatever crates are asked for")
            self.assertIn("bad.txt:2: whitespace", done.stderr)

    def test_runnable_exits_1_naming_each_line_that_runs_nothing(self):
        with tempfile.TemporaryDirectory() as directory:
            path, inventory = Path(directory) / "list.txt", Path(directory) / "list.json"
            path.write_text(Runnable.LINES)
            inventory.write_text(Runnable().nextest_json())
            done = self.run_it("runnable", str(path), "--nextest", str(inventory), "a")
            self.assertEqual(done.returncode, 1, "SPEC runnable")
            self.assertIn("a:lib:m::ignored: selects no test a runs", done.stderr)
            self.assertNotIn("b:it:gone", done.stderr, "SPEC only the given crates")
            path.write_text("a:lib:m::run\n")
            self.assertEqual(self.run_it("runnable", str(path), "--nextest", str(inventory)).returncode, 0)


if __name__ == "__main__":
    unittest.main()
