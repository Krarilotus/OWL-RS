"""The counting programs over the release (scripts/lib/over-release.sh; push and quick run it where one of them
changed): this tree's count runner and perf lab, checked over the crates of the release they count against.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_over_release.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import isolation  # the suite's git environment policy (inherit())
from test_job_namespace import BASH  # Git's bash on Windows, not WSL's launcher

READS = ("scripts/lib/over-release.sh", "benches/count/night.toml", "benches/suite/tests/test_job_namespace.py")

ROOT = Path(__file__).resolve().parents[3]
LAB = "crates/nrese-store/examples/perf_lab/main.rs"
# The build admission, called in the release's source: each call one line in $CALLS, then what it found there. It says of our
# crates what cargo does, except of STALE: a crate that cargo takes for compiled. A call holding FAIL_AT ends with FAIL_AS, one
# holding ALSO_AT with 101.
GUARDED = """#!/bin/sh
{ echo "$*"
  cat benches/count/src/main.rs crates/nrese-store/examples/perf_lab/* crates/nrese-sparql/src/lib.rs .cargo/config.toml toolchain
  grep -c '"benches/count"' Cargo.toml
  echo "warnings $CARGO_BUILD_WARNINGS, target ${CARGO_TARGET_DIR##*/gate-target/}"; } >> "$CALLS"
mkdir -p "$CARGO_TARGET_DIR" && : > "$CARGO_TARGET_DIR/built"
for crate in nrese-count nrese-sparql nrese-store; do
  [ "$crate" = "${STALE:-}" ] || echo "    Checking $crate v1.0.0 ($PWD/crates/$crate)" >&2
done
case "$*" in *"${FAIL_AT:-no failure planted}"*) exit "${FAIL_AS:-101}" ;; *"${ALSO_AT:-no failure planted}"*) exit 101 ;; esac
exit 0
"""
# cargo tree names the crates of a build; cargo metadata resolves the lock: the runner's entry, and with LOCKS another package's.
CARGO = """#!/bin/sh
[ "$1" != tree ] || { printf 'nrese-store v1.0.0 (%s)\\nserde v1.0.0\\nnrese-sparql v1.0.0 (*)\\n' "$PWD"; exit 0; }
[ -z "${METADATA_FAILS:-}" ] || exit 101
printf '\\n[[package]]\\nname = "nrese-count"\\n' >> Cargo.lock
[ -z "${LOCKS:-}" ] || printf '\\n[[package]]\\nname = "%s"\\n' "$LOCKS" >> Cargo.lock
"""
RELEASE = {"Cargo.toml": '[workspace]\nmembers = [\n    "crates/nrese-store",\n]\n',
           "Cargo.lock": 'version = 4\n\n[[package]]\nname = "nrese-store"\n', "toolchain": "the release's toolchain\n",
           LAB: "the release's lab\n", "crates/nrese-store/examples/perf_lab/gone.rs": "gone since\n",
           ".cargo/config.toml": "the release's settings\n", "benches/count/src/main.rs": "the release's runner\n"}
RUNNER, PERF_LAB = "check --locked -p nrese-count", "rustc --locked -p nrese-store --example perf_lab --profile check --"


@unittest.skipUnless(BASH, "the gate is a bash script")
class OverRelease(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nrese-over-release-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        tools = self.root / "bin"
        tools.mkdir()
        (tools / "cargo").write_text(CARGO, newline="\n")
        (tools / "cargo").chmod(0o755)
        self.target = self.root / "gate-target"
        self.env = isolation.inherit("NRESE_", "FLEET_", "CARGO_", PATH=tools.as_posix() + os.pathsep + os.environ["PATH"],
                                     CALLS=(self.root / "calls").as_posix(), CARGO_BUILD_WARNINGS="deny",
                                     CARGO_TARGET_DIR=self.target.as_posix())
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

    def tree_over(self, release_crate="the release's crate\n", names="release"):
        """This tree over a release with RELEASE_CRATE; night.toml names the commit NAMES with the release's tree."""
        release = self.commit({**RELEASE, "crates/nrese-sparql/src/lib.rs": release_crate})
        tree = self.git("rev-parse", "HEAD^{tree}")
        self.git("rm", "-q", "crates/nrese-store/examples/perf_lab/gone.rs")
        later = self.commit({LAB: "this tree's lab\n", "benches/count/src/main.rs": "this tree's runner\n",
                             "crates/nrese-sparql/src/lib.rs": "this tree's crate\n", "toolchain": "this tree's toolchain\n",
                             ".cargo/config.toml": "this tree's settings\n"})
        named = {"release": release, "a later commit": later, "no commit here": "0" * 40}[names]
        script = self.repo / "scripts/lib/over-release.sh"
        script.parent.mkdir(parents=True)
        shutil.copy(ROOT / "scripts/lib/over-release.sh", script)
        (self.repo / "scripts/cargo-guarded.sh").write_text(GUARDED, newline="\n")
        (self.repo / "scripts/cargo-guarded.sh").chmod(0o755)
        self.commit({"benches/count/night.toml":
                     f'[release]\nname = "v1"\ncommit = "{named}"\ntree = "{tree}"\n[crates]\ncommit = ["a"]\n'})

    def over(self, **env):
        """(exit, the build admission's calls, output) of the script; nothing of it stays in the gate's target."""
        calls = self.root / "calls"
        calls.unlink(missing_ok=True)
        done = subprocess.run([BASH, "scripts/lib/over-release.sh"], cwd=self.repo, capture_output=True, text=True,
                              timeout=60, stdin=subprocess.DEVNULL, env={**self.env, **env})
        out = done.stdout + done.stderr
        self.assertEqual([p.name for p in self.target.glob("*")], [], f"SPEC over-release-clean\n{out}")
        return done.returncode, calls.read_text().splitlines() if calls.exists() else [], out

    def test_each_release_of_the_real_list_is_read_as_one_commit(self):
        # Spec: over-release.sh reads night.toml by its lines; what else stands there must not add a second commit or tree.
        listed = tomllib.loads((ROOT / "benches/count/night.toml").read_text(encoding="utf-8"))
        named = re.search(r"^named\(\) .*$", (ROOT / "scripts/lib/over-release.sh").read_text(encoding="utf-8"), re.M)[0]
        for which in ("release", "first"):
            for key in ("commit", "tree"):
                done = subprocess.run([BASH, "-c", f"{named}\nnamed {which} {key}"], cwd=ROOT, capture_output=True, text=True, timeout=60)
                self.assertEqual(done.stdout.split(), [listed[which][key]], f"SPEC over-release-one {which} {key}")

    def test_this_trees_programs_are_checked_over_the_releases_crates(self):
        # Spec: both programs, each whole from this tree (a file it dropped isn't left from the release), over the
        # release's crates, with its toolchain and this tree's build settings, as the count builds them; in a target of
        # their own; checked, not built; the release's warnings fail nothing. The perf lab in its older form where the
        # release keeps a read's graphs in the access itself. What a killed run left is no part of it.
        for crate, form in (("the release's crate\n", " --cfg flat_graphs"), ("pub struct GraphPatterns {}\n", "")):
            with self.subTest(form=form or "today's"):
                self.setUp()
                self.tree_over(crate)
                left = self.target / "over-release/release/src/crates/nrese-sparql/src/left.rs"
                left.parent.mkdir(parents=True)
                left.write_text("pub struct GraphPatterns {}\n")
                code, calls, out = self.over()
                seen = ["this tree's runner", "this tree's lab", crate.strip(), "this tree's settings",
                        "the release's toolchain", "1", "warnings allow, target over-release/release/target"]
                self.assertEqual((code, calls), (0, [RUNNER, *seen, PERF_LAB + form, *seen]), f"SPEC over-release\n{out}")

    def test_where_two_releases_are_named_the_programs_are_checked_over_each(self):
        # Spec: the last release first, then the first one, each over its own crates. A failure over one hides none over the
        # other.
        first = self.commit({**RELEASE, "crates/nrese-sparql/src/lib.rs": "the first release's crate\n"})
        tree = self.git("rev-parse", "HEAD^{tree}")
        self.tree_over()
        listed = self.repo / "benches/count/night.toml"
        for named, want in ((tree, 0), ("0" * 40, 1)):
            with self.subTest(tree=named):
                self.commit({"benches/count/night.toml": re.sub(r"\[first\][^\[]*", "", listed.read_text()).replace(
                    "[crates]", f'[first]\nname = "v0"\ncommit = "{first}"\ntree = "{named}"\n[crates]')})
                code, calls, out = self.over()
                over = [line for line in calls if line.endswith("release's crate")]
                self.assertEqual((code, over), (want, ["the release's crate"] * 2 + ["the first release's crate"] * (0 if want else 2)), f"SPEC over-each\n{out}")
        self.commit({"benches/count/night.toml": listed.read_text().replace("0" * 40, tree)})
        code, calls, out = self.over(FAIL_AT=RUNNER)
        self.assertEqual((code, sum("--locked" in c for c in calls)), (101, 4), f"SPEC over-each\n{out}")

    def test_a_crate_that_is_not_compiled_from_the_release_s_own_source_fails_it(self):
        # Spec: cargo goes by the files' times, so it can take a crate that another tree left for compiled, and says nothing. Then
        # nothing was shown of this release, whatever the exit.
        self.tree_over()
        code, _, out = self.over(STALE="nrese-sparql")
        self.assertEqual((code, "nrese-sparql wasn't compiled from the release's own source" in out), (1, True), f"SPEC over-own\n{out}")

    def test_either_program_that_no_longer_builds_fails_it_and_both_are_tried(self):
        # The guard's 75 is no verdict, and stands over the other's failure (check.sh's header).
        self.tree_over()
        for env, want in (({"FAIL_AT": RUNNER}, 101), ({"FAIL_AT": PERF_LAB}, 101),
                          ({"FAIL_AT": RUNNER, "FAIL_AS": "75", "ALSO_AT": PERF_LAB}, 75)):
            with self.subTest(**env):
                code, calls, out = self.over(**env)
                self.assertEqual((code, sum("--locked" in c for c in calls)), (want, 2), f"SPEC over-release-both\n{out}")

    def test_what_no_count_would_take_is_refused_before_a_build(self):
        # The count refuses a side whose lock the runner changes beyond its own entry, and a release that isn't the
        # tree night.toml names (benches/count/job-parts.sh, night-job.sh).
        for names, env, says in (("a later commit", {}, "night.toml"), ("no commit here", {}, "night.toml"),
                                 ("release", {"LOCKS": "multer"}, "lock file"), ("release", {"METADATA_FAILS": "1"}, "")):
            with self.subTest(names=names, **env):
                self.setUp()
                self.tree_over(names=names)
                code, calls, out = self.over(**env)
                self.assertEqual((code != 0, calls, says in out), (True, [], True), f"SPEC over-release-refused\n{out}")


if __name__ == "__main__":
    unittest.main()
