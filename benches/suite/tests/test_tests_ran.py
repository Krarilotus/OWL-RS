"""scripts/tests-ran.sh: a run of tests says how many ran, and fails on none. The outputs are as cargo-nextest
0.9.146 and libtest (Rust 1.98.1; Miri and doc tests alike) wrote them."""
import re
import shutil
import subprocess
import time
import unittest

import isolation

READS = ("scripts/**/*.sh", "benches/**/*.sh", ".github/workflows/*.yml", ".githooks/*")
RUN = [shutil.which("bash"), (isolation.ROOT / "scripts/tests-ran.sh").as_posix(), shutil.which("bash"), "-c"]
LIBTEST = "test result: ok. {} passed; {} failed; {} ignored; 0 measured; {} filtered out; finished in 0.00s\n"
NEXTEST = "     Summary [   0.006s] {} tests run: {} passed, {} skipped\n"
FAILS = "TESTS RUN: {} left out): none ran, so this run fails"


@unittest.skipUnless(RUN[0], "a bash script")
class TestsRan(unittest.TestCase):
    def test_the_number_is_said_and_a_run_without_a_test_fails(self):
        # Spec (a comparison was green without having run a test): the programs' own whole result lines count; none ran
        # or none read fails; the allowance covers only a run that left nothing out; a command's own failure stands.
        line, one = LIBTEST.format(9, 0, 0, 0), LIBTEST.format(1, 0, 0, 0)
        for name, output, code, allow, want, said in (
                ("two programs", LIBTEST.format(2, 0, 0, 1) + LIBTEST.format(1, 0, 1, 0), 0, "", 0, "TESTS RUN: 3 (2 left out)"),
                ("nextest, coloured", "\x1b[32;1m     Summary\x1b[0m [   0.004s] \x1b[1m1\x1b[0m test run: 1 passed, \x1b[1m1\x1b[0m \x1b[33;1mskipped\x1b[0m\n", 0, "", 0, "TESTS RUN: 1 (1 left out)"),
                ("one failed", LIBTEST.format(1, 1, 0, 0), 101, "", 101, "TESTS RUN: 2 (0 left out)"),
                ("a wrong name", LIBTEST.format(0, 0, 0, 2), 0, "", 4, FAILS.format("0 (2")),
                ("only ignored", LIBTEST.format(0, 0, 1, 0), 0, "none-there", 4, FAILS.format("0 (1")),
                ("none there", LIBTEST.format(0, 0, 0, 0), 0, "", 4, FAILS.format("0 (0")),
                ("none there, allowed", NEXTEST.format(0, 0, 0), 0, "none-there", 0, "TESTS RUN: 0 (0 left out), as its caller allows"),
                ("nextest told to pass", NEXTEST.format(0, 0, 9), 0, " --no-tests=pass", 0, "TESTS RUN: 0 (9 left out), as its caller allows"),
                ("nextest told to pass, allowed none there", NEXTEST.format(0, 0, 9), 0, "none-there --no-tests=pass", 4, FAILS.format("0 (9")),
                ("a failed build", "error: no\n", 101, "", 101, "TESTS RUN: no count could be read, so this run fails"),
                ("no count", "error: no\n", 0, "none-there", 4, "TESTS RUN: no count could be read, so this run fails"),
                ("a test's own words", f"    {line}test a ... {line}{line[:-1]} it said\n{one}", 0, "", 0, "TESTS RUN: 1 (0 left out)")):
            with self.subTest(name):
                done = subprocess.run([*RUN, 'printf %s "$1" >&2; exit $2', "run", output, str(code), *allow.split(" ")[1:]], timeout=60,
                                      env=isolation.inherit() | {"NRESE_NO_TESTS": allow.split(" ")[0]}, capture_output=True, encoding="utf-8")
                self.assertEqual((done.returncode, done.stdout), (want, f"{output}{said}\n"), f"SPEC tests-ran: {done.stderr}")

    def test_a_line_is_passed_on_as_it_comes_and_a_stop_reaches_the_command(self):
        # Spec: the log is live (the command waits for an answer to `up`); a stop of the group (timeout's, as the
        # fleet's) lets the command end its own way, its last words in the log; it never sees the allowance.
        command = 'trap "echo last words; exit 9" TERM; echo "up ${NRESE_NO_TESTS-unset}"; read -r; echo on; while :; do sleep 0.1; done'
        with subprocess.Popen([RUN[0], "-c", 'exec timeout 5 "$@"', "run", *RUN, command], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, encoding="utf-8", env=isolation.inherit() | {"NRESE_NO_TESTS": "none-there"}) as run:
            self.assertEqual(run.stdout.readline(), "up unset\n", "SPEC the allowance is its one call's")
            print(file=run.stdin, flush=True)
            self.assertEqual(run.stdout.readline(), "on\n", "SPEC live")
            self.assertIn("last words", run.stdout.read(), "SPEC a stop reaches the command")

    def test_it_ends_with_its_command_and_not_before_its_reader(self):
        # Spec: a process left behind holds nothing up; without GNU sed none starts; a reader's pause cuts nothing (its log fits the pipes).
        for sed, command, want, said in (("", f"printf '{LIBTEST.format(1, 1, 0, 0)[:-1]}'; sleep 90 & exit 75", 75, "TESTS RUN: 2 (0 left out)"),
                                         ("sed() { echo BSD; }; export -f sed;", "echo ran", 4, "tests-ran.sh: it needs GNU")):
            done = subprocess.run([RUN[0], "-c", sed + ' exec "$@"', "run", *RUN, command], capture_output=True, encoding="utf-8", timeout=9)
            self.assertEqual((done.returncode, done.stdout[-26:-1] or done.stderr[:26]), (want, said), f"SPEC {done}")
        with subprocess.Popen([*RUN, f"seq 45000; printf '{LIBTEST.format(1, 0, 0, 0)}no end'"], stdout=subprocess.PIPE, encoding="utf-8") as run:
            time.sleep(12)
            lines = run.stdout.read().splitlines()
        self.assertEqual((run.returncode, len(lines), lines[-2:]), (0, 45003, ["no end", "TESTS RUN: 1 (0 left out)"]), "SPEC a pause")

    def test_a_reader_that_has_gone_leaves_the_commands_exit(self):
        # Spec: the log's reader closes it, and the command writes nothing more: the caller still gets the command's own exit.
        with subprocess.Popen([*RUN, "echo up; read -r; echo on; sleep 1; exit 75"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, encoding="utf-8") as run:
            self.assertEqual(run.stdout.readline(), "up\n")
            run.stdout.close()
            print(file=run.stdin, flush=True)
        self.assertEqual(run.returncode, 75, "SPEC the command's exit")

    def test_no_script_or_workflow_runs_rust_tests_past_it(self):
        # Spec: they go through scripts/cargo-guarded.sh, which counts, or this script; a build alone runs none, an
        # echo may quote the call. benches/count/job.sh is still to change: then it goes from here.
        words = r"(?: +[+-]\S+(?: +[^-\s]\S*)??)*?"
        run = re.compile(rf"(?<!tests-ran\.sh )\bcargo{words}(?: +miri)?{words} +(?:t|test|nextest{words} +(?:r|run))(?![\w-])(?![^;&|]*--no-run)")
        for call in ("cargo test;", "(cargo test)", "$(cargo test)", 'bash -c "cargo test"', "cargo test|tee", 'cargo -p "$x" test', "cargo t", "cargo nextest --profile x r"):
            self.assertRegex(call, run, "SPEC seen")
        past = [p.relative_to(isolation.ROOT).as_posix() for read in READS for p in isolation.ROOT.glob(read)
                for line in p.read_text(encoding="utf-8").replace("\\\n", " ").splitlines() if not line.lstrip().startswith("#")
                for m in run.finditer(line) if not re.search(r'echo "[^"]*$', line[:m.start()])]
        self.assertEqual(past, ["benches/count/job.sh"], "SPEC counted")
