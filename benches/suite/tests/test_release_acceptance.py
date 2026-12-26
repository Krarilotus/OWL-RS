"""Release acceptance (benches/fast/release_gate.py verdict, w3c, guards; scripts/release-gate.sh):
the gate passes only the exact candidate, with every required outcome present and only approved
exceptions.

The audit of 8 Nov 2026 (tests-tooling T01-T03; catalogue D16-130, D16-126, D16-125) found the
final join pass a candidate it must refuse, each reproduced on engine-v2 03e17fb96:
- checks of another candidate, or naming none, joined to a candidate's timed parts (D16-130);
- a launched W3C kit that died without a libtest summary left no trace in the verdict (D16-126);
- a wrong answer the case catalogue declares as known passed without any owner exception, and the
  verdict didn't name it (D16-125).
"""
from __future__ import annotations

import contextlib
import copy
import ctypes
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
from unittest.mock import patch
from pathlib import Path

import isolation
import test_release_gate as fixtures  # the gate's pass and round fixtures (a module: its tests aren't rerun here)
from suitekit import driver  # noqa: E402 (on the path through the gate's module)

READS = (".gitignore", "benches/cases/core.toml", "benches/cases/sparql.toml", "benches/competitors/queries/",
         "benches/datasets.toml", "benches/fast/fast.py", "benches/fast/queries/",
         "benches/fast/release_gate.py", "benches/fast/w3c-expected.toml", "benches/hosts.toml",
         "benches/reasoning/queries/lubm/", "benches/reasoning/queries/owl2bench/",
         "benches/release-tradeoffs.toml", "benches/suite/suitekit/",
         "benches/suite/tests/test_release_gate.py", "docs/design/performance.md", "scripts/lib/",
         "scripts/release-gate.sh")

ROOT = Path(__file__).resolve().parents[3]
GATE = ROOT / "benches/fast/release_gate.py"
gate_module = fixtures.gate_module
POLICY = "benches/release-tradeoffs.toml"
# What the candidate's tree requires of its checks (release_gate.py load_contract): this tree's, in
# every candidate a test makes.
CONTRACT = ("benches/fast/w3c-expected.toml", "docs/design/performance.md")
IDENTITY = "rustc-1.98.1-0123456789ab flags=-C_target-cpu=native tools=abcdef012345"
ATTEMPT = "a" * 32  # a check's attempt (release_gate.py attempt), in its result, receipt and attempt record
QUOTE = 'quote = "accept it for v1.5"\nsource = "OWL-RS master thread, 9 Nov 2026 10:11"\n'
# A verdict where nothing blocks but timed rows no round bounded: undecided, never PASSED, exit 6
# (benches/PROTOCOL.md section 5; release_gate.py verdict); rounds() and its kin time such rows.
UNDECIDED = 6


def git(repo: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, check=True,
                          timeout=60, env=isolation.inherit()).stdout.strip()


class Repository:
    """A repository of the test's own: commits whose trees differ only by their policy file, each
    holding this tree's contract (CONTRACT)."""

    def __init__(self, path: Path):
        self.path = path
        path.mkdir(parents=True, exist_ok=True)
        git(path, "init", "-q")

    def commit(self, policy: str = "", message: str = "a candidate", files: dict[str, str] | None = None) -> str:
        contract = {rel: (ROOT / rel).read_text(encoding="utf-8") for rel in CONTRACT}
        for rel, text in {**contract, POLICY: policy, **(files or {})}.items():
            (self.path / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.path / rel).write_text(text, encoding="utf-8", newline="\n")
        git(self.path, "add", "-A")
        git(self.path, "commit", "-q", "--allow-empty", "-m", message)
        return git(self.path, "rev-parse", "HEAD")

    def tree(self, rev: str) -> str:
        return git(self.path, "rev-parse", f"{rev}^{{tree}}")

    def same_tree(self, rev: str) -> str:
        """Another commit of REV's tree (a merge commit that changed nothing, say)."""
        return git(self.path, "commit-tree", self.tree(rev), "-p", rev, "-m", "the same tree")


def contract():
    """This tree's contract: the declared kits and suites, and the §0 guards."""
    suites, kits, bad = gate_module.load_w3c_expected((ROOT / CONTRACT[0]).read_text(encoding="utf-8"))
    assert not bad, bad
    return suites, kits, gate_module.guard_names((ROOT / CONTRACT[1]).read_text(encoding="utf-8"))


def receipt(kind: str, commit: str, tree: str, **changes) -> dict:
    """A check's receipt as release_gate.py w3c/guards --run write it: every unit the contract
    requires launched once and run whole."""
    units = [kit.name for kit in contract()[1]] if kind == "w3c" else ["guards"]
    # The attempt where the receipt type holds one: on the code before attempts (where this test was red)
    # the join then reads its own receipts, and shows what it accepts, not a receipt it can't read.
    attempt = {"attempt": ATTEMPT} if "attempt" in gate_module.CheckReceipt._fields else {}
    return {"kind": kind, "commit": commit, "tree": tree, "dirty": False, "identity": IDENTITY,
            "host": "shared-a", "job": "rg-cand-checks", **attempt,
            "outcomes": [{"unit": unit, "exit": 0, "log_sha256": "0" * 64, "summary": True} for unit in units],
            **changes}


def checks(commit: str, tree: str) -> tuple[dict, dict]:
    """Passed W3C and guard results as the contract requires them (every kit, every suite's counts,
    every guard ok), each with its receipt for COMMIT at TREE."""
    suites, _, guards = contract()
    counts = {suite: {**want, "failed": 0} for suite, want in suites.items()}
    counts["test results"] = {"passed": len(suites), "failed": 0}
    return ({"counts": counts, "expected": suites, "errors": [], "passed": True, "attempt": ATTEMPT,
             "receipt": receipt("w3c", commit, tree)},
            {"guards": len(guards), "results": {name: ["ok"] for name in guards}, "errors": [], "passed": True,
             "attempt": ATTEMPT, "receipt": receipt("guards", commit, tree)})


def with_attempt(result: dict, attempt: str) -> dict:
    """RESULT as attempt ATTEMPT's: its own field, and its receipt's where it holds one (receipt())."""
    result["attempt"] = attempt
    if "attempt" in result["receipt"]:
        result["receipt"]["attempt"] = attempt
    return result


def attempt_record(kind: str, attempt: str, tree: str) -> dict:
    """KIND's attempt record as `release_gate.py attempt` writes it (KIND.attempt.SEQUENCE.json beside
    its result; write_attempts() adds its sequence)."""
    return {"kind": kind, "attempt": attempt, "tree": tree}


def write_attempts(where: Path, kind: str, records: list) -> list[Path]:
    """RECORDS as KIND's attempt records in WHERE, oldest first (KIND.attempt.SEQUENCE.json, sequence 1,
    2, ...): a dict as its content, with its sequence; a str as a record's raw text that isn't one.
    Their paths."""
    paths = []
    for sequence, record in enumerate(records, start=1):
        paths.append(where / f"{kind}.attempt.{sequence:09d}.json")
        paths[-1].write_text(json.dumps({**record, "sequence": sequence}) if isinstance(record, dict) else record,
                             encoding="utf-8")
    return paths


def rounds(candidate: str, records_of=None) -> list[dict]:
    """Two timed rounds of one part whose candidate side is CANDIDATE: a gate's first run and its
    confirmation (a verdict decides over both)."""
    out = []
    for k in (0, 1):
        summary = fixtures.run_gate(fixtures.passes(records_of, layouts=fixtures.round_layouts(k)),
                                    context={**fixtures.CONTEXT, "round": k})
        summary["candidate"]["revision"] = candidate
        out.append(summary)
    return out


def verdict(repo: Path, candidate: str, timed: list[dict], w3c: dict, guards: dict,
            attempts: dict | None = None, flags: tuple = ()) -> subprocess.CompletedProcess:
    """`release_gate.py verdict` on these parts, CANDIDATE resolved in REPO; each check's attempt records
    beside its result: the one its result names (ATTEMPTS: a kind's records instead, oldest first, or
    None for none)."""
    tmp = Path(tempfile.mkdtemp(prefix="acceptance-", dir=isolation.SCRATCH))
    tree = git(repo, "rev-parse", f"{candidate}^{{tree}}")
    for kind, result in (("w3c", w3c), ("guards", guards)):
        records = (attempts or {}).get(kind, [attempt_record(kind, str(result.get("attempt")), tree)])
        write_attempts(tmp, kind, records or [])
    try:
        return verdict_on(repo, candidate, tmp, timed, w3c, guards, flags)
    finally:
        shutil.rmtree(tmp, True)


def verdict_on(repo: Path, candidate: str, where: Path, timed: list[dict], w3c: dict | Path,
               guards: dict | Path, flags: tuple = ()) -> subprocess.CompletedProcess:
    """`release_gate.py verdict` with the timed parts and each check written into WHERE (a check given as a
    path: that file, where its attempt record lies beside it). A timed part goes where a fetch puts it, a
    directory of its own (WHERE/part-I), its report its part's newest attempt's (one carrying none is
    given one)."""
    files = []
    for i, part in enumerate([*timed, w3c, guards]):
        if isinstance(part, Path):
            files.append(part)
            continue
        if i < len(timed):
            (where / f"part-{i}").mkdir(exist_ok=True)
            files.append(where / f"part-{i}" / "release-gate.json")
            part = {**part, "attempt": part.get("attempt") or f"{i + 1:032x}"}
            write_attempts(files[-1].parent, "timed", [attempt_record("timed", part["attempt"], "t")])
        else:
            files.append(where / ("w3c.json" if i == len(timed) else "guards.json"))
        files[-1].write_text(json.dumps(part), encoding="utf-8")
    args = [a for f in files[:-2] for a in ("--timed", str(f))]
    return subprocess.run([sys.executable, str(GATE), "verdict", "--checkout", str(repo), "--candidate", candidate,
                           *args, "--w3c", str(files[-2]), "--guards", str(files[-1]), *flags],
                          capture_output=True, text=True, timeout=120,
                          env=isolation.inherit("NRESE_", "FLEET_", PYTHONIOENCODING="utf-8"))


class Scratch(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="release-acceptance-", dir=isolation.SCRATCH))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.repo = Repository(self.tmp / "repo")


class CandidateJoin(Scratch):
    """D16-130 (audit T01): every input of the verdict is evidence of the one candidate tree named."""

    def test_checks_of_another_candidate_never_pass(self):
        # Spec: T01 / the design's invariant 1: the candidate's timed parts with genuine passed checks of
        # another tree, or checks naming no candidate (results from before receipts), are NOT PASSED,
        # the receipt's mismatch named.
        a = self.repo.commit(message="candidate A")
        b = self.repo.commit(policy="# another tree\n", message="candidate B")
        w3c, guards = checks(b, self.repo.tree(b))
        done = verdict(self.repo.path, a, rounds(a), w3c, guards)
        self.assertEqual(done.returncode, 1, f"SPEC checks of B joined to A's timed parts\n{done.stdout}{done.stderr}")
        self.assertIn(f"ran tree {self.repo.tree(b)}", done.stdout)
        bare = ({"counts": {}, "expected": {}, "errors": [], "passed": True},
                {"guards": 81, "results": {}, "errors": [], "passed": True})
        done = verdict(self.repo.path, a, rounds(a), *bare)
        self.assertEqual(done.returncode, 1, f"SPEC checks naming no candidate\n{done.stdout}{done.stderr}")
        self.assertIn("no receipt", done.stdout)

    def test_a_timed_part_of_another_candidate_never_passes(self):
        # Spec: T01: the candidate's checks with a timed part (one of several) that timed another tree.
        a = self.repo.commit(message="candidate A")
        b = self.repo.commit(policy="# another tree\n", message="candidate B")
        done = verdict(self.repo.path, a, [rounds(a)[0], rounds(b)[1]], *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, f"SPEC a timed round of B joined to A\n{done.stdout}{done.stderr}")
        self.assertIn(f"timed {b[:12]}", done.stdout)

    def test_the_candidate_s_own_evidence_passes_under_any_commit_of_its_tree(self):
        # Guard (the positive side; red on the parent only for want of --candidate): a verdict belongs
        # to a tree: checks run at a merge commit of the candidate's
        # tree are the candidate's. A receipt whose commit isn't of the tree it names is refused.
        a = self.repo.commit(message="candidate A")
        merged = self.repo.same_tree(a)
        done = verdict(self.repo.path, a, rounds(a), *checks(merged, self.repo.tree(a)))
        self.assertEqual(done.returncode, UNDECIDED, done.stdout + done.stderr)
        self.assertIn("**UNDECIDED**", done.stdout)
        b = self.repo.commit(policy="# another tree\n", message="candidate B")
        done = verdict(self.repo.path, a, rounds(a), *checks(b, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(f"{b[:12]} isn't of tree", done.stdout)


class KnownOpenFaults(Scratch):
    """The known open faults the verdict names are the candidate's own list (scripts/lib/known-faults.tsv)."""

    def test_the_verdict_names_the_candidate_s_known_faults_and_a_full_correctness_cut_needs_none(self):
        # Spec (scripts/lib/known-faults.tsv, its header; release_gate.py verdict --full-correctness): the
        # verdict names each known open fault of the candidate's tree, never another commit's (HEAD here
        # lists other ones), and counts them. An intermediate cut passes with them; a cut that claims full
        # correctness is NOT PASSED with one listed or with no list at all, and passes with the candidate's
        # list empty, whatever HEAD's says.
        none = self.repo.commit(message="no list")
        listed = "crate::it a::b\tA, said plainly.\n"
        a = self.repo.commit(message="candidate A", files={"scripts/lib/known-faults.tsv": "# header\n" + listed})
        empty = self.repo.commit(policy="# another tree\n", message="candidate B",
                                 files={"scripts/lib/known-faults.tsv": "# header\n"})
        self.repo.commit(policy="# a third tree\n", message="head", files={
            "scripts/lib/known-faults.tsv": "# header\ncrate::it c::d\tC, said plainly.\n"})
        done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, UNDECIDED, f"SPEC known-intermediate\n{done.stdout}{done.stderr}")
        self.assertIn("- known open fault: crate::it a::b: A, said plainly.\n- known open faults: 1\n", done.stdout,
                      "SPEC known-notes: the candidate's list")
        self.assertNotIn("c::d", done.stdout, "SPEC known-notes: never HEAD's list")
        done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)), flags=("--full-correctness",))
        self.assertEqual(done.returncode, 1, f"SPEC known-full-correctness\n{done.stdout}{done.stderr}")
        self.assertIn("a cut that claims full correctness needs a list, and an empty one", done.stdout)
        done = verdict(self.repo.path, empty, rounds(empty), *checks(empty, self.repo.tree(empty)),
                       flags=("--full-correctness",))
        self.assertEqual(done.returncode, UNDECIDED, f"SPEC known-full-correctness: an empty list\n{done.stdout}{done.stderr}")
        done = verdict(self.repo.path, none, rounds(none), *checks(none, self.repo.tree(none)),
                       flags=("--full-correctness",))
        self.assertEqual(done.returncode, 1, f"SPEC known-full-correctness: no list\n{done.stdout}{done.stderr}")


class StackPass(Scratch):
    """The Windows stack guard (scripts/check.sh stack, a fleet job of its own) binds by its pass record:
    a line `stack <tree> ... fleet | <commit> <job>@<host> ...` in <git-common-dir>/nrese-gate-passed,
    which only check.sh writes (scripts/lib/gate-key.sh)."""

    TIER = {"scripts/check.sh": 'case $mode in\n  stack)\n    stack_guard\n    ;;\nesac\n'}

    def record(self, line: str) -> None:
        with (self.repo.path / ".git" / "nrese-gate-passed").open("a", encoding="utf-8", newline="\n") as f:
            f.write(line + "\n")

    @staticmethod
    def key(tree: str, fleet: str = " fleet") -> str:
        return f"stack {tree} {'e' * 40} {IDENTITY} python=0123456789ab{fleet}"

    @staticmethod
    def stack_line(stdout: str) -> str | None:
        return next((line for line in stdout.splitlines() if line.startswith("Stack guard")), None)

    NOT_REQUIRED = "Stack guard (Windows): not required (the candidate's scripts/check.sh has no stack tier)"

    def test_without_a_fleet_pass_for_the_candidate_s_tree_the_verdict_is_not_passed(self):
        # Spec (the suite lead's settled form): a candidate whose scripts/check.sh has the stack tier is NOT
        # PASSED unless the pass record holds a `stack` line for its tree that ends its key with `fleet` and
        # names, as check.sh writes it, the commit checked, the fleet job, its host and CPU; the verdict names
        # the command that makes the pass. Everything else as a passing verdict's (UNDECIDED).
        a = self.repo.commit(message="candidate A", files=self.TIER)
        b = self.repo.commit(policy="# another tree\n", message="candidate B", files=self.TIER)
        key = self.key(self.repo.tree(a))
        for name, line in (("no record", None),
                           ("another tree's", f"{self.key(self.repo.tree(b))} | {b} fleet:gate-stack-b@shared-a cpu=x"),
                           ("not a fleet pass", f"{self.key(self.repo.tree(a), '')} | {a} by hand"),
                           ("a commit only", f"{key} | {a}"),
                           ("a host but no job", f"{key} | {a} shared-a cpu=znver3"),
                           ("no CPU", f"{key} | {a} fleet:gate-stack-a@shared-a")):
            with self.subTest(name):
                (self.repo.path / ".git" / "nrese-gate-passed").unlink(missing_ok=True)
                if line:
                    self.record(line)
                done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)))
                self.assertEqual(done.returncode, 1, f"SPEC {name}: NOT PASSED\n{done.stdout}{done.stderr}")
                self.assertIn(f"bash scripts/check.sh stack {a}", done.stdout)

    def test_a_fleet_pass_of_the_tree_at_another_commit_counts_and_is_named(self):
        # Spec: the binding is the tree and `fleet`: a pass checked at another commit of the candidate's tree
        # (a merge that changed nothing) stands, and the verdict names that commit, its job and host, and
        # says the commit is the one checked, of the candidate's tree; so does a pass after a re-check, as
        # scripts/lib/fleet-gate.sh records one (the run it re-checked after the CPU), and so does a pass whose
        # job found no CPU (scripts/lib/windows-job.sh probes it after the checks; the fleet writer records
        # `cpu=` empty, and the CPU binds nothing).
        a = self.repo.commit(message="candidate A", files=self.TIER)
        merged = self.repo.same_tree(a)
        for run in ("fleet:gate-stack-m@shared-a cpu=znver3",
                    "fleet:gate-stack-m@shared-a cpu=znver3 re-checking fleet:gate-stack-n@shared-b (failed there)",
                    "fleet:gate-stack-m@shared-a cpu=",
                    "fleet:gate-stack-m@shared-a cpu= re-checking fleet:gate-stack-n@shared-b (failed there)"):
            with self.subTest(run):
                (self.repo.path / ".git" / "nrese-gate-passed").unlink(missing_ok=True)
                self.record(f"{self.key(self.repo.tree(a))} | {merged} {run}")
                done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)))
                self.assertEqual((done.returncode, self.stack_line(done.stdout)),
                                 (UNDECIDED, f"Stack guard (Windows): passed on the fleet, {run}, checked at "
                                             f"{merged[:12]} (a commit of the candidate's tree, not necessarily "
                                             f"the candidate)"), done.stdout + done.stderr)

    def test_a_checkout_named_below_the_repository_root_reads_the_same_tier_and_record(self):
        # Spec: `--checkout` names the repository the candidate is in, at any directory of it: from a
        # subdirectory the verdict still finds the tier in the candidate's scripts/check.sh and the pass record
        # in the repository's git common dir, so it names a recorded pass and is NOT PASSED without one.
        a = self.repo.commit(message="candidate A", files=self.TIER)
        below = self.repo.path / "scripts"
        for name, line, want in (("a fleet pass for the tree",
                                  f"{self.key(self.repo.tree(a))} | {a} fleet:gate-stack-a@shared-a cpu=znver3",
                                  (UNDECIDED, f"Stack guard (Windows): passed on the fleet, fleet:gate-stack-a@shared-a "
                                              f"cpu=znver3, checked at {a[:12]} (a commit of the candidate's tree, "
                                              f"not necessarily the candidate)")),
                                 ("no record", None, (1, None))):
            with self.subTest(name):
                (self.repo.path / ".git" / "nrese-gate-passed").unlink(missing_ok=True)
                if line:
                    self.record(line)
                done = verdict(below, a, rounds(a), *checks(a, self.repo.tree(a)))
                self.assertEqual((done.returncode, self.stack_line(done.stdout)), want, done.stdout + done.stderr)

    def test_a_candidate_without_the_stack_tier_needs_no_stack_pass(self):
        # Spec: a candidate whose own scripts/check.sh has no `  stack)` line (check.sh stack refuses to check
        # it) needs no stack pass, and the verdict says so in one line.
        a = self.repo.commit(message="candidate A", files={"scripts/check.sh": "case $mode in\n  push)\n    ;;\nesac\n"})
        done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)))
        self.assertEqual((done.returncode, self.stack_line(done.stdout)), (UNDECIDED, self.NOT_REQUIRED),
                         done.stdout + done.stderr)

    def test_a_check_sh_that_can_t_be_read_never_waives_or_grants_the_stack_pass(self):
        # Spec (a reading that fails never waives or grants the pass): the candidate's scripts/check.sh is in its
        # tree but its blob can't be read (the object is gone), so whether it has the tier is unknown: NOT
        # PASSED, the unread file named, with no record and beside a fleet pass for the tree alike.
        a = self.repo.commit(message="candidate A", files=self.TIER)
        blob = git(self.repo.path, "rev-parse", f"{a}:scripts/check.sh")
        gone = self.repo.path / ".git" / "objects" / blob[:2] / blob[2:]
        gone.chmod(0o600)  # git writes its objects read-only
        gone.unlink()
        for name, line in (("no record", None),
                           ("a fleet pass for the tree",
                            f"{self.key(self.repo.tree(a))} | {a} fleet:gate-stack-a@shared-a cpu=znver3")):
            with self.subTest(name):
                (self.repo.path / ".git" / "nrese-gate-passed").unlink(missing_ok=True)
                if line:
                    self.record(line)
                done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)))
                self.assertEqual(done.returncode, 1, f"SPEC {name}: NOT PASSED\n{done.stdout}{done.stderr}")
                self.assertIn(f"scripts/check.sh at {a[:12]} can't be read", done.stdout)

    def test_a_pass_record_that_can_t_be_read_is_not_passed_and_unread_without_the_tier(self):
        # Spec (a reading that fails never waives or grants the pass): with the tier, a pass record holding a
        # fleet pass for the tree that can't be read (bytes that aren't UTF-8; on Windows, a file held without
        # read sharing) gives a NOT PASSED verdict naming the record, never an abort; a candidate without the
        # tier never reads the record and needs no pass.
        a = self.repo.commit(message="candidate A", files=self.TIER)
        none = self.repo.commit(policy="# another tree\n", message="no tier",
                                files={"scripts/check.sh": "case $mode in\n  push)\n    ;;\nesac\n"})
        path = self.repo.path / ".git" / "nrese-gate-passed"
        line = f"{self.key(self.repo.tree(a))} | {a} fleet:gate-stack-a@shared-a cpu=znver3\n".encode()
        cases = [("not UTF-8", line + b"\xff\n", contextlib.nullcontext)]
        if os.name == "nt":
            cases.append(("held without read sharing", line, lambda: undeletable(path, share=0)))
        for name, content, hold in cases:
            with self.subTest(name):
                path.write_bytes(content)
                with hold():
                    done = verdict(self.repo.path, a, rounds(a), *checks(a, self.repo.tree(a)))
                    other = verdict(self.repo.path, none, rounds(none), *checks(none, self.repo.tree(none)))
                self.assertEqual((done.returncode, "**NOT PASSED**" in done.stdout), (1, True),
                                 f"SPEC {name}: a verdict, NOT PASSED\n{done.stdout}{done.stderr}")
                self.assertIn("the gate's pass record can't be read", done.stdout)
                self.assertEqual((other.returncode, self.stack_line(other.stdout)), (UNDECIDED, self.NOT_REQUIRED),
                                 f"SPEC {name}: without the tier, never read\n{other.stdout}{other.stderr}")


class EvidenceContract(Scratch):
    """A check binds as the run the candidate's tree requires (its kits, suites
    and guards), never by its own `passed`; the receipt proves that run."""

    def refused(self, name: str, w3c: dict, guards: dict, *named: str) -> None:
        a = self.repo.commit()
        for part in (w3c, guards):
            part["receipt"].update(commit=a, tree=self.repo.tree(a))
        done = verdict(self.repo.path, a, rounds(a), w3c, guards)
        self.assertEqual(done.returncode, 1, f"SPEC {name}: refused\n{done.stdout}{done.stderr}")
        for text in named:
            self.assertIn(text, done.stdout, name)

    def test_a_receipt_of_a_failed_or_unproven_run_is_refused_whatever_passed_says(self):
        # Spec: probes failed-kit, missing-summary, missing-hash, truthy-failed-result, and a
        # unit launched twice: each result claims passed; each fails the candidate's contract, named.
        kit = contract()[1][0].name
        for name, change, text in (("failed-kit", {"exit": 101}, f"{kit}: exited 101"),
                                   ("missing-summary", {"summary": False}, f"{kit}: exited 0 without passing"),
                                   ("missing-hash", {"log_sha256": ""}, f"{kit}: no SHA-256 of its log")):
            with self.subTest(name):
                w3c, guards = checks("c", "t")
                w3c["receipt"]["outcomes"][0].update(change)
                self.refused(name, w3c, guards, text)
        with self.subTest("truthy-failed-result"):
            w3c, guards = checks("c", "t")
            w3c.update(passed="false", errors=["the W3C run failed"])
            self.refused("truthy-failed-result", w3c, guards, "w3c: its result doesn't say passed")
        with self.subTest("a unit launched twice"):
            w3c, guards = checks("c", "t")
            w3c["receipt"]["outcomes"].append(dict(w3c["receipt"]["outcomes"][0]))
            self.refused("a unit launched twice", w3c, guards, f"{kit}: launched 2 times")

    def test_a_partial_run_is_refused_its_missing_kits_suites_and_guards_named(self):
        # Spec: probe partial-kits-zero-guards: one of the seven kits, no guard ran.
        w3c, guards = checks("c", "t")
        w3c["receipt"]["outcomes"] = w3c["receipt"]["outcomes"][:1]
        del w3c["counts"]["OWL 2 RL"]
        guards.update(guards=0, results={})
        missing_kit = contract()[1][-1].name
        self.refused("partial-kits-zero-guards", w3c, guards, f"{missing_kit}: no launch recorded",
                     "OWL 2 RL: no counts", f"{contract()[2][0]}: no test of that name ran")

    def test_the_producer_s_partial_expectations_never_pass_the_candidate(self):
        # Spec: probe generated-partial-w3c-final-verdict: `w3c --run` with an expectations
        # file declaring one kit writes a passing result and receipt at the candidate's own tree; the join
        # holds it to the candidate tree's own kits.
        stub = f"#!/usr/bin/env bash\nprintf '%s' '{RL_LOG}'\n"
        a = self.repo.commit(files={"scripts/cargo-guarded.sh": stub})
        partial = self.tmp / "partial.toml"
        partial.write_text(kits_toml(("nrese-store:w3c_owl2_rl", ["OWL 2 RL"]), suites=RL_SUITE), encoding="utf-8")
        result = self.tmp / "w3c.json"
        made = subprocess.run([sys.executable, str(GATE), "w3c", str(self.tmp / "logs"), "--expected", str(partial),
                               "--run", "--identity", IDENTITY, "--attempt", ATTEMPT, "--json", str(result)],
                              cwd=self.repo.path,
                              capture_output=True, text=True, timeout=120,
                              env=isolation.inherit("NRESE_", "FLEET_", "CARGO_", PYTHONIOENCODING="utf-8"))
        self.assertEqual(made.returncode, 0, made.stdout + made.stderr)
        w3c = json.loads(result.read_text(encoding="utf-8"))
        self.assertEqual(w3c["receipt"]["tree"], self.repo.tree(a))
        done = verdict(self.repo.path, a, rounds(a), w3c, checks(a, self.repo.tree(a))[1])
        self.assertEqual(done.returncode, 1, f"SPEC one kit of the tree's\n{done.stdout}")
        self.assertIn("nrese-sparql:w3c_sparql11: no launch recorded", done.stdout)


class CheckDirectory(Scratch):
    """D16-130 at the shell (scripts/release-gate.sh verdict): the checks' directory holds one result of each."""

    def test_two_w3c_results_in_the_checks_directory_are_refused_not_the_first_taken(self):
        # Spec: T01 ("selecting a result directory with two incompatible checks fails"): today the step
        # takes `ls | head -1` of the W3C and guard results; a rerun beside the first leaves two.
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        candidate = self.repo.commit(message="candidate", files={
            rel: (ROOT / rel).read_text(encoding="utf-8") for rel in ("scripts/release-gate.sh", "benches/fast/release_gate.py",
                                                                     ".gitignore")})
        for directory in ("scripts/lib", "benches/suite/suitekit"):
            shutil.copytree(ROOT / directory, self.repo.path / directory, ignore=shutil.ignore_patterns("__pycache__"))
        candidate = self.repo.commit(message="the gate")
        tree = self.repo.tree(candidate)
        timed, results = self.tmp / "timed", self.tmp / "checks"
        (results / "rerun").mkdir(parents=True)
        timed.mkdir()
        (timed / "release-gate.json").write_text(json.dumps(rounds(candidate)[0]), encoding="utf-8")
        w3c, guards = checks(candidate, tree)
        (results / "w3c.json").write_text(json.dumps(w3c), encoding="utf-8")
        (results / "rerun" / "w3c.json").write_text(json.dumps(w3c), encoding="utf-8")
        (results / "guards.json").write_text(json.dumps(guards), encoding="utf-8")
        shim = self.tmp / "shim"
        shim.mkdir()
        (shim / "python3").write_text(f'#!/usr/bin/env bash\nexec "{Path(sys.executable).as_posix()}" "$@"\n',
                                      encoding="utf-8", newline="\n")
        (shim / "python3").chmod(0o755)
        env = isolation.inherit("NRESE_", "FLEET_", NRESE_GATE_DIR=(self.tmp / "gate").as_posix(),
                                GATE_BIN=(self.tmp / "bin").as_posix(), FLEET_OUT=(self.tmp / "out").as_posix(),
                                PATH=shim.as_posix() + os.pathsep + os.environ["PATH"])
        done = subprocess.run([bash, "scripts/release-gate.sh", "verdict", candidate, timed.as_posix(), results.as_posix()],
                              cwd=self.repo.path, env=env, capture_output=True, text=True, timeout=300)
        output = done.stdout + done.stderr
        self.assertEqual(done.returncode, 2, f"SPEC two W3C results: refused\n{output}")
        self.assertIn("2 w3c.json", output)
        self.assertNotIn("PASSED", output.replace("NOT PASSED", ""))


def kits_toml(*kits: tuple[str, list[str]], suites: str = "") -> str:
    lines = [suites]
    for kit, names in kits:
        lines.append(f'[kit."{kit}"]\nsuites = {json.dumps(names)}\n')
    return "\n".join(lines)


RL_SUITE = '[suite."OWL 2 RL"]\npassed = 86\nskipped = 3\n'
RL_LOG = ("W3C OWL 2 RL test cases (RDF-based semantics): 86 passed, 0 failed (0 expected), 3 skipped\n"
          "test result: ok. 1 passed; 0 failed; 0 ignored\n")
OWL_LOG = "295 test cases compared\ntest result: ok. 3 passed; 0 failed; 0 ignored\n"
N3_LOG = ("N3 reasoner tests: 13 in scope, 13 passed; 76 out of scope:\n"
          "test result: ok. 1 passed; 0 failed; 0 ignored\n")
SUITES = RL_SUITE + '[suite."OWL 2 profiles"]\nchecked = 295\n[suite."N3 reasoner"]\npassed = 13\nskipped = 76\n'
KITS = (("nrese-store:w3c_owl2_rl", ["OWL 2 RL"]), ("nrese-owl:w3c_owl2", ["OWL 2 profiles"]),
        ("nrese-reasoner:w3c_n3_reasoner", ["N3 reasoner"]))


class KitOutcomes(Scratch):
    """D16-126 (audit T02): every declared W3C kit has one recorded launch outcome; a kit that
    didn't run whole is no pass, whatever its log says or doesn't."""

    def w3c(self, logs: Path, *extra: str, cwd: Path | None = None) -> subprocess.CompletedProcess:
        expected = self.tmp / "w3c-expected.toml"
        if not expected.exists():
            expected.write_text(kits_toml(*KITS, suites=SUITES), encoding="utf-8")
        return subprocess.run([sys.executable, str(GATE), "w3c", str(logs), "--expected", str(expected),
                               "--json", str(self.tmp / "w3c.json"), *extra], cwd=cwd, capture_output=True,
                              text=True, timeout=120, env=isolation.inherit("NRESE_", "FLEET_", "CARGO_",
                                                                            PYTHONIOENCODING="utf-8"))

    def test_logs_without_a_recorded_launch_of_every_declared_kit_fail(self):
        # Spec: T02's witness: w3c_owl2 failed to compile (no libtest summary) and w3c_n3_reasoner was
        # killed before writing anything; every suite with an expectation is fine. Exit 1, both kits named.
        logs = self.tmp / "logs"
        logs.mkdir()
        (logs / "w3c_owl2_rl.log").write_text(RL_LOG, encoding="utf-8")
        (logs / "w3c_owl2.log").write_text("error[E0425]: cannot find value `x` in this scope\n"
                                           "error: could not compile `nrese-owl` (test \"w3c_owl2\")\n", encoding="utf-8")
        (logs / "w3c_n3_reasoner.log").write_text("", encoding="utf-8")
        done = self.w3c(logs)
        self.assertEqual(done.returncode, 1, f"SPEC kits that didn't run whole\n{done.stdout}{done.stderr}")
        for kit in ("nrese-owl:w3c_owl2", "nrese-reasoner:w3c_n3_reasoner"):
            self.assertIn(kit, done.stdout)

    def cargo_guarded(self, behaviour: dict[str, str]) -> Path:
        """A checkout whose scripts/cargo-guarded.sh plays each kit (its --test name) as BEHAVIOUR says,
        committed: the receipt names its commit and tree."""
        checkout = self.tmp / "checkout"
        cases = "\n".join(f"  {name}) {body} ;;" for name, body in behaviour.items())
        stub = checkout / "scripts" / "cargo-guarded.sh"
        stub.parent.mkdir(parents=True)
        stub.write_text(f'#!/usr/bin/env bash\n# test --release --locked -p CRATE --test NAME -- --nocapture\n'
                        f'case "$7" in\n{cases}\n  *) echo "unexpected $*"; exit 3 ;;\nesac\n',
                        encoding="utf-8", newline="\n")
        git(checkout.parent, "init", "-q", str(checkout))
        git(checkout, "add", "-A")
        git(checkout, "commit", "-q", "-m", "the checks' checkout")
        return checkout

    def run_kits(self, behaviour: dict[str, str]) -> tuple[subprocess.CompletedProcess, dict]:
        checkout = self.cargo_guarded(behaviour)
        logs = self.tmp / "out-w3c"
        done = self.w3c(logs, "--run", "--identity", IDENTITY, "--attempt", ATTEMPT, cwd=checkout)
        result = json.loads((self.tmp / "w3c.json").read_text(encoding="utf-8")) if (self.tmp / "w3c.json").exists() else {}
        return done, result

    RL_OK = f"printf '%s' '{RL_LOG}'; exit 0"
    OWL_OK = f"printf '%s' '{OWL_LOG}'; exit 0"
    N3_OK = f"printf '%s' '{N3_LOG}'; exit 0"
    OK = "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'; exit 0"

    def test_a_kit_that_exits_non_zero_or_without_its_summary_fails_and_each_launch_is_recorded(self):
        # Spec: T02's proof list: exit 101 without a summary, death by a signal, an empty or truncated log,
        # the guard's 75: each NOT PASSED with the kit named; all ran whole: passed, and the receipt holds
        # every launch (its exit, its log's SHA-256) and the checkout's commit and tree.
        for name, body in {"compile error, exit 101": "echo 'error: could not compile'; exit 101",
                           "killed (exit 137)": "kill -9 $$",
                           "summary missing, exit 0": "echo 'running 1 test'; exit 0",
                           "a failed summary, exit 0": "echo 'test result: FAILED. 0 passed; 1 failed'; exit 0",
                           "the guard held the build (75)": "exit 75"}.items():
            with self.subTest(name):
                shutil.rmtree(self.tmp / "checkout", True)
                shutil.rmtree(self.tmp / "out-w3c", True)
                (self.tmp / "w3c.json").unlink(missing_ok=True)
                done, result = self.run_kits({"w3c_owl2_rl": self.RL_OK, "w3c_owl2": body, "w3c_n3_reasoner": self.N3_OK})
                self.assertEqual(done.returncode, 1, f"SPEC {name}\n{done.stdout}{done.stderr}")
                self.assertIn("nrese-owl:w3c_owl2", " ".join(result.get("errors", [])), result)
        shutil.rmtree(self.tmp / "checkout", True)
        shutil.rmtree(self.tmp / "out-w3c", True)
        done, result = self.run_kits({"w3c_owl2_rl": self.RL_OK, "w3c_owl2": self.OWL_OK, "w3c_n3_reasoner": self.N3_OK})
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        checkout = self.tmp / "checkout"
        r = result["receipt"]
        self.assertEqual((r["kind"], r["commit"], r["tree"], r["identity"]),
                         ("w3c", git(checkout, "rev-parse", "HEAD"), git(checkout, "rev-parse", "HEAD^{tree}"), IDENTITY))
        self.assertEqual([(o["unit"], o["exit"], o["summary"]) for o in r["outcomes"]],
                         [(k, 0, True) for k, _ in KITS])
        log = (self.tmp / "out-w3c" / "w3c_owl2_rl.log").read_bytes()
        self.assertEqual(r["outcomes"][0]["log_sha256"], hashlib.sha256(log).hexdigest())

    def test_a_re_check_refuses_a_receipt_whose_logs_a_later_run_replaced(self):
        # Spec: a run passed and left its receipt; a later run stopped midway, having
        # replaced w3c_owl2's log with a compile failure; a re-check (no --run) reads the logs as they are.
        done, _ = self.run_kits({"w3c_owl2_rl": self.RL_OK, "w3c_owl2": self.OWL_OK, "w3c_n3_reasoner": self.N3_OK})
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        (self.tmp / "out-w3c" / "w3c_owl2.log").write_text("error: could not compile `nrese-owl`\n", encoding="utf-8")
        again = self.w3c(self.tmp / "out-w3c")
        self.assertEqual(again.returncode, 1, f"SPEC a replaced log\n{again.stdout}{again.stderr}")
        self.assertIn("nrese-owl:w3c_owl2: its log isn't the one its launch recorded", again.stdout)

    def test_a_suite_s_counts_come_from_its_own_kit_s_log(self):
        # Spec: the design's attack 8: the RL counts printed by another kit's log (whose own counts are
        # whole) don't stand for the RL kit: RL alone has no counts.
        borrowed = f"printf '%s' '{RL_LOG}{OWL_LOG}'; exit 0"
        done, result = self.run_kits({"w3c_owl2_rl": self.OK, "w3c_owl2": borrowed, "w3c_n3_reasoner": self.N3_OK})
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertEqual(result["errors"], ["OWL 2 RL: no counts (its kit didn't run, or its data was missing)"])

    def local(self, checkout: Path, *extra: str) -> subprocess.CompletedProcess:
        expected = self.tmp / "w3c-expected.toml"
        expected.write_text(kits_toml(*KITS, suites=SUITES), encoding="utf-8")
        return subprocess.run([sys.executable, str(GATE), "w3c", str(self.tmp / "out-w3c"), "--expected", str(expected),
                               "--local", *extra], cwd=checkout, capture_output=True, text=True, timeout=120,
                              env=isolation.inherit("NRESE_", "FLEET_", "CARGO_", PYTHONIOENCODING="utf-8"))

    def test_the_local_check_checks_every_count_and_is_no_verdict(self):
        # Spec: `w3c --local` launches the declared kits here and checks the same counts and outcomes as the
        # gate, says it is not a verdict, and leaves no receipt or result a verdict could read.
        checkout = self.cargo_guarded({"w3c_owl2_rl": self.RL_OK, "w3c_owl2": self.OWL_OK, "w3c_n3_reasoner": self.N3_OK})
        done = self.local(checkout)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("not a verdict", done.stdout)
        self.assertEqual(sorted(p.name for p in (self.tmp / "out-w3c").iterdir()),
                         ["local-check.txt", "w3c_n3_reasoner.log", "w3c_owl2.log", "w3c_owl2_rl.log"])
        self.assertFalse((self.tmp / "w3c.json").exists())
        # The gate never reads a local check's directory, as a re-check or a run.
        self.assertEqual(self.w3c(self.tmp / "out-w3c").returncode, 2)
        # One kit, by name, in the directory the local check marked: only its suites are checked.
        done = self.local(checkout, "--kits", "nrese-store:w3c_owl2_rl")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertNotIn("OWL 2 profiles", done.stdout)
        self.assertEqual(self.local(checkout, "--kits", "nrese-store:w3c_owl2_qq").returncode, 2)
        # A gate's flags, even empty, are refused before the gate's earlier result or receipt is touched.
        receipt, result = self.tmp / "out-w3c" / "receipt.json", self.tmp / "w3c.json"
        result.write_text("{}", encoding="utf-8")
        receipt.write_text("{}", encoding="utf-8")
        for flags in (("--json", str(result)), ("--run",), ("--identity=",), ("--attempt=",), ()):
            self.assertEqual(self.local(checkout, *flags).returncode, 2, flags)
            self.assertTrue(receipt.exists() and result.exists(), flags)
        # A gate's directory, done or running (a run removes its receipt first), is never a local check's.
        gate_logs = self.tmp / "gate-w3c"
        gate_logs.mkdir()
        (gate_logs / "w3c_owl2_rl.log").write_text(RL_LOG, encoding="utf-8")
        done = subprocess.run([sys.executable, str(GATE), "w3c", str(gate_logs), "--expected",
                               str(self.tmp / "w3c-expected.toml"), "--local"], cwd=checkout, capture_output=True,
                              text=True, timeout=120, env=isolation.inherit("NRESE_", "FLEET_", "CARGO_"))
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)
        self.assertEqual([p.name for p in gate_logs.iterdir()], ["w3c_owl2_rl.log"])

    def test_the_local_check_fails_a_count_or_a_kit_as_the_gate_does(self):
        # Spec: RL passes fewer than stated, w3c_owl2 doesn't compile: exit 1, both named.
        short = RL_LOG.replace("86 passed", "85 passed")
        checkout = self.cargo_guarded({"w3c_owl2_rl": f"printf '%s' '{short}'; exit 0",
                                       "w3c_owl2": "echo 'error: could not compile'; exit 101",
                                       "w3c_n3_reasoner": self.N3_OK})
        done = self.local(checkout)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("OWL 2 RL: 85 passed, at least 86 required", done.stdout)
        self.assertIn("nrese-owl:w3c_owl2: exited 101", done.stdout)

    def test_the_gate_s_kits_are_declared_once_and_claim_every_expected_suite(self):
        # Spec: T02 ("the expectation table still omits the two extra kits"): release-gate.sh's w3c step
        # launches what w3c-expected.toml declares (no list of its own), every kit the step ran before
        # this change among them, and every suite with an expectation belongs to exactly one kit.
        listed = subprocess.run([sys.executable, str(GATE), "w3c", "--list-kits", "--expected",
                                 str(ROOT / "benches/fast/w3c-expected.toml")], capture_output=True, text=True,
                                timeout=60, env=isolation.inherit("NRESE_", "FLEET_"))
        self.assertEqual(listed.returncode, 0, listed.stderr)
        self.assertEqual(listed.stdout.split(), [
            "nrese-sparql:w3c_sparql11", "nrese-sparql:geosparql_compliance", "nrese-shacl:w3c_shacl",
            "nrese-store:w3c_owl2_rl", "nrese-dl:tableau_w3c", "nrese-owl:w3c_owl2", "nrese-reasoner:w3c_n3_reasoner",
            "nrese-store:w3c_owl2_ql", "nrese-rdf-io:w3c_rdf", "nrese-rdf-io:w3c_jsonld", "nrese-rdf-io:w3c_rdfc",
            "nrese-rdf-io:w3c_n3", "nrese-sparql-syntax:w3c_syntax"])
        # Every W3C runner in the workspace is a declared kit: none runs outside the gate's counts. Cargo
        # makes a test target of each `tests/NAME/main.rs` and each `tests/NAME.rs`.
        runners = {f"{p.parent.parent.name}:{p.stem}" for p in (ROOT / "crates").glob("**/tests/*w3c*")
                   if (p / "main.rs").is_file() or (p.is_file() and p.suffix == ".rs")}
        self.assertEqual(runners - set(listed.stdout.split()), set())
        declared = tomllib.loads((ROOT / "benches/fast/w3c-expected.toml").read_text(encoding="utf-8"))
        owners = [s for kit in declared["kit"].values() for s in kit["suites"]]
        self.assertEqual(sorted(owners), sorted(declared["suite"]))
        step = (ROOT / "scripts/release-gate.sh").read_text(encoding="utf-8").split("\nw3c)", 1)[1].split("\n  ;;", 1)[0]
        self.assertNotIn("w3c_sparql11", step, "SPEC the step's kits are the declared ones, never a list of its own")


class GuardRun(Scratch):
    """D16-126's guard half: the guards' test run keeps its exit code; a guard reported ok under a run
    that failed is no pass."""

    def test_guards_under_a_failed_test_run_do_not_pass(self):
        checkout = self.tmp / "checkout"
        stub = checkout / "scripts" / "cargo-guarded.sh"
        stub.parent.mkdir(parents=True)
        stub.write_text("#!/usr/bin/env bash\necho 'test a::first_guard_name_here ... ok'\n"
                        "echo 'test b::other_matched_test_failing ... FAILED'\nexit 101\n", encoding="utf-8", newline="\n")
        git(checkout.parent, "init", "-q", str(checkout))
        git(checkout, "add", "-A")
        git(checkout, "commit", "-q", "-m", "checks")
        (self.tmp / "names").write_text("first_guard_name_here\n", encoding="utf-8")
        out = self.tmp / "guards.json"
        done = subprocess.run([sys.executable, str(GATE), "guards", "--run", "--names", str(self.tmp / "names"),
                               "--log", str(self.tmp / "test.log"), "--identity", IDENTITY, "--attempt", ATTEMPT,
                               "--json", str(out)],
                              cwd=checkout, capture_output=True, text=True, timeout=120,
                              env=isolation.inherit("NRESE_", "FLEET_", "CARGO_", PYTHONIOENCODING="utf-8"))
        self.assertEqual(done.returncode, 1, f"SPEC a guard ok under a run that exited 101\n{done.stdout}{done.stderr}")
        result = json.loads(out.read_text(encoding="utf-8"))
        self.assertIn("exited 101", " ".join(result["errors"]))
        self.assertEqual([(o["unit"], o["exit"]) for o in result["receipt"]["outcomes"]], [("guards", 101)])

    def test_the_guards_run_in_the_repository_bash(self):
        # Spec: the guards' producer runs its script in the repository's bash (suitekit.driver.bash(): on
        # Windows Git's, or NRESE_BASH), never a bare `bash`, which Windows resolves to System32's WSL
        # launcher. Fixture at the launch boundary: any other bash can't run the script (exit 127, no
        # output), so a launch outside the resolver leaves every guard unrun.
        checkout = self.tmp / "checkout"
        stub = checkout / "scripts" / "cargo-guarded.sh"
        stub.parent.mkdir(parents=True)
        stub.write_text("#!/usr/bin/env bash\necho 'test a::first_guard_name_here ... ok'\n"
                        "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'\n", encoding="utf-8", newline="\n")
        git(checkout.parent, "init", "-q", str(checkout))
        git(checkout, "add", "-A")
        git(checkout, "commit", "-q", "-m", "checks")
        (self.tmp / "names").write_text("first_guard_name_here\n", encoding="utf-8")
        out = self.tmp / "guards.json"
        shell, real = driver.bash(), subprocess.run

        def launch(argv, *args, **kwargs):
            other = Path(argv[0]).stem.lower() == "bash" and argv[0] != shell
            return subprocess.CompletedProcess(argv, 127) if other else real(argv, *args, **kwargs)
        argv = ["release_gate.py", "guards", "--run", "--names", str(self.tmp / "names"), "--log",
                str(self.tmp / "test.log"), "--identity", IDENTITY, "--attempt", ATTEMPT, "--json", str(out)]
        stdout = io.TextIOWrapper(io.BytesIO(), encoding="utf-8")  # main() reconfigures its stdout
        with (contextlib.chdir(checkout), patch.object(sys, "argv", argv), patch.object(sys, "stdout", stdout),
              patch.object(gate_module.subprocess, "run", launch)):
            code = gate_module.main()
        result = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual((code, result["results"], result["errors"]), (0, {"first_guard_name_here": ["ok"]}, []),
                         f"SPEC the guard ran in {shell}")

    def test_a_launch_that_fails_leaves_no_earlier_result(self):
        # Spec: probes guards-launch-error and stale-guard-after-launch-error: a passed
        # guards.json from an earlier run, then a run that fails before it launches (its setup raises: the
        # guards' names can't be read): no result stands afterwards, never the earlier one.
        out = self.tmp / "guards.json"
        out.write_text(json.dumps(checks("c", "t")[1]), encoding="utf-8")
        done = subprocess.run([sys.executable, str(GATE), "guards", "--run", "--names", str(self.tmp / "no-names"),
                               "--log", str(self.tmp / "test.log"), "--identity", IDENTITY, "--attempt", ATTEMPT,
                               "--json", str(out)],
                              cwd=self.tmp, capture_output=True, text=True, timeout=120,
                              env=isolation.inherit("NRESE_", "FLEET_", "CARGO_", PYTHONIOENCODING="utf-8"))
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertFalse(out.exists(), f"SPEC the earlier passed result is gone\n{done.stdout}{done.stderr}")

    def test_the_guards_step_fails_when_its_checker_publishes_nothing(self):
        # Spec: probe exact-guards-shell-boundary: release-gate.sh's guards step, its checker
        # failing before it publishes, an earlier passed guards.json in its results: the step fails and no
        # earlier result stands.
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        body = (ROOT / "scripts/release-gate.sh").read_text(encoding="utf-8").split("\nguards)\n", 1)[1].split("\n  ;;", 1)[0]
        script = self.tmp / "guards-step.sh"
        script.write_text('set -uo pipefail\nOUT="$1"\nGATE="$1"\nlog() { echo "$*"; }\n'
                          'gate_identity() { echo identity; }\n'
                          # The step's attempt record is made (AttemptRecords tests it); its checker fails.
                          'py() { [ "${2:-}" != attempt ] || { echo attempt-id; return 0; }; '
                          'echo "the checker failed before publishing" >&2; return 1; }\n' + body + "\n",
                          encoding="utf-8", newline="\n")
        out = self.tmp / "out"
        out.mkdir()
        (out / "guards.json").write_text(json.dumps(checks("c", "t")[1]), encoding="utf-8")
        done = subprocess.run([bash, script.as_posix(), out.as_posix()], capture_output=True, text=True, timeout=60,
                              env=isolation.inherit("NRESE_", "FLEET_"))
        self.assertNotEqual(done.returncode, 0, f"SPEC the step fails\n{done.stdout}{done.stderr}")
        self.assertFalse((out / "guards.json").exists(), "SPEC no earlier result stands")


class AttemptRecords(Scratch):
    """Each check step writes a fresh attempt record
    first, its sequence its name (KIND.attempt.SEQUENCE.json, created exclusively; inside, a random id
    and the tree); its result and receipt carry that id; the verdict takes a
    result only of the newest record's id, and none from a history it can't order."""

    def attempt(self, kind: str, where: Path) -> str:
        done = subprocess.run([sys.executable, str(GATE), "attempt", kind, str(where)], cwd=self.repo.path,
                              capture_output=True, text=True, timeout=60,
                              env=isolation.inherit("NRESE_", "FLEET_", PYTHONIOENCODING="utf-8"))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        return done.stdout.strip()

    def test_a_normal_run_passes_with_its_own_attempt(self):
        # Spec: a guards run end to end (attempt record, then the real producer through a cargo stand-in
        # that runs every §0 guard ok), a W3C result of its own attempt: the verdict passes; each record
        # names a fresh id and the candidate's tree.
        names = contract()[2]
        stub = "#!/usr/bin/env bash\n" + "".join(f"echo 'test a::{n} ... ok'\n" for n in names) + \
               "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'\n"
        a = self.repo.commit(files={"scripts/cargo-guarded.sh": stub})
        out = self.tmp / "out"
        out.mkdir()
        attempts = {kind: self.attempt(kind, out) for kind in ("w3c", "guards")}
        self.assertNotEqual(attempts["w3c"], attempts["guards"])
        for kind in attempts:
            [path] = out.glob(f"{kind}.attempt.*.json")
            self.assertEqual(path.name, f"{kind}.attempt.000000001.json")
            record = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(record, {**attempt_record(kind, attempts[kind], self.repo.tree(a)), "sequence": 1})
        # A second attempt of a kind is a new file, one sequence higher; the first stays.
        again = self.attempt("w3c", out)
        self.assertEqual(sorted(p.name for p in out.glob("w3c.attempt.*.json")),
                         ["w3c.attempt.000000001.json", "w3c.attempt.000000002.json"])
        self.assertEqual(json.loads((out / "w3c.attempt.000000002.json").read_text(encoding="utf-8"))["attempt"], again)
        attempts["w3c"] = again
        made = subprocess.run([sys.executable, str(GATE), "guards", "--run", "--log", str(out / "test.log"),
                               "--identity", IDENTITY, "--attempt", attempts["guards"], "--json", str(out / "guards.json")],
                              cwd=self.repo.path, capture_output=True, text=True, timeout=120,
                              env=isolation.inherit("NRESE_", "FLEET_", "CARGO_", PYTHONIOENCODING="utf-8"))
        log = out / "test.log"  # a rejected run names its shell and its log's first bytes
        self.assertEqual(made.returncode, 0, f"{made.stdout}{made.stderr}\nshell {driver.bash()}\nlog starts "
                         f"{log.read_bytes()[:160] if log.is_file() else 'missing'!r}")
        guards = json.loads((out / "guards.json").read_text(encoding="utf-8"))
        self.assertEqual((guards["attempt"], guards["receipt"]["attempt"]), (attempts["guards"],) * 2)
        w3c = checks(a, self.repo.tree(a))[0]
        with_attempt(w3c, attempts["w3c"])
        (out / "w3c.json").write_text(json.dumps(w3c), encoding="utf-8")
        done = verdict_on(self.repo.path, a, self.tmp, rounds(a), out / "w3c.json", out / "guards.json")
        self.assertEqual(done.returncode, UNDECIDED, done.stdout + done.stderr)

    def test_overlapping_attempts_never_hide_the_newest_behind_a_reused_sequence(self):
        # Spec: attempt A scans the records, is descheduled before
        # it records itself; B and then C record theirs, C's result is published; A resumes and records
        # its own. A's step never published. The verdict must refuse C's result: A's attempt is the newest.
        # Today A takes the sequence B already holds, C's stays highest, and the verdict passes, exit 0.
        a = self.repo.commit()
        tree = self.repo.tree(a)
        where = self.tmp / "ordering"
        where.mkdir()
        w3c_attempt = self.attempt("w3c", where)
        self.attempt("guards", where)
        scanned, resume, delayed = threading.Event(), threading.Event(), {}
        real = gate_module.attempt_records

        def scan(*args):
            found = real(*args)
            if threading.current_thread().name == "delayed":
                scanned.set()
                resume.wait(60)
            return found

        def allocate():
            try:
                delayed["attempt"] = gate_module.attempt_record("guards", where)
            except BaseException as error:  # the test's thread reports, never swallows
                delayed["error"] = repr(error)
        launched = os.getcwd()
        os.chdir(self.repo.path)  # the allocator names the tree of the checkout it runs in
        try:
            with patch.object(gate_module, "attempt_records", scan):
                worker = threading.Thread(target=allocate, name="delayed")
                worker.start()
                try:
                    self.assertTrue(scanned.wait(60), "A never reached its scan")
                    self.attempt("guards", where)
                    third = self.attempt("guards", where)
                finally:
                    resume.set()
                    worker.join(60)
        finally:
            os.chdir(launched)
        self.assertNotIn("error", delayed)
        w3c, guards = checks(a, tree)
        with_attempt(w3c, w3c_attempt)
        with_attempt(guards, third)
        done = verdict_on(self.repo.path, a, where, rounds(a), w3c, guards)
        self.assertEqual(done.returncode, 1, f"SPEC A's attempt is the newest\n{done.stdout}")
        self.assertIn("guards:", done.stdout)

    def test_an_ambiguous_attempt_history_is_refused_at_any_position(self):
        # Spec (the 1, 1, 2 fixture): two records of sequence 1 under a third: the history
        # doesn't order its attempts, so no result of it passes. Today only a doubled highest sequence
        # is refused; 1, 1, 2 passes, exit 0. Guard (no red on the code before, which reads no other
        # names): a name the verdict can't read, below the newest.
        a = self.repo.commit()
        tree = self.repo.tree(a)
        ids = ["1" * 32, "2" * 32, "3" * 32]
        for name, files in (("1, 1, 2", [f"guards.attempt.000000001-{ids[0]}.json",
                                         f"guards.attempt.000000001-{ids[1]}.json",
                                         f"guards.attempt.000000002-{ids[2]}.json"]),):
            with self.subTest(name):
                where = self.tmp / f"history-{name.replace(', ', '-')}"
                where.mkdir()
                w3c_attempt = self.attempt("w3c", where)
                for file, attempt in zip(files, ids):
                    (where / file).write_text(json.dumps(attempt_record("guards", attempt, tree)), encoding="utf-8")
                w3c, guards = checks(a, tree)
                with_attempt(w3c, w3c_attempt)
                with_attempt(guards, ids[-1])
                done = verdict_on(self.repo.path, a, where, rounds(a), w3c, guards)
                self.assertEqual(done.returncode, 1, f"SPEC {name}: an ambiguous history\n{done.stdout}")
                self.assertIn("guards: its attempt history is ambiguous", done.stdout)
        with self.subTest("an unreadable name below the newest"):
            where = self.tmp / "history-unreadable"
            where.mkdir()
            w3c_attempt = self.attempt("w3c", where)
            (where / "guards.attempt.junk.json").write_text("{}", encoding="utf-8")
            newest = self.attempt("guards", where)
            w3c, guards = checks(a, tree)
            with_attempt(w3c, w3c_attempt)
            with_attempt(guards, newest)
            done = verdict_on(self.repo.path, a, where, rounds(a), w3c, guards)
            self.assertEqual(done.returncode, 1, f"SPEC an unreadable name\n{done.stdout}")
            self.assertIn("guards.attempt.junk.json: not an attempt record's name", done.stdout)

    def test_an_attempt_never_takes_a_sequence_another_holds_and_its_tries_are_bounded(self):
        # Spec: a taken name sends an attempt to the next
        # sequence; when every sequence it may try is taken, it refuses by name and records nothing.
        where = self.tmp / "taken"
        where.mkdir()
        (where / "guards.attempt.000000002.json").write_text("{}", encoding="utf-8")
        real = gate_module.attempt_records
        stale = lambda *args: gate_module.AttemptHistory([], [], [])  # noqa: E731  a scan before 2 was taken
        launched = os.getcwd()
        os.chdir(self.repo.path)
        try:
            self.repo.commit()
            with patch.object(gate_module, "attempt_records", lambda *args: real(*args)._replace(sequences=[1])):
                gate_module.attempt_record("guards", where)
            self.assertTrue((where / "guards.attempt.000000003.json").is_file(), "SPEC 2 was taken: 3")
            with patch.object(gate_module, "ATTEMPT_TRIES", 2), patch.object(gate_module, "attempt_records", stale):
                (where / "guards.attempt.000000001.json").write_text("{}", encoding="utf-8")
                with self.assertRaisesRegex(SystemExit, "sequences 1 to 2 of guards .* are all taken"):
                    gate_module.attempt_record("guards", where)
        finally:
            os.chdir(launched)
        self.assertEqual(sorted(p.name for p in where.iterdir()),
                         [f"guards.attempt.00000000{n}.json" for n in (1, 2, 3)])

    def test_a_result_of_another_attempt_or_none_is_refused(self):
        # Spec: the result's own record, then a newer
        # one without its result (that attempt's producer never published); a result beside no record; a
        # malformed newest record; an attempt record with no result: each refused with its named reason.
        a = self.repo.commit()
        tree = self.repo.tree(a)
        w3c, guards = checks(a, tree)
        own = attempt_record("guards", ATTEMPT, tree)
        for name, attempts, text in (
                ("a newer record without its result", {"guards": [own, attempt_record("guards", "b" * 32, tree)]},
                 "guards: stale result from an earlier attempt"),
                ("no attempt record", {"w3c": None}, "w3c: no attempt record"),
                ("a malformed newest record", {"guards": [own, "{not a record"]}, "guards: its newest attempt record")):
            with self.subTest(name):
                done = verdict(self.repo.path, a, rounds(a), copy.deepcopy(w3c), copy.deepcopy(guards), attempts)
                self.assertEqual(done.returncode, 1, f"SPEC {name}\n{done.stdout}")
                self.assertIn(text, done.stdout)
        with self.subTest("an attempt record without its result"):
            where = self.tmp / "no-result"
            where.mkdir()
            write_attempts(where, "guards", [attempt_record("guards", "c" * 32, tree)])
            write_attempts(where, "w3c", [attempt_record("w3c", ATTEMPT, tree)])
            done = verdict_on(self.repo.path, a, where, rounds(a), w3c, where / "guards.json")
            self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
            self.assertIn("guards: no result for its latest attempt", done.stdout)


@contextlib.contextmanager
def undeletable(path: Path, share: int = 0x00000003):
    """PATH held open as a Windows reader may hold it: read and write sharing, no delete sharing
    (CreateFileW), so neither rm nor os.remove can take it away while held. SHARE 0: no sharing at all,
    so no one else can even read it."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateFileW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p,
                                   ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p]
    kernel.CreateFileW.restype = ctypes.c_void_p
    kernel.CloseHandle.argtypes = [ctypes.c_void_p]
    generic_read, open_existing = 0x80000000, 3
    handle = kernel.CreateFileW(str(path), generic_read, share, None, open_existing, 0, None)
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        yield
    finally:
        kernel.CloseHandle(handle)


@unittest.skipUnless(os.name == "nt", "a reader that blocks deletion is Windows' (no delete sharing)")
class ResultInvalidation(Scratch):
    """An earlier result that can't be removed is no run's result. The
    step fails before anything runs; the checker's failed removal is a crash (exit 3), never the judged
    result's 0 or 1."""

    def setUp(self):
        super().setUp()
        self.out = self.tmp / "out"
        (self.out / "guards").mkdir(parents=True)
        (self.out / "w3c").mkdir()

    def step(self, name: str, py: str) -> subprocess.CompletedProcess:
        """release-gate.sh's NAME step as checked in, its checker PY (`-c` the step's summary line)."""
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        body = (ROOT / "scripts/release-gate.sh").read_text(encoding="utf-8").split(f"\n{name})\n", 1)[1].split("\n  ;;", 1)[0]
        # The step's checkout: a commit of its own (an attempt record names its tree).
        cwd = self.tmp / "cwd"
        if not (cwd / ".git").exists():
            (cwd / "scripts").mkdir(parents=True, exist_ok=True)
            (cwd / "scripts/fetch-w3c-tests.sh").write_text("exit 0\n", encoding="utf-8", newline="\n")
            git(self.tmp, "init", "-q", str(cwd))
            git(cwd, "add", "-A")
            git(cwd, "commit", "-q", "-m", "the step's checkout")
        script = self.tmp / f"{name}-step.sh"
        # py: the step's summary line (-c) prints nothing; its attempt record is the real checker's; its
        # check is PY's.
        script.write_text('set -uo pipefail\nOUT="$1"\nGATE="$1"\nlog() { echo "$*"; }\n'
                          'gate_identity() { echo identity; }\nsha256sum() { cat > /dev/null; }\n'
                          'py() { [ "$1" != -c ] || return 0; [ "${2:-}" != attempt ] || { "$REALPY" "$REALGATE" "${@:2}"; return; }; '
                          f'"$REALPY" "$REALGATE" {py}; }}\n' + body + "\n",
                          encoding="utf-8", newline="\n")
        return subprocess.run([bash, script.as_posix(), self.out.as_posix()], cwd=cwd, capture_output=True, text=True,
                              timeout=120, env=isolation.inherit("NRESE_", "FLEET_", "CARGO_",
                                                                 REALPY=Path(sys.executable).as_posix(),
                                                                 REALGATE=GATE.as_posix(), PYTHONIOENCODING="utf-8"))

    def test_a_step_whose_earlier_result_can_t_be_removed_fails_and_runs_nothing(self):
        # Spec: a passed guards.json (w3c.json) of an earlier run,
        # held by a reader without delete sharing; the step's checker can't publish (its names / expectations
        # can't be read). Today the step's rm fails silently, the checker exits 1 and the step accepts the
        # earlier file: exit 0, and the verdict passes on it. The step must fail, saying why.
        for name, result, py in (
                ("guards", "guards.json", 'guards --run --identity identity --names "$OUT/no-names" '
                                          '--log "$OUT/guards/test.log" --json "$OUT/guards.json"'),
                ("w3c", "w3c.json", 'w3c "$OUT/w3c" --expected "$OUT/no-expected" --run --identity identity '
                                    '--json "$OUT/w3c.json"')):
            with self.subTest(name):
                earlier = self.out / result
                earlier.write_text(json.dumps(checks("c", "t")[0 if name == "w3c" else 1]), encoding="utf-8")
                with undeletable(earlier):
                    done = self.step(name, py)
                self.assertNotEqual(done.returncode, 0, f"SPEC {name}: an earlier result held\n{done.stdout}{done.stderr}")
                self.assertIn(f"{name}: the earlier result", done.stdout + done.stderr)

    def test_a_locked_earlier_result_is_refused_by_the_verdict_after_its_step_fails(self):
        # Spec (IB1254-0ebf): an earlier
        # complete passing result of this very candidate and its attempt record, both held by a reader
        # without delete sharing (the record too: a fixed-name record, replaced in place, could not be
        # renewed then); its step fails before anything runs; the actual verdict CLI on what the results
        # directory then holds refuses it: a stale result from an earlier attempt. Today it passes, exit 0.
        a = self.repo.commit()
        tree = self.repo.tree(a)
        earlier = "0" * 32
        for name, py in (("guards", 'guards --run --identity identity --attempt x --names "$OUT/no-names" '
                                    '--log "$OUT/guards/test.log" --json "$OUT/guards.json"'),
                         ("w3c", 'w3c "$OUT/w3c" --expected "$OUT/no-expected" --run --identity identity '
                                 '--attempt x --json "$OUT/w3c.json"')):
            with self.subTest(name):
                self.out = self.tmp / f"out-{name}"
                (self.out / "guards").mkdir(parents=True)
                (self.out / "w3c").mkdir()
                w3c, guards = checks(a, tree)
                held = []
                for kind, result in (("w3c", w3c), ("guards", guards)):
                    if kind == name:
                        with_attempt(result, earlier)
                    (self.out / f"{kind}.json").write_text(json.dumps(result), encoding="utf-8")
                    records = write_attempts(self.out, kind, [attempt_record(kind, result["attempt"], tree)])
                    if kind == name:
                        held = [self.out / f"{kind}.json", *records]
                with contextlib.ExitStack() as stack:
                    for path in held:
                        stack.enter_context(undeletable(path))
                    done = self.step(name, py)
                self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
                judged = verdict_on(self.repo.path, a, self.tmp, rounds(a), self.out / "w3c.json",
                                    self.out / "guards.json")
                self.assertEqual(judged.returncode, 1, f"SPEC {name}: the earlier result refused\n{judged.stdout}")
                self.assertIn(f"{name}: stale result from an earlier attempt", judged.stdout)

    def test_the_checker_s_failed_removal_is_a_crash_not_a_judged_result(self):
        # Spec: the checker exits 0 (passed) or 1 (not passed) only with its own published
        # result; an earlier result it can't remove exits 3.
        for name, args in (("guards", ["guards", "--run", "--identity", IDENTITY, "--attempt", ATTEMPT,
                                       "--names", "no-names", "--log", "test.log", "--json", "guards.json"]),
                           ("w3c", ["w3c", "logs", "--expected", "no-expected", "--run", "--identity", IDENTITY,
                                    "--attempt", ATTEMPT, "--json", "w3c.json"])):
            with self.subTest(name):
                earlier = self.tmp / f"{name}.json"
                earlier.write_text("{}", encoding="utf-8")
                with undeletable(earlier):
                    done = subprocess.run([sys.executable, str(GATE), *args], cwd=self.tmp, capture_output=True,
                                          text=True, timeout=120,
                                          env=isolation.inherit("NRESE_", "FLEET_", "CARGO_", PYTHONIOENCODING="utf-8"))
                self.assertEqual(done.returncode, 3, f"SPEC {name}: a crash\n{done.stdout}{done.stderr}")
                self.assertIn("can't be removed", done.stderr)


def wrong_everywhere(side, n):
    return [fixtures.record(status="wrong", expected="wrong")]


# The policy file names its approver, and an entry by another name is refused.
APPROVER = 'approver = "the maintainer"\n'


def exception(case: str = "lab-olympics", outcome: str = "wrong", by: str = "the maintainer", extra: str = QUOTE) -> str:
    return (f'[[exception]]\ncase = "{case}"\noutcome = "{outcome}"\napproved = "2026-11-09"\nby = "{by}"\n'
            f'reason = "the fixture\'s inherited answer"\n{extra}')


class Authority(Scratch):
    """D16-125 (audit T03): a known issue explains evidence; only the owner grants a release exception,
    named and scoped, in the candidate tree's one policy file."""

    def test_a_declared_wrong_answer_without_an_owner_exception_blocks_and_is_named(self):
        # Spec: T03: both sides wrong, the case declares `outcome = "wrong"` with its `known` issue, the
        # policy holds no exception: NOT PASSED, the case and its wrong answer named.
        a = self.repo.commit()
        done = verdict(self.repo.path, a, rounds(a, wrong_everywhere), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, f"SPEC an unapproved wrong answer\n{done.stdout}{done.stderr}")
        self.assertIn("lab-olympics: wrong, no owner exception", done.stdout)

    def test_a_named_exception_covers_its_case_and_outcome_only_and_is_listed(self):
        # Spec: T03's proof list: a named approved exception is disclosed and accepted within its scope;
        # a mismatched one blocks.
        a = self.repo.commit(policy=exception())
        done = verdict(self.repo.path, a, rounds(a, wrong_everywhere), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("owner exception: lab-olympics wrong, approved 2026-11-09 by the maintainer", done.stdout)
        for policy in (exception(case="kernel-intersect"), exception(outcome="memory-limit")):
            b = self.repo.commit(policy=policy)
            done = verdict(self.repo.path, b, rounds(b, wrong_everywhere), *checks(b, self.repo.tree(b)))
            self.assertEqual(done.returncode, 1, f"SPEC out of scope: {policy}\n{done.stdout}")

    def test_an_exception_governs_its_wrong_answer_where_a_baseline_answers_right(self):
        # Spec: the candidate wrong, as the case declares, every baseline right. Without an
        # exception: NOT PASSED, and the round alone never passes; with the owner's for that case and outcome:
        # PASSED, no other blocker left standing for the same outcome.
        def records_of(side, n):
            return [fixtures.record(status="wrong" if side == "cand" else "ok", expected="wrong")]
        a = self.repo.commit()
        timed = rounds(a, records_of)
        self.assertFalse(timed[0]["passed"], "SPEC a declared wrong answer passes no round alone")
        done = verdict(self.repo.path, a, timed, *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, done.stdout)
        self.assertIn("lab-olympics: wrong, no owner exception", done.stdout)
        b = self.repo.commit(policy=exception())
        done = verdict(self.repo.path, b, rounds(b, records_of), *checks(b, self.repo.tree(b)))
        self.assertEqual(done.returncode, 0, f"SPEC the exception governs its wrong answer\n{done.stdout}")

    def test_an_entry_without_the_maintainers_word_is_refused(self):
        # Spec: bar exceptions are the owner's, in the owner's recorded words: an entry
        # by anyone else, or without the quote and its source, is a policy error: NOT PASSED.
        for policy in (APPROVER + exception(by="the owner"), exception(extra="")):
            a = self.repo.commit(policy=policy)
            done = verdict(self.repo.path, a, rounds(a, wrong_everywhere), *checks(a, self.repo.tree(a)))
            self.assertEqual(done.returncode, 1, f"SPEC {policy}\n{done.stdout}")
            self.assertIn("release-tradeoffs.toml", done.stdout)

    def test_the_approver_is_the_policy_files_own_so_an_older_candidate_keeps_its_policy(self):
        # Spec (18 Nov 2026): the approver's name is read with the policy at the candidate's commit and
        # the code names nobody, so a re-verdict of a candidate from before `approver` keeps its entries.
        old = exception(by="the owner")
        kept = gate_module.load_policy(old)
        self.assertEqual((len(kept.exceptions), kept.errors), (1, []), "SPEC an older file: its entries' one name")
        self.assertTrue(gate_module.load_policy(APPROVER + old).errors, "SPEC a name other than the approver's")
        two = gate_module.load_policy(old + exception(case="lab-x", by="the maintainer"))
        self.assertEqual((two.exceptions, len(two.errors)), ([], 1), "SPEC two names and no approver")

    def test_the_policy_is_the_candidate_tree_s_never_a_report_s_or_another_tree_s(self):
        # Spec: the design's attack 4: a timed report carries what its harness tree held; the verdict reads
        # the policy at the candidate's commit only.
        other = self.repo.commit(policy=exception(), message="a tree with the exception")
        a = self.repo.commit(message="the candidate, without it")
        timed = rounds(a, wrong_everywhere)
        for summary in timed:
            summary["exceptions"] = [{"case": "lab-olympics", "outcome": "wrong", "by": "the maintainer"}]
        done = verdict(self.repo.path, a, timed, *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, f"SPEC {other[:8]}'s exception doesn't cover {a[:8]}\n{done.stdout}")

    def test_a_limit_every_side_stops_at_is_named_never_silent(self):
        # Guard (decided on 9 Nov; red on the parent only for want of --candidate): a
        # declared capability limit (memory-limit) where every side stops is no wrong answer and no loss:
        # it passes, listed. One where a baseline completes blocks, as before.
        a = self.repo.commit()
        limit = lambda side, n: [fixtures.record(status="memory-limit", expected="memory-limit")]  # noqa: E731
        done = verdict(self.repo.path, a, rounds(a, limit), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("known issue: lab-olympics: memory-limit", done.stdout)


def absent_case(**absent) -> dict:
    """lab-olympics as a catalogue case of two series (q01, q06: the fixture's records) whose baselines
    ABSENT lack it (side = the capability it lacks)."""
    case = {"name": "lab-olympics", "area": "query", "what": "w", "semantics": "none", "data": "none",
            "metric": "p50_ms", "cap_gb": 1, "systems": [], "sweep": [["q01"], ["q06"]]}
    return {**case, "absent": absent} if absent else case


def refused(*sides):
    """records_of: SIDES' perf lab refuses the case's arguments (main's measurement build and --commits,
    11 Nov); every other side answers."""
    def records_of(side, n):
        if side in sides:
            return [{**fixtures.record(status="failed", anon=1000),
                     "notes": ['Error: "unknown argument --commits\\nsee the usage at the top of perf_lab.rs"']}]
        return [fixtures.record(anon=1000)]
    return records_of


def absence(side: str = "main", scope: str = 'cases = ["lab-olympics"]', by: str = "the maintainer",
            extra: str = QUOTE, side_toml: str | None = None) -> str:
    """An [[absence]] entry; `side_toml`: its side's TOML value as written (a malformed one)."""
    side_toml = side_toml if side_toml is not None else f'"{side}"'
    return (f'[[absence]]\n{scope}\nside = {side_toml}\nreason = "its perf lab has no commits mode"\n'
            f'port = "the commits port, after v1.5"\napproved = "2026-11-11"\nby = "{by}"\n{extra}')


class DeclaredAbsence(Scratch):
    """A baseline that can't run a case (the release rehearsal of 11 Nov: main's measurement build
    refuses 105 of the 172 cases, base's 57). Decided on 11 Nov (IB1347): a product
    gap is a fact the catalogue states with the case; a harness gap is accepted only by the owner's
    entry in the policy file; an undeclared refusal still blocks; the verdict counts, per baseline,
    what was compared and what is absent by product and by decision."""

    def rounds(self, candidate: str, records_of, catalog: list[dict]) -> list[dict]:
        family = gate_module.family_of(catalog, ["lab-olympics"])
        out = []
        for k in (0, 1):
            summary = fixtures.run_gate(fixtures.passes(records_of, layouts=fixtures.round_layouts(k)), catalog=catalog, family=family,
                                        context={**fixtures.CONTEXT, "round": k})
            summary["candidate"]["revision"] = candidate
            out.append(summary)
        return out

    def test_a_product_gap_the_catalogue_states_is_no_hypothesis_and_is_named(self):
        # Spec: decision 1a: a case whose catalogue entry says main lacks a capability declares no
        # hypothesis against main; the verdict names it "not compared: main has no <capability>" and
        # passes on base's comparison; base is still compared.
        catalog = [absent_case(main="supported inference")]
        a = self.repo.commit()
        done = verdict(self.repo.path, a, self.rounds(a, refused("main"), catalog), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, UNDECIDED, f"SPEC a product gap is no loss and no gap\n{done.stdout}")
        self.assertIn("- not compared: lab-olympics against main: main has no supported inference", done.stdout)
        self.assertIn("base: 1 compared, 0 absent by product, 0 absent by the owner's decision", done.stdout)
        self.assertIn("main: 0 compared, 1 absent by product, 0 absent by the owner's decision", done.stdout)

    def test_a_harness_gap_blocks_unless_the_maintainers_entry_names_its_case_and_side(self):
        # Spec: decisions 1b and 2: main refuses the case's arguments; with no entry the hypothesis stays
        # not compared and blocks, as before; the owner's [[absence]] entry naming the case (or a pattern
        # matching it) and main lists it "not compared by the owner's decision" and passes; an entry for
        # another side or case leaves main's refusal blocking.
        catalog = [absent_case()]
        a = self.repo.commit()
        done = verdict(self.repo.path, a, self.rounds(a, refused("main"), catalog), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, f"SPEC an undeclared refusal blocks\n{done.stdout}")
        self.assertIn("**not compared**: lab-olympics against main", done.stdout)
        for scope in ('cases = ["lab-olympics"]', 'pattern = "lab-*"'):
            b = self.repo.commit(policy=absence(scope=scope))
            done = verdict(self.repo.path, b, self.rounds(b, refused("main"), catalog), *checks(b, self.repo.tree(b)))
            self.assertEqual(done.returncode, UNDECIDED, f"SPEC {scope}: the owner's decision\n{done.stdout}{done.stderr}")
            self.assertIn("- not compared by the owner's decision: lab-olympics against main: its perf lab has no "
                          "commits mode (port: the commits port, after v1.5; approved 2026-11-11 by the maintainer",
                          done.stdout)
            self.assertNotIn("**not compared**", done.stdout)
            self.assertIn("main: 0 compared, 0 absent by product, 1 absent by the owner's decision", done.stdout)
        for policy in (absence(side="base"), absence(scope='cases = ["lab-yago-tiny"]')):
            c = self.repo.commit(policy=policy)
            done = verdict(self.repo.path, c, self.rounds(c, refused("main"), catalog), *checks(c, self.repo.tree(c)))
            self.assertEqual(done.returncode, 1, f"SPEC out of scope: {policy}\n{done.stdout}")
            self.assertIn("**not compared**: lab-olympics against main", done.stdout)

    def test_a_malformed_absence_is_a_policy_error_and_the_verdict_never_passes(self):
        # Spec: decision 1b (11 Nov): an entry without by, approved, quote
        # and source, without its port, with both scopes, or whose side isn't base or main (a list, a
        # table, a number, a boolean, another name) is a policy error: the verdict NOT PASSED, the entry
        # named, no crash; on rounds that otherwise pass, every side compared.
        catalog = [absent_case()]
        a = self.repo.commit()
        done = verdict(self.repo.path, a, self.rounds(a, refused(), catalog), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, UNDECIDED, f"nothing blocks without a policy\n{done.stdout}{done.stderr}")
        for policy in (APPROVER + absence(by="the owner"), absence(extra=""), absence().replace('port = "the commits port, '
                                                                                     'after v1.5"\n', ""),
                       absence(scope='cases = ["lab-olympics"]\npattern = "lab-*"'),
                       *(absence(side_toml=v) for v in ("[]", "{}", "1", "true", '"cand"'))):
            a = self.repo.commit(policy=policy)
            done = verdict(self.repo.path, a, self.rounds(a, refused(), catalog), *checks(a, self.repo.tree(a)))
            self.assertIn("**NOT PASSED**", done.stdout, f"SPEC {policy}\n{done.stdout}{done.stderr}")
            self.assertEqual(done.returncode, 1, f"SPEC {policy}\n{done.stdout}{done.stderr}")
            self.assertIn("**policy**: benches/release-tradeoffs.toml: absence 1", done.stdout)
            self.assertNotIn("Traceback", done.stderr)

    def test_a_case_the_candidate_fails_is_never_counted_as_compared(self):
        # Spec: "N compared" counts only cases with an actual comparison;
        # the candidate failing lab-olympics (main absent by product) leaves base with none compared.
        catalog = [absent_case(main="supported inference")]

        def records_of(side, n):
            return [fixtures.record(status="failed" if side == "cand" else "ok", anon=1000)]
        a = self.repo.commit()
        done = verdict(self.repo.path, a, self.rounds(a, records_of, catalog), *checks(a, self.repo.tree(a)))
        self.assertEqual(done.returncode, 1, done.stdout)
        self.assertIn("base: 0 compared, 0 absent by product, 0 absent by the owner's decision, 1 not compared",
                      done.stdout)


class Tradeoffs(Scratch):
    """Only an owner-approved trade-off accepts a loss (benches/release-tradeoffs.toml at the
    candidate's tree). Moved from test_release_gate.py: the verdict reads its policy from the
    candidate commit, no longer from what each timed report embedded."""

    def rounds(self, candidate: str, losses: tuple = (1.08, 1.08), wins: tuple | None = None) -> list[dict]:
        """One round per LOSSES entry, round k's q06 LOSSES[k] times the baselines' (a tuple: one
        factor per block, so that round's interval is as broad as they differ), and its paying win
        WINS[k] (default 0.36: the triangles 2.8x faster; 1.0: none)."""
        wins = wins or (0.36,) * len(losses)

        def factor(loss, n):
            # n: the pass number, six a block (three sides, two runs each; fixtures.passes).
            return loss[(n - 1) // 6] if isinstance(loss, tuple) else fixtures.worse(loss, n)

        def records_of(loss, win):
            def records(side, n):
                cand = side == "cand"
                return [fixtures.record(samples={"q01": [10.0, 10.1, 9.9],
                                                 "q06": [v * (factor(loss, n) if cand else 1)
                                                         for v in [4.8, 4.85, 4.8]]}),
                        fixtures.record(case="kernel-intersect",
                                        samples={"triangles": [v * (fixtures.worse(win, n) if cand else 1)
                                                               for v in [140.0, 140.5]]})]
            return records
        # Three blocks: with two, the 8 % loss sat on Holm's threshold (combined p 0.0082 against
        # 0.0083), and which runs a side got in the block's order decided it.
        out = []
        for k, (loss, win) in enumerate(zip(losses, wins)):
            summary = fixtures.run_gate(fixtures.passes(records_of(loss, win), blocks=3, layouts=fixtures.round_layouts(k, 3)),
                                        context={**fixtures.CONTEXT, "round": k})
            summary["candidate"]["revision"] = candidate
            out.append(summary)
        return out

    def entry(self, **changes) -> str:
        fields = {"case": "lab-olympics", "dimension": "time/q06", "max_ratio": 1.12, "approved": "2026-10-20",
                  "by": "the maintainer", "reason": "text index: 8 % slower filters for 2.8x faster triangles",
                  "quote": "accept the filters' loss for the triangles", "source": "OWL-RS master thread, 20 Oct 2026",
                  "pays_with": {"case": "kernel-intersect", "dimension": "time/triangles"}, **changes}
        lines = ["[[tradeoff]]"]
        for key, value in fields.items():
            if isinstance(value, dict):
                value = "{ " + ", ".join(f'{k} = "{v}"' for k, v in value.items()) + " }"
            elif isinstance(value, str):
                value = json.dumps(value)
            lines.append(f"{key} = {value}")
        return "\n".join(lines) + "\n"

    def verdict(self, policy: str = "", losses: tuple = (1.08, 1.08), wins: tuple | None = None) -> subprocess.CompletedProcess:
        a = self.repo.commit(policy=policy)
        return verdict(self.repo.path, a, self.rounds(a, losses, wins), *checks(a, self.repo.tree(a)))

    # A first round too broad to show the loss: its blocks 0 %, 8 % and 30 % slower (p about 0.14,
    # its interval reaching 1.56, past the 1.12 bound); the rounds after show 8 % within it.
    BROAD = (1.00, 1.08, 1.30)

    def test_a_round_that_showed_no_loss_neither_needs_nor_gives_cover(self):
        # Spec: release-tradeoffs.toml: the bound is judged in the
        # rounds that showed the loss. An early broad round that didn't show it no longer sinks an
        # approval the later rounds confirm within its bound.
        done = self.verdict(self.entry(), losses=(self.BROAD, 1.08, 1.08))
        self.assertEqual(done.returncode, UNDECIDED, f"SPEC a broad round that showed no loss sank the approval\n{done.stdout}")
        self.assertIn("accepted trade-off", done.stdout)

    def test_every_round_that_showed_the_loss_must_lie_within_the_bound_and_show_the_win(self):
        # Spec: the rounds that showed the loss each need the bound and the win, a fourth confirmation
        # round included; a broad round before them changes none of that.
        for label, losses, wins in (
                ("a later round beyond the bound", (self.BROAD, 1.08, 1.50), None),
                ("a round that showed it without the win", (self.BROAD, 1.08, 1.08), (0.36, 1.0, 0.36)),
                ("a fourth round beyond the bound", (1.08, 1.08, 1.08, 1.50), None)):
            with self.subTest(label):
                done = self.verdict(self.entry(), losses=losses, wins=wins)
                self.assertEqual(done.returncode, 1, f"SPEC {label} was accepted\n{done.stdout}")
                self.assertIn("**confirmed loss**: lab-olympics against", done.stdout)

    def test_a_trade_off_covers_a_loss_only_within_its_bound_in_every_round(self):
        # Spec: probe real-reports-tradeoff-8-percent-then-50-percent: an approval bounded
        # at 1.12 with its win shown in both rounds; round 1's loss 8 %, round 2's 50 %: anything beyond
        # the bound blocks (PROTOCOL.md §5), whichever round shows it.
        done = self.verdict(self.entry(), losses=(1.08, 1.50))
        self.assertEqual(done.returncode, 1, f"SPEC a 50 % loss beyond a 1.12 bound\n{done.stdout}")
        self.assertIn("**confirmed loss**: lab-olympics against", done.stdout)

    def test_a_policy_file_of_another_shape_is_refused_never_read_as_none(self):
        # Spec (malformed input): `tradeoff = 1` raised TypeError; a [tradeoff] or [exception]
        # table read as no entries. Each is an error naming its table, never an exception or an empty policy.
        for text in ("tradeoff = 1", '[tradeoff]\ncase = "x"\n', '[exception]\ncase = "x"\n', "exception = [1]"):
            with self.subTest(text):
                policy = gate_module.load_policy(text)
                self.assertEqual((policy.tradeoffs, policy.exceptions), ([], []))
                self.assertTrue(any("an array of tables" in e for e in policy.errors), policy.errors)

    def test_an_entry_whose_value_has_another_type_is_refused_one_message_per_fault_never_raised(self):
        # Spec (18 Nov 2026): every key of every kind is read by its type before any use, so a malformed
        # entry makes the file an error with one message per fault and never raises (this loader also
        # decides fast.py's absences). Each case raised, or loaded what it shouldn't, before, but the
        # side's and the approval's, checked already and kept as the one read for every kind.
        auth = 'approved = "2026-11-09"\nby = "the maintainer"\nreason = "r"\n' + QUOTE
        win = 'pays_with = { case = "kernel-intersect", dimension = "time/triangles" }\n'
        loss = '[[tradeoff]]\ncase = "lab-olympics"\ndimension = "time/q06"\n'
        for label, text, faults in (
                ("an outcome that is a list", exception().replace('"wrong"', '["wrong"]'), 1),
                ("a case that is a list, and an outcome too", exception().replace('"lab-olympics"', '["x"]')
                 .replace('"wrong"', '["wrong"]'), 2),
                ("a max no float holds", '[[emerged]]\ncase = "x"\ndimension = "time/a"\nmax = 1' + "0" * 400 + "\n" + auth, 1),
                ("a baseline that is a list", '[[emerged]]\ncase = "x"\ndimension = "time/a"\nmax = 2.0\nagainst = ["main"]\n'
                 + auth, 1),
                ("a win named by a list", loss + "max_ratio = 1.1\n" + win.replace('"kernel-intersect"', '["k"]') + auth, 1),
                ("a bound that bounds nothing", loss + "max_ratio = inf\n" + win + auth, 1),
                ("a baseline misspelt", loss + 'against = "mian"\nmax_ratio = 1.1\n' + win + auth, 1),
                ("a side that is a table", absence(side_toml="{ a = 1 }"), 1),
                ("a bound past the digit limit", loss + "max_ratio = 0x" + "f" * 4000 + "\n" + win + auth, 1),
                ("an integer the TOML reader can't convert", loss + "max_ratio = 1" + "0" * 4300 + "\n" + win + auth, 1),
                ("a case missing and an outcome that is a list",
                 exception().replace('case = "lab-olympics"\n', "").replace('"wrong"', '["wrong"]'), 2),
                ("an approval that is a time", exception().replace('approved = "2026-11-09"', "approved = 2026-11-09T10:00:00"), 1)):
            with self.subTest(label):
                # a valid exception beside it: discarded with the file
                policy = gate_module.load_policy(APPROVER + text + exception(case="lab-sibling"))
                self.assertEqual((policy.tradeoffs, policy.exceptions, policy.absences, policy.emerged, len(policy.errors)),
                                 ([], [], (), (), faults), policy.errors)

    def test_a_confirmed_loss_blocks_unless_an_approved_trade_off_with_its_win_covers_it(self):
        self.assertEqual(self.verdict().returncode, 1)
        done = self.verdict(self.entry())
        self.assertEqual(done.returncode, UNDECIDED, done.stdout + done.stderr)
        self.assertIn("accepted trade-off", done.stdout)
        for entry in (self.entry(max_ratio=1.05), self.entry(pays_with={"case": "lab-olympics", "dimension": "time/q01"}),
                      self.entry(dimension="time/q01"), APPROVER + self.entry(by="the owner")):
            self.assertEqual(self.verdict(entry).returncode, 1, entry)

    def test_the_verdict_names_the_approver_it_read_from_the_candidates_policy(self):
        # Spec: a changed approver can't pass unseen: the verdict's report names the approver the
        # candidate's policy file gives, whichever name that is.
        for name in ("the maintainer", "a new approver"):
            with self.subTest(name):
                done = self.verdict(f'approver = "{name}"\n' + self.entry(by=name))
                self.assertIn(f"approver {name!r};", done.stdout)

    # An accepted row: the reading the approver accepted for it.
    ROW = '{ row = 17, case = "lab-olympics", dimension = "time/q06", ratio = 1.08, interval = [1.05, 1.11] }'

    def known(self, rows: str = ROW) -> str:
        return ('[[accepted]]\nrelease = "1.5"\nagainst = "main"\nbaseline_commit = "928100bdc095195ae515"\n'
                'tree = "180860fbadc7"\napproved = "2026-11-17"\n'
                f'by = "the maintainer"\nreason = "r"\nquote = "q"\nsource = "s"\nrows = [{rows}]\n')

    def test_an_accepted_row_is_named_beside_its_flag_and_the_flag_still_blocks(self):
        # Spec (18 Nov 2026): beside a row accepted for a release the report prints the reading
        # accepted and this run's; the gate derives nothing from it (no tolerance), and it names the row
        # only against its baseline.
        done = self.verdict(self.known())
        self.assertEqual(done.returncode, 1, f"SPEC an accepted row waived its loss\n{done.stdout}")
        flag = {side: next(line for line in done.stdout.splitlines()
                           if line.startswith(f"- **confirmed loss**: lab-olympics against {side}"))
                for side in ("main", "base")}
        self.assertIn("; known, accepted for 1.5, row 17: 1.08 [1.05, 1.11] on tree 180860fbadc7 against main at "
                      "928100bdc095", flag["main"])
        self.assertRegex(flag["main"], r"; now 1\.0[6-9]\d \[")
        self.assertNotIn("known", flag["base"])

    def test_an_accepted_row_below_the_step_shows_this_runs_medians_beside_the_reading_accepted(self):
        # Spec (review r1, finding 2): below the counter's step the ratio is the step's midpoint on both
        # sides, so the note shows the medians, unit and step this run read, beside the reading accepted.
        r = {"status": "below resolution", "base": 0.0006, "new": 0.0007, "unit": "ms", "step": 0.001, "ratio": 1.0,
             "ci": [1.0, 1.0]}
        policy = gate_module.load_policy(APPROVER + self.known())
        note = gate_module.known_note(policy, frozenset({"main"}), "lab-olympics", "time/q06", r)
        self.assertIn("; now below resolution: 0.0006 -> 0.0007 ms, step 0.001; known, accepted for 1.5, row 17", note)
        self.assertIn("now no reading in the report;", gate_module.known_note(policy, frozenset({"main"}), "lab-olympics",
                                                                              "time/q06", {"ratio": "x", "ci": [1]}))

    def test_an_accepted_entry_lists_its_rows_and_one_of_another_shape_is_refused(self):
        # Spec: a row needs its number, case, dimension, and its ratio within its interval; a case and
        # dimension listed twice against one baseline is ambiguous. Each makes the file an error, so
        # it lists nothing (and accepts nothing else).
        policy = gate_module.load_policy(APPROVER + self.known())
        self.assertEqual(([k["row"] for k in getattr(policy, "accepted", ())], policy.errors), ([17], []))
        for label, rows in (("a ratio outside its interval", self.ROW.replace("1.08", "1.2")),
                            ("no interval", self.ROW.replace(", interval = [1.05, 1.11]", "")),
                            ("a row listed twice", f"{self.ROW}, {self.ROW.replace('17', '18')}"),
                            ("no rows", "")):
            with self.subTest(label):
                policy = gate_module.load_policy(APPROVER + self.known(rows))
                self.assertEqual((policy.accepted, len(policy.errors)), ((), 1), policy.errors)
        # The entry itself: a baseline that is no name (TOML gives a list), a ratio no float holds, a
        # release over two lines, a key it doesn't have (a tolerance). Each is refused, never raised.
        for label, text in (("a list as the baseline", self.known().replace('against = "main"', 'against = ["main"]')),
                            ("a ratio no float holds", self.known(self.ROW.replace("ratio = 1.08", "ratio = 1" + "0" * 400))),
                            ("a release over two lines", self.known().replace('release = "1.5"', 'release = "1.5\\nx"')),
                            ("a key it doesn't have", self.known() + "max_ratio = 1.1\n")):
            with self.subTest(label):
                policy = gate_module.load_policy(APPROVER + text + exception())
                self.assertEqual((policy.accepted, policy.exceptions, len(policy.errors)), ((), [], 1), policy.errors)

    def test_the_trees_policy_names_gated_rows_and_a_malformed_entry_is_refused(self):
        # A malformed file makes every verdict NOT PASSED; a trade-off whose loss or win names no
        # row the gate judges covers nothing, and the loss it was approved for blocks.
        policy = gate_module.load_policy((ROOT / POLICY).read_text(encoding="utf-8"))
        self.assertEqual((policy.exceptions, policy.errors), ([], []))
        catalog = gate_module.cases_registry.load()
        for t in policy.tradeoffs:
            sides = [t["against"]] if t.get("against") in ("base", "main") else ["base", "main"]  # a release: either name
            for case, dimension_ in ((t["case"], t["dimension"]), (t["pays_with"]["case"], t["pays_with"]["dimension"])):
                family = gate_module.family_of(catalog, [case])
                self.assertTrue(any(gate_module.hypothesis(s, case, dimension_) in family for s in sides),
                                f"{case} {dimension_}: no row the gate judges ({t['reason']})")
        # An accepted row names a case the gate runs, and one of its rows where the catalogue declares
        # them (a workload's, as watdiv's, come from its query set when it runs: `time/_` here).
        for k in policy.accepted:
            family = gate_module.family_of(catalog, [k["case"]])
            self.assertTrue(family, f"row {k['row']}: {k['case']} is no case the gate runs")
            if not (k["dimension"].startswith("time/") and gate_module.hypothesis(k["against"], k["case"], "time/_") in family):
                self.assertIn(gate_module.hypothesis(k["against"], k["case"], k["dimension"]), family, f"row {k['row']}")
        bad = gate_module.load_policy('[[tradeoff]]\ncase = "x"\ndimension = "time/q"\nmax_ratio = 1.1\n')
        self.assertEqual(bad.tradeoffs, [])
        self.assertIn("missing approved, by, pays_with, quote, reason, source", bad.errors[0])


if __name__ == "__main__":
    unittest.main()
