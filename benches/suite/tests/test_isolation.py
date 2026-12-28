"""The suite's runner keeps a test that runs git out of the repository, the configuration and the
hooks a calling git names (isolation.py). 20 Oct 2026: under the commit hook, tests that ran git
emptied two commits and moved a branch of the repository being committed to; a caller's
configuration (GIT_CONFIG_GLOBAL, GIT_CONFIG_SYSTEM, GIT_CONFIG_COUNT) set core.hooksPath and ran
an outside hook in a test's own repository.

A test's own setup runs git under the suite's policy too; only the process under test starts from
a caller's environment (isolation.inherit(git={})). PR #57: the setup here built its git
environment by dropping every GIT_* variable, the suite's own configuration with them, so a
caller's global commit.gpgSign failed it before its assertions."""
from __future__ import annotations

import ast
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import isolation

READS = ("benches/suite/suitekit/lock.py", "benches/suite/tests/", "scripts/lib/ns.sh")

ISOLATION = Path(__file__).with_name("isolation.py")
INNER_TEST = '''
import subprocess, tempfile, unittest

class Inner(unittest.TestCase):
    def test_commits_in_its_own_repository_with_the_suite_s_configuration(self):
        with tempfile.TemporaryDirectory() as tmp:
            git = lambda *a: subprocess.run(["git", "-C", tmp, *a], capture_output=True, text=True,
                                            check=True).stdout.strip()
            git("init", "-q")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "inner")
            git("checkout", "-q", "-b", "elsewhere")
            self.assertIn("inner", git("log", "--oneline"))
            self.assertEqual(git("config", "user.name"), "suite test")
            self.assertTrue(git("config", "core.hooksPath").endswith("/hooks"))
'''
INNER_FINDS_NO_REPOSITORY = '''
import os, subprocess, tempfile, unittest

class Inner(unittest.TestCase):
    def test_finds_no_repository(self):
        for where in (tempfile.mkdtemp(), os.getcwd()):
            found = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=where, capture_output=True, text=True)
            self.assertNotEqual(found.returncode, 0, (where, found.stdout))
'''

SEVERAL = '''
import os, unittest

class Passes(unittest.TestCase):
    def test_one(self): pass
    @unittest.skip("not here")
    def test_two(self): pass

class {other}(unittest.TestCase):
    def test_three(self): {does}
'''


class Isolation(unittest.TestCase):
    def test_a_test_running_git_under_a_hook_touches_neither_the_outer_repository_nor_its_hooks(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            outer, inner, hooks = tmp / "outer", tmp / "inner", tmp / "outside-hooks"
            for d in (outer, inner, hooks):
                d.mkdir()
            git = lambda *a: subprocess.run(["git", "-C", str(outer), *a], capture_output=True, text=True,  # noqa: E731
                                            env=isolation.inherit(), check=True).stdout
            git("init", "-q")
            git("commit", "-q", "--allow-empty", "-m", "outer")
            state = lambda: (git("for-each-ref"), git("rev-parse", "HEAD"), git("symbolic-ref", "HEAD"),  # noqa: E731
                             (outer / ".git" / "index").read_bytes() if (outer / ".git" / "index").exists() else b"")
            before = state()
            # An outside hook a caller's configuration names: it marks where it ran.
            marker = tmp / "hook-ran"
            (hooks / "pre-commit").write_text(f"#!/bin/sh\necho ran > '{marker.as_posix()}'\n", encoding="utf-8",
                                              newline="\n")
            (hooks / "pre-commit").chmod(0o755)
            config = tmp / "caller.gitconfig"
            config.write_text(f"[core]\n\thooksPath = {hooks.as_posix()}\n", encoding="utf-8")
            (inner / "test_inner.py").write_text(INNER_TEST, encoding="utf-8")
            # What a commit hook's environment can name: the outer repository, its index and tree,
            # a namespace, and configuration of every level.
            hook = isolation.inherit(git={"GIT_DIR": str(outer / ".git"), "GIT_INDEX_FILE": str(outer / ".git" / "index"),
                                          "GIT_WORK_TREE": str(outer), "GIT_NAMESPACE": "caller",
                                          "GIT_CONFIG_GLOBAL": str(config), "GIT_CONFIG_SYSTEM": str(config),
                                          "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "core.hooksPath",
                                          "GIT_CONFIG_VALUE_0": hooks.as_posix()})
            done = subprocess.run([sys.executable, str(ISOLATION), "discover", "-s", str(inner)], env=hook,
                                  capture_output=True, text=True, timeout=120)
            self.assertFalse(marker.exists(), "an outside hook ran in a test's repository")
            self.assertEqual(state(), before)
            self.assertEqual(done.returncode, 0, done.stderr[-800:])

    def test_classes_side_by_side_pass_only_where_every_test_ran_and_none_failed(self):
        """SUITE_BESIDE, the gate's way to run the contracts: a class that fails, or whose process ends early, is
        named with what it said, whatever its exit."""
        for other, does, code, says in (("Fine", "pass", 0, r"(?m)^Ran 3 tests in .*\n\nOK \(skipped=1\)$"),
                                        ("Fails", "self.fail('as told')", 1, r"(?s)as told.*FAILED \(test_several\.Fails\)"),
                                        ("Ends", "os._exit(0)", 1, r"(?s)\(exit 0\).*FAILED \(test_several\.Ends\)")):
            with self.subTest(other), tempfile.TemporaryDirectory() as tmp:
                tests = Path(tmp, "benches", "suite", "tests")
                tests.mkdir(parents=True)
                shutil.copy(ISOLATION, tests)
                (tests / "test_several.py").write_text(SEVERAL.format(other=other, does=does), encoding="utf-8")
                done = subprocess.run([sys.executable, str(tests / "isolation.py"), "discover", "-s", str(tests)],
                                      env=isolation.inherit(SUITE_BESIDE="2"), capture_output=True, text=True, timeout=120)
                self.assertEqual(done.returncode, code, done.stdout + done.stderr)
                self.assertRegex(done.stdout, says)

    def test_a_test_reaches_no_repository_it_did_not_name_or_make(self):
        """27 Oct 2026: a test read the history of the checkout it ran in and failed on hosts
        that had pruned it. Run from a checkout whose temporary directory lies inside it (a job
        directory's), a test's own directory and the one it runs in find no repository."""
        with tempfile.TemporaryDirectory() as tmp:
            outer, inner = Path(tmp) / "outer", Path(tmp) / "inner"
            for d in (outer / "tmp", inner):
                d.mkdir(parents=True)
            for args in (["init", "-q"], ["commit", "-q", "--allow-empty", "-m", "outer"]):
                subprocess.run(["git", "-C", str(outer), *args], env=isolation.inherit(), check=True,
                               capture_output=True, timeout=60)
            (inner / "test_inner.py").write_text(INNER_FINDS_NO_REPOSITORY, encoding="utf-8")
            done = subprocess.run([sys.executable, str(ISOLATION), "discover", "-s", str(inner)], cwd=outer,
                                  env=isolation.inherit(git={}, TMPDIR=str(outer / "tmp"), TEMP=str(outer / "tmp"),
                                                        TMP=str(outer / "tmp")),
                                  capture_output=True, text=True, timeout=120)
            self.assertEqual(done.returncode, 0, done.stderr[-800:])

    def test_only_isolation_builds_a_git_environment(self):
        """PR #57: five tests stripped or rebuilt git's environment themselves, and one of
        them dropped the suite's configuration with the caller's. A test module names no
        GIT_ prefix to strip and asks git for no list of its variables: it takes
        isolation.inherit() or environment() and sets its scenario's values on top."""
        found = []
        for path in sorted(ISOLATION.parent.glob("*.py")):
            if path not in (ISOLATION, Path(__file__)):  # the policy, and this check's own two names
                found += [f"{path.name}:{node.lineno} {node.value}" for node in ast.walk(ast.parse(path.read_text("utf-8")))
                          if isinstance(node, ast.Constant) and node.value in ("GIT_", "--local-env-vars")]
        self.assertEqual(found, [], "SPEC one git policy: only isolation.py strips or lists git's variables")

    def test_a_fixture_copies_ns_sh_only_with_its_lock(self):
        """Three fixtures copied scripts/lib/ns.sh by hand, two of them
        without suitekit/lock.py, which ns.sh locks with where there is no flock (Git Bash); #153's
        Windows gate failed on one. No fixture's list of files to copy (a module's constant) names
        ns.sh itself: it takes isolation.NS_SH; and a checkout of ns.sh without its lock is refused.
        (A test making a file of that name in a repository of its own copies nothing; a contract's
        READS, what it reads (contracts.py), copies nothing either.)"""
        found = []
        for path in sorted(ISOLATION.parent.glob("*.py")):
            if path != ISOLATION:
                found += [f"{path.name}:{node.lineno}" for node in ast.parse(path.read_text("utf-8")).body
                          if isinstance(node, ast.Assign) and isinstance(node.value, (ast.Tuple, ast.List, ast.Set))
                          and not any(isinstance(t, ast.Name) and t.id == "READS" for t in node.targets)
                          and any(isinstance(e, ast.Constant) and e.value == "scripts/lib/ns.sh"
                                  for e in node.value.elts)]
        self.assertEqual(found, [], "SPEC a fixture copies ns.sh through isolation.NS_SH, its lock with it")
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                isolation.checkout(Path(tmp), "scripts/lib/ns.sh")
            self.assertFalse((Path(tmp) / "scripts/lib/ns.sh").exists())


if __name__ == "__main__":
    unittest.main()
