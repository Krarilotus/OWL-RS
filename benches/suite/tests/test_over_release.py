"""The counting programs over the release (scripts/lib/over-release.sh; push and quick run it where one of them
changed): this tree's count runner and perf lab, checked over the crates of the release they count against.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_over_release.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import isolation  # the suite's git environment policy (inherit())

READS = ("scripts/lib/over-release.sh",)

ROOT = Path(__file__).resolve().parents[3]
BASH = shutil.which("bash")
LAB = "crates/nrese-store/examples/perf_lab/main.rs"
# The build admission: each call one line in $CALLS, then what of the programs and the release it was given.
GUARDED = """#!/bin/sh
echo "$*" | sed "s|--manifest-path [^ ]*|over|" >> "$CALLS"
while [ "$1" != --manifest-path ]; do shift; done
at=$(dirname "$2")
cat "$at/benches/count/src/main.rs" "$at/crates/nrese-store/examples/perf_lab/"* "$at/crates/nrese-sparql/src/lib.rs" >> "$CALLS"
grep -c '"benches/count"' "$at/Cargo.toml" >> "$CALLS"
echo "warnings $CARGO_BUILD_WARNINGS" >> "$CALLS"
case "$(cat "$CALLS")" in *"${FAIL:-no failure planted}"*) exit 101 ;; esac
exit 0
"""
RELEASE = {"Cargo.toml": '[workspace]\nmembers = [\n    "crates/nrese-store",\n]\n', "Cargo.lock": "",
           LAB: "the release's lab\n", "crates/nrese-store/examples/perf_lab/gone.rs": "gone since\n",
           "crates/nrese-sparql/src/lib.rs": "the release's crate\n", "benches/count/src/main.rs": "the release's runner\n"}


@unittest.skipUnless(BASH, "the gate is a bash script")
class OverRelease(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nrese-over-release-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        tools = self.root / "bin"
        tools.mkdir()
        (tools / "cargo").write_text("#!/bin/sh\nexit 0\n", newline="\n")
        (tools / "cargo").chmod(0o755)
        self.env = isolation.inherit("NRESE_", "FLEET_", "CARGO_", PATH=tools.as_posix() + os.pathsep + os.environ["PATH"],
                                     CALLS=(self.root / "calls").as_posix(), CARGO_BUILD_WARNINGS="deny")
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "-q")

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@t", *args], check=True,
                              capture_output=True, text=True, env=self.env).stdout.strip()

    def commit(self, files):
        for rel, text in files.items():
            (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / rel).write_text(text, newline="\n")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "a commit")
        return self.git("rev-parse", "HEAD")

    def run_over(self, release_crate, named=None, **env):
        """(exit, the build admission's calls, output) of this tree's programs over a release with RELEASE_CRATE."""
        release = self.commit({**RELEASE, "crates/nrese-sparql/src/lib.rs": release_crate})
        self.git("rm", "-q", "crates/nrese-store/examples/perf_lab/gone.rs")
        script = self.repo / "scripts/lib/over-release.sh"
        script.parent.mkdir(parents=True)
        shutil.copy(ROOT / "scripts/lib/over-release.sh", script)
        guard = self.repo / "scripts/cargo-guarded.sh"
        guard.write_text(GUARDED, newline="\n")
        guard.chmod(0o755)
        self.commit({LAB: "this tree's lab\n", "benches/count/src/main.rs": "this tree's runner\n",
                     "crates/nrese-sparql/src/lib.rs": "this tree's crate\n",
                     "benches/count/night.toml": f'[release]\nname = "v1"\ncommit = "{named or release}"\n[crates]\ncommit = ["a"]\n'})
        done = subprocess.run([BASH, "scripts/lib/over-release.sh"], cwd=self.repo, capture_output=True, text=True,
                              timeout=60, stdin=subprocess.DEVNULL, env={**self.env, **env})
        calls = self.root / "calls"
        return done.returncode, calls.read_text().splitlines() if calls.exists() else [], done.stdout + done.stderr

    def test_this_trees_programs_are_checked_over_the_releases_crates(self):
        # Spec: both programs, each whole from this tree (a file it dropped isn't left from the release), over the
        # release's crates; checked, not built; the release's own warnings fail nothing. The perf lab in its older
        # form where the release keeps a read's graphs in the access itself (crates/nrese-store/examples/perf_lab).
        for crate, form in (("the release's crate\n", " --cfg flat_graphs"), ("pub struct GraphPatterns {}\n", "")):
            with self.subTest(form=form or "today's"):
                self.setUp()
                code, calls, out = self.run_over(crate)
                seen = ["this tree's runner", "this tree's lab", crate.strip(), "1", "warnings allow"]
                self.assertEqual((code, calls), (0, [
                    "check --locked over -p nrese-count", *seen,
                    f"rustc --locked over -p nrese-store --example perf_lab --profile check --{form}", *seen]),
                    f"SPEC over-release\n{out}")

    def test_either_program_that_no_longer_builds_fails_it_and_both_are_told(self):
        code, calls, out = self.run_over("the release's crate\n", FAIL="check --locked over -p nrese-count")
        self.assertEqual((code != 0, sum("-p " in c for c in calls)), (True, 2), f"SPEC over-release-both\n{out}")

    def test_a_release_that_isnt_there_is_never_a_pass(self):
        code, calls, out = self.run_over("the release's crate\n", named="0" * 40)
        self.assertEqual((code != 0, calls), (True, []), f"SPEC over-release-named\n{out}")
        self.assertIn("night.toml", out, "SPEC over-release-named: it says where the release is named")


if __name__ == "__main__":
    unittest.main()
