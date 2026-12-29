"""D16-109: a full tier requires cargo-deny in both Cargo workspaces. The Windows tier: when it gives no verdict."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

import isolation

READS = ("scripts/",)

ROOT = Path(__file__).resolve().parents[3]
CARGO = '''case "$1" in
  metadata) echo '{"packages":[{"name":"fixture"}]}' ;;
  deny)
    [ "$DENY" != missing ] || exit 101
    [ "$2" != --version ] || { echo "cargo-deny $DENY_VERSION"; exit 0; }
    echo "$*" >> "$SEEN"
    case "$DENY:$*" in
      workspace:*--manifest-path*) exit 0 ;;
      workspace:*|harness:*--manifest-path*) exit 1 ;;
    esac ;;
esac
exit 0
'''
# The scripts check.sh names that run as they are: the full tier's features step (DUR-4) runs the
# real guard, whose `cargo tree` reaches the fake cargo, which lists nothing, so no test-only
# feature is found.
REAL = {"check-features.sh"}
# The tools the full tier runs, in one place: cargo; python, which runs every Python script under
# benches/ that check.sh names as exiting 0; and the console's npm and npx (check.sh console), as
# the fake cargo stands in for cargo: the host's would install nothing here.
TOOLS = {
    "cargo": CARGO,
    "npm": 'echo "npm $*" >> "$CONSOLE_SEEN"\n',
    "npx": 'echo "npx $*" >> "$CONSOLE_SEEN"\n',
}


def full_gate_root(root: Path, source: Path = ROOT) -> Path:
    """A checkout at ROOT in which `scripts/check.sh all` runs SOURCE's check.sh with its tools stubbed,
    in one place: SOURCE's scripts/ whole, every script check.sh names exiting 0 (but REAL), TOOLS
    on PATH (D16-371: a step of a new name needs no edit here). Its bin directory."""
    shutil.copytree(source / "scripts", root / "scripts", ignore=shutil.ignore_patterns("__pycache__"))
    check = (source / "scripts/check.sh").read_text(encoding="utf-8")
    for name in sorted(set(re.findall(r"scripts/([\w./-]+\.(?:sh|py))", check)) - {"check.sh"} - REAL):
        (root / "scripts" / name).parent.mkdir(parents=True, exist_ok=True)
        (root / "scripts" / name).write_text("#!/bin/sh\nexit 0\n" if name.endswith(".sh") else "raise SystemExit(0)\n",
                                             newline="\n")
        (root / "scripts" / name).chmod(0o755)
    binaries = root / "bin"
    binaries.mkdir()
    benches = sorted(set(re.findall(r"benches/[\w./-]+\.py", check)))
    scripts = {
        **TOOLS,
        "python": f'case "$1" in {"|".join(benches)}) exit 0 ;; esac\n'
                  'exec "$REAL_PYTHON" "$@"\n',
    }
    for name, body in scripts.items():
        path = binaries / name
        path.write_text("#!/bin/sh\n" + body, newline="\n")
        path.chmod(0o755)
    return binaries


def run_all(root: Path, binaries: Path, state: str, version: str, seen: Path,
            console_seen: Path, tier: str = "all", **more: str) -> subprocess.CompletedProcess:
    env = isolation.inherit("NRESE_", "FLEET_", "CARGO_",
        PATH=binaries.as_posix() + os.pathsep + os.environ["PATH"],
        REAL_PYTHON=Path(sys.executable).as_posix(), NRESE_ON_BUILD_HOST="1",
        DENY=state, DENY_VERSION=version, SEEN=seen.as_posix(), CONSOLE_SEEN=console_seen.as_posix(), **more)
    return subprocess.run([shutil.which("bash"), "scripts/check.sh", tier],
                          cwd=root, env=env, capture_output=True, text=True, timeout=60)


class FullGate(unittest.TestCase):
    def test_deny_is_required_and_both_workspaces_are_checked(self):
        # Spec: D16-109: absent or failing cargo-deny
        # cannot produce a full-tier pass; success checks both workspaces.
        with tempfile.TemporaryDirectory(prefix="nrese-full-gate-") as directory:
            root = Path(directory)
            binaries = full_gate_root(root)
            # Spec: a version other than the checked-in pin fails
            # all, with both installed and required versions in its diagnostic.
            for state in ("missing", "workspace", "harness", "older", "newer", "ok"):
                with self.subTest(state=state):
                    seen = root / f"seen-{state}"
                    console_seen = root / f"console-{state}"
                    version = {"older": "0.20.1", "newer": "0.20.3"}.get(state, "0.20.2")
                    done = run_all(root, binaries, state, version, seen, console_seen)
                    self.assertEqual(done.returncode, 0 if state == "ok" else 1,
                                     f"SPEC required deny: {state}\n{done.stdout}{done.stderr}")
                    if state in ("older", "newer"):
                        self.assertIn(version, done.stdout + done.stderr)
                        self.assertIn("0.20.2", done.stdout + done.stderr)
                    if state != "missing":
                        self.assertEqual(seen.read_text().splitlines(), [
                            "deny --all-features check",
                            "deny --manifest-path benches/nrese-bench-harness/Cargo.toml "
                            "--config deny.toml --all-features check"], done.stdout + done.stderr)
                    if state == "ok":
                        # The full tier checks the console too: installed from its lockfile,
                        # typechecked and tested, each a step of its own.
                        self.assertEqual(console_seen.read_text().splitlines(), [
                            "npm --prefix apps/nrese-console ci --no-audit --no-fund",
                            "npm --prefix apps/nrese-console run typecheck",
                            "npx --prefix apps/nrese-console vitest run --root apps/nrese-console"],
                            done.stdout + done.stderr)
                        for step in ("console dependencies", "console typecheck", "console tests"):
                            self.assertRegex(done.stdout, rf"(?m)^  0  {step} \(", done.stdout)

    def test_a_new_full_tier_step_needs_no_fixture_edit(self):
        # Spec: D16-371: the fixture is check.sh's, not a hand-picked copy: #186 (`features`) and #207
        # (console steps) each broke this test by adding a step, and cost a merge-set gate. A check.sh
        # whose full tier runs a script of a new name still passes here with cargo-deny as pinned.
        with tempfile.TemporaryDirectory(prefix="nrese-full-gate-source-") as directory:
            source = Path(directory) / "source"
            shutil.copytree(ROOT / "scripts", source / "scripts", ignore=shutil.ignore_patterns("__pycache__"))
            check = source / "scripts/check.sh"
            text = check.read_text(encoding="utf-8")
            anchor = '    step "cargo-deny version" deny_version\n'
            self.assertIn(anchor, text)
            check.write_text(text.replace(anchor, '    step "a new step" bash scripts/a-new-step.sh\n' + anchor),
                             encoding="utf-8", newline="\n")
            (source / "scripts/a-new-step.sh").write_text("#!/bin/sh\necho 'a step that needs its host'; exit 1\n",
                                                          encoding="utf-8", newline="\n")
            root = Path(directory) / "root"
            root.mkdir()
            binaries = full_gate_root(root, source)
            done = run_all(root, binaries, "ok", "0.20.2", root / "seen", root / "console")
            self.assertEqual(done.returncode, 0, f"SPEC a new step, no fixture edit\n{done.stdout}{done.stderr}")
            self.assertIn("=== a new step: exit 0", done.stdout)


# The Windows tier's cargo-guarded.sh: the compiler jobs of each build and clippy noted, then as BUILD says.
WINDOWS_BUILD = '''#!/bin/sh
case "$1" in build|clippy) echo "$1 $CARGO_BUILD_JOBS" >> "$BUILDS" ;; esac
case "$BUILD:$1:$CARGO_BUILD_JOBS" in
  memory-once:build:4|clippy-once:clippy:4) echo "memory allocation of 25427984 bytes failed" >&2; exit 101 ;;
  memory-twice:build:*) echo "  = note: LINK : fatal error LNK1102: out of memory" >&2; exit 101 ;;
  tree-fault:build:*) echo "error[E0308]: mismatched types" >&2
    echo '12 |     "memory allocation of 8 bytes failed"' >&2; exit 101 ;;
  guard-stops-tests:nextest:*) exit 75 ;;
esac
'''


class WindowsTier(unittest.TestCase):
    def test_what_the_host_cannot_answer_is_no_verdict_and_ends_the_check(self):
        # Spec (27 Dec 2026: two checks ran on for an hour each after they could pass no more, and one called a
        # compiler out of memory the tree's failure): out of memory, build and clippy go on with half the compiler jobs,
        # once; out of memory again, or stopped by the PC's guard in any step, the check ends there with 75, its
        # summary written. A fault of the tree, whatever source it quotes, is built once and stays one, and the
        # other steps still run.
        whole = ["W3C data", "build", "clippy", "test", "doc tests"]
        for how, code, compiled, ends in (("memory-once", 0, ["build 4", "build 2", "clippy 4"], None),
                                          ("clippy-once", 0, ["build 4", "clippy 4", "clippy 2"], None),
                                          ("memory-twice", 75, ["build 4", "build 2"], "build"),
                                          ("tree-fault", 1, ["build 4", "clippy 4"], None),
                                          ("guard-stops-tests", 75, ["build 4", "clippy 4"], "test")):
            with self.subTest(how), tempfile.TemporaryDirectory(prefix="nrese-windows-tier-") as directory:
                root = Path(directory)
                binaries = full_gate_root(root)
                shutil.copy(ROOT / "scripts/lib/gate-key.sh", root / "scripts/lib/gate-key.sh")
                (root / "scripts/cargo-guarded.sh").write_text(WINDOWS_BUILD, newline="\n")
                (root / "out").mkdir()
                done = run_all(root, binaries, "ok", "0.20.2", root / "seen", root / "console", tier="windows",
                               FLEET_OUT=(root / "out").as_posix(), CARGO_BUILD_JOBS="4", BUILD=how,
                               BUILDS=(root / "builds").as_posix())
                said = done.stdout + done.stderr
                self.assertEqual(done.returncode, code, f"SPEC no-verdict\n{said}")
                self.assertEqual((root / "builds").read_text().splitlines(), compiled, f"SPEC once-more\n{said}")
                steps = re.findall(r"(?m)^  \d+  (.+) \(\d+ s\)$", done.stdout.partition("=== summary")[2])
                if ends:
                    self.assertEqual(steps, whole[:whole.index(ends) + 1], f"SPEC ends-there\n{said}")
                else:
                    self.assertEqual(steps[:5] + steps[-1:], [*whole, "console tests"], f"SPEC goes-on\n{said}")
