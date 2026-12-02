"""D16-477: a campaign's failed build keeps and reports the compiler's diagnostic. A campaign runs
each target's test harness, never another executable of the same build."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import isolation

READS = ("scripts/fuzz-campaign.sh", "scripts/lib/target_list.py")


def campaign_checkout(root: Path, targets: str) -> Path:
    scripts = root / "scripts"
    (scripts / "lib").mkdir(parents=True)
    campaign = scripts / "fuzz-campaign.sh"
    shutil.copyfile(isolation.ROOT / "scripts/fuzz-campaign.sh", campaign)
    shutil.copyfile(isolation.ROOT / "scripts/lib/target_list.py", scripts / "lib/target_list.py")
    (scripts / "lib/fuzz-targets.txt").write_text(targets)
    return campaign


def harness_body(ran: Path, listed: str = "http_fuzz_tests::random_requests: test\n", ignored: str = "",
                 on_list: str = "") -> str:
    """A test harness: its `--list` (after the shell ON_LIST) and `--list --ignored` as given; any other call
    recorded in RAN."""
    return (f"case \"$*\" in\n  --list) {on_list}printf '%s' '{listed}' ;;\n"
            f"  '--list --ignored') printf '%s' '{ignored}' ;;\n  *) echo \"$@\" > '{ran.as_posix()}' ;;\nesac\n")


def outside(test: unittest.TestCase, root: Path) -> Path:
    """An output directory of the campaign's own, outside its checkout ROOT, removed after TEST."""
    out = Path(tempfile.mkdtemp(prefix="fuzz-out-"))
    test.addCleanup(shutil.rmtree, out, True)
    return out


def executable(path: Path, body: str) -> Path:
    path.write_text("#!/bin/sh\n" + body, newline="\n")
    path.chmod(0o755)
    return path


def artifact(kind: str, name: str, test: bool, path: Path) -> str:
    """One compiler-artifact message as `cargo --message-format=json` writes it: compact, one line."""
    return json.dumps({
        "reason": "compiler-artifact", "package_id": "path+file:///w/crates/nrese-server#0.1.0",
        "manifest_path": "/w/crates/nrese-server/Cargo.toml",
        "target": {"kind": [kind], "crate_types": ["bin"], "name": name, "test": True},
        "profile": {"opt_level": "3", "test": test}, "features": [],
        "filenames": [path.as_posix()], "executable": path.as_posix(), "fresh": True}, separators=(",", ":"))


@unittest.skipUnless(shutil.which("bash"), "the campaign runs in Bash")
class BuildDiagnostics(unittest.TestCase):
    def test_failed_build_keeps_and_reports_its_stderr(self):
        # Spec: D16-477 requires the compiler's error, not only 'no test binary'.
        diagnostic = "error[E0433]: cannot find witness in classes"
        with tempfile.TemporaryDirectory(prefix="fuzz-build-diagnostic-") as directory:
            root = Path(directory)
            campaign = campaign_checkout(root, "nrese-engine:lib:witness\n")
            executable(root / "scripts/cargo-guarded.sh", f"printf '%s\\n' '{diagnostic}' >&2\nexit 101\n")
            out = outside(self, root)
            done = subprocess.run([shutil.which("bash"), campaign.as_posix(), "0", out.as_posix()],
                                  env=isolation.environment(), capture_output=True, text=True, timeout=10)
            self.assertIn(diagnostic, done.stderr)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn(diagnostic, (out / "build-nrese-engine-lib.log").read_text())


@unittest.skipUnless(shutil.which("bash"), "the campaign runs in Bash")
class TestHarness(unittest.TestCase):
    """12 Nov 2026: an integration test's build also gives its crate's program, which a warm build
    listed after the harness; the campaign ran the program with the test filter, and every server
    run failed with 'unsupported argument'. Spec: the campaign runs the requested target's test
    harness (its kind and name, test profile), and refuses a build without exactly one, or one
    that failed after building it."""

    def campaign(self, root: Path, messages: list[str], then: str = "",
                 targets: str = "nrese-server:it:http_fuzz_tests::\n") -> subprocess.CompletedProcess:
        campaign = campaign_checkout(root, targets)
        listing = root / "cargo.json"
        listing.write_text("".join(m + "\n" for m in messages), newline="\n")
        executable(root / "scripts/cargo-guarded.sh", f"cat '{listing.as_posix()}'\n{then}")
        # One round: the deadline is taken at 100, the first check sees 100, the next the end.
        bin_dir = root / "bin"
        bin_dir.mkdir()
        calls = root / "date-calls"
        executable(bin_dir / "date", f"echo x >> '{calls.as_posix()}'\n"
                   f"[ $(wc -l < '{calls.as_posix()}') -le 2 ] && echo 100 || echo 999999\n")
        env = isolation.environment()
        env["PATH"] = str(bin_dir) + os.pathsep + env["PATH"]
        self.out = outside(self, root)
        return subprocess.run([shutil.which("bash"), campaign.as_posix(), "1", self.out.as_posix()],
                              env=env, capture_output=True, text=True, timeout=30)

    def test_the_harness_runs_when_the_crate_s_program_is_listed_after_it(self):
        with tempfile.TemporaryDirectory(prefix="fuzz-harness-") as directory:
            root = Path(directory)
            ran = root / "harness-ran"
            harness = executable(root / "it-harness", harness_body(ran))
            program = executable(root / "nrese-server",
                                 "echo 'Error: unsupported argument: \"'$1'\"'\nexit 1\n")
            messages = [artifact("test", "it", True, harness), artifact("bin", "nrese-server", False, program),
                        '{"reason":"build-finished","success":true}']
            done = self.campaign(root, messages)
            self.assertIn("DONE runs=1 seeds=1 failures=0", done.stdout, done.stdout + done.stderr)
            self.assertEqual(ran.read_text().split(), ["http_fuzz_tests::", "-q"])
            out = self.out
            self.assertEqual((out / "build-nrese-server-it.json").read_text().splitlines(), messages)
            self.assertEqual((out / "binaries.txt").read_text(), f"nrese-server:it {harness.as_posix()}\n")

    def test_a_build_that_fails_after_the_harness_is_refused(self):
        diagnostic = "error[E0425]: cannot find value `route` in this scope"
        with tempfile.TemporaryDirectory(prefix="fuzz-harness-") as directory:
            root = Path(directory)
            ran = root / "harness-ran"
            harness = executable(root / "it-harness", f"touch '{ran.as_posix()}'\n")
            done = self.campaign(root, [artifact("test", "it", True, harness)],
                                 then=f"printf '%s\\n' '{diagnostic}' >&2\nexit 101\n")
            self.assertNotEqual(done.returncode, 0, done.stdout)
            self.assertFalse(ran.exists(), "the harness ran after a failed build")
            self.assertIn(diagnostic, done.stderr)
            self.assertNotIn("DONE", done.stdout)

    def test_a_build_without_the_harness_is_refused(self):
        with tempfile.TemporaryDirectory(prefix="fuzz-harness-") as directory:
            root = Path(directory)
            program = executable(root / "nrese-server", "exit 0\n")
            done = self.campaign(root, [artifact("bin", "nrese-server", False, program)])
            self.assertNotEqual(done.returncode, 0, done.stdout)
            self.assertIn("no test binary for nrese-server it", done.stderr)
            self.assertNotIn("DONE", done.stdout)

    def test_a_line_selecting_no_test_its_harness_runs_runs_no_seed(self):
        """Sol's review of 2 Dec 2026 (B2): a line on an ignored test, or one the build left out, ran nothing
        every seed. Spec: the harness's own lists decide before the first seed, the line named."""
        for listed, ignored, why in (("http_fuzz_tests::random_requests: test\n",
                                      "http_fuzz_tests::random_requests: test\n", "ignored"),
                                     ("other::test: test\n", "", "left out")):
            with self.subTest(why=why), tempfile.TemporaryDirectory(prefix="fuzz-harness-") as directory:
                root = Path(directory)
                ran = root / "harness-ran"
                harness = executable(root / "it-harness", harness_body(ran, listed, ignored))
                done = self.campaign(root, [artifact("test", "it", True, harness)])
                self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
                self.assertIn("nrese-server:it:http_fuzz_tests::: selects no test", done.stderr, "SPEC named")
                self.assertFalse(ran.exists(), "SPEC no seed ran")
                self.assertNotIn("DONE", done.stdout)

    def test_the_lines_checked_are_the_lines_run(self):
        """Sol's fix check of 2 Dec 2026: the campaign read its list to build and again to check; a line edited
        between the two reads was checked as edited and run as first read. Spec: one read, which the check and
        the runs both use."""
        with tempfile.TemporaryDirectory(prefix="fuzz-harness-") as directory:
            root = Path(directory)
            ran = root / "harness-ran"
            edit = (f"printf '%s\\n' 'nrese-server:it:http_fuzz_tests::' "
                    f"> '{(root / 'scripts/lib/fuzz-targets.txt').as_posix()}'; ")
            harness = executable(root / "it-harness", harness_body(ran, on_list=edit))
            done = self.campaign(root, [artifact("test", "it", True, harness)], targets="nrese-server:it:gone::\n")
            self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
            self.assertIn("nrese-server:it:gone::: selects no test", done.stderr, "SPEC the line read is checked")
            self.assertFalse(ran.exists(), "SPEC no seed ran")


@unittest.skipUnless(shutil.which("bash"), "the campaign runs in Bash")
class ListGrammar(unittest.TestCase):
    def test_a_malformed_list_is_refused_before_anything_is_built(self):
        """Sol's review (B3): the campaign passed a leading space on to Cargo and dropped a bad cap. Spec: the
        one parser's refusals, before any build."""
        for text in (" nrese-engine:lib:witness\n", "nrese-engine:lib:witness memory_mib=8GiB\n"):
            with self.subTest(text=text), tempfile.TemporaryDirectory(prefix="fuzz-grammar-") as directory:
                root = Path(directory)
                campaign = campaign_checkout(root, text)
                built = root / "built"
                executable(root / "scripts/cargo-guarded.sh", f"touch '{built.as_posix()}'\nexit 0\n")
                done = subprocess.run([shutil.which("bash"), campaign.as_posix(), "0", outside(self, root).as_posix()],
                                      env=isolation.environment(), capture_output=True, text=True, timeout=10)
                self.assertEqual(done.returncode, 2, "SPEC refused")
                self.assertIn("fuzz-targets.txt:1:", done.stderr)
                self.assertFalse(built.exists(), "SPEC nothing built")


@unittest.skipUnless(shutil.which("bash"), "the campaign runs in Bash")
class OutputDirectory(unittest.TestCase):
    def test_an_output_directory_not_the_campaign_s_own_is_refused_before_anything_is_written(self):
        """2 Dec 2026: the campaign copied its list into OUT; OUT=scripts/lib truncated the
        list itself and the campaign ran nothing and exited 0; two campaigns on one OUT overwrote each other's
        copy. Spec: a campaign runs with an output directory of its own: one inside the checkout, or one that
        isn't empty (another campaign's included), is refused (2) before anything is written or built."""
        text = "nrese-engine:lib:witness\n"
        for where in ("inside the checkout", "not empty"):
            with self.subTest(where=where), tempfile.TemporaryDirectory(prefix="fuzz-out-dir-") as directory:
                root = Path(directory)
                campaign = campaign_checkout(root, text)
                built = root / "built"
                executable(root / "scripts/cargo-guarded.sh", f"touch '{built.as_posix()}'\nexit 0\n")
                if where == "inside the checkout":
                    out = root / "scripts/lib"
                else:
                    out = outside(self, root)
                    (out / "campaign.claim").write_text("")
                before = sorted(p.name for p in out.iterdir())
                done = subprocess.run([shutil.which("bash"), campaign.as_posix(), "0", out.as_posix()],
                                      env=isolation.environment(), capture_output=True, text=True, timeout=10)
                self.assertEqual(done.returncode, 2, f"SPEC refused\n{done.stdout}{done.stderr}")
                self.assertEqual((root / "scripts/lib/fuzz-targets.txt").read_text(), text, "SPEC the list intact")
                self.assertEqual(sorted(p.name for p in out.iterdir()), before, "SPEC nothing written")
                self.assertFalse(built.exists(), "SPEC nothing built")


if __name__ == "__main__":
    unittest.main()
