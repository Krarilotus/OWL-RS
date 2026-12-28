"""The quick check (scripts/check.sh quick; scripts/lib/fleet-gate.sh and gate-job.sh, mode quick): a
package's one job before it is filed, on the fleet only. It runs the push
tier's own steps, fewer, and clippy over the workspace, on the crates push selects for the same branch; its pass is recorded under
its own tier, by tree, and never opens a push.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_quick_check.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

from fnmatch import fnmatch
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time
import unittest

import isolation
import test_push_gate as fixture  # the push gate's scratch repository and fleet stand-in (its tests aren't rerun here)

READS = (".githooks/pre-push", "benches/suite/suitekit/__init__.py", "benches/suite/suitekit/lock.py",
         "benches/suite/tests/test_push_gate.py", "rust-toolchain.toml", "scripts/cargo-guarded.sh",
         "scripts/check.sh", "scripts/lib/*", "scripts/ratchet.py", "scripts/tests-ran.sh")

ROOT = fixture.ROOT
BASH = fixture.BASH
ZERO = fixture.ZERO


def step_args(job_text):
    """The gate step's arguments of a submitted job: (mode, tree, files)."""
    steps = json.loads(re.search(r"^steps = (.*)$", job_text, re.M).group(1))[0]
    return steps[2], steps[3], steps[steps.index("--") + 1:]


@unittest.skipUnless(BASH, "the gate is a bash script")
class QuickOnTheFleet(fixture.Repo):
    """check.sh quick by hand, with the push gate's stand-in fleet."""

    def quick(self, **env):
        return subprocess.run([BASH, "scripts/check.sh", "quick"], cwd=self.repo, capture_output=True, text=True,
                              env={**self.env, **env}, timeout=120, stdin=subprocess.DEVNULL)

    def submitted(self):
        return [step_args(path.read_text()) for path in sorted(self.fake.glob("job-*.toml"))]

    def passes(self):
        passed = Path(self.git(self.repo, "rev-parse", "--absolute-git-dir")) / "nrese-gate-passed"
        return passed.read_text().splitlines() if passed.exists() else []

    def test_it_checks_the_branchs_files_as_a_push_of_the_new_branch_does(self):
        # Spec (quick check design, 21 Nov 2026, §2): the files are the branch's against the line, from
        # where it left origin's refactor/engine-v2: a push of the branch new on the remote gates the
        # same files; never only since its upstream (a push by hand of a branch with one: the control).
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        self.fleet("pending")
        self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.git(self.repo, "update-ref", "refs/remotes/origin/pkg/x", first)
        self.git(self.repo, "branch", "-q", "-u", "origin/pkg/x")
        self.quick()
        subprocess.run([BASH, "scripts/check.sh", "push"], cwd=self.repo, capture_output=True, env=self.env,
                       timeout=120, stdin=subprocess.DEVNULL)
        tree = self.tree(tip)
        self.assertEqual(self.submitted(), [("push", tree, ["a.txt", "b.txt"]), ("quick", tree, ["a.txt", "b.txt"]),
                                            ("push", tree, ["b.txt"])],
                         "SPEC quick-branch: quick wasn't told the branch's files against the line")

    def test_what_may_not_be_published_is_told_before_the_job(self):
        # Spec (26 Dec 2026: a package was filed, read and green, and the landing refused a mark in it): quick reads the
        # branch's commits as the landing's push does (scripts/lib/private_terms.py), on the submitting machine, and a
        # refusal sends no job; without the private overlay nothing is asked.
        overlay = self.repo.parent / "overlay"
        overlay.mkdir()
        (overlay / "hosts.toml").write_text("", newline="\n")
        (overlay / "publish-deny-added.txt").write_text("ZK-[0-9]+\n", newline="\n")
        self.commit("a.txt", "see ZK-7\n")
        self.fleet("pending")
        refused = self.quick(NRESE_BENCH_PRIVATE=overlay.as_posix())
        self.assertEqual((refused.returncode, "adds the mark ZK-7" in refused.stdout, self.submitted()), (1, True, []),
                         f"SPEC quick-publish\n{refused.stdout}{refused.stderr}")
        (overlay / "publish-deny-added.txt").unlink()
        (overlay / "hosts.toml").write_text('[host.zzkeyzz]\nhostname = "zk-7"\n', newline="\n")
        refused = self.quick(NRESE_BENCH_PRIVATE=overlay.as_posix())
        self.assertEqual((refused.returncode, "a private bench name would be published" in refused.stdout, self.submitted()),
                         (1, True, []), f"SPEC quick-publish: a private name\n{refused.stdout}{refused.stderr}")
        self.git(self.repo, "reset", "-q", "--hard", "refs/remotes/origin/refactor/engine-v2")
        self.commit("a.txt", "plain\n")
        self.git(self.repo, "checkout", "-q", "-b", "pkg/ends-zk-7")
        refused = self.quick(NRESE_BENCH_PRIVATE=overlay.as_posix())
        self.assertEqual((refused.returncode, "the branch name matches" in refused.stdout, self.submitted()), (1, True, []),
                         f"SPEC quick-publish: the branch's name\n{refused.stdout}{refused.stderr}")
        self.git(self.repo, "checkout", "-q", "--detach")
        self.quick()
        self.assertEqual(len(self.submitted()), 1, "SPEC quick-publish: no overlay, nothing to check")

    def test_it_is_a_quick_job_of_the_gate_kind_and_never_a_merge_gate(self):
        # Spec (design §3, §7; sizes of 24 Dec 2026): kind owlrs.gate, est_min 25, no step deadline (the wait for
        # its lane's lock would count) and, off a terminal, push's window and limit: a day, as a check withdrawn from the
        # queue starts again at its end (24 Dec 2026: two lost four hours each); it lands
        # nothing, so no merge-gate class whatever ref the caller names. Its ask is the measured one, whatever
        # size the caller names: the queue goes by what jobs ask.
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"], tier="quick")
        done = self.quick(NRESE_PUSH_REF="refs/heads/refactor/engine-v2", NRESE_GATE_START_S="",
                          NRESE_GATE_CORES="8", NRESE_GATE_RAM_GB="12")
        self.assertIn("a start within 86400 s, a verdict within 93600 s", done.stderr, "SPEC quick-job")
        self.assertIn("NRESE_GATE_CORES and NRESE_GATE_RAM_GB don't change it", done.stderr, "SPEC quick-job: the caller isn't told")
        # A head without the line as it stands is told that this isn't the check to file it with.
        self.git(self.repo, "update-ref", "refs/remotes/origin/refactor/engine-v2",
                 self.git(self.repo, "commit-tree", f"{self.base}^{{tree}}", "-p", self.base, "-m", "the line"))
        self.assertEqual(["isn't merged into" in said for said in (done.stdout, self.quick().stdout)], [False, True],
                         "SPEC quick-line-merged")
        job = (self.fake / "job-0.toml").read_text()
        got = {line for line in job.splitlines() if line.startswith(("kind", "est_min", "step_deadline_min",
                                                                      "start_deadline_min", "priority_class", "cores", "ram_gb"))}
        self.assertEqual(got, {'kind = "owlrs.gate"', "est_min = 25", "start_deadline_min = 1535", "cores = 4", "ram_gb = 8"},
                         "SPEC quick-job")

    def test_a_pass_is_its_tiers_by_tree_and_never_opens_a_push(self):
        # Spec (design §3, §6): a verified quick pass is recorded under tier quick, keyed as push's
        # (tree, file list, toolchain), naming the commit first; a push of that commit is still gated on
        # its own; the same tree and files then pass at once, and another tree runs again.
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"], tier="quick")
        host = json.loads((self.fake / "results" / "out" / "gate.json").read_text())["fleet_host"]
        done = self.quick()
        self.assertEqual(done.returncode, 0, f"SPEC quick-verified: {done.stderr}")
        pushed = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual((pushed.returncode != 0, [m for m, _, _ in self.submitted()]), (True, ["quick", "push"]),
                         f"SPEC quick-not-push: a quick pass let a push through\n{pushed.stderr}")
        record = self.passes()
        self.assertEqual(len(record), 1, record)
        self.assertRegex(record[0], rf"^quick {self.tree(tip)} [0-9a-f]{{40}} rustc-\S+ flags=\S* tools=\S+ fleet"
                                    rf" \| {tip} fleet:gate-1@{re.escape(host)} cpu=znver3$", "SPEC quick-record")
        self.fleet("pending")
        again = self.quick()
        self.assertEqual((again.returncode, len(self.submitted())), (0, 2), f"SPEC quick-verified: {again.stderr}")
        other = self.commit("b.txt", "b changed\n")
        self.quick()
        self.assertEqual([(m, t) for m, t, _ in self.submitted()][-1], ("quick", self.tree(other)),
                         "SPEC quick-by-tree: another tree passed on the pass")

    def test_it_runs_on_the_fleet_only(self):
        # Spec (design §3; rule: heavy work on the fleet only): no fleet, or no verdict from it, is no
        # pass and exit 75, and nothing runs here instead; a failed verdict is exit 1 and no pass.
        tip = self.commit("a.txt", "a changed\n")
        owner = self.env.pop("FLEET_OWNER")
        unowned = self.quick()
        self.env["FLEET_OWNER"] = owner
        self.fleet("pending")
        waited = self.quick()
        self.fleet("failed", self.tree(tip), ["a.txt"], tier="quick")  # a whole record of a failed clippy
        result = self.fake / "results" / "out" / "gate.json"
        record = json.loads(result.read_text())
        record.update(code=1, steps=[{"name": "clippy", "code": 101, "seconds": 1}])
        result.write_text(json.dumps(record))
        failed = self.quick()
        for done, want in ((unowned, 75), (waited, 75), (failed, 1)):
            self.assertEqual(done.returncode, want, f"SPEC quick-fleet-only: {done.stdout}{done.stderr}")
            self.assertNotIn("=== fmt", done.stdout, "SPEC quick-fleet-only: a step ran here")
        self.assertEqual((len(self.submitted()), self.passes()), (2, []), "SPEC quick-fleet-only")

    def test_a_commit_whose_runner_has_no_quick_mode_is_refused_before_any_job(self):
        # Spec (review r1, 1): the job runs the commit's own gate-job.sh; one from before quick's own
        # entries (under the cache's quick/) would run push's, or leave quick's where older sweeps remove
        # them. Such a commit, named (NRESE_PUSH_COMMIT) or HEAD, is refused: exit 2, nothing submitted.
        current = (self.repo / "scripts/lib/gate-job.sh").read_text()
        self.commit("a.txt", "a changed\n")
        old = self.commit("scripts/lib/gate-job.sh", "#!/usr/bin/env bash\n# a gate job from before quick/\n")
        self.commit("scripts/lib/gate-job.sh", current)
        self.fleet("pending")
        named = self.quick(NRESE_PUSH_COMMIT=old)
        self.assertEqual((named.returncode, "has no quick check" in named.stderr, self.submitted()), (2, True, []),
                         f"SPEC quick-runner: {named.stdout}{named.stderr}")
        head = self.quick()  # the control: HEAD's runner has the quick mode
        self.assertEqual((head.returncode, len(self.submitted())), (75, 1), f"SPEC quick-runner: {head.stderr}")


# The build host's side: check.sh's tiers over a file list, with stand-ins, each call one line in $CALLS.
# A workspace of alpha, beta depending on alpha, gamma nested under crates/rdf/, and nrese-server (the
# generated views' crate). HAS_NEXTEST says whether cargo-nextest is there;
# TREE_FAILS makes cargo tree fail (1: for every crate, else for the one it names); a build admission call
# holding FAIL fails, one holding EMPTY selects no test (it fails, 4, unless told to pass:
# scripts/tests-ran.sh), as does one ending in EMPTY_AT_END. nextest's list: alpha's random_walk, ignored under
# IGNORED; beta's random_walk and explore::walk.
CARGO = """#!/bin/sh
echo "cargo $*" >> "$CALLS"
case "$1" in
  metadata) [ -z "${METADATA_FAILS:-}" ] || exit 101
    echo '{"packages":[{"name":"alpha"},{"name":"beta"},{"name":"gamma"},{"name":"nrese-server"}]}' ;;
  test) echo "test result: ok. ${RAN:-1} passed; 0 failed; 0 ignored; 0 measured; ${LEFT:-0} filtered out; finished in 0.00s" ;;
  nextest) [ -n "${HAS_NEXTEST:-}" ] || exit 1
    [ "$2" != run ] || echo "     Summary [   0.001s] ${RAN:-1} tests run: ${RAN:-1} passed, ${LEFT:-0} skipped"
    # NEXTEST_SWITCH_AFTER_LIST: 1, the version is another once a list's inventory was taken; 0, never.
    if [ -n "${NEXTEST_SWITCH_AFTER_LIST:-}" ] && [ "$2" = --version ]; then
      if [ "$NEXTEST_SWITCH_AFTER_LIST" = 1 ] && grep -q '^guarded nextest list' "$CALLS"; then echo "cargo-nextest 0.0.1"
      else echo "cargo-nextest $NRESE_NEXTEST_REQUIRED"; fi
    fi
    # NEXTEST_LATE_FOR_SCANS: the first version probe once the scans' copy of their list exists fails, later
    # ones succeed (nextest there, or not, between two probes).
    if [ -n "${NEXTEST_LATE_FOR_SCANS:-}" ] && [ "$2" = --version ] && [ ! -e "$TMPDIR/late" ] \\
        && ls "$TMPDIR"/tmp.*/source-scans.txt > /dev/null 2>&1; then : > "$TMPDIR/late"; exit 1; fi
    # NEXTEST_GONE_DURING_SEEDS: the required nextest is gone once the seeds' copy of their list exists.
    if [ -n "${NEXTEST_GONE_DURING_SEEDS:-}" ] && [ "$2" = --version ]; then
      if ls "$TMPDIR"/tmp.*/fuzz-targets.txt > /dev/null 2>&1; then echo "cargo-nextest 0.0.1"
      else echo "cargo-nextest $NRESE_NEXTEST_REQUIRED"; fi
    fi ;;
  deny) [ "$2" != --version ] || echo "cargo-deny 0.20.2 (stand-in)"
    case "$*" in *"${DENY_FAIL:-no failure planted}"*) exit 1 ;; esac ;;
  tree) [ -z "${EDIT_EXPLORER:-}" ] || printf '%s\\n' "$EDIT_EXPLORER" > scripts/lib/explorer-targets.txt
    case "${TREE_FAILS:-}" in 1|"$3") exit 101 ;; esac
    case "$3" in alpha) printf 'alpha v0.1.0\\nbeta v0.1.0\\n' ;; *) printf '%s v0.1.0\\n' "$3" ;; esac ;;
esac
exit 0
"""
GUARDED = """#!/bin/sh
echo "guarded${NRESE_FUZZ_SEED:+ seed=$NRESE_FUZZ_SEED}${NRESE_NO_TESTS:+ $NRESE_NO_TESTS} $*" >> "$CALLS"
case "$*" in *"${FAIL:-no failure planted}"*) exit 1 ;; esac
case "$*" in
  "nextest list"*)
    [ -z "${EDIT_LIST:-}" ] || printf '%s\\n' "$EDIT_LIST" > scripts/lib/fuzz-targets.txt
    runs='{"ignored":false,"filter-match":{"status":"matches"}}'
    alpha=$runs
    [ -z "${IGNORED:-}" ] || alpha='{"ignored":true,"filter-match":{"status":"mismatch","reason":"ignored"}}'
    printf '{"rust-suites":{"alpha":{"testcases":{"random_walk":%s}},"beta":{"testcases":{"random_walk":%s,"explore::walk":%s}}}}\\n' \\
      "$alpha" "$runs" "$runs" ;;
  *"${EMPTY:-no empty selection}"*|*"${EMPTY_AT_END:-no empty selection}")
    case "$NRESE_NO_TESTS $*" in none-there*|*--no-tests=pass*) ;; *) exit 4 ;; esac ;;
  test*|"nextest run"*) echo "TESTS RUN: 5 (2 left out)" ;;
  doc*) [ "$CARGO_BUILD_WARNINGS" = deny ] || exit 101 ;;  # rustdoc's findings are warnings: not denied, they pass
esac
exit 0
"""
RECORD = '#!/bin/sh\necho "{name} $*" >> "$CALLS"\nexit 0\n'
STUBS = {
    "scripts/cargo-guarded.sh": GUARDED,
    "scripts/fetch-w3c-tests.sh": RECORD.format(name="w3c"),
    "scripts/check-locks.sh": RECORD.format(name="locks"),
    "scripts/check-features.sh": RECORD.format(name="features"),
    "scripts/check-names.sh": RECORD.format(name="names"),
    "scripts/check-doc-paths.py": "",  # every path the documents name exists (check.sh guards)
    "scripts/check-effect.sh": RECORD.format(name="effect"),
    "scripts/check-lock-span.py": 'import os\nopen(os.environ["CALLS"], "a").write("lock-span\\n")\n',
    "scripts/miri.sh": RECORD.format(name="miri"),
    "scripts/check-python-names.py": 'import os, sys\nopen(os.environ["CALLS"], "a")'
                                     '.write("python-names " + " ".join(sys.argv[1:]) + "\\n")\n',
    "scripts/lib/over-release.sh": RECORD.format(name="over-release"),
    "scripts/lib/test-targets.py": 'import sys\nprint("-p " + sys.argv[2] + " --lib")\n',
    "scripts/lib/fuzz-targets.txt": "alpha:lib:random\nbeta:lib:random\n",
    "scripts/lib/gate-tools.txt": "cargo-deny 0.20.2\n",
    "scripts/lib/explorer-targets.txt": "# a listed explorer\nbeta:lib:explore::\n",
    # No source scan, but in the tests that write one (check.sh source_scans).
    "scripts/lib/source-scans.txt": "# none\n",
    "benches/suite/tests/isolation.py": 'import os\nopen(os.environ["CALLS"], "a").write("suite\\n")\n',
    # Contracts the tier selects by what they read (benches/suite/tests/contracts.py, copied in as it
    # is): the gate's scripts and hooks, one by its own file, and the crate scan, which a crate's
    # sources reach.
    "benches/suite/tests/test_gate.py": 'READS = ("scripts/", ".githooks/")\n',
    "benches/suite/tests/test_push_gate.py": 'READS = (".githooks/pre-push",)\n',
    "benches/suite/tests/crate_scan.py": 'READS = ("crates/**/src/**/*.rs",)\n',
    "crates/alpha/Cargo.toml": '[package]\nname = "alpha"\n',
    "crates/beta/Cargo.toml": '[package]\nname = "beta"\n',
    "crates/rdf/gamma/Cargo.toml": '[package]\nname = "gamma"\n',
    "crates/nrese-server/Cargo.toml": '[package]\nname = "nrese-server"\n',
}
ALPHA = ["crates/alpha/src/lib.rs"]
OVER_RELEASE = "counting programs over the release"


@unittest.skipUnless(BASH, "the gate is a bash script")
class QuickTier(unittest.TestCase):
    """check.sh quick and push as a build host runs them, in a scratch repository where origin's
    refactor/engine-v2 is HEAD."""

    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory(prefix="nrese-quick-tier-")
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name)
        tools = cls.root / "bin"
        tools.mkdir()
        (tools / "cargo").write_text(CARGO, newline="\n")
        (tools / "cargo").chmod(0o755)
        gitconfig = cls.root / "gitconfig"
        gitconfig.write_text("[user]\n\tname = t\n\temail = t@t\n[core]\n\tautocrlf = false\n"
                             "[init]\n\tdefaultBranch = main\n")
        cls.env = isolation.inherit(
            *fixture.LEAKS, git={"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": gitconfig.as_posix()},
            PATH=tools.as_posix() + os.pathsep + os.environ.get("PATH", ""), NRESE_ON_BUILD_HOST="1")
        cls.repo = cls.root / "repo"
        subprocess.run(["git", "init", "-q", str(cls.repo)], check=True, capture_output=True, env=cls.env)
        (cls.repo / "scripts").mkdir()
        shutil.copy(ROOT / "scripts/check.sh", cls.repo / "scripts/check.sh")
        (cls.repo / "benches/suite/tests").mkdir(parents=True)
        shutil.copy(ROOT / "benches/suite/tests/contracts.py", cls.repo / "benches/suite/tests/contracts.py")
        (cls.repo / "scripts/lib").mkdir()
        shutil.copy(ROOT / "scripts/lib/target_list.py", cls.repo / "scripts/lib/target_list.py")
        for rel, text in STUBS.items():
            (cls.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (cls.repo / rel).write_text(text, newline="\n")
        (cls.repo / "scripts/cargo-guarded.sh").chmod(0o755)
        for args in (["add", "-A"], ["commit", "-q", "-m", "base"],
                     ["update-ref", "refs/remotes/origin/refactor/engine-v2", "HEAD"]):
            subprocess.run(["git", "-C", str(cls.repo), *args], check=True, capture_output=True, env=cls.env)
        cls.runs = 0

    def tier(self, mode, files, **env):
        """(exit, {step: exit}, the build admission's calls, output) of MODE over FILES."""
        QuickTier.runs += 1
        own = self.root / f"run-{self.runs}"
        own.mkdir()
        (own / "files").write_text("".join(f"{f}\n" for f in files), newline="\n")
        calls = own / "calls"
        done = subprocess.run([BASH, "scripts/check.sh", mode], cwd=self.repo, capture_output=True, text=True,
                              timeout=120, stdin=subprocess.DEVNULL,
                              env={**self.env, "CALLS": calls.as_posix(),
                                   "NRESE_FILES_FROM": (own / "files").as_posix(), **env})
        steps = {name: int(code) for code, name in re.findall(r"(?m)^ +(\d+)  (.+) \(\d+ s\)$", done.stdout)}
        lines = calls.read_text().splitlines() if calls.exists() else []
        return done.returncode, steps, [line for line in lines if line.startswith("guarded ")], \
            done.stdout + done.stderr

    def test_a_changed_crate_gets_the_quick_steps_and_no_more(self):
        # Spec (design §1), worked by hand for a change to alpha (beta depends on it, has the listed
        # explorer target): fmt, message strings; clippy on every target of the workspace, so a crate that no
        # longer compiles with this change is found (24 Dec 2026: two packages, each compiling alone, didn't
        # together), and the workspace's docs, whose links into alpha can break too; all of alpha's tests, the
        # W3C data there for them; nrese-server's generated views; one
        # seed of alpha's random tests; beta's explorer target; alpha compiled on its own, as push has it (the
        # checklist's one command, 22 Nov 2026: push's steps that run no test); the source scans (none listed here); the
        # crate scan, which alpha's source reaches (push's selection, contracts.py); the documents' paths. Not beta's tests or beta
        # alone, Miri, the other suite contracts (none reads it), nor the lock files and the test-only features (no
        # Cargo file changed).
        alone = "guarded check --locked -p alpha --lib --bins --tests"
        fallback = ["guarded clippy --locked --workspace --all-targets",
                    "guarded doc --locked --workspace --no-deps",
                    "guarded none-there test --locked --no-fail-fast -p alpha --lib --bins --tests",
                    "guarded test --locked --no-fail-fast -p nrese-server --test it -- generated_views",
                    "guarded seed=SEED test --locked -q -p alpha --lib -- random",
                    "guarded test --locked -q -p beta --lib -- explore::", alone]
        nextest = ["guarded clippy --locked --workspace --all-targets",
                   "guarded doc --locked --workspace --no-deps",
                   "guarded none-there nextest run --locked --no-fail-fast --no-tests=pass -p alpha",
                   "guarded nextest run --locked --no-fail-fast --no-tests=fail -p nrese-server "
                   "-E (binary_id(nrese-server::it)) & test(generated_views)",
                   "guarded nextest list --locked --message-format json -p alpha",
                   "guarded seed=SEED nextest run --locked --no-fail-fast -p alpha -E (binary_id(alpha) & test(random))",
                   "guarded nextest list --locked --message-format json -p beta",
                   "guarded nextest run --locked --no-fail-fast -p beta -E (binary_id(beta) & test(explore::))", alone]
        steps = {"fmt", "message strings", "clippy", "docs", "W3C data", "test", "generated views", "seeds", "explorer",
                 "crates alone", "source scans", "crate scan", "document paths"}
        for has, want in (("", fallback), ("1", nextest)):
            with self.subTest(nextest=bool(has)):
                code, got, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST=has)
                self.assertEqual(code, 0, out)
                self.assertEqual([re.sub(r"seed=\d+", "seed=SEED", c) for c in calls], want,
                                 f"SPEC quick-steps: the build admission's calls\n{out}")
                self.assertEqual(set(got), steps, f"SPEC quick-steps: the summary\n{out}")
                self.assertRegex(out, r"(?ms)^=== seeds$.*^NRESE_FUZZ_SEED=\d+ TESTS RUN: 5 \(2 left out\)$.*^=== explorer$\n^TESTS RUN: 5 \(2")
                self.assertLess(list(got).index("W3C data"), list(got).index("test"), "SPEC the data before its suites")

    def test_what_a_package_changes_beside_the_crates_is_checked_too(self):
        # Spec (24 Dec 2026: a package has no push tier of its own): the bench harness, the console and nrese-exec's
        # doc tests run where their files changed, as in push; the lock files and the test-only features where what
        # they rest on did, the toolchain and Cargo's settings too; a workspace-wide file with no crate found is no pass.
        for file, *want in (("benches/nrese-bench-harness/src/main.rs", "clippy (bench harness)"),
                           ("apps/nrese-console/src/a.ts", "console dependencies"),
                           ("crates/nrese-exec/src/region.rs", "doc tests (nrese-exec)"),
                           ("crates/nrese-store/examples/perf_lab/views.rs", OVER_RELEASE),
                           ("benches/count/src/main.rs", OVER_RELEASE), ("benches/count/Cargo.toml", OVER_RELEASE),
                           ("benches/count/night.toml", OVER_RELEASE), (".cargo/config.toml", OVER_RELEASE, "locks", "features"),
                           ("scripts/lib/over-release.sh", OVER_RELEASE),
                           ("Cargo.lock", "locks", "features"), ("rust-toolchain.toml", "locks", "features"),
                           ("scripts/check-locks.sh", "locks", "features")):
            for mode in ("quick", "push"):
                with self.subTest(file=file, mode=mode):
                    _, steps, _, out = self.tier(mode, [file])
                    self.assertLessEqual(set(want), set(steps), f"SPEC quick-beside\n{out}")
        for mode in ("quick", "push"):
            code, steps, _, out = self.tier(mode, ["Cargo.lock"], METADATA_FAILS="1")
            self.assertEqual((code, steps), (2, {}), f"SPEC crates-told: {mode}\n{out}")

    def test_only_the_counting_programs_own_files_have_them_checked_over_the_release(self):
        # Spec (24 Dec 2026: the perf lab no longer built over v1.5.0, and only a count found it): the release's
        # crates and toolchain never change, so only the programs' own files can break that build: no
        # crate's sources, no other example, no page or report of the count. Where it fails, so does the tier.
        for file in (*ALPHA, "crates/nrese-store/src/lib.rs", "crates/nrese-store/examples/restart.rs",
                     "benches/count/README.md", "benches/count/report.py", "rust-toolchain.toml"):
            for mode in ("quick", "push"):
                with self.subTest(file=file, mode=mode):
                    self.assertNotIn(OVER_RELEASE, self.tier(mode, [file])[1], "SPEC over-release-when")
        path = self.repo / "scripts/lib/over-release.sh"
        original = path.read_text()
        path.write_text("exit 1\n", newline="\n")
        try:
            code, steps, _, out = self.tier("quick", ["benches/count/src/main.rs"])
        finally:
            path.write_text(original, newline="\n")
        self.assertEqual((code, steps.get(OVER_RELEASE)), (1, 1), f"SPEC over-release-red\n{out}")

    def test_a_change_to_the_gates_own_files_gets_the_suite_contracts_as_in_push(self):
        # Spec (check.sh reached_contracts, one rule for both tiers): a change to the gate's own files
        # runs the suite contracts that read them in quick as in push. The cases are the
        # gate files of two changes whose contracts failed only in the push gate (21 Nov 2026): the
        # effect check added to the guards, its stand-in missing from this file's fixture; the
        # runner check that took a silent `cargo nextest --version` for no runner. And each of the other
        # two folders alone: a contract, a hook.
        cases = {"effect check": ["scripts/check-effect.sh", "scripts/check.sh"],
                 "runner check": ["benches/suite/tests/test_push_gate.py",
                                  "benches/suite/tests/test_push_tier_monotone.py", "scripts/check.sh",
                                  "scripts/lib/gate-tools.txt", "scripts/lib/windows-job.sh"],
                 "a contract": ["benches/suite/tests/test_push_gate.py"], "a hook": [".githooks/pre-push"]}
        for name, files in cases.items():
            for mode in ("quick", "push"):
                with self.subTest(case=name, mode=mode):
                    code, steps, _, out = self.tier(mode, files)
                    self.assertEqual((code, steps.get("suite contracts")), (0, 0),
                                     f"SPEC quick-suite-contracts\n{out}")

    def test_a_lockfile_a_manifest_or_deny_toml_gets_licences_bans_and_sources_never_the_advisories(self):
        # Spec (the orchestrator, 7 Dec 2026: the dependency checks where a change reaches them): push and quick
        # run the pinned cargo-deny's licences, bans and sources, of the workspace and of the bench harness under
        # the root's deny.toml, blocking, where the files hold a lockfile, a manifest or deny.toml; never the
        # advisories (a new one appears with no change of ours: the nightly's); for other files, no cargo-deny.
        checks = "--locked --color never --all-features check bans licenses sources"
        want = ["cargo deny --version", f"cargo deny {checks}",
                f"cargo deny --manifest-path benches/nrese-bench-harness/Cargo.toml --config deny.toml {checks}"]
        for files, ran in ((["Cargo.lock"], want), (["crates/beta/Cargo.toml"], want), (["deny.toml"], want),
                           (ALPHA, []), (["docs/a.md"], [])):
            for mode in ("push", "quick"):
                with self.subTest(files=files, mode=mode):
                    code, steps, _, out = self.tier(mode, files)
                    calls = (self.root / f"run-{self.runs}" / "calls").read_text().splitlines()
                    self.assertEqual([c for c in calls if c.startswith("cargo deny")], ran, f"SPEC deny-reached\n{out}")
                    self.assertEqual(steps.get("deny (licences, bans, sources)"), 0 if ran else None,
                                     f"SPEC deny-reached\n{out}")
        for mode in ("push", "quick"):
            with self.subTest(red=mode):
                code, steps, _, out = self.tier(mode, ["Cargo.lock"], DENY_FAIL="--config deny.toml")
                self.assertEqual((code, steps.get("deny (licences, bans, sources)")), (1, 1),
                                 f"SPEC deny-blocks: the harness's check red\n{out}")

    def test_both_tiers_draw_the_same_seeds_whatever_the_commit_or_the_environment(self):
        # Spec (24 Dec 2026: a new seed showed old faults of the line, which stopped sound packages): push's three
        # seeds and quick's one, the first of them, are the same for every commit; never the caller's NRESE_SEEDS.
        seeds = {}
        for mode, inherited in (("push", "1"), ("quick", "3")):
            _, _, calls, out = self.tier(mode, ALPHA, NRESE_SEEDS=inherited)
            seeds[mode] = [re.search(r"seed=(\d+)", c).group(1) for c in calls if "seed=" in c and "-p alpha" in c]
        self.assertEqual((seeds["push"], seeds["quick"]), (["1000", "1001", "1002"], ["1000"]), "SPEC fixed-seeds")

    def test_it_selects_the_crates_push_selects(self):
        # Spec (design §2): changed_crates on the same list, unchanged: a crate's file, one depending on
        # it, a workspace-wide file (every crate), no crate at all.
        for files, want in ((ALPHA, "alpha"), (["crates/beta/src/lib.rs", "docs/a.md"], "beta"),
                            (["Cargo.lock"], "alpha beta gamma nrese-server"), (["docs/a.md"], "none")):
            with self.subTest(files=files):
                lines = []
                for mode in ("push", "quick"):
                    said = re.search(r"(?m)^=== changed: ([^;\n]*)", self.tier(mode, files)[3])
                    lines.append(said.group(1) if said else "no changed: line")
                self.assertEqual(lines, [want, want], "SPEC quick-same-crates")

    def test_miri_runs_when_the_pushed_range_changes_nrese_exec_whatever_the_jobs_origin(self):
        # Spec (check.sh exec_changed; the push tier's case): Miri's step and nrese-exec's doc tests run
        # when the pushed range, the gate's list, names a file under crates/nrese-exec (as git lists it, or
        # quoted, as git lists a path with a tab, quote or backslash), and only then; an empty list (the
        # range changed no file) runs neither. Where the job's checkout left its origin's
        # refactor/engine-v2 decides nothing: first that origin is HEAD (no nrese-exec change from it),
        # then HEAD is a commit whose nrese-exec changed after it (stale: behind the base the push is from).
        # Where the checkout left that origin was taken for the push's change, and Miri ran for pushes of
        # documents alone.
        def git(*args):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True, env=self.env)
        def rows(*table):
            for files, want in table:
                with self.subTest(files=files):
                    code, steps, _, out = self.tier("push", files)
                    self.assertEqual(("miri" in steps, "doc tests (nrese-exec)" in steps, code), (want, want, 0),
                                     f"SPEC miri-by-range\n{out}")
        rows((["crates/nrese-exec/src/lib.rs"], True), (['"crates/nrese-exec/src/a\\tb.rs"'], True))
        head = subprocess.run(["git", "-C", str(self.repo), "rev-parse", "HEAD"], check=True, capture_output=True,
                              text=True, env=self.env).stdout.strip()
        self.addCleanup(git, "reset", "-q", "--hard", head)
        for rel, text in (("crates/nrese-exec/Cargo.toml", '[package]\nname = "nrese-exec"\n'),
                          ("crates/nrese-exec/src/lib.rs", "\n")):
            (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / rel).write_text(text, newline="\n")
        git("add", "crates/nrese-exec")
        git("commit", "-q", "-m", "nrese-exec changed on the base, after the job's origin")
        rows((["docs/a.md"], False), ([], False))
        # A list the tier can't read is not an empty one: it refuses to run (2), passing nothing. A missing
        # file, and a directory (it opens, then fails to read).
        for unreadable in (self.root / "no-such-list", self.root):
            with self.subTest(list=unreadable.name):
                code, steps, _, out = self.tier("push", [], NRESE_FILES_FROM=unreadable.as_posix())
                self.assertEqual((code, steps), (2, {}), f"SPEC miri-by-range: an unreadable list ran the tier\n{out}")

    def test_a_failing_clippy_test_or_drift_step_fails_the_tier(self):
        # Spec (design §8): a planted clippy finding, a planted doc warning, a planted failure of the changed
        # crate's tests (its integration tests too: the call names every target) and a planted drift each fail the tier at that step;
        # the drift tests run whatever changed, a document alone included. Controls: nothing planted, it
        # passes.
        cases = ((ALPHA, None, 0, "clippy"), (ALPHA, "clippy", 1, "clippy"),
                 (ALPHA, "doc --locked --workspace --no-deps", 1, "docs"),
                 (ALPHA, None, 0, "test"), (ALPHA, "test --locked --no-fail-fast -p alpha --lib --bins --tests", 1, "test"),
                 (ALPHA, None, 0, "generated views"), (ALPHA, "generated_views", 1, "generated views"),
                 (["docs/a.md"], None, 0, "generated views"), (["docs/a.md"], "generated_views", 1, "generated views"))
        for files, plant, want, step in cases:
            with self.subTest(files=files, plant=plant):
                code, steps, _, out = self.tier("quick", files, **({"FAIL": plant} if plant else {}))
                self.assertIn(step, steps, f"SPEC quick-fails: no {step} step\n{out}")
                self.assertEqual((code, steps[step] != 0), (want, want != 0), f"SPEC quick-fails\n{out}")

    def test_a_landing_builds_the_whole_workspaces_docs_as_quick_does(self):
        # Spec (24 Dec 2026: a package whose check.sh was older than quick's docs step landed a broken doc link, and every
        # next package's quick was red): push builds the same docs where a crate changed, and is red on a warning.
        docs = "guarded doc --locked --workspace --no-deps"
        for files, plant, built, want in ((ALPHA, "", 1, 0), (ALPHA, docs.removeprefix("guarded "), 1, 1), (["docs/a.md"], "", 0, 0)):
            with self.subTest(files=files, plant=plant):
                code, steps, calls, out = self.tier("push", files, **({"FAIL": plant} if plant else {}))
                self.assertEqual((code, calls.count(docs), steps.get("docs", 0) != 0), (want, built, want != 0), f"SPEC push-docs\n{out}")

    def test_no_tests_pass_and_no_drift_test_fails_under_both_runners(self):
        # Spec (review r1, 3): a changed crate with no tests passes that step; the generated views' test gone
        # fails its step; the same under nextest and cargo test, whose runs of alpha's tests end differently.
        for has, end in (("", "no-fail-fast -p alpha --lib --bins --tests"), ("1", "--no-tests=pass -p alpha")):
            for empty, want, step in (({"EMPTY_AT_END": end}, 0, "test"),
                                      ({"EMPTY": "generated_views"}, 1, "generated views")):
                with self.subTest(nextest=bool(has), empty=empty):
                    code, steps, _, out = self.tier("quick", ALPHA, HAS_NEXTEST=has, **empty)
                    self.assertEqual((code, step in steps, steps.get(step) == 0), (want, True, want == 0),
                                     f"SPEC quick-empty\n{out}")

    def test_push_with_the_real_guard_and_count_passes_without_a_test_only_where_there_is_none(self):
        # Spec: check.sh, cargo-guarded.sh and tests-ran.sh together, cargo alone a stand-in that runs RAN tests and
        # leaves LEFT out: a changed crate without tests passes and says so; tests a selection missed fail the step.
        with tempfile.TemporaryDirectory(prefix="nrese-quick-real-") as temp:
            self.repo = Path(shutil.copytree(self.repo, Path(temp) / "repo"))
            for rel in ("cargo-guarded.sh", "tests-ran.sh", "lib/disk.sh", "lib/target-cpu.sh", "lib/memory-cap.ps1"):
                shutil.copy(ROOT / "scripts" / rel, self.repo / "scripts" / rel)
            env = {"HOME": temp, "CARGO_TARGET_DIR": f"{temp}/target", "FLEET_SLICE": "1", "NRESE_MEMORY_CAP_GB": "0", "NRESE_MIN_FREE_GB": "0"}
            for has, ran, left, want in (("1", 0, 0, 0), ("1", 0, 9, 4), ("", 0, 9, 4), ("", 2, 9, 0)):
                _, steps, _, out = self.tier("push", ALPHA, HAS_NEXTEST=has, RAN=str(ran), LEFT=str(left), **env)
                self.assertEqual((steps["test"], f"TESTS RUN: {ran} ({left} left out)" in out), (want, True), f"SPEC joined\n{out}")

    def test_a_line_selecting_no_test_that_runs_fails_its_step_before_any_seed(self):
        # Spec (Sol's review of 2 Dec 2026, B2): a line on an ignored test (by nextest's inventory) or one
        # whose run runs none (cargo test's own count) fails the seeds step, the line named; under nextest
        # before any seed runs. Controls: the same tier passes in test_a_changed_crate_gets_the_quick_steps.
        for has, env in (("1", {"IGNORED": "1"}), ("", {"EMPTY": "-- random"})):
            with self.subTest(nextest=bool(has)):
                code, steps, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST=has, **env)
                self.assertEqual((code, steps.get("seeds", 0) != 0), (1, True), f"SPEC runnable\n{out}")
                self.assertIn("alpha:lib:random", out, "SPEC the line named")
                if has:
                    self.assertFalse([c for c in calls if "seed=" in c], f"SPEC before any seed\n{calls}")

    def test_a_list_its_parser_refuses_fails_its_step_and_runs_nothing(self):
        # Spec (Sol's review, B3): a leading space, a malformed cap: the one parser's refusals, here too.
        path = self.repo / "scripts/lib/fuzz-targets.txt"
        original = path.read_text()
        for text in (" alpha:lib:random\n", "alpha:lib:random memory_mib=8GiB\n"):
            with self.subTest(text=text):
                path.write_text(text, newline="\n")
                try:
                    code, steps, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST="1")
                finally:
                    path.write_text(original, newline="\n")
                self.assertEqual((code, steps.get("seeds", 0) != 0), (1, True), f"SPEC refused\n{out}")
                self.assertIn("fuzz-targets.txt:1:", out)
                self.assertFalse([c for c in calls if "seed=" in c or "test(random)" in c or "-- random" in c],
                                 f"SPEC runs nothing\n{calls}")

    def test_the_lines_checked_are_the_lines_run(self):
        # Spec (Sol's fix check of 2 Dec 2026): run_targets read the list to build its runs and again to check
        # them; a line edited between the two (here while nextest lists) was checked as edited and run as first
        # read. One read, which the check and the runs both use: the unrunnable line read fails the step.
        path = self.repo / "scripts/lib/fuzz-targets.txt"
        original = path.read_text()
        path.write_text("alpha:lib:gone\n", newline="\n")
        try:
            code, steps, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST="1", EDIT_LIST="alpha:lib:random")
        finally:
            path.write_text(original, newline="\n")
        self.assertEqual((code, steps.get("seeds", 0) != 0), (1, True), f"SPEC the line read is checked\n{out}")
        self.assertIn("alpha:lib:gone: selects no test", out)
        self.assertFalse([c for c in calls if "seed=" in c], f"SPEC before any seed\n{calls}")

    def test_the_explorer_lines_found_are_the_lines_run(self):
        # Spec (2 Dec 2026): quick found the explorer's crates in one read of its list and ran
        # them from another; beta's row, replaced by an alpha row while the dependents were looked up, found beta
        # and ran nothing. One read: beta's explorer test runs.
        path = self.repo / "scripts/lib/explorer-targets.txt"
        original = path.read_text()
        try:
            code, steps, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST="1", EDIT_EXPLORER="alpha:lib:random_walk")
        finally:
            path.write_text(original, newline="\n")
        self.assertEqual((steps.get("explorer"), bool([c for c in calls if "test(explore::)" in c])), (0, True),
                         f"SPEC the lines found run\n{out}\n{calls}")

    def test_every_run_runs_the_listed_source_scans_whatever_changed(self):
        # Spec (the orchestrator's rulings of 20 Dec 2026, 12:00 and 12:31): a store change broke nrese-engine's
        # scan of the store's sources, and the store's push tier ran no engine test. Each line of
        # scripts/lib/source-scans.txt runs, its own step, in every push and quick run: here beta's test, for a
        # change to gamma (beta doesn't depend on it), to a document no crate holds, and to alpha (beta's own
        # dependency: run all the same).
        path = self.repo / "scripts/lib/source-scans.txt"
        original = path.read_text()
        path.write_text("beta:lib:explore::walk\n", newline="\n")
        try:
            for mode in ("push", "quick"):
                for files in (["crates/rdf/gamma/src/lib.rs"], ["docs/a.md"], ALPHA):
                    for has in ("", "1"):
                        with self.subTest(mode=mode, files=files, nextest=bool(has)):
                            code, steps, calls, out = self.tier(mode, files, HAS_NEXTEST=has)
                            ran = [c for c in calls if "test(explore::walk)" in c or c.endswith("-- explore::walk")]
                            self.assertEqual((code, steps.get("source scans"), len(ran)), (0, 0, 1),
                                             f"SPEC every run runs the scans, as a step\n{out}\n{calls}")
        finally:
            path.write_text(original, newline="\n")

    def test_every_listed_scan_runs_however_the_list_reaches_the_runner(self):
        # Spec (reviews of 20 Dec 2026, R1): the list is checked whole, then run whole. Two lines of one binary,
        # the second planted to fail: the tier fails, its step too. It still fails where the handoff to the
        # runner breaks after the first line (BASH_ENV plants the fault as a function: Git Bash puts /usr/bin
        # before a PATH stand-in): a `grep .` that ends early (the old handoff), a read of the second line
        # that fails. Each once ran the first line alone and passed; a refusal before any run is a failure too.
        path = self.repo / "scripts/lib/source-scans.txt"
        original = path.read_text()
        faults = {}
        for name, text in (("grep", 'grep() {\n  case " ${FUNCNAME[*]} " in *" listed_targets "*) [ "$*" = . ] && '
                                    '{ IFS= read -r l && printf "%s\\n" "$l"; return 2; } ;; esac\n'
                                    '  command grep "$@"\n}\n'),
                           ("read", 'read() {\n  case "${FUNCNAME[1]}:${list:-}" in listed_targets:*source-scans.txt)\n'
                                    '    reads=$(( ${reads:-0} + 1 ))\n'
                                    '    [ "$reads" != 2 ] || { builtin read "$@" <&-; return; } ;; esac\n'
                                    '  builtin read "$@"\n}\n')):
            faults[name] = self.root / f"{name}-breaks.sh"
            faults[name].write_text(text, newline="\n")
        path.write_text("beta:lib:explore::walk\nbeta:lib:random_walk\n", newline="\n")
        try:
            for mode in ("push", "quick"):
                for has in ("", "1"):
                    for fault in (None, "grep", "read"):
                        with self.subTest(mode=mode, nextest=bool(has), breaks=fault):
                            planted = {"BASH_ENV": faults[fault].as_posix()} if fault else {}
                            code, steps, calls, out = self.tier(mode, ["docs/a.md"], HAS_NEXTEST=has,
                                                                FAIL="random_walk", **planted)
                            self.assertEqual((code, steps.get("source scans", 0) != 0), (1, True),
                                             f"SPEC the tier fails: the second line ran and failed, or the list "
                                             f"was refused\n{out}\n{calls}")
                            if not fault:
                                self.assertTrue([c for c in calls if "random_walk" in c], f"SPEC it ran\n{calls}")
        finally:
            path.write_text(original, newline="\n")

    def test_the_runner_that_checked_a_list_runs_it(self):
        # Spec (review of 20 Dec 2026, round 3, W1): nextest's inventory checks that every line selects a test;
        # cargo test checks each line's count. Where nextest's first probe fails and a later one succeeds, the
        # list runs under cargo test, line by line, never under nextest unchecked: a line that selects no test
        # (here `missing`, behind a real one) fails the step and the tier.
        path = self.repo / "scripts/lib/source-scans.txt"
        original = path.read_text()
        path.write_text("beta:lib:explore::walk\nbeta:lib:missing\n", newline="\n")
        try:
            for mode in ("push", "quick"):
                with self.subTest(mode=mode):
                    tmp = self.root / f"tmp-{QuickTier.runs + 1}"
                    tmp.mkdir()
                    code, steps, calls, out = self.tier(mode, ["docs/a.md"], HAS_NEXTEST="1", EMPTY_AT_END="missing",
                                                        NEXTEST_LATE_FOR_SCANS="1", TMPDIR=tmp.as_posix())
                    self.assertTrue((tmp / "late").exists(), "the probe failed once")
                    self.assertEqual((code, steps.get("source scans", 0) != 0), (1, True),
                                     f"SPEC a line that selects no test fails\n{out}\n{calls}")
                    self.assertFalse([c for c in calls if c.startswith("guarded nextest run") and "missing" in c],
                                     f"SPEC no unchecked nextest run\n{calls}")
        finally:
            path.write_text(original, newline="\n")

    def test_a_required_nextest_that_changes_after_the_inventory_gives_no_verdict(self):
        # Spec (review of 20 Dec 2026, round 4): where a version is required, the runner is that version right
        # before each run, the inventory's check notwithstanding: another version there after the inventory
        # ends the run with 3, no verdict, and the listed tests aren't run by it. The control: the version
        # stays, and the scans run and pass.
        path = self.repo / "scripts/lib/source-scans.txt"
        original = path.read_text()
        path.write_text("beta:lib:explore::walk\n", newline="\n")
        try:
            for mode in ("push", "quick"):
                for switch, want in (("0", 0), ("1", 3)):
                    with self.subTest(mode=mode, switch=switch):
                        code, steps, calls, out = self.tier(mode, ["docs/a.md"], HAS_NEXTEST="1",
                                                            NRESE_NEXTEST_REQUIRED="0.9.146",
                                                            NEXTEST_SWITCH_AFTER_LIST=switch)
                        ran = [c for c in calls if c.startswith("guarded nextest run") and "explore::walk" in c]
                        self.assertEqual((code, len(ran)), (want, 1 - int(switch)),
                                         f"SPEC the required version or no verdict\n{out}\n{calls}")
        finally:
            path.write_text(original, newline="\n")

    def test_a_scan_list_its_parser_refuses_fails_its_step(self):
        # Spec: a list refused or unreadable fails the step, never a pass that ran none.
        path = self.repo / "scripts/lib/source-scans.txt"
        original = path.read_text()
        for text in (" beta:lib:explore::walk\n", "beta:lib:explore::walk memory_mib=x\n", None):
            with self.subTest(text=text):
                if text is None:
                    path.unlink()
                else:
                    path.write_text(text, newline="\n")
                try:
                    code, steps, calls, out = self.tier("push", ["docs/a.md"], HAS_NEXTEST="1")
                finally:
                    path.write_text(original, newline="\n")
                self.assertEqual((code, steps.get("source scans", 0) != 0), (1, True), f"SPEC refused\n{out}")
                self.assertFalse([c for c in calls if "explore::walk" in c], f"SPEC runs nothing\n{calls}")

    def test_a_run_that_ends_inside_a_step_leaves_no_copy_of_a_list(self):
        # Spec (2 Dec 2026): the seeds' copy of their list was removed at the step's end, and a run ended
        # inside it (the required nextest gone: exit 3, no verdict) left it in the temporary directory. Every
        # temporary file and directory goes with the run, however it ends.
        tmp = self.root / f"tmp-{QuickTier.runs + 1}"
        tmp.mkdir()
        code, steps, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST="1", NRESE_NEXTEST_REQUIRED="0.9.146",
                                            NEXTEST_GONE_DURING_SEEDS="1", TMPDIR=tmp.as_posix())
        self.assertEqual(code, 3, f"the run ends inside the seeds step\n{out}")
        self.assertEqual(sorted(p.name for p in tmp.iterdir()), [], "SPEC nothing left")

    def test_an_explorer_list_its_parser_refuses_fails_its_step(self):
        # Spec (Sol's fix check of 2 Dec 2026): the explorer list's crates come from the one parser too; its
        # sole line with a leading space was read as crate " beta", matched no changed crate, and quick skipped
        # the step, the parser never called.
        path = self.repo / "scripts/lib/explorer-targets.txt"
        original = path.read_text()
        path.write_text(" beta:lib:explore::\n", newline="\n")
        try:
            code, steps, calls, out = self.tier("quick", ALPHA, HAS_NEXTEST="1")
        finally:
            path.write_text(original, newline="\n")
        self.assertEqual((code, steps.get("explorer", 0) != 0), (1, True), f"SPEC refused\n{out}")
        self.assertIn("explorer-targets.txt:1:", out)
        self.assertFalse([c for c in calls if "explore" in c], f"SPEC runs nothing\n{calls}")

    def test_targets_that_cant_be_told_fail_their_step(self):
        # Spec (review r1, 5): a failed lookup of the dependents and a target list that can't be read
        # fail their step, never select nothing; a readable list naming none of the crates passes.
        code, steps, _, out = self.tier("quick", ALPHA, TREE_FAILS="1")
        self.assertEqual((code, steps.get("explorer", 0) != 0), (1, True), f"SPEC quick-discovery: cargo tree\n{out}")
        # Review r2, 3: a list that is there but can't be read (a directory in its place) as one that is gone.
        for rel, step in (("scripts/lib/explorer-targets.txt", "explorer"), ("scripts/lib/fuzz-targets.txt", "seeds")):
            for how in ("missing", "a directory"):
                with self.subTest(list=rel, how=how):
                    path = self.repo / rel
                    path.rename(path.with_name("away"))
                    try:
                        if how == "a directory":
                            path.mkdir()
                            (path / "entry").write_text(path.with_name("away").read_text())
                        code, steps, _, out = self.tier("quick", ALPHA)
                    finally:
                        if path.is_dir():
                            shutil.rmtree(path)
                        path.with_name("away").rename(path)
                    self.assertEqual((code, steps.get(step, 0) != 0), (1, True),
                                     f"SPEC quick-discovery: {rel} {how}\n{out}")
        code, steps, _, out = self.tier("quick", ["crates/nrese-server/src/lib.rs"])
        self.assertEqual((code, steps.get("seeds"), "explorer" in steps), (0, 0, False),
                         f"SPEC quick-discovery: lists naming no changed crate\n{out}")

    def test_a_lookup_failing_for_one_crate_fails_quick_and_leaves_push_the_dependents_found(self):
        # Spec (review r2, 2): alpha's lookup finds beta, gamma's fails. Push runs the dependents found (beta),
        # as before quick; quick fails its explorer step on the failed lookup.
        files = ALPHA + ["crates/rdf/gamma/src/lib.rs"]
        pushed = self.tier("push", files, TREE_FAILS="gamma")[3]
        said = re.search(r"(?m)^=== changed: .*; depending on them: (.*)$", pushed)
        code, steps, _, out = self.tier("quick", files, TREE_FAILS="gamma")
        self.assertEqual((said and said.group(1), code, steps.get("explorer", 0) != 0), ("beta", 1, True),
                         f"SPEC dependents-partial\n{pushed}\n{out}")


# The sweeps of every runner before this one, push's and /verify's: these entries at the cache's root
# (and wt/target).
OLDER_SWEEPS = ("bin-*", "target-*", "py-*", "node-*")


def real_cargo():
    """The toolchain's own cargo binary (rustup's proxy needs the host's home, which the jobs here
    don't have), or None where there is no Cargo."""
    if not shutil.which("cargo") or not shutil.which("rustc"):
        return None
    sysroot = subprocess.run(["rustc", "--print", "sysroot"], cwd=ROOT, capture_output=True, text=True,
                             timeout=60, env={**os.environ, "RUSTUP_AUTO_INSTALL": "0"})
    cargo = Path(sysroot.stdout.strip()) / "bin" / "cargo"
    return cargo if sysroot.returncode == 0 and cargo.is_file() else None


class GateHost(fixture.Repo):
    """A fleet host scripts/lib/gate-job.sh runs on, with stand-ins for its tools (as test_push_gate's
    GateJob). Each job runs in a process group of its own, stopped with its tree at the test's end."""

    HOST = "host-a"

    def setUp(self):
        super().setUp()
        stubs = self.root / "stubs"
        stubs.mkdir()
        for name, body in {
            "rustup": "exit 0",
            "rustc": '[ "${1#+}" != "$1" ] && shift; case "$1" in -vV) echo "release: 1.98.1"; echo "commit-hash: abcdef1234567890" ;;'
                     ' --print) echo "    native - Select the CPU of the current host (currently znver3)." ;; esac',
            "cargo": '[ "$1" = nextest ] && exec cargo-nextest "$@"\n' + fixture.INSTALL_DENY + 'exit 0',
            # get.nexte.st/<version>/linux: the stand-in archive of that version (pin() below).
            "curl": 'for a; do url=$a; done; v=${url#https://get.nexte.st/}; v=${v%%/*}\n'
                    'STUB_ARCHIVE="$STUB_ARCHIVES/$v.tar.gz"; [ -e "$STUB_ARCHIVE" ] || STUB_ARCHIVE=\n'
                    + fixture.CURL_ARCHIVE.removeprefix("#!/bin/sh\n"),
            "cc": 'while [ $# -gt 0 ]; do [ "$1" = -o ] && { shift; : > "$1"; }; shift; done',
        }.items():
            (stubs / name).write_text("#!/bin/sh\n" + body + "\n")
            (stubs / name).chmod(0o755)
        self.stubs, self.cache, self.seen = stubs, self.root / "cache", self.root / "seen"
        self.archives = self.root / "archives"
        self.archives.mkdir()
        self.pin("0.9.146")
        # check.sh: where it builds and runs, its files and Python; held (HOLD) until told to go, at most
        # 30 s; then the cargo-nextest it runs.
        check = ('s="$SEEN-$1"\n'
                 'printf "target=%s\\nwt=%s\\nfiles=%s\\npython=%s\\n" "$CARGO_TARGET_DIR" "$PWD" "$NRESE_FILES_FROM"'
                 ' "$(command -v python)" > "$s"\n'
                 'if [ -n "${HOLD:-}" ]; then : > "$HOLD.ready"; n=0\n'
                 '  while [ ! -e "$HOLD.go" ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n + 1)); done; fi\n'
                 'echo "nextest=$(cargo nextest --version | cut -d" " -f2)" >> "$s"\n'
                 'echo "deny=$(command -v cargo-deny)" >> "$s"\n'
                 'printf "=== summary\\n  0  fmt (1 s)\\n"\n'
                 '[ -z "${CHECK_FAILS:-}" ] || exit 1\n')
        for rel, body in {"scripts/check.sh": check, "scripts/cargo-guarded.sh": 'echo "-C target-cpu=native"\n',
                          "rust-toolchain.toml": '[toolchain]\nchannel = "1.98.1"\n',
                          "benches/suite/requirements.txt": ""}.items():
            (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / rel).write_text(body)
        self.empty = self.git(self.repo, "hash-object", "/dev/null")
        for home in (self.cache, self.cache / "quick", self.cache / "quick-2"):  # the suite's Python, made already in each place
            python = home / f"py-{self.empty[:12]}" / "bin"
            python.mkdir(parents=True)
            (python / "python").write_text('#!/bin/sh\nexec python3 "$@"\n')
            (python / "python").chmod(0o755)
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", "two")
        self.sent = self.tree("HEAD")
        self.jobs = 0

    def pin(self, version):
        """The checkout's scripts/lib/gate-tools.txt pinning cargo-nextest VERSION: a stand-in runner of that
        version, in an archive get.nexte.st serves (the curl stand-in), both by their sha256."""
        made = self.archives / version
        made.mkdir(exist_ok=True)
        archive, _, archive_sum, exe_sum = fixture.nextest_archives(
            made, f'#!/bin/sh\necho "cargo-nextest {version}"\n')
        shutil.copy(archive, self.archives / f"{version}.tar.gz")
        (self.repo / "scripts/lib/gate-tools.txt").write_text(
            f"cargo-nextest {version}\ncargo-nextest-linux {version} {archive_sum} {exe_sum}\ncargo-deny 0.20.2\n")

    def start(self, mode, files=(), **env):
        """gate-job.sh MODE for the list FILES, started in a process group of its own."""
        self.jobs += 1
        out = self.root / f"out-{self.jobs}"
        out.mkdir()
        log = open(self.root / f"job-{self.jobs}.log", "w")
        listed = out / "list"
        listed.write_text("".join(f"{f}\n" for f in files))
        job = subprocess.Popen(
            [BASH, "scripts/lib/gate-job.sh", mode, self.sent, self.git(self.repo, "hash-object", str(listed)), "--", *files],
            cwd=self.repo, stdout=log,
            stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, start_new_session=True,
            env={**self.env, "FLEET_OUT": str(out), "NRESE_GATE_CACHE": str(self.cache), "SEEN": str(self.seen),
                 "HOME": str(self.root), "PATH": f"{self.stubs}:{os.environ['PATH']}", "NRESE_GATE_CC": "cc",
                 "STUB_ARCHIVES": str(self.archives), "CARGO_HOME": str(self.root / "no-cargo-home"),
                 "FLEET_JOB": f"gate-{self.jobs}", "FLEET_STEP": "1", "FLEET_HOST": self.HOST, **env})
        self.addCleanup(self.stop, job, log)
        return job

    @staticmethod
    def stop(job, log):
        if job.poll() is None:
            os.killpg(job.pid, signal.SIGKILL)
        job.wait(timeout=30)
        log.close()

    @staticmethod
    def ended(job, seconds=30):
        """The job's exit, or None if it is still running after SECONDS."""
        try:
            return job.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            return None

    def said(self, mode):
        path = Path(f"{self.seen}-{mode}")
        return dict(line.split("=", 1) for line in path.read_text().splitlines()) if path.exists() else {}

    def run_job(self, mode, **env):
        job = self.start(mode, **env)
        code = self.ended(job)
        self.assertEqual(code, 0, f"{mode} job\n{(self.root / f'job-{self.jobs}.log').read_text()}")

    @staticmethod
    def appeared(path, seconds=30):
        deadline = time.monotonic() + seconds
        while not path.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        return path.exists()

    def locked(self, lock):
        """LOCK, held by a stand-in gate until the returned call (or the test's end); that gate's process."""
        holder = subprocess.Popen(["flock", str(lock), "cat"], stdin=subprocess.PIPE,
                                  stdout=subprocess.DEVNULL, start_new_session=True)

        def release():
            holder.stdin.close()
            try:
                holder.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(holder.pid, signal.SIGKILL)
                holder.wait(timeout=10)
        self.addCleanup(release)
        deadline = time.monotonic() + 10
        while subprocess.run(["flock", "-n", str(lock), "true"]).returncode == 0:
            self.assertLess(time.monotonic(), deadline, "the stand-in gate didn't take its lock")
            time.sleep(0.05)
        return release, holder


@unittest.skipUnless(BASH and shutil.which("flock"), "the gate job runs on Linux fleet hosts (flock)")
class QuickGateJob(GateHost):
    """scripts/lib/gate-job.sh mode quick on its host."""

    def test_it_runs_and_ends_while_a_push_gate_holds_its_lock(self):
        # Spec (design §3): a quick check never waits behind a push gate's lock.
        _, holder = self.locked(self.cache / "lock")
        job = self.start("quick")
        code = self.ended(job)
        self.assertEqual((code, "target" in self.said("quick"), holder.poll()), (0, True, None),
                         f"SPEC quick-own-lock: quick didn't run its check and end while the push lock was held\n"
                         f"{(self.root / 'job-1.log').read_text()}")

    def test_its_entries_are_out_of_every_other_sweep_and_its_sweep_leaves_theirs(self):
        # Spec (design §3; review r1, 1): what quick uses (target, worktree, files, Python) is in quick/,
        # which no older runner's or /verify's sweep matches, nor push's now: an over-budget push sweep
        # leaves it; quick's sweep removes its own stale entries only, never push's.
        self.run_job("quick")
        used = {k: Path(v).resolve() for k, v in self.said("quick").items() if k not in ("nextest", "deny")}
        cache = self.cache.resolve()
        matched = [k for k, p in used.items() if p.relative_to(cache).parts[0] != "quick"
                   or any(fnmatch(p.relative_to(cache).parts[0], g) for g in OLDER_SWEEPS)
                   or p.relative_to(cache).parts[:2] == ("wt", "target")]
        self.assertEqual(matched, [], f"SPEC quick-out-of-older-sweeps: {used}")
        stale = self.cache / "target-old", self.cache / "quick" / "target-old"
        for old in stale:
            old.mkdir()
            (old / ".last-used").write_text("0")
        self.run_job("push", NRESE_HOST_CACHE_GB="0")
        self.assertEqual(([k for k, p in used.items() if not p.exists()], stale[0].exists()), ([], False),
                         "SPEC quick-out-of-older-sweeps: push's sweep, over budget")
        pushed = [Path(p) for k, p in self.said("push").items() if k in ("target", "python")]
        self.run_job("quick", NRESE_HOST_CACHE_GB="0")
        self.assertEqual(([p for p in pushed if not p.exists()], stale[1].exists()), ([], False),
                         "SPEC quick-sweeps-its-own: quick's sweep, over budget")

    def test_a_sweep_takes_a_tool_by_its_age_alone_and_a_build_folder_for_the_budget_too(self):
        # Spec (23 Dec 2026: a gate's sweep, over its budget, took the console's Node from under a job that used it):
        # over the budget a build folder used a day ago goes; a Node, a Python and a kept program (benches/kept) unused for 8 days stay, a binary used
        # a day ago too, and go after 14 days, the binary after 7. One a job takes (suite_python_entry, as gate_node and suite_python do) counts as used then.
        days = {"target-1": 1, "node-8": 8, "py-8": 8, "bin-1": 1, "node-15": 15, "py-15": 15, "bin-8": 8, "node-taken": 15,
                "kept/v1-lab/release-8": 8, "kept/v1-lab/release-15": 15}
        for name, unused in days.items():
            (self.cache / name).mkdir(parents=True)
            (self.cache / name / ".last-used").write_text(str(int(time.time()) - unused * 86400))
        subprocess.run([BASH, "-c", '. scripts/lib/suite-python.sh; there() { [ -d "$1" ]; }; suite_python_entry "$1" there false',
                        "-", str(self.cache / "node-taken")], cwd=self.repo, check=True, env=self.env, timeout=30)
        self.run_job("push", NRESE_HOST_CACHE_GB="0")
        self.assertEqual(sorted(n for n in days if (self.cache / n).exists()), ["bin-1", "kept/v1-lab/release-8", "node-8", "node-taken", "py-8"],
                         "SPEC tools-by-age")

    def test_each_job_runs_the_nextest_its_checkout_pins(self):
        # Spec (review r1, 2): two jobs pinning different cargo-nextest versions, the second installing
        # its own while the first runs: each runs its own version.
        self.pin("0.9.1")
        hold = self.root / "hold"
        first = self.start("quick", HOLD=str(hold))
        self.assertTrue(self.appeared(Path(f"{hold}.ready")), "the quick job didn't reach its check")
        self.pin("0.9.2")
        second = self.start("push")
        pushed = self.ended(second)
        Path(f"{hold}.go").touch()
        quick = self.ended(first)
        self.assertEqual((quick, self.said("quick").get("nextest"), pushed, self.said("push").get("nextest")),
                         (0, "0.9.1", 0, "0.9.2"), "SPEC tools-per-version\n"
                         f"{(self.root / 'job-1.log').read_text()}{(self.root / 'job-2.log').read_text()}")

    def test_the_pinned_cargo_deny_is_built_once_per_host_and_runs_first(self):
        # Spec (the orchestrator, 7 Dec 2026: the pinned cargo-deny installed once per host under the gate's
        # tools, as nextest is): the first job builds the version gate-tools.txt pins into the tools' entry for
        # that version, first on check.sh's PATH; a later job, either mode, builds nothing. A build that fails
        # is no verdict (3) and leaves no entry a later job would take for built.
        self.run_job("quick")
        self.run_job("push")
        entry = self.cache / "tools" / "cargo-deny-0.20.2"
        record = Path(f"{self.seen}.install")
        installs = record.read_text().splitlines() if record.exists() else []
        self.assertEqual([("--locked" in i.split(), "--version 0.20.2" in i) for i in installs], [(True, True)],
                         f"SPEC deny-once: {installs}")
        self.assertEqual(Path(self.said("push")["deny"]).resolve(), (entry / "bin" / "cargo-deny").resolve(),
                         "SPEC deny-first")
        shutil.rmtree(entry)
        job = self.start("quick", DENY_INSTALL="fail")
        self.assertEqual((self.ended(job), entry.exists(), Path(f"{entry}.part").exists()), (3, False, False),
                         f"SPEC deny-no-verdict\n{(self.root / f'job-{self.jobs}.log').read_text()}")

    def test_a_job_whose_cargo_runs_another_nextest_than_the_pinned_one_has_no_verdict(self):
        # Spec (review r2, 1; r3, 1; the pinned runner by its sha256): real Cargo runs `cargo nextest` from
        # $CARGO_HOME/bin before PATH. Any runner there (another version, the pinned one's text from a
        # version command that fails, or the pinned version itself, which isn't the pinned executable)
        # ends the job with no verdict (3) before its check; with none there, cargo runs the pinned one.
        cargo = real_cargo()
        if cargo is None:
            self.skipTest("no Cargo here")
        (self.stubs / "cargo").write_text(f'#!/bin/sh\n[ "$1" = nextest ] && exec "{cargo}" "$@"\n'
                                          + fixture.INSTALL_DENY + 'exit 0\n')
        self.pin("0.9.2")
        got = {}
        for case, version, status in (("other", "0.9.1", 0), ("failing", "0.9.2", 1), ("same-version", "0.9.2", 0),
                                      ("none", None, None)):
            home = self.root / f"cargo-home-{case}"
            (home / "bin").mkdir(parents=True)
            if version:
                (home / "bin" / "cargo-nextest").write_text(f'#!/bin/sh\necho "cargo-nextest {version}"\nexit {status}\n')
                (home / "bin" / "cargo-nextest").chmod(0o755)
            Path(f"{self.seen}-quick").unlink(missing_ok=True)
            job = self.start("quick", CARGO_HOME=str(home))
            got[case] = (self.ended(job), self.said("quick").get("nextest"))
        self.assertEqual(got, {"other": (3, None), "failing": (3, None), "same-version": (3, None), "none": (0, "0.9.2")},
                         f"SPEC cargo-runs-the-pinned-nextest ({cargo})\n"
                         + "".join((self.root / f"job-{n}.log").read_text() for n in (1, 2, 3, 4)))


if __name__ == "__main__":
    unittest.main()
