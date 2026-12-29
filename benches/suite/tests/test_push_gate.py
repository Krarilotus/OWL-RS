"""The push gate (.githooks/pre-push, scripts/check.sh push, scripts/lib/fleet-gate.sh): a pushed
commit is gated on the fleet, by its own tree and the files of the pushed range, and only a verified
fleet result for exactly that tree lets it through. No verdict means no push: nothing runs here
instead. A push of deletions alone has no tree to gate. The merge check's Windows part
(scripts/check.sh windows, scripts/lib/windows-job.sh) is gated the same way, on a Windows host, and
a push to refactor/engine-v2 needs it too.

Run: python -m unittest discover -s benches/suite/tests -p test_push_gate.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
import zipfile

import isolation

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches" / "suite"))
from suitekit.lock import lock  # noqa: E402

READS = (".gitattributes", ".githooks/pre-push", "benches/fast/release_gate.py", "benches/hosts.toml",
         "benches/suite/suitekit/", "rust-toolchain.toml", "scripts/cargo-guarded.sh", "scripts/check.sh",
         "scripts/lib/*", "scripts/ratchet.py")

BASH = shutil.which("bash")
# Run from a git hook or inside a gate job, the caller's variables (git's own: isolation.inherit()
# drops them; the gate's, the fleet's, the thread counts, the Windows job's RUSTUP_AUTO_INSTALL)
# would make the gates these tests run behave as their caller does.
LEAKS = ("NRESE_", "FLEET_", "NEXTEST_", "CARGO_BUILD_", "CARGO_TARGET_DIR", "CARGO_ENCODED_RUSTFLAGS",
         "RUSTFLAGS", "RUST_TEST_THREADS", "RUSTUP_AUTO_INSTALL")
ZERO = "0" * 40
# The scripts a push runs, copied into each scratch repository (those that exist).
COPIED = (".githooks/pre-push", "scripts/check.sh", "scripts/cargo-guarded.sh", "scripts/lib/disk.sh",
          "scripts/lib/target-cpu.sh", "scripts/lib/remote.sh", "scripts/lib/gate-key.sh",
          "scripts/lib/fleet-gate.sh", "scripts/lib/fleet-job.sh", "scripts/lib/gate-tools.txt",
          "scripts/lib/gate-publish.sh", "rust-toolchain.toml",
          "scripts/lib/gate-record.py", "scripts/lib/windows-job.ps1", "scripts/lib/windows-job.sh",
          "scripts/lib/suite-python.sh", "scripts/lib/gate-node.sh", "scripts/lib/gate-nextest.sh", *isolation.NS_SH,
          "benches/suite/requirements.txt", "scripts/lib/gate-job.sh", "scripts/lib/private_terms.py",
          "benches/hosts.toml", "benches/suite/suitekit/hosts.py", "scripts/ratchet.py")
# The private overlay's [fleet] lists fleet-gate.sh reads (benches/suite/suitekit/hosts.py fleet).
FLEET_LISTS = """[fleet]
gate_unconfirmed = ["dev-host", "dev-host-wsl"]
gate_confirm = ["shared-host", "timed-host", "checks-host"]
gate_confirm_windows = ["win-host"]
"""
# A stand-in for the fleet's CLI: each submit keeps its job file; status, results and cancel as told. It knows
# its jobs as gate-1 only, not by the id each was given.
FLEET = """#!/bin/sh
answer() {
  tier=$(cat "$FAKE/tier" 2> /dev/null)
  if [ -d "$FAKE/$tier" ]; then echo "$FAKE/$tier"; else echo "$FAKE"; fi
}
case "$1" in
  submit) n=$(ls "$FAKE"/job-*.toml 2> /dev/null | wc -l)
    cp "$2" "$FAKE/job-$n.toml" || exit $?
    tier=push; grep -q windows-job.ps1 "$2" && tier=windows
    printf '%s\\n' "$tier" > "$FAKE/tier" || exit $?
    echo gate-1 ;;
  status) [ "$2" = gate-1 ] || { printf 'no job %s\\n  next: fleet status gate-0\\n' "$2" >&2; exit 1; }
    cat "$(answer)/status" ;;
  cancel) echo "$2" >> "$FAKE/cancelled" ;;
  results) echo "$(answer)/results" ;;
esac
"""
# A stand-in for rustc: the toolchain a gate's identity names.
RUSTC = """#!/bin/sh
[ "${1#+}" != "$1" ] && shift
[ "$1" = -vV ] && printf 'rustc 1.98.1\\nbinary: rustc\\ncommit-hash: abcdef1234567890\\nrelease: 1.98.1\\n'
exit 0
"""
# A stand-in for curl fetching a cargo-nextest release (get.nexte.st/<version>/<platform>): it copies
# STUB_ARCHIVE where -o says, or fails as curl does on a server's error where there is none.
CURL_ARCHIVE = ('#!/bin/sh\n[ -n "$STUB_ARCHIVE" ] || exit 22\n'
                'while [ $# -gt 1 ]; do [ "$1" != -o ] || out=$2; shift; done\n'
                'cp "$STUB_ARCHIVE" "$out"\n')
# A stand-in cargo's `cargo install ... --root R` (the pinned cargo-deny, scripts/lib/gate-job.sh): each call
# recorded in $SEEN.install, R/bin/cargo-deny left where it says, or nothing under DENY_INSTALL=fail.
INSTALL_DENY = ('if [ "$1" = install ]; then echo "$*" >> "$SEEN.install"; [ "${DENY_INSTALL:-}" != fail ] || exit 101\n'
                '  for a; do r=$a; done; mkdir -p "$r/bin" && printf "#!/bin/sh\\necho cargo-deny stand-in\\n" > "$r/bin/cargo-deny"\n'
                '  chmod +x "$r/bin/cargo-deny"; exit 0; fi\n')


def nextest_archives(root, runner):
    """RUNNER (a cargo-nextest stand-in's text) in two archives as get.nexte.st serves them: the first,
    which a tree pins by its sha256 and the executable's; the second holds that same executable and a
    file more, so only the archive's own sha256 tells it apart. Returns both, and the sha256 of the
    first and of the executable."""
    archives = []
    for which, members in (("pinned", {"cargo-nextest": runner}),
                           ("another", {"cargo-nextest": runner, "extra.txt": "not in the release\n"})):
        path = root / f"nextest-{which}.tar.gz"
        with tarfile.open(path, "w:gz") as tar:
            for name, body in members.items():
                member = tarfile.TarInfo(name)
                member.size, member.mode = len(body.encode()), 0o755
                tar.addfile(member, io.BytesIO(body.encode()))
        archives.append(path)
    return (*archives, hashlib.sha256(archives[0].read_bytes()).hexdigest(),
            hashlib.sha256(runner.encode()).hexdigest())


def pin_nextest(tools_txt, platform, archive_sum, exe_sum):
    """TOOLS_TXT (a tree's scripts/lib/gate-tools.txt) pinning PLATFORM's cargo-nextest archive and
    executable by these sha256; returns how many pins it changed."""
    text, pins = re.subn(rf"^(cargo-nextest-{platform} \S+) \S+ \S+$", rf"\g<1> {archive_sum} {exe_sum}",
                         tools_txt.read_text(), flags=re.M)
    tools_txt.write_text(text, newline="\n")
    return pins


class Repo(unittest.TestCase):
    """A scratch repository whose `origin` has refactor/engine-v2, the push scripts copied in, the
    fleet and rustc stood in for."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nrese-push-gate-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.fake = self.root / "fake"
        (self.fake / "bin").mkdir(parents=True)
        (self.fake / "results" / "out").mkdir(parents=True)
        for name, text in (("fleet", FLEET), ("bin/rustc", RUSTC)):
            (self.fake / name).write_text(text, newline="\n")
            (self.fake / name).chmod(0o755)
        gitconfig = self.root / "gitconfig"
        gitconfig.write_text("[user]\n\tname = t\n\temail = t@t\n[core]\n\tautocrlf = false\n"
                             "[init]\n\tdefaultBranch = main\n")
        # Its own git configuration in place of the suite's (identity, autocrlf, the default
        # branch); the hook it runs is the copied .githooks/pre-push, called by path.
        self.env = isolation.inherit(
            *LEAKS, git={"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": gitconfig.as_posix()},
            PATH=(self.fake / "bin").as_posix() + os.pathsep + os.environ.get("PATH", ""),
            FAKE=self.fake.as_posix(), NRESE_FLEET_BIN=(self.fake / "fleet").as_posix(),
            FLEET_OWNER="t3:test", NRESE_GATE_START_S="0", NRESE_GATE_POLL_S="0")
        policy = self.root / "empty-policy"
        policy.mkdir()
        # A push is refused where the overlay names no private term or no mark (scripts/lib/private_terms.py).
        (policy / "hosts.toml").write_text("[host.zzkeyzz]\n[fleet]\ngate_unconfirmed = []\n", encoding="utf-8")
        (policy / "publish-deny-added.txt").write_text("ZKNONE\n", encoding="utf-8")
        self.env["NRESE_BENCH_PRIVATE"] = policy.as_posix()
        self.origin = self.root / "origin.git"
        self.git(self.root, "init", "-q", "--bare", str(self.origin))
        self.repo = self.root / "repo"
        self.git(self.root, "init", "-q", str(self.repo))
        for rel in COPIED:
            if (ROOT / rel).exists():
                (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(ROOT / rel, self.repo / rel)
        for name in ("a.txt", "b.txt", "c.txt"):
            (self.repo / name).write_text(f"{name}\n", newline="\n")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", "base")
        self.git(self.repo, "remote", "add", "origin", self.origin.as_posix())
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        self.git(self.repo, "config", "nrese.buildHost", "fleet")
        self.base = self.git(self.repo, "rev-parse", "HEAD")

    def git(self, where, *args):
        return subprocess.run(["git", "-C", str(where), *args], check=True, capture_output=True, text=True,
                              env=self.env).stdout.strip()

    def commit(self, name, text):
        (self.repo / name).write_text(text, newline="\n")
        self.git(self.repo, "commit", "-q", "-am", f"change {name}")
        return self.git(self.repo, "rev-parse", "HEAD")

    def push(self, *lines):
        """The hook as git runs it for a push to origin: one line per ref on stdin, each ended by a
        bare LF as git ends it (bytes: a text-mode pipe on Windows would add CR)."""
        stdin = "".join(" ".join(line) + "\n" for line in lines).encode()
        done = subprocess.run([BASH, ".githooks/pre-push", "origin", self.origin.as_posix()], cwd=self.repo,
                              input=stdin, capture_output=True, env=self.env, timeout=120)
        return subprocess.CompletedProcess(done.args, done.returncode, done.stdout.decode(errors="replace"),
                                           done.stderr.decode(errors="replace"))

    def declared(self, commit="HEAD"):
        """The Python runtime COMMIT declares for the Windows tier's suite (gate_runtime) and the
        key's name of it (gate_python), or None where it declares none."""
        done = subprocess.run([BASH, "-c", '. scripts/lib/gate-key.sh && r=$(gate_runtime "$1") && printf "%s\\n" "$r"'
                               ' && gate_python "$r"', "-", commit], cwd=self.repo, capture_output=True, text=True,
                              env=self.env)
        if done.returncode:
            return None
        *runtime, name = done.stdout.rstrip("\n").split("\n")
        return "\n".join(runtime), name

    def fleet(self, state, tree=None, files=(), tier="push", runtime="declared", separate=False):
        """The fleet's answer: the job's state and, with TREE, a whole, consistent passing result
        of its gate (TIER) for TREE and FILES; a Windows one, as its job records it, under the
        Python runtime HEAD declares, if it declares one, or under RUNTIME (None: it states none)."""
        where = self.fake / tier if separate else self.fake
        out = where / "results" / "out"
        out.mkdir(parents=True, exist_ok=True)
        (where / "status").write_text(json.dumps({"state": state, "host": "shared-host"}))
        for name in ("gate.json", "attempt", "gate.log"):
            if (out / name).exists():
                (out / name).unlink()
        if tree is None:
            return
        listed = "".join(f"{f}\n" for f in files).encode()  # bytes: the list check.sh hashes has bare LFs
        list_hash = subprocess.run(["git", "hash-object", "--stdin"], input=listed, capture_output=True, cwd=self.repo,
                                   env=self.env, check=True).stdout.decode().strip()
        identity = subprocess.run([BASH, "-c", ". scripts/lib/gate-key.sh && gate_identity HEAD"], cwd=self.repo,
                                  capture_output=True, text=True, env=self.env).stdout.strip()
        record = {
            "tier": tier, "part": "rest", "tree": tree, "list_hash": list_hash, "identity": identity,
            "w3c_optional": False, "tracked_changes": "", "code": 0, "host": "shared-host", "cpu": "znver3",
            "job": "gate-1", "fleet_host": "shared-host", "attempt": "gate-1:0:1:1", "summary": True,
            "steps": [{"name": "fmt", "code": 0, "seconds": 1}]}
        declared = self.declared() if tier == "windows" else None
        if declared:
            record["identity"] = f"{identity} {declared[1]}"
            record["runtime"] = declared[0] if runtime == "declared" else runtime
        (out / "gate.json").write_text(json.dumps(record))
        (out / "attempt").write_text("gate-1:0:1:1\n")
        (out / "gate.log").write_text("=== summary\n  0  fmt (1 s)\n")

    def jobs(self):
        """(input rev, the gated tree, the files) of each job submitted, in order."""
        found = []
        for path in sorted(self.fake.glob("job-*.toml")):
            text = path.read_text()
            steps = json.loads(re.search(r"^steps = (.*)$", text, re.M).group(1))[0]
            rev = re.search(r'rev = "([0-9a-f]+)"', text).group(1)
            found.append((rev, steps[3], steps[steps.index("--") + 1:]))
        return found

    def tree(self, commit):
        return self.git(self.repo, "rev-parse", f"{commit}^{{tree}}")


class PushGate(Repo):
    """The hook and check.sh's push tier, end to end with the stand-in fleet."""

    def test_identity_uses_the_requested_commits_inputs(self):
        # Spec: IB0622-25e2: the identity of a pushed commit equals its own checkout's,
        # even when the pusher has different tools, requirements, compiler and flag code.
        compiler = self.fake / "bin/rustc"
        compiler.write_text('#!/bin/sh\ncase "$1" in\n+1.98.1) v=1.98.1;;\n'
                            '+1.99.0) v=1.99.0;;\n*) v=WRONG;;\nesac\n'
                            'printf "release: %s\\ncommit-hash: abcdef1234567890\\n" "$v"\n', newline="\n")
        compiler.chmod(0o755)

        def identity(rev):
            done = subprocess.run([BASH, "-c", '. scripts/lib/gate-key.sh && gate_identity "$1"', "-", rev],
                                  cwd=self.repo, env=self.env, capture_output=True, text=True, timeout=30)
            self.assertEqual(done.returncode, 0, done.stderr)
            return done.stdout.strip()

        previous = identity("HEAD")
        for path, text in (("scripts/lib/gate-tools.txt", "# changed tools\n"),
                           ("benches/suite/requirements.txt", "# changed requirements\n"),
                           ("rust-toolchain.toml", '[toolchain]\nchannel = "1.99.0"\n'),
                           ("scripts/lib/target-cpu.sh", 'export_target_cpu_rustflags() { export RUSTFLAGS="-C opt-level=1"; }\n')):
            with self.subTest(path=path):
                original = (self.repo / path).read_text()
                tip = self.commit(path, text if path.endswith((".toml", ".sh")) else original + text)
                own = identity("HEAD")
                self.git(self.repo, "checkout", "-q", "--detach", f"{tip}^")
                self.assertEqual(identity(tip), own, f"SPEC identity reads {path} from the pushed commit")
                self.assertNotEqual(own, previous, f"SPEC identity distinguishes changed {path}")
                if path.endswith(".toml"):
                    self.assertIn("rustc-1.99.0-", own)
                self.git(self.repo, "checkout", "-q", "--detach", tip)
                previous = own

    def private_name(self):
        """An overlay whose one private name is zznamezz."""
        overlay = self.root / "overlay"
        overlay.mkdir()
        (overlay / "publish-deny-added.txt").write_text("ZKNONE\n", newline="\n")
        (overlay / "hosts.toml").write_text('[host.zzkeyzz]\nhostname = "zznamezz"\n[fleet]\ngate_unconfirmed = []\n',
                                            newline="\n")
        self.env["NRESE_BENCH_PRIVATE"] = overlay.as_posix()

    def test_a_private_host_name_stops_the_push_before_the_fleet(self):
        # Spec (22 Nov: the private-terms rule, scripts/check.sh private_terms, read on the pusher's machine
        # before the fleet's tier): a private host name in a pushed commit's message stops the push, no job sent.
        self.private_name()
        (self.repo / "a.txt").write_text("changed\n", newline="\n")
        self.git(self.repo, "commit", "-q", "-am", "runs on zznamezz")
        tip = self.git(self.repo, "rev-parse", "HEAD")
        self.fleet("pending")  # a job that is sent is refused at once: no verdict
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual(sorted(self.fake.glob("job-*.toml")), [],
                         f"SPEC push-private-terms: no job is sent:\n{done.stdout}{done.stderr}")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("message matches", done.stdout)
        self.assertNotIn("zznamezz", done.stdout + done.stderr)

    def line_then(self, *texts):
        """refactor/engine-v2, here and on origin, with an old commit that names zznamezz and a clean one after it;
        then a commit of a.txt with each of TEXTS here alone. The ids of the old one, the line's head and those.
        The base names origin as the project's own repository (Cargo.toml)."""
        self.base = self.add("Cargo.toml", f'[workspace.package]\nrepository = "{self.origin.as_posix()}"\n')
        ids = [self.commit("b.txt", "runs on zznamezz\n"), self.commit("b.txt", "runs on a host\n")]
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        return ids + [self.commit("a.txt", text) for text in texts]

    def names_check(self, tip, ref="refs/heads/main", push=None):
        """A push of TIP to REF from the base (PUSH: made otherwise): the files of the gate the names check let it
        go on to, or None where it was refused; and what it said, which is never the name."""
        self.fleet("pending")
        before = len(self.jobs())
        done = push() if push else self.push(("refs/heads/x", tip, ref, self.base))
        said = done.stdout + done.stderr
        self.assertNotIn("zznamezz", said, "SPEC names-range: the name itself is printed")
        self.assertEqual("private terms: refused" in said, len(self.jobs()) == before, said)
        self.assertNotEqual(done.returncode, 0, f"SPEC names-range: the push isn't stopped\n{said}")  # no verdict here
        return (self.jobs()[before][2] if len(self.jobs()) > before else None), said

    def test_a_push_to_main_is_read_for_what_the_remotes_line_doesnt_show_yet(self):
        # Spec (23 Dec 2026: the check for private names reads what a push newly publishes): a push to main leaves
        # out the commits the remote it goes to holds on its refactor/engine-v2 now. The gate's files stay the whole
        # range's. A new commit's lines and message are read, and a merge's own line though both its parents are
        # there. A package's branch is read as ever, whatever the line holds.
        self.private_name()
        old, line, clean, named = self.line_then("a changed\n", "on zznamezz\n")
        files, said = self.names_check(clean)
        self.assertEqual(files, ["a.txt", "b.txt"], f"SPEC names-range: what the line shows refuses the push\n{said}")
        files, said = self.names_check(named)
        self.assertEqual((files, named[:9] in said, old[:9] in said), (None, True, False), f"SPEC names-range: new\n{said}")
        self.git(self.repo, "checkout", "-q", "--detach", clean)
        self.git(self.repo, "commit", "-q", "--allow-empty", "-m", "for zznamezz")
        self.assertIsNone(self.names_check(self.git(self.repo, "rev-parse", "HEAD"))[0], "SPEC names-range: a new message")
        self.git(self.repo, "checkout", "-q", "--detach", old)
        side = self.commit("c.txt", "c changed\n")
        self.git(self.repo, "checkout", "-q", "--detach", line)
        self.git(self.repo, "merge", "-q", "--no-ff", "--no-commit", side)
        (self.repo / "c.txt").write_text("c on zznamezz\n", newline="\n")
        self.git(self.repo, "commit", "-q", "-am", "a merge")
        merge = self.git(self.repo, "rev-parse", "HEAD")
        both = self.git(self.repo, "commit-tree", f"{line}^{{tree}}", "-p", line, "-p", side, "-m", "the line")
        self.git(self.repo, "push", "-q", "origin", f"{both}:refs/heads/refactor/engine-v2")
        files, said = self.names_check(merge)
        self.assertEqual((files, merge[:9] in said, old[:9] in said), (None, True, False), f"SPEC names-range: a merge\n{said}")
        self.assertIsNone(self.names_check(clean, "refs/heads/pkg/x")[0], "SPEC names-range: a package's branch")

    def test_only_the_remotes_own_answer_leaves_commits_out(self):
        # Spec (as above): no local branch, remote-tracking ref or replace ref stands for it, and with no answer every
        # commit is read, and the check says so: no remote named, a URL Git rewrites for the read, a commit that isn't
        # here, no such branch there. Nor does another repository's answer count, whatever its line holds: only the
        # project's own, by the manifest committed, is known to be read and written at one address, with its whole
        # history.
        self.private_name()
        old, line, clean = self.line_then("a changed\n")
        by_hand = lambda **env: subprocess.run([BASH, "scripts/check.sh", "push"], cwd=self.repo, capture_output=True, text=True,
                                         env={**self.env, "NRESE_PUSH_REF": "refs/heads/main", "NRESE_PUSH_BASE": self.base, **env},
                                         timeout=120, stdin=subprocess.DEVNULL)
        other = self.root / "other.git"
        self.git(self.root, "init", "-q", "--bare", str(other))
        self.git(self.repo, "push", "-q", str(other), f"{line}:refs/heads/refactor/engine-v2")
        hidden = self.git(self.origin, "-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", f"{line}^{{tree}}", "-p", line, "-m", "x")
        rewrite = f"url.{other.as_posix()}.insteadOf"
        for name, spoil, push, known in (
                ("no remote named", lambda: None, by_hand, False),
                ("another repository", lambda: None, lambda: by_hand(NRESE_PUSH_REMOTE=other.as_posix()), False),
                ("another one the manifest names on disk alone", lambda: (self.repo / "Cargo.toml").write_text(
                    f'[workspace.package]\nrepository = "{other.as_posix()}"\n'),
                 lambda: by_hand(NRESE_PUSH_REMOTE=other.as_posix()), False),
                ("a commit that isn't here", lambda: self.git(self.origin, "update-ref", "refs/heads/refactor/engine-v2", hidden), None, False),
                ("a rewritten URL", lambda: self.git(self.repo, "config", rewrite, self.origin.as_posix()), None, False),
                ("no such branch there", lambda: (self.git(self.repo, "config", "--unset", rewrite),
                                                  self.git(self.origin, "update-ref", "-d", "refs/heads/refactor/engine-v2")), None, False),
                ("only refs here hold it", lambda: (self.git(self.origin, "update-ref", "refs/heads/refactor/engine-v2", self.base),
                                                    self.git(self.repo, "update-ref", "refs/remotes/origin/refactor/engine-v2", clean),
                                                    self.git(self.repo, "update-ref", "refs/heads/refactor/engine-v2", clean)), None, True),
                ("a replace ref", lambda: self.git(self.repo, "replace", "--graft", self.base, clean), None, True)):
            with self.subTest(name):
                spoil()
                files, said = self.names_check(clean, push=push)
                self.assertEqual((files, old[:9] in said, "every commit is read" in said), (None, True, not known),
                                 f"SPEC names-range: {name}\n{said}")

    def test_which_address_is_the_projects_own(self):
        # Spec (as above): the one the committed Cargo.toml's [workspace.package] repository names, as it is, with .git,
        # or an https one's ssh form; compared whole. None named, two named or no file: no address is.
        named = '[workspace.package]\nrepository = "https://forge.example/team/thing"\n'
        own = ("https://forge.example/team/thing", "https://forge.example/team/thing.git", "git@forge.example:team/thing.git")
        others = ("https://forge.example/team/thing/", "https://forge.example/Team/thing", "http://forge.example/team/thing",
                  "git@forge.example:team/thing", "ssh://git@forge.example/team/thing.git", "git@other.example:team/thing.git",
                  "https://forge.example/team/thing.git.git", "x https://forge.example/team/thing", "")
        for text, wanted in ((named, own), (named + named.split("\n", 1)[1], ()), ("[workspace.package]\n", ()),
                             (named.replace("workspace.", ""), ()), (None, ())):
            self.git(self.repo, "rm", "-q", "Cargo.toml") if text is None else self.add("Cargo.toml", text)
            self.git(self.repo, "commit", "-q", "--allow-empty", "-m", "the manifest")
            done = subprocess.run([BASH, "-c", 'type -P python > /dev/null || python() { python3 "$@"; }  # as check.sh has it\n'
                                   '. scripts/lib/gate-key.sh; for url; do own_repository "$url" && echo "$url"; done; exit 0',
                                   "-", *own, *others], cwd=self.repo, capture_output=True, text=True, env=self.env, timeout=60)
            self.assertEqual((tuple(done.stdout.splitlines()), done.returncode), (wanted, 0), f"SPEC own-address: {text!r}\n{done.stderr}")

    def test_growth_without_a_reason_stops_the_push_before_the_fleet(self):
        # Spec (scripts/ratchet.py, its own contract test_ratchet.py): asked on the pusher's machine, before any job.
        self.fleet("pending")
        for name, text, jobs in (("crates/a/src/a.rs", "#[allow(dead_code)]\nfn f() {}\n", 0),
                                 ("scripts/ratchet/a.tsv", "lint-exceptions\t+1\tthe reader needs it\n", 1)):
            tip = self.add(name, text)
            done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
            self.assertEqual((done.returncode != 0, len(self.jobs())), (True, jobs),
                             f"SPEC ratchet: {name}\n{done.stdout}{done.stderr}")
            self.assertEqual("lint-exceptions\t+1\t<why>" in done.stdout, not jobs, done.stdout)

    def test_only_a_push_with_a_landing_ref_and_a_given_base_is_walked_as_a_landing(self):
        # Spec (as above): a package that merged the line into itself, run by hand with the landing ref alone, is
        # judged as a package and goes on to the fleet; with a base given too it is a landing, to be rebuilt on the
        # line. The quick check lands nothing: always a package.
        self.git(self.repo, "checkout", "-q", "--detach", self.base)
        moved = self.commit("c.txt", "the line moved\n")
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        self.git(self.repo, "checkout", "-q", "--detach", self.base)
        self.commit("a.txt", "a changed\n")
        self.git(self.repo, "merge", "-q", "--no-ff", "-m", "the line", moved)
        self.fleet("pending")
        ref = {"NRESE_PUSH_REF": "refs/heads/refactor/engine-v2"}
        for mode, given, jobs in (("push", {}, 1), ("push", {"NRESE_PUSH_BASE": moved}, 1),
                                  ("quick", {"NRESE_PUSH_BASE": moved}, 2)):
            with self.subTest(mode=mode, given=bool(given)):
                done = subprocess.run([BASH, "scripts/check.sh", mode], cwd=self.repo, capture_output=True, text=True,
                                      env={**self.env, **ref, **given}, timeout=120, stdin=subprocess.DEVNULL)
                walked = mode == "push" and bool(given)
                self.assertEqual((done.returncode, len(self.jobs()), "rebuild on the line" in done.stdout),
                                 (2 if walked else 75, jobs, walked), f"SPEC landing\n{done.stdout}{done.stderr}")

    def test_fake_submit_refuses_a_job_it_cannot_copy(self):
        # Spec: D16-150: the fleet fake cannot acknowledge a submission it lost.
        done = subprocess.run([BASH, str(self.fake / "fleet"), "submit", "missing.toml"],
                              cwd=self.repo, env=self.env, capture_output=True, text=True, timeout=30)
        self.assertNotEqual(done.returncode, 0, f"SPEC faithful fake: {done.stdout}{done.stderr}")
        self.assertEqual(done.stdout, "", "SPEC faithful fake: no success id for a lost job")

    def test_deletions_alone_need_no_gate(self):
        """A push that only deletes refs has no tree to gate: the hook lets it through and asks
        nothing of the fleet (I9: the remote deletion of a plan branch was refused on 25 Oct)."""
        env_owner = self.env.pop("FLEET_OWNER")
        done = self.push(("(delete)", ZERO, "refs/heads/plan/old", self.base))
        self.env["FLEET_OWNER"] = env_owner
        self.assertEqual((done.returncode, self.jobs()), (0, []), f"SPEC deletions: {done.stderr}")

    def test_no_fleet_verdict_no_push(self):
        """When no fleet host starts the gate in time, the push is refused: the job is cancelled
        and nothing runs here instead (no local fallback)."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual((done.returncode != 0, len(self.jobs()), (self.fake / "cancelled").exists()),
                         (True, 1, True), f"SPEC no-verdict: the fleet wasn't asked, or the push went\n{done.stderr}")
        self.assertNotIn("=== fmt", done.stdout + done.stderr, "a tier ran here")

    def test_a_new_branch_is_based_on_what_the_remote_has(self):
        # Spec (the master, 22 Nov 04:40, the private-terms base finding): a new branch's base is its merge base with
        # refactor/engine-v2 as the remote has it now; a local copy that differs is refused before the fleet is asked
        # ("fetch first").
        self.git(self.repo, "update-ref", "refs/remotes/origin/refactor/engine-v2", self.commit("b.txt", "b\n"))
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual((done.returncode != 0, self.jobs()), (True, []),
                         f"SPEC push-base: a stale engine-v2 is refused before the fleet\n{done.stderr}")
        self.assertIn("fetch first", done.stderr)

    def merged(self):
        """A package published with a.txt changed, which then took in the line (its c.txt moved):
        its published head and the new one."""
        self.git(self.repo, "checkout", "-q", "--detach", self.base)
        line = self.commit("c.txt", "the line moved\n")
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        self.git(self.repo, "checkout", "-q", "--detach", self.base)
        published = self.commit("a.txt", "a changed\n")
        self.git(self.repo, "merge", "-q", "--no-ff", "-m", "the line", line)
        return published, self.git(self.repo, "rev-parse", "HEAD")

    def test_a_package_that_took_in_the_line_is_gated_on_its_own_files(self):
        # Spec (23 Dec 2026): once a package took in the line, its push is gated on what it changes against the line,
        # as its landing is, not on the line's files too; so the pass of its tier run by hand serves the push.
        published, tip = self.merged()
        self.fleet("done", self.tree(tip), ["a.txt"])
        by_hand = subprocess.run([BASH, "scripts/check.sh", "push"], cwd=self.repo, capture_output=True, text=True,
                                 env=self.env, timeout=120, stdin=subprocess.DEVNULL)
        self.assertEqual((by_hand.returncode, [files for _, _, files in self.jobs()]), (0, [["a.txt"]]), by_hand.stderr)
        self.fleet("pending")
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", published))
        self.assertEqual((done.returncode, len(self.jobs())), (0, 1), f"SPEC merged-line\n{done.stdout}{done.stderr}")

    def test_only_a_package_and_a_line_that_answers_narrow_the_range(self):
        # Spec (as above): a push that lands, on the line or a release branch, or goes to main keeps the range from
        # what the remote has; so does a package's where the remote's line can't be told.
        published, tip = self.merged()
        self.fleet("pending")
        refs = ("refactor/engine-v2", "release/v9", "main", "pkg/x")
        for ref in refs:
            if ref == "pkg/x":
                self.git(self.origin, "update-ref", "-d", "refs/heads/refactor/engine-v2")
            self.push(("refs/heads/x", tip, f"refs/heads/{ref}", published))
        self.assertEqual([files for _, _, files in self.jobs()], [["c.txt"]] * len(refs), "SPEC merged-line: narrowed")

    def test_no_replace_ref_or_graft_moves_the_line_for_a_package(self):
        # Spec (as above): the commits as stored. One that made the line, moved on since, seem to hold the pushed
        # commit would leave its files out.
        published, tip = self.merged()
        self.git(self.repo, "checkout", "-q", "--detach", f"{tip}^2")
        line = self.commit("b.txt", "the line moved on\n")
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        (self.repo / ".git/info").mkdir(exist_ok=True)
        self.fleet("pending")
        for spoil in (lambda: self.git(self.repo, "replace", "--graft", line, tip),
                      lambda: (self.git(self.repo, "replace", "-d", line),
                               self.git(self.repo, "replace", f"{tip}^2", tip)),
                      lambda: (self.git(self.repo, "replace", "-d", f"{tip}^2"),
                               (self.repo / ".git/info/grafts").write_text(f"{line} {tip}\n", newline="\n"))):
            spoil()
            self.push(("refs/heads/x", tip, "refs/heads/pkg/x", published))
        self.assertEqual([files for _, _, files in self.jobs()], [["a.txt"]] * 3, "SPEC merged-line: the stored commits")

    def test_only_the_push_urls_own_branch_answers(self):
        # Spec (as above): the answer is refactor/engine-v2's own row from the URL the push goes to; a longer ref
        # that ends in that name, or a URL Git rewrites for the read, answers nothing (no base, no job).
        stale = self.commit("b.txt", "b\n")
        tip = self.commit("a.txt", "a changed\n")
        other = (self.root / "other.git").as_posix()
        self.git(self.root, "init", "-q", "--bare", other)
        self.git(self.repo, "push", "-q", other, f"{stale}:refs/heads/refactor/engine-v2")
        self.fleet("pending")
        longer = f"{stale}:refs/heads/x/refs/heads/refactor/engine-v2"
        for name, spoil in (
                ("a longer ref with that name's ending",
                 lambda: self.git(self.repo, "push", "-q", "origin", longer, ":refs/heads/refactor/engine-v2")),
                ("a URL Git rewrites for the read",
                 lambda: self.git(self.repo, "config", f"url.{other}.insteadOf", self.origin.as_posix()))):
            with self.subTest(name):
                spoil()  # then the copy here holds what the wrong row says (a deleting push drops it)
                self.git(self.repo, "update-ref", "refs/remotes/origin/refactor/engine-v2", stale)
                done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
                self.assertEqual((done.returncode != 0, self.jobs()), (True, []), f"SPEC push-base\n{done.stderr}")
                self.assertIn("couldn't be asked", done.stderr)

    def test_a_replace_ref_doesnt_move_a_new_branchs_base(self):
        # Spec (as above): the base is read with no replace ref, which could make engine-v2 seem to descend from an
        # unpublished commit and so leave that commit out of the gated range.
        self.fleet("pending")
        self.git(self.repo, "checkout", "-q", "-b", "next", self.base)
        moved = self.commit("c.txt", "c moved\n")
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        self.git(self.repo, "checkout", "-q", "--detach", self.base)
        unpublished = self.commit("a.txt", "unpublished\n")
        tip = self.commit("b.txt", "tip\n")
        self.git(self.repo, "replace", "--graft", moved, unpublished)  # engine-v2 seems to descend from it
        done = self.push(("refs/heads/pkg/y", tip, "refs/heads/pkg/y", ZERO))
        self.assertEqual([files for _, _, files in self.jobs()], [["a.txt", "b.txt"]],
                         f"SPEC push-base: a replace ref doesn't move the base\n{done.stderr}")

    def test_a_push_to_engine_v2_is_a_merge_gate_and_a_packages_isnt(self):
        """The hook names the ref each commit goes to: the push tier of refactor/engine-v2's is a merge
        gate on the fleet, a package's isn't (31 Oct 2026)."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.push(("refs/heads/v2", tip, "refs/heads/refactor/engine-v2", self.base))
        classes = [re.findall(r"^priority_class = .*$", path.read_text(), re.M)
                   for path in sorted(self.fake.glob("job-*.toml"))]
        self.assertEqual(classes, [[], ['priority_class = "merge-gate"']], "SPEC merge-gate: by the hook")

    def test_the_hook_tells_both_tiers_their_ref(self):
        """PR #69: one predicate for both tiers. The hook tells each ref's push tier, and
        refactor/engine-v2's Windows check, the ref the commit goes to, over whatever the pusher's
        environment holds: a package's push beside engine-v2's stays unclassed, and engine-v2's
        Windows check is a merge gate with nothing in the environment too."""
        gate = 'priority_class = "merge-gate"'
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"], separate=True)
        self.fleet("done", self.tree(tip), tier="windows", separate=True)
        self.env["NRESE_PUSH_REF"] = "refs/heads/refactor/engine-v2"  # left in the pusher's environment
        first = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO),
                          ("refs/heads/v2", tip, "refs/heads/refactor/engine-v2", self.base))
        del self.env["NRESE_PUSH_REF"]
        tip = self.commit("b.txt", "b changed\n")
        self.fleet("done", self.tree(tip), ["a.txt", "b.txt"], separate=True)
        self.fleet("done", self.tree(tip), tier="windows", separate=True)
        second = self.push(("refs/heads/v2", tip, "refs/heads/refactor/engine-v2", self.base))
        diagnostics = "\n".join(f"hook {i}: rc={d.returncode}\nstdout:\n{d.stdout}\nstderr:\n{d.stderr}"
                                for i, d in enumerate((first, second), 1))
        self.assertEqual([first.returncode, second.returncode], [0, 0], diagnostics)
        jobs = [("windows" if "windows-job.ps1" in path.read_text() else "push",
                 re.findall(r"^priority_class = .*$", path.read_text(), re.M))
                for path in sorted(self.fake.glob("job-*.toml"))]
        # The package's push tier; engine-v2's passed before for this tree, then its Windows check;
        # the next push's two.
        self.assertEqual(jobs, [("push", []), ("windows", [gate]), ("push", [gate]), ("windows", [gate])],
                         "SPEC merge-gate: by the hook, each check told its own ref\n" + diagnostics)

    def test_a_build_host_variable_in_the_pushers_environment_changes_nothing(self):
        """NRESE_ON_BUILD_HOST, the gate's own mark for a run on a build host, in the pusher's
        environment doesn't open a push: it is gated on the fleet as any push, and with no verdict
        it is refused, with no tier run here (the push went through on an
        empty file list, fmt alone)."""
        cargo = self.fake / "bin" / "cargo"  # a formatted tree's `cargo fmt --check`: the empty tier passes
        cargo.write_text("#!/bin/sh\nexit 0\n", newline="\n")
        cargo.chmod(0o755)
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        self.env["NRESE_ON_BUILD_HOST"] = "1"
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual((done.returncode != 0, len(self.jobs()), "=== fmt" in done.stdout + done.stderr),
                         (True, 1, False), "SPEC build-host-env: the push skipped the fleet gate, or a tier ran here\n"
                                           f"{done.stdout}{done.stderr}")

    def test_a_verified_fleet_result_for_the_tree_lets_the_push_through(self):
        """A whole, consistent passing result of the fleet's gate for exactly the pushed tree and
        files lets the push through and is remembered: the next push of that tree needs no job."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"])
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual(done.returncode, 0, f"SPEC verified: a verified pass didn't let the push through\n"
                                             f"{done.stderr}")
        self.fleet("pending")
        again = self.push(("refs/heads/pkg/y", tip, "refs/heads/pkg/y", ZERO))
        self.assertEqual((again.returncode, len(self.jobs())), (0, 1), f"SPEC verified: not remembered\n{again.stderr}")

    def test_a_pass_counts_only_for_the_pushed_tree(self):
        """A pass for one tree never lets another through: a tip with another tree is gated on
        its own, and a fleet result for the earlier tree doesn't count for it."""
        first = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(first), ["a.txt"])
        done = self.push(("refs/heads/pkg/x", first, "refs/heads/pkg/x", ZERO))
        self.assertEqual(done.returncode, 0, f"SPEC verified: {done.stderr}")
        second = self.commit("b.txt", "b changed\n")
        done = self.push(("refs/heads/pkg/x", second, "refs/heads/pkg/x", first))
        self.assertNotEqual(done.returncode, 0, f"SPEC pushed-tree: a tree passed on another's result\n{done.stderr}")
        self.assertEqual([tree for _, tree, _ in self.jobs()], [self.tree(first), self.tree(second)])

    def add(self, name, text):
        """A commit adding NAME (or changing it) with TEXT; its id."""
        (self.repo / name).parent.mkdir(parents=True, exist_ok=True)
        (self.repo / name).write_text(text, newline="\n")
        self.git(self.repo, "add", name)
        self.git(self.repo, "commit", "-q", "-m", f"add {name}")
        return self.git(self.repo, "rev-parse", "HEAD")

    def test_a_pass_on_more_files_covers_a_narrower_push_of_its_tree(self):
        """Spec (21 Nov 2026): a pass of the same commit whose recorded file list contains the
        pushed range's files, its other files reaching no crate, lets the push through with no job:
        those files only add steps of their own (test_push_tier_monotone.py). The second of two
        approved branches, gated on top of the first, lands on that pass once the first has landed."""
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        self.fleet("done", self.tree(tip), ["a.txt", "b.txt"])
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual(done.returncode, 0, f"SPEC verified: {done.stderr}")
        self.fleet("pending")
        narrower = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", first))
        self.assertEqual((narrower.returncode, len(self.jobs())), (0, 1),
                         f"SPEC covering-pass: the pass on [a.txt, b.txt] didn't cover [b.txt]\n{narrower.stderr}")

    def test_a_pass_on_fewer_or_other_files_covers_nothing_more(self):
        """A pass covers only files its list holds: a push of its tree whose range has a file it
        didn't hold is gated on its own (here refused: no verdict)."""
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        self.fleet("done", self.tree(tip), ["b.txt"])
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", first))
        self.assertEqual(done.returncode, 0, f"SPEC verified: {done.stderr}")
        self.fleet("pending")
        wider = self.push(("refs/heads/pkg/y", tip, "refs/heads/pkg/y", ZERO))
        self.assertEqual((wider.returncode != 0, len(self.jobs())), (True, 2),
                         f"SPEC covering-pass: a pass on [b.txt] let [a.txt, b.txt] through\n{wider.stderr}")

    def test_a_pass_on_more_files_covers_only_its_own_tree(self):
        """A pass on more files never covers another tree: a later tip whose range's files the pass
        held is still gated on its own."""
        self.commit("a.txt", "a changed\n")
        second = self.commit("b.txt", "b changed\n")
        self.fleet("done", self.tree(second), ["a.txt", "b.txt"])
        done = self.push(("refs/heads/pkg/x", second, "refs/heads/pkg/x", ZERO))
        self.assertEqual(done.returncode, 0, f"SPEC verified: {done.stderr}")
        third = self.commit("b.txt", "b changed again\n")
        self.fleet("pending")
        later = self.push(("refs/heads/pkg/x", third, "refs/heads/pkg/x", second))
        self.assertEqual((later.returncode != 0, [tree for _, tree, _ in self.jobs()]),
                         (True, [self.tree(second), self.tree(third)]),
                         f"SPEC covering-pass: another tree passed on a wider list's pass\n{later.stderr}")

    def test_a_pass_whose_other_files_reach_a_crate_covers_nothing_narrower(self):
        """Review r1 (21 Nov 2026): cargo resolves features across the crates one run selects, so a
        run over more crates isn't the same check of each; and a workspace-wide file selects every
        crate. A pass whose files beyond the push's reach a crate (under crates/, or workspace-wide)
        doesn't cover it: the push is gated on its own (here refused: no verdict)."""
        cases = (("crates/alpha/src/a.rs", "b.txt"), ("Cargo.lock", "c.txt"))
        for n, (other, own) in enumerate(cases):
            with self.subTest(other=other):
                # Each case's range starts where the last one's commits end, whatever its outcome.
                start = self.git(self.repo, "rev-parse", "HEAD")
                for job in self.fake.glob("job-*.toml"):
                    job.unlink()
                first = self.add(other, f"{other} changed\n")
                tip = self.commit(own, f"{own} changed\n")
                self.fleet("done", self.tree(tip), sorted([other, own]))
                done = self.push((f"refs/heads/pkg/x{n}", tip, f"refs/heads/pkg/x{n}", start))
                self.assertEqual(done.returncode, 0, f"SPEC verified: {done.stderr}")
                self.fleet("pending")
                narrower = self.push((f"refs/heads/pkg/x{n}", tip, f"refs/heads/pkg/x{n}", first))
                self.assertEqual((narrower.returncode != 0, len(self.jobs())), (True, 2),
                                 f"SPEC covering-crates: a pass whose {other} reaches a crate covered "
                                 f"[{own}]\n{narrower.stderr}")

    def test_a_pass_covers_only_its_own_commit(self):
        """Review r1 (21 Nov 2026): the fleet checks out the commit, and its runner is the
        commit's own. Another commit with the same tree and a narrower range isn't
        covered by the pass: it is gated on its own (here refused: no verdict)."""
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        self.fleet("done", self.tree(tip), ["a.txt", "b.txt"])
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.assertEqual(done.returncode, 0, f"SPEC verified: {done.stderr}")
        twin = self.git(self.repo, "commit-tree", self.tree(tip), "-p", first, "-m", "the same tree again")
        self.fleet("pending")
        again = self.push(("refs/heads/pkg/y", twin, "refs/heads/pkg/y", first))
        self.assertEqual((again.returncode != 0, [rev for rev, _, _ in self.jobs()]), (True, [tip, twin]),
                         f"SPEC covering-commit: another commit of the tree passed on the pass\n{again.stderr}")

    def test_a_record_without_its_provenance_covers_nothing(self):
        """Review r1 (21 Nov 2026): a line in the pass file that is a bare key, with no record of
        where it ran, is no pass, though its file list is kept: the push is gated on its own."""
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        kept = subprocess.run(["git", "hash-object", "-w", "--stdin"], input=b"a.txt\nb.txt\n", capture_output=True,
                              cwd=self.repo, env=self.env, check=True).stdout.decode().strip()
        identity = subprocess.run([BASH, "-c", ". scripts/lib/gate-key.sh && gate_identity HEAD"], cwd=self.repo,
                                  capture_output=True, text=True, env=self.env).stdout.strip()
        common = Path(self.git(self.repo, "rev-parse", "--absolute-git-dir"))
        (common / "nrese-gate-passed").write_text(f"push {self.tree(tip)} {kept} {identity} fleet\n", newline="\n")
        self.fleet("pending")
        done = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", first))
        self.assertEqual((done.returncode != 0, len(self.jobs())), (True, 1),
                         f"SPEC covering-record: a bare key covered the push\n{done.stderr}")

    def test_the_files_come_from_the_pushed_range(self):
        """The gate is told the files of the pushed range, from where the remote has the branch
        (or, new there, where it left refactor/engine-v2) to the pushed commit: not the last commit's
        alone, nor what the work tree holds besides. It gates that commit itself."""
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        (self.repo / "c.txt").write_text("c, not committed\n", newline="\n")
        (self.repo / "d.txt").write_text("d, untracked\n", newline="\n")
        self.fleet("pending")
        self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", first))
        self.assertEqual(self.jobs(), [(tip, self.tree(tip), ["a.txt", "b.txt"]), (tip, self.tree(tip), ["b.txt"])],
                         "SPEC pushed-range: the gate wasn't told the pushed range's files, for the pushed commit")

    @unittest.skipUnless(shutil.which("flock"), "the gate job runs on Linux fleet hosts (flock)")
    def test_a_range_too_long_for_a_request_is_listed_on_the_host_as_here(self):
        """The fleet refuses a request over 64 KB, and a range's file list can be longer (a release
        merge's listed 2,057 paths, 95 KB). Then the request names the range instead, and its step
        makes the list on the host and hands gate-job.sh the list check.sh hashed here, whatever the
        host's git configuration."""
        # 69,000 bytes of paths, one outside ASCII: listed as it is, never quoted (a contract's read
        # matches the path, review r1 of pkg/contracts-by-reads, 22 Nov 2026).
        names = [f"many/{n:04}-{'x' * 100}.txt" for n in range(600)] + ["many/über.txt"]
        for name in names:
            (self.repo / name).parent.mkdir(exist_ok=True)
            (self.repo / name).write_text(f"{name}\n", newline="\n")
        # A rename: listed by both its names, as what was read from where it left changed too (the same review).
        self.git(self.repo, "mv", "a.txt", "many/a.txt")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", "many")
        tip = self.git(self.repo, "rev-parse", "HEAD")
        self.fleet("pending")
        # The pusher's own order for diffs, the rename's new name first, where git's order has it near the
        # end: the list is in git's order still, as the host makes it (review r2 of pkg/contracts-by-reads,
        # 22 Nov 2026).
        (self.root / "pusher-order").write_text("many/a.txt\n")
        self.git(self.repo, "config", "diff.orderFile", "../pusher-order")
        self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", ZERO))
        request = (self.fake / "job-0.toml").read_text()
        self.assertLess(len(request.encode()), 64 * 1024, "SPEC long-range: the request is over the fleet's limit")
        listed = "".join(f"{name}\n" for name in sorted([*names, "a.txt", "many/a.txt"])).encode()
        want = subprocess.run(["git", "hash-object", "--stdin"], input=listed, capture_output=True, check=True,
                              env=self.env).stdout.decode().strip()
        step = json.loads(re.search(r"^steps = (.*)$", request, re.M).group(1))[0]
        # The host: a git configured otherwise, the real gate-job.sh, no C compiler (its first check
        # after the list's: exit 3, no verdict). gate-job.sh says why on its output, stderr included.
        host, order = self.root / "host-gitconfig", self.root / "host-order"
        order.write_text("many/a.txt\n")  # the rename first, where git's order has it last
        # orderFile relative to the work tree's top: no temporary path in the config to quote.
        host.write_text("[diff]\n\trenames = true\n\trenameLimit = 1\n\torderFile = ../host-order\n"
                        "[core]\n\tquotePath = true\n")
        shutil.copy(ROOT / "scripts/lib/gate-job.sh", self.repo / "scripts/lib/gate-job.sh")
        out, cache = self.root / "out", self.root / "cache"
        out.mkdir()
        done = subprocess.run([BASH, *step[1:]], cwd=self.repo, capture_output=True, text=True, timeout=120,
                              env={**self.env, "GIT_CONFIG_GLOBAL": host.as_posix(), "FLEET_OUT": str(out),
                                   "NRESE_GATE_CACHE": str(cache), "HOME": str(self.root),
                                   "NRESE_GATE_CC": "no-such-cc", "FLEET_JOB": "gate-1", "FLEET_STEP": "1"})
        self.assertIn("no C compiler", done.stdout, f"SPEC long-range: the list didn't pass gate-job.sh's check\n"
                                                    f"{done.stdout}{done.stderr}")
        self.assertEqual((done.returncode, self.git(self.repo, "hash-object", str(cache / "files"))), (3, want))

    def test_landing_on_engine_v2_takes_the_windows_part_too(self):
        """A push to refactor/engine-v2 lands a merge: besides the push tier it needs the merge
        check's Windows part for the pushed commit, since nothing else builds and tests it on Windows
        before it lands (the commit tier builds nothing). With no Windows verdict the push is refused;
        the merge check's own pass, stored for the commit's inputs, serves without a new job."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"])  # the push tier passes; no Windows result anywhere
        landing = ("refs/heads/refactor/engine-v2", tip, "refs/heads/refactor/engine-v2", self.base)
        done = self.push(landing)
        jobs = sorted(self.fake.glob("job-*.toml"))
        self.assertNotEqual(done.returncode, 0, f"SPEC landing-windows: engine-v2 took a commit no Windows check "
                                                f"passed\n{done.stderr}")
        self.assertEqual([('os = "windows"' in j.read_text(), f'rev = "{tip}"' in j.read_text()) for j in jobs],
                         [(False, True), (True, True)],
                         "SPEC landing-windows: not the push tier, then the Windows part, both for the pushed commit")
        self.fleet("done", self.tree(tip), [], tier="windows")
        merge_check = subprocess.run([BASH, "scripts/check.sh", "windows", tip], cwd=self.repo, capture_output=True,
                                     text=True, env=self.env, timeout=120)
        self.assertEqual(merge_check.returncode, 0, merge_check.stderr)
        self.fleet("pending")
        again = self.push(landing)
        self.assertEqual((again.returncode, len(list(self.fake.glob("job-*.toml")))), (0, 3),
                         f"SPEC landing-windows-reuse: the merge check's pass didn't serve the push\n{again.stderr}")

    def test_a_hook_that_cant_tell_whether_a_ref_lands_refuses_it(self):
        """Review r1 (21 Nov 2026): the hook asks scripts/lib/gate-key.sh's landing_ref whether a
        ref lands. Where the helper lacks it (a hook and helper of different versions), a push to
        the line is refused, not let through without the Windows part; a deletion still goes."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"])  # the push tier would pass
        with (self.repo / "scripts/lib/gate-key.sh").open("a", newline="\n") as helper:
            helper.write("unset -f landing_ref\n")
        landing = self.push(("refs/heads/refactor/engine-v2", tip, "refs/heads/refactor/engine-v2", self.base))
        self.assertNotEqual(landing.returncode, 0, f"SPEC landing-unknown: the line took a commit with no Windows "
                                                   f"part\n{landing.stderr}")
        self.assertIn("landing_ref", landing.stderr, "SPEC landing-unknown: the refusal names the cause")
        deletion = self.push(("(delete)", ZERO, "refs/heads/plan/old", self.base))
        self.assertEqual(deletion.returncode, 0, f"SPEC deletions: {deletion.stderr}")

    def test_landing_on_a_release_branch_takes_the_windows_part_too(self):
        """Spec (21 Nov 2026): a release is cut as its own branch, release/<name>, at the freeze; a
        fix pushed there lands as on the line: the push tier and the merge check's Windows part,
        both merge gates. A package whose name holds "release" takes neither."""
        gate = 'priority_class = "merge-gate"'
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"], separate=True)
        self.fleet("done", self.tree(tip), tier="windows", separate=True)
        package = self.push(("refs/heads/pkg/release-notes", tip, "refs/heads/pkg/release-notes", ZERO))
        landing = self.push(("refs/heads/r", tip, "refs/heads/release/v1.5.1", self.base))
        diagnostics = "\n".join(f"hook {i}: rc={d.returncode}\nstderr:\n{d.stderr}"
                                for i, d in enumerate((package, landing), 1))
        self.assertEqual([package.returncode, landing.returncode], [0, 0], diagnostics)
        jobs = [("windows" if "windows-job.ps1" in path.read_text() else "push",
                 re.findall(r"^priority_class = .*$", path.read_text(), re.M))
                for path in sorted(self.fake.glob("job-*.toml"))]
        # The package's push tier; the release branch's push tier passed before for this tree and
        # these files, then its Windows part.
        self.assertEqual(jobs, [("push", []), ("windows", [gate])],
                         "SPEC release-landing: the release branch's push took no Windows part, or not as a merge "
                         "gate\n" + diagnostics)


class FleetGate(Repo):
    """scripts/lib/fleet-gate.sh on its own, against a stand-in for the fleet's CLI that keeps several
    jobs (gate-1, gate-2, ...). Ported with the script from tooling/remote-gates' test_gate_offload.py."""

    MULTI = """#!/bin/sh
case "$1" in
  submit) n=$(( $(cat "$FAKE/n" 2> /dev/null || echo 0) + 1 )); echo $n > "$FAKE/n"
          cp "$2" "$FAKE/job-$n.toml"; echo gate-$n ;;
  status) [ -e "$FAKE/status-$2" ] || { printf 'no job %s\\n  next: fleet status gate-0\\n' "$2" >&2; exit 1; }
          cat "$FAKE/status-$2"; [ ! -e "$FAKE/failing-$2" ] ;;
  cancel) echo "$2" >> "$FAKE/cancelled" ;;
  results) [ ! -e "$FAKE/ended-$2" ] || { cat "$FAKE/ended-$2"; exit 1; }
           [ "$3" = --json ] && printf '{"path": "%s"}\\n' "$FAKE/results-$2" || echo "$FAKE/results-$2" ;;
esac
"""

    def setUp(self):
        super().setUp()
        self.tip = self.commit("a.txt", "a changed\n")
        (self.fake / "fleet").write_text(self.MULTI, newline="\n")
        # Which hosts' failures count alone, and where a gate runs again: the private overlay's.
        overlay = self.root / "overlay"
        overlay.mkdir()
        (overlay / "publish-deny-added.txt").write_text("ZKNONE\n", newline="\n")
        (overlay / "hosts.toml").write_text('[host.zzkeyzz]\n' + FLEET_LISTS, newline="\n")
        self.env["NRESE_BENCH_PRIVATE"] = overlay.as_posix()

    def reset(self):
        for path in self.fake.iterdir():
            if path.name not in ("fleet", "bin"):
                shutil.rmtree(path) if path.is_dir() else path.unlink()

    def job(self, n, host, state, **result):
        """Job gate-N: its end on HOST, and its record: a whole, passing one (a Windows one under the
        Python runtime the tip declares, as its job records it), changed by RESULT."""
        (self.fake / f"status-gate-{n}").write_text(json.dumps({"state": state, "host": host}))
        out = self.fake / f"results-gate-{n}" / "out"
        out.mkdir(parents=True)
        declared = self.declared(self.tip) if result.get("tier") == "windows" else None
        (out / "gate.json").write_text(json.dumps({
            "tier": "push", "tree": self.tree(self.tip), "list_hash": "L", "identity": "ID", "w3c_optional": False,
            "tracked_changes": "", "code": 0, "host": host, "cpu": "znver3", "job": f"gate-{n}", "fleet_host": host,
            "attempt": f"gate-{n}:1", "summary": True, "steps": [{"name": "test", "code": 0, "seconds": 1}],
            "runtime": declared[0] if declared else None, **result}))
        (out / "attempt").write_text(f"gate-{n}:1\n")
        (out / "gate.log").write_text("=== summary\n  0  test (1 s)\n")

    def gate(self, mode="push", listed="/dev/null", stderr=subprocess.PIPE):
        """(exit, where it passed, jobs submitted, stderr) of one fleet-gate.sh run for the tip, its list
        LISTED and that list's hash L; its stderr goes to STDERR."""
        where = self.fake / "where"
        done = subprocess.run(
            [BASH, "scripts/lib/fleet-gate.sh", mode, listed, self.tree(self.tip), "L", "ID", where.as_posix(),
             self.tip], cwd=self.repo, stdout=subprocess.PIPE, stderr=stderr, text=True, env=self.env, timeout=120)
        submitted = int((self.fake / "n").read_text()) if (self.fake / "n").exists() else 0
        place, *commit = where.read_text().splitlines() if where.exists() else [""]
        self.assertEqual(commit, [self.tip] if done.returncode == 0 else [], "SPEC its-commit: a pass names the commit it ran on")
        return done.returncode, place, submitted, done.stderr

    def test_only_a_whole_consistent_record_of_this_job_gives_a_verdict(self):
        failing = [{"name": "test", "code": 1, "seconds": 1}]
        cases = [  # the job's end, the record's differences -> exit
            ("done", {}, 0),
            ("failed", {"code": 1, "steps": failing}, 1),
            ("done", {"tree": "0" * 40}, 75),
            ("done", {"identity": "other"}, 75),
            ("done", {"tracked_changes": " M a.txt"}, 75),
            ("done", {"code": 137}, 75),
            # Evidence acceptance: a failed job with a
            # zero-exit record and no steps; a done job whose record has exit 0 and a failed step.
            ("failed", {"steps": []}, 75),
            ("done", {"steps": failing}, 75),
            # Another job's, another host's, an earlier attempt's record; no summary.
            ("done", {"job": "gate-0"}, 75),
            ("done", {"fleet_host": "timed-host"}, 75),
            ("done", {"attempt": "gate-1:0"}, 75),
            ("done", {"summary": False}, 75),
        ]
        for state, result, want in cases:
            self.reset()
            self.job(1, "shared-host", state, **result)
            code, where, _, err = self.gate()
            self.assertEqual((code, where), (want, "fleet:gate-1@shared-host cpu=znver3" if want == 0 else ""),
                             f"SPEC whole-record: {state} {result}\n{err}")

    def test_a_windows_job_runs_the_contracts_its_list_names_and_counts_only_for_that_list(self):
        """SPEC case 4 (pkg/contracts-by-reads): the Windows job is told the suite contracts its list
        names (NRESE_CONTRACTS; none for an empty list: all of them), and its record counts only with
        that list's hash: a record of another list is no verdict."""
        listed = self.root / "contracts"
        listed.write_text("test_a\ntest_c\n", newline="\n")
        for record, want in (("L", 0), ("another list", 75)):
            with self.subTest(record):
                self.reset()
                self.job(1, "host-a", "done", tier="windows", list_hash=record)
                code, _, _, err = self.gate("windows", listed.as_posix())
                self.assertEqual(code, want, f"SPEC windows-select: a record of list {record!r}\n{err}")
                job = (self.fake / "job-1.toml").read_text()
                self.assertIn('NRESE_CONTRACTS = "test_a test_c"', job, "SPEC windows-select: the job isn't told")
        self.reset()
        self.job(1, "host-a", "done", tier="windows")
        self.assertEqual(self.gate("windows")[0], 0)
        self.assertNotIn("NRESE_CONTRACTS", (self.fake / "job-1.toml").read_text(), "SPEC windows-select: all of them")

    def test_a_job_compiles_and_tests_on_the_cores_it_asks_for(self):
        """A host shared under a presence cap (the shared host, the development machine) limits memory, not CPUs: the job's
        compilers and test runners use the cores it asks for (remote-gates, uncommitted, 21 Oct). The Windows part
        has at most four compilers, all that its memory has room for."""
        self.env["NRESE_GATE_START_S"] = "0"
        for mode, asked, cores, compilers in (("push", None, 8, 8), ("windows", "2", 2, 2), ("windows", "8", 8, 4),
                                              ("stack", None, 4, 4), ("stack", "8", 8, 8)):
            with self.subTest(mode, asked=asked):
                self.reset()
                (self.fake / "status-gate-1").write_text(json.dumps({"state": "pending", "host": "-"}))
                self.env.pop("NRESE_GATE_CORES", None)
                if asked:
                    self.env["NRESE_GATE_CORES"] = asked
                self.gate(mode)
                job = (self.fake / "job-1.toml").read_text()
                for line in (f"cores = {cores}", f'CARGO_BUILD_JOBS = "{compilers}"', f'NEXTEST_TEST_THREADS = "{cores}"',
                             f'RUST_TEST_THREADS = "{cores}"'):
                    self.assertIn(line, job, "SPEC job-cores")
                self.assertIn(f'rev = "{self.tip}"', job, "the job isn't for the commit")

    def test_a_rerun_after_a_failure_outside_the_tree_says_what_was_repaired(self):
        """The fleet refuses a failed job's rerun unless the job says what was repaired, with its
        evidence (its spec 12; #272's Windows gate, 11 Nov 2026). NRESE_GATE_REPAIR is that
        statement, in the job as given; without it the job says nothing of a repair."""
        import tomllib
        statement = 'host load, four gates at once; evidence: "gate-windows-0d54ed893f-1794406264" C:\\fleet'
        # Pasted, over lines and with a tab (a literal line break made the job invalid TOML).
        pasted = "host load, four gates at once\r\nevidence:\tgate.log\n"
        for repair in (None, statement, pasted):
            self.reset()
            (self.fake / "status-gate-1").write_text(json.dumps({"state": "pending", "host": "-"}))
            self.env.pop("NRESE_GATE_REPAIR", None)
            if repair:
                self.env["NRESE_GATE_REPAIR"] = repair
            self.gate()
            job = tomllib.loads((self.fake / "job-1.toml").read_text())
            self.assertEqual((job.get("spec"), job.get("repair")), (12, repair) if repair else (None, None),
                             f"SPEC gate-repair: {repair!r}")

    def test_the_merge_checks_jobs_are_merge_gates(self):
        """The merge check's jobs go ahead as the fleet's merge gates, either
        tier's for a commit that goes to refactor/engine-v2, as its caller states (NRESE_PUSH_REF).
        Told by the parents instead, a merge check of merges chained before their
        push wasn't one, and a package that merges another was. PR #69: every Windows check was
        one, a package's own included."""
        package = self.tip
        self.git(self.repo, "checkout", "-q", "-b", "other", self.base)
        other = self.commit("b.txt", "b changed\n")
        # engine-v2 as a merge check meets it: two merges on the base, neither pushed yet
        self.git(self.repo, "checkout", "-q", "-b", "v2", self.base)
        self.git(self.repo, "merge", "-q", "--no-ff", "-m", "merge a package", package)
        self.git(self.repo, "merge", "-q", "--no-ff", "-m", "merge another", other)
        chained = self.git(self.repo, "rev-parse", "HEAD")
        # a package that takes another in, from engine-v2's head
        self.git(self.repo, "checkout", "-q", "-b", "integrated", self.base)
        self.git(self.repo, "merge", "-q", "--no-ff", "-m", "take a package in", package)
        integrated = self.git(self.repo, "rev-parse", "HEAD")
        v2, gate = "refs/heads/refactor/engine-v2", 'priority_class = "merge-gate"'
        cases = [  # tier, commit, the ref it goes to -> its job's class
            ("windows", package, None, None),  # a package's own Windows check
            ("windows", chained, v2, gate),
            ("push", chained, v2, gate),
            ("push", integrated, "refs/heads/pkg/integrated", None),
            ("push", chained, None, None),  # by hand, naming no ref
            # A release branch, cut from the line at a freeze, lands its fixes as the line does
            # (21 Nov 2026); a package's name holding "release" is still a package.
            ("push", chained, "refs/heads/release/v1.5.1", gate),
            ("windows", chained, "refs/heads/release/v1.5.1", gate),
            ("push", integrated, "refs/heads/pkg/release-notes", None),
            ("push", integrated, "refs/heads/release", None),
        ]
        for mode, commit, ref, want in cases:
            self.reset()
            (self.fake / "status-gate-1").write_text(json.dumps({"state": "pending", "host": "-"}))
            self.tip = commit
            self.env.pop("NRESE_PUSH_REF", None)
            if ref:
                self.env["NRESE_PUSH_REF"] = ref
            self.gate(mode)
            got = re.findall(r"^priority_class = .*$", (self.fake / "job-1.toml").read_text(), re.M)
            self.assertEqual(got, [want] if want else [], f"SPEC merge-gate: {mode} {commit} for {ref}")

    def test_a_failure_on_an_unconfirmed_host_counts_only_when_another_host_fails_too(self):
        cases = [  # first host, its code, the re-run's code -> exit, recorded pass, jobs submitted
            # The pass names the run it re-checked (durable provenance).
            ("dev-host-wsl", 1, 0, 0,
             "fleet:gate-2@shared-host cpu=znver3 re-checking fleet:gate-1@dev-host-wsl (failed there)", 2),
            ("dev-host-wsl", 1, 1, 1, "", 2),
            ("shared-host", 1, None, 1, "", 1),
        ]
        failing = {"code": 1, "steps": [{"name": "test", "code": 1, "seconds": 1}]}
        for first, code, again, want, recorded, submitted in cases:
            self.reset()
            self.job(1, first, "failed", **failing)
            if again is not None:
                self.job(2, "shared-host", "done" if again == 0 else "failed", **({} if again == 0 else failing))
            got, where, n, err = self.gate()
            self.assertEqual((got, where, n), (want, recorded, submitted), f"SPEC unconfirmed: {first} {again}\n{err}")
            if again is not None:
                self.assertIn(f"unconfirmed ({first})", err)
                self.assertIn('hosts = ["shared-host", "timed-host", "checks-host"]', (self.fake / "job-2.toml").read_text())

    def test_a_windows_failure_on_an_unconfirmed_host_is_checked_again_on_a_windows_host(self):
        """The Windows part's re-check after an unconfirmed failure goes to the Windows host: a Linux host
        would never start it."""
        failing = {"code": 1, "steps": [{"name": "test", "code": 1, "seconds": 1}]}
        self.job(1, "dev-host", "failed", tier="windows", **failing)
        self.job(2, "win-host", "done", tier="windows")
        got, where, n, err = self.gate("windows")
        self.assertEqual(
            (got, where, n, 'hosts = ["win-host"]' in (self.fake / "job-2.toml").read_text()),
            (0, "fleet:gate-2@win-host cpu=znver3 re-checking fleet:gate-1@dev-host (failed there)", 2, True),
            f"SPEC windows-unconfirmed\n{err}")

    def test_a_confirming_run_lost_with_its_host_advises_no_other(self):
        """Spec (24 Dec 2026): a call held to the host the advice names would be a first run there, and its pass
        would say nothing of the failure that was to be confirmed. A first run lost so is advised (the control)."""
        self.env["NRESE_FLEET_SILENT_S"] = "1"
        failing = {"code": 1, "steps": [{"name": "test", "code": 1, "seconds": 1}]}
        for lost in (2, 1):
            with self.subTest(lost="the confirming run" if lost == 2 else "the first run"):
                self.reset()
                if lost == 2:
                    self.job(1, "dev-host", "failed", tier="windows", **failing)
                (self.fake / f"status-gate-{lost}").write_text(json.dumps({"state": "failed", "host": "win-host"}))
                (self.fake / f"ended-gate-{lost}").write_text(json.dumps({"result": {"cause": "host-lost"}}))
                got, where, n, err = self.gate("windows")
                self.assertEqual((got, n, "win-host was lost" in where), (75, lost, lost == 1), f"SPEC lost-confirming\n{where}{err}")

    def test_no_gate_under_flags_its_identity_doesnt_name(self):
        """Encoded rustflags: two encoded cfgs gave one identity."""
        for flags in ("--cfg\x1fvariant_a", ""):
            done = subprocess.run([BASH, "-c", ". scripts/lib/gate-key.sh && gate_identity HEAD"], cwd=self.repo,
                                  capture_output=True, text=True, env={**self.env, "CARGO_ENCODED_RUSTFLAGS": flags})
            self.assertNotEqual(done.returncode, 0, f"SPEC encoded-flags: {done.stdout}")
            self.assertIn("CARGO_ENCODED_RUSTFLAGS", done.stderr)


class RemoteBuildHost(unittest.TestCase):
    """scripts/lib/remote.sh: a host the private overlay's [fleet] builds_by_fleet_only names times
    benchmarks, so a build reaches it only as a fleet job (19 Oct 2026: hooks built on the shared
    host during A-B-B-As). remote.sh refuses it, by its ssh alias whatever its case, before any ssh."""

    def test_a_host_the_overlay_names_is_refused_before_any_ssh(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        checkout = isolation.checkout(root / "repo", "scripts/lib/remote.sh", "benches/hosts.toml",
                                      "benches/suite/suitekit/hosts.py")
        isolation.repo(checkout, 1)
        (root / "overlay").mkdir()
        (root / "overlay" / "hosts.toml").write_text('[fleet]\nbuilds_by_fleet_only = ["timed-host"]\n', newline="\n")
        (root / "bin").mkdir()
        (root / "bin" / "ssh").write_text(f'#!/bin/sh\ntouch "{(root / "ssh-called").as_posix()}"\nexit 255\n',
                                          newline="\n")
        (root / "bin" / "ssh").chmod(0o755)
        env = isolation.inherit(*LEAKS, PATH=(root / "bin").as_posix() + os.pathsep + os.environ.get("PATH", ""),
                                NRESE_BENCH_PRIVATE=(root / "overlay").as_posix(), NRESE_BUILD_HOST="Timed-Host")
        done = subprocess.run([BASH, "scripts/lib/remote.sh", "run", "true"], cwd=checkout, env=env,
                              capture_output=True, text=True, timeout=120)
        self.assertEqual((done.returncode, (root / "ssh-called").exists()), (2, False), done.stderr)
        self.assertIn("is a fleet host", done.stderr)


class MeasurementRefs(Repo):
    """A pushed refs/measure/* ref is a commit on an old side's tree (benches/PROTOCOL.md §5), which
    engine-v2's push tier isn't for: check.sh push checks it by the measurement rule against the
    declared sides (release_gate.py measurement-ref), and refuses anything else. T0, 28 Oct 2026: the
    tier ran on main's and v1.5's measurement commits and both gates failed, so neither ref could go."""

    PERF_LAB = "crates/nrese-store/examples/perf_lab.rs"

    def setUp(self):
        super().setUp()
        (self.repo / "benches/fast").mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / "benches/fast/release_gate.py", self.repo / "benches/fast/release_gate.py")
        shutil.copytree(ROOT / "benches/suite/suitekit", self.repo / "benches/suite/suitekit",  # NS_SH's lock.py is there
                        ignore=shutil.ignore_patterns("__pycache__"), dirs_exist_ok=True)
        self.side = self.add({self.PERF_LAB: "fn main() { spawn(); }\n",
                              "crates/nrese-store/src/lib.rs": "pub fn engine() {}\n"}, "an old side")
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")

    def add(self, changes: dict, message: str, on: str | None = None) -> str:
        if on:
            self.git(self.repo, "checkout", "-q", "--detach", on)
        for path, text in changes.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text, newline="\n")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", message)
        return self.git(self.repo, "rev-parse", "HEAD")

    def declare(self, side: str, ref: str, commit: str):
        """The sides table of the pushing checkout: SIDE measured at COMMIT, pushed as REF."""
        (self.repo / "benches/fast/measurement-sides.toml").write_text(
            f'[side.{side}]\ncommit = "{commit}"\nref = "{ref}"\n', newline="\n")

    def pushed(self, ref: str, commit: str):
        self.fleet("pending")
        return self.push((ref, commit, ref, ZERO))

    def test_a_declared_measurement_ref_goes_without_the_push_tier(self):
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "its measurement side", self.side)
        ref = f"refs/measure/old-{self.side[:8]}"
        self.declare(self.side, ref, commit)
        done = self.pushed(ref, commit)
        self.assertEqual((done.returncode, self.jobs()), (0, []), f"SPEC measurement ref: {done.stderr}")

    def test_a_measurement_ref_whose_commit_touches_the_engine_is_refused(self):
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n",
                           "crates/nrese-store/src/lib.rs": "pub fn engine() { faster() }\n"}, "more", self.side)
        ref = f"refs/measure/old-{self.side[:8]}"
        self.declare(self.side, ref, commit)
        done = self.pushed(ref, commit)
        self.assertNotEqual(done.returncode, 0, "SPEC measurement ref: a commit touching the engine went")
        self.assertIn("changes more than its perf lab", done.stdout + done.stderr)
        self.assertEqual(self.jobs(), [], "the push tier ran instead")

    def test_a_measurement_ref_that_doesnt_name_its_commits_parent_is_refused(self):
        later = self.add({"a.txt": "later\n"}, "a later revision", self.side)
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "on the later revision", later)
        ref = f"refs/measure/old-{self.side[:8]}"
        self.declare(self.side, ref, commit)  # the ref names the side; the commit's parent is another
        wrong_parent = self.pushed(ref, commit)
        self.declare(self.side, ref, commit)
        undeclared = self.pushed(f"refs/measure/old-{later[:8]}", commit)
        self.assertEqual((wrong_parent.returncode != 0, undeclared.returncode != 0), (True, True),
                         f"SPEC measurement ref: went\n{wrong_parent.stderr}\n{undeclared.stderr}")
        self.assertIn(f"isn't a commit on {self.side[:12]} alone", wrong_parent.stdout + wrong_parent.stderr)
        self.assertIn("declares this measurement ref", undeclared.stdout + undeclared.stderr)
        self.assertEqual(self.jobs(), [])

    def test_a_table_with_an_abbreviated_side_admits_nothing(self):
        """With the side abbreviated, the lookup by full revision missed, the
        parent and path checks never ran, and a commit changing the lockfile went."""
        later = self.add({"a.txt": "later\n"}, "a later revision", self.side)
        commit = self.add({"Cargo.lock": "# another\n"}, "not a measurement side", later)
        ref = f"refs/measure/old-{self.side[:8]}"
        self.declare(self.side[:8], ref, commit)
        done = self.pushed(ref, commit)
        self.assertNotEqual(done.returncode, 0, f"SPEC measurement ref: went\n{done.stderr}")
        self.assertIn("full revisions", done.stdout + done.stderr)
        self.assertEqual(self.jobs(), [])

    def test_a_measurement_ref_whose_side_is_on_no_remote_is_refused(self):
        """T0, 28 Oct 2026: a side whose commit is on no remote ref is refused; the ref's push would
        have published it with it."""
        unpublished = self.add({"a.txt": "only here\n"}, "a side no remote has", self.side)
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "its measurement side", unpublished)
        ref = f"refs/measure/old-{unpublished[:8]}"
        self.declare(unpublished, ref, commit)
        done = self.pushed(ref, commit)
        self.assertNotEqual(done.returncode, 0, f"SPEC measurement ref: an unpublished side went\n{done.stderr}")
        self.assertIn("the side must be published", done.stdout + done.stderr)
        self.assertEqual(self.jobs(), [])

    def test_a_graft_publishes_no_side(self):
        """PR #54, the check's other walk: whether the side is on a remote ref was
        asked of a history walk, which a graft changes; a graft putting an unpublished side under
        the remote branch let its ref go, and the push would have published the side. The check
        reads the objects as stored (release_gate.py STORED_OBJECTS)."""
        unpublished = self.add({"a.txt": "only here\n"}, "a side no remote has", self.base)
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "its measurement side", unpublished)
        self.git(self.repo, "checkout", "-q", "--detach", self.side)  # the push's own scripts, which base lacks
        git_dir = Path(self.git(self.repo, "rev-parse", "--absolute-git-dir"))
        (git_dir / "info").mkdir(exist_ok=True)
        (git_dir / "info" / "grafts").write_text(f"{self.side} {unpublished}\n", encoding="utf-8")
        ref = f"refs/measure/old-{unpublished[:8]}"
        self.declare(unpublished, ref, commit)
        done = self.pushed(ref, commit)
        self.assertNotEqual(done.returncode, 0, f"SPEC measurement ref: a grafted side went\n{done.stderr}")
        self.assertIn("the side must be published", done.stdout + done.stderr)

    def test_a_remote_tracking_ref_made_here_publishes_no_side(self):
        """PR #54: the check took any refs/remotes/* ref for the remote's word, and
        any local process can write one; a side no remote has went with a ref made here. Only the
        remote's own list of its branches counts."""
        unpublished = self.add({"a.txt": "only here\n"}, "a side no remote has", self.side)
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "its measurement side", unpublished)
        self.git(self.repo, "update-ref", "refs/remotes/origin/planted", unpublished)
        ref = f"refs/measure/old-{unpublished[:8]}"
        self.declare(unpublished, ref, commit)
        done = self.pushed(ref, commit)
        self.assertNotEqual(done.returncode, 0, f"SPEC measurement ref: a side published by a local ref went\n"
                                                f"{done.stderr}")
        self.assertIn("the side must be published", done.stdout + done.stderr)
        self.assertEqual(self.jobs(), [])

    def test_a_remote_that_cant_be_asked_publishes_no_side(self):
        """The check asks the remote the push goes to; a remote that doesn't answer proves nothing, even
        for a side its branches have."""
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "its measurement side", self.side)
        ref = f"refs/measure/old-{self.side[:8]}"
        self.declare(self.side, ref, commit)
        self.fleet("pending")
        gone = (self.root / "gone.git").as_posix()
        done = subprocess.run([BASH, ".githooks/pre-push", "origin", gone], cwd=self.repo,
                              input=f"{ref} {commit} {ref} {ZERO}\n".encode(), capture_output=True, env=self.env,
                              timeout=120)
        self.assertNotEqual(done.returncode, 0, "SPEC measurement ref: went without the remote's answer")
        self.assertIn(b"couldn't be asked", done.stdout + done.stderr)
        self.assertEqual(self.jobs(), [])

    @unittest.skipUnless(shutil.which("setsid"), "a process left behind in its own session (setsid)")
    def test_a_process_a_remote_leaves_behind_doesnt_hold_the_answer(self):
        """Git's output was read from pipes, drained without a bound, so a transport
        helper's process left behind holding stderr (an ssh master, say) kept the check waiting after
        git had failed. Only git's exit counts: the push is refused at once."""
        commit = self.add({self.PERF_LAB: "fn main() { arm(); }\n"}, "its measurement side", self.side)
        ref = f"refs/measure/old-{self.side[:8]}"
        self.declare(self.side, ref, commit)
        self.fleet("pending")
        helper, pidfile = self.root / "helper.sh", self.root / "helper.pid"
        helper.write_text(f"setsid sh -c 'echo $$ > {pidfile.as_posix()}; exec sleep 100' >&2 &\nexit 1\n",
                          newline="\n")
        self.git(self.repo, "config", "protocol.ext.allow", "always")
        try:
            done = subprocess.run([BASH, ".githooks/pre-push", "origin", f"ext::sh {helper.as_posix()}"],
                                  cwd=self.repo, input=f"{ref} {commit} {ref} {ZERO}\n".encode(),
                                  capture_output=True, env=self.env, timeout=45)
        finally:
            if pidfile.exists():
                try:
                    os.kill(int(pidfile.read_text()), 9)
                except (ValueError, ProcessLookupError):
                    pass
        self.assertNotEqual(done.returncode, 0, "SPEC measurement ref: went without the remote's answer")
        self.assertIn(b"couldn't be asked", done.stdout + done.stderr)


@unittest.skipUnless(shutil.which("flock"), "the gate job runs on Linux fleet hosts (flock)")
class GateJob(Repo):
    """scripts/lib/gate-job.sh, the job's step on its host, with stand-ins for its tools. Ported with the
    script from tooling/remote-gates' test_gate_offload.py."""

    def test_it_runs_only_the_tree_it_was_sent_on_a_host_that_links_and_says_what_it_was(self):
        stubs = self.root / "stubs"
        stubs.mkdir()
        tools_txt = self.repo / "scripts/lib/gate-tools.txt"
        v = re.search(r"^cargo-nextest (\S+)$", tools_txt.read_text(), re.M).group(1)
        for name, body in {
            "rustup": "exit 0",
            "rustc": '[ "${1#+}" != "$1" ] && shift; case "$1" in -vV) echo "release: 1.98.1"; echo "commit-hash: abcdef1234567890" ;;'
                     ' --print) echo "    native - Select the CPU of the current host (currently znver3)." ;; esac',
            # `cargo nextest` runs a cargo-nextest as cargo finds it: in $CARGO_HOME/bin first, then on PATH.
            # Miri there: nothing to install. `cargo install ... --root R` (the pinned cargo-deny) leaves R/bin/cargo-deny.
            "cargo": 'if [ "$1" = nextest ]; then [ ! -x "$CARGO_HOME/bin/cargo-nextest" ] || exec "$CARGO_HOME/bin/cargo-nextest" "$@"\n'
                     '  exec cargo-nextest "$@"; fi\n' + INSTALL_DENY + 'echo "miri 0.1.0"',
            "cc-links": 'while [ $# -gt 0 ]; do [ "$1" = -o ] && { shift; : > "$1"; }; shift; done',
            "cc-broken": "exit 1",
        }.items():
            (stubs / name).write_text("#!/bin/sh\n" + body + "\n")
            (stubs / name).chmod(0o755)
        (stubs / "curl").write_text(CURL_ARCHIVE)
        (stubs / "curl").chmod(0o755)
        # The pinned cargo-nextest: one executable, with the pinned version (STUB_NEXTEST `failing`: its
        # version command prints it and fails). Two archives of it as get.nexte.st serves them: the tree
        # pins the first and the executable by their sha256 (cargo-nextest-linux); the second holds that
        # same executable and a file more, so only the archive's own sha256 tells it apart.
        runner = ('#!/bin/sh\ncase "$STUB_NEXTEST" in\n'
                  f'  failing) echo "cargo-nextest {v}"; exit 1 ;;\n'
                  f'  *) echo "cargo-nextest {v} (stand-in)" ;;\nesac\n')
        good_archive, bad_archive, good_sum, exe_sum = nextest_archives(self.root, runner)
        self.assertEqual(pin_nextest(tools_txt, "linux", good_sum, exe_sum), 1,
                         "the tree pins the Linux archive of cargo-nextest and its executable by their sha256")
        cache, seen = self.root / "cache", self.root / "seen"
        # check.sh: says whether an old cache entry was still there while it ran, where it builds and which
        # cargo-nextest the job requires of it, and prints its summary; or ends as STUB_CHECK says (3: cargo
        # didn't run the required one, as its nextest() ends).
        check = ('echo "old=$(test -d "$NRESE_GATE_CACHE/target-old" && echo there)" > "$SEEN"\n'
                 'echo "target=$CARGO_TARGET_DIR" >> "$SEEN"\n'
                 'echo "required=${NRESE_NEXTEST_REQUIRED:-none}" >> "$SEEN"\n'
                 '[ -z "$STUB_CHECK" ] || exit "$STUB_CHECK"\n'
                 'printf "=== summary\\n  0  fmt (1 s)\\n"\n')
        for rel, body in {"scripts/check.sh": check, "scripts/cargo-guarded.sh": 'echo "-C target-cpu=native"\n',
                          "rust-toolchain.toml": '[toolchain]\nchannel = "1.98.1"\n',
                          "benches/suite/requirements.txt": ""}.items():
            (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / rel).write_text(body)
        # The suite's Python environment, made already (the empty requirements file's).
        empty = self.git(self.repo, "hash-object", "/dev/null")
        python = cache / f"py-{empty[:12]}" / "bin"
        python.mkdir(parents=True)
        (python / "python").write_text('#!/bin/sh\nexec python3 "$@"\n')
        (python / "python").chmod(0o755)
        shutil.copy(ROOT / "scripts/lib/gate-job.sh", self.repo / "scripts/lib/gate-job.sh")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", "two")
        tree = self.tree("HEAD")
        # The cargo-nextest the tree pins, in the host's cache as the job lays it out
        # (tools/nextest-<version>-<archive sha256, 12>): the pinned one; or none there, and an archive to
        # fetch (the pinned one, or another holding the same runner). `failing`: the pinned one there, its
        # version command printing the pinned version and failing (as a runner that can't run just now);
        # `cold-failing`: none there, and the pinned archive's runner answering so. `tampered`: an entry
        # whose executable isn't the pinned one; `mixed`: an entry holding the pinned executable as
        # cargo-nextest.exe and another as cargo-nextest, which cargo runs on Linux; both with the pinned
        # archive to fetch. `host-own`: the pinned archive to fetch, and a runner in $CARGO_HOME/bin, which
        # cargo would run first. `gate-own`: the same in the gate's own cargo home on a host without rustup
        # (where that home is cargo's); `gate-own-unused`: there on a host with rustup (where cargo never
        # looks). `late-3`: the pinned one there, and the tier ending with 3 (cargo didn't run it inside the
        # run). `mispinned`: the checkout pins an archive whose executable isn't the pinned one (a wrong
        # pin): fetched, its executable is never run. `rustup-late`: a host without rustup whose rustup
        # appears while the job waits for the tools' lock, and another runner in $CARGO_HOME/bin: the job
        # keeps the home it checked (its own), so that runner never runs.
        nextest_entry = cache / "tools" / f"nextest-{v}-{good_sum[:12]}"
        pinned, failing, cold_failing, tampered, mixed = "pinned", "failing", "cold-failing", "tampered", "mixed"
        host_own, gate_own, gate_unused, late_3 = "host-own", "gate-own", "gate-own-unused", "late-3"
        mispinned, rustup_late = "mispinned", "rustup-late"
        cargo_home, tampered_ran, marked_ran = self.root / "cargo-home", self.root / "tampered-ran", self.root / "marked-ran"
        late_ran = self.root / "late-ran"
        (self.root / "marked").mkdir()
        marked_archive, _, marked_sum, _ = nextest_archives(self.root / "marked", runner + f': > "{marked_ran}"\n')
        # The host without rustup: the stand-ins but rustup, and no PATH directory holding one.
        no_rustup = self.root / "stubs-no-rustup"
        shutil.copytree(stubs, no_rustup)
        (no_rustup / "rustup").unlink()
        path_no_rustup = os.pathsep.join([str(no_rustup)] + [d for d in os.environ["PATH"].split(os.pathsep)
                                                             if d and not (Path(d) / "rustup").exists()])
        # rustup-late: a flock that puts rustup on PATH when the job takes the tools' lock (flock -w).
        late = self.root / "stubs-late"
        late.mkdir()
        (late / "flock").write_text(f'#!/bin/sh\ncase "$*" in *-w*) cp "{stubs / "rustup"}" "{late}/rustup" ;; esac\n'
                                    f'exec "{shutil.which("flock")}" "$@"\n')
        (late / "flock").chmod(0o755)
        pins_text = tools_txt.read_text()
        cases = [  # tree sent, C compiler, nextest -> exit
            # None there: the archive the tree pins by its sha256 is fetched, installed and runs.
            (tree, "cc-links", good_archive, 0),
            ("0" * 40, "cc-links", pinned, 3),   # another tree checked out
            (tree, "no-such-cc", pinned, 3),     # no C compiler: no verdict
            (tree, "cc-broken", pinned, 3),      # one that doesn't link: no verdict
            (tree, "cc-links", pinned, 0),       # the pinned one there: it runs
            # Another archive, holding a runner of the pinned version all the same, installs nothing: no verdict.
            (tree, "cc-links", bad_archive, 3),
            # The pinned one there, but its version command fails: no verdict, and it stays (another job may
            # be running it). From the pinned archive, such a runner is never installed.
            (tree, "cc-links", failing, 3),
            (tree, "cc-links", cold_failing, 3),
            # An entry whose executable cargo would run isn't the pinned one: never run, made again from the
            # pinned archive.
            (tree, "cc-links", tampered, 0),
            (tree, "cc-links", mixed, 0),
            # A runner where cargo looks first: no verdict, before anything is installed. One where cargo
            # doesn't look refuses nothing.
            (tree, "cc-links", host_own, 3),
            (tree, "cc-links", gate_own, 3),
            (tree, "cc-links", gate_unused, 0),
            # rustup appearing after that check changes nothing: the home checked is the home used.
            (tree, "cc-links", rustup_late, 0),
            # The tier ends with 3: no verdict, nothing recorded.
            (tree, "cc-links", late_3, 3),
            # A wrong pin: the archive's executable isn't the pinned one: never run, nothing installed.
            (tree, "cc-links", mispinned, 3),
        ]
        for case, (sent, linker, nextest, code) in enumerate(cases):
            old = cache / "target-old"  # another toolchain's, unused for long
            old.mkdir(exist_ok=True)
            (old / ".last-used").write_text("0")
            out = self.root / f"out-{case}"
            out.mkdir()
            shutil.rmtree(nextest_entry.parent, ignore_errors=True)
            shutil.rmtree(cache / "cargo", ignore_errors=True)
            shutil.rmtree(cargo_home, ignore_errors=True)
            (cargo_home / "bin").mkdir(parents=True)
            fetched = (nextest if isinstance(nextest, Path) else marked_archive if nextest == mispinned else
                       good_archive if nextest in (cold_failing, tampered, mixed, host_own, gate_own, gate_unused,
                                                   rustup_late) else None)
            # The checkout's pins: the tree's, or (mispinned) the marked archive's sha256 beside the pinned
            # executable's.
            tools_txt.write_text(pins_text.replace(good_sum, marked_sum) if nextest == mispinned else pins_text,
                                 newline="\n")
            if nextest in (pinned, failing, tampered, mixed, late_3):
                nextest_entry.mkdir(parents=True)
                body = runner + (f': > "{tampered_ran}"\n' if nextest in (tampered, mixed) else "")
                (nextest_entry / "cargo-nextest").write_text(body, newline="\n")
                (nextest_entry / "cargo-nextest").chmod(0o755)
                if nextest == mixed:
                    (nextest_entry / "cargo-nextest.exe").write_text(runner, newline="\n")
            own = {host_own: cargo_home / "bin", gate_own: cache / "cargo" / "bin",
                   gate_unused: cache / "cargo" / "bin"}.get(nextest)
            if own:
                own.mkdir(parents=True, exist_ok=True)
                (own / "cargo-nextest").write_text(runner, newline="\n")
                (own / "cargo-nextest").chmod(0o755)
                if nextest in (gate_own, gate_unused):  # the gate's own rustup there, as its bootstrap leaves it
                    shutil.copy(stubs / "rustup", own / "rustup")
            if nextest == rustup_late:  # the host's runner of the pinned version, which marks that it ran
                (late / "rustup").unlink(missing_ok=True)
                (cargo_home / "bin" / "cargo-nextest").write_text(runner + f': > "{late_ran}"\n', newline="\n")
                (cargo_home / "bin" / "cargo-nextest").chmod(0o755)
            done = subprocess.run(
                [BASH, "scripts/lib/gate-job.sh", "push", sent, empty, "--"], cwd=self.repo, capture_output=True,
                text=True, timeout=120,
                env={**self.env, "FLEET_OUT": str(out), "NRESE_GATE_CACHE": str(cache), "SEEN": str(seen),
                     "HOME": str(self.root), "NRESE_GATE_CC": linker,
                     "PATH": (path_no_rustup if nextest == gate_own else f"{late}:{path_no_rustup}"
                              if nextest == rustup_late else f"{stubs}:{os.environ['PATH']}"),
                     "FLEET_JOB": f"gate-{case}", "FLEET_STEP": "1", "FLEET_HOST": "shared-host",
                     "CARGO_HOME": str(cargo_home), "STUB_ARCHIVE": str(fetched) if fetched else "",
                     "STUB_NEXTEST": "failing" if nextest in (failing, cold_failing) else "",
                     "STUB_CHECK": "3" if nextest == late_3 else ""})
            self.assertEqual(done.returncode, code, f"SPEC job: case {case}\n{done.stdout}{done.stderr}")
            if nextest in (tampered, mixed):
                self.assertFalse(tampered_ran.exists(), f"SPEC gate-nextest: a cached runner not the pinned one ran: case {case}")
            if nextest == mispinned:
                self.assertFalse(marked_ran.exists(), f"SPEC gate-nextest: an executable not the pinned one ran: case {case}")
            if nextest == rustup_late:
                self.assertFalse(late_ran.exists(),
                                 f"SPEC gate-nextest: a runner in a Cargo home the job didn't check ran: case {case}")
            if fetched is bad_archive or nextest in (cold_failing, host_own, gate_own, mispinned):
                self.assertEqual([p.name for p in nextest_entry.parent.glob("nextest-*")], [],
                                 f"SPEC gate-nextest: a cargo-nextest was installed: case {case}")
            if nextest == failing:
                self.assertTrue((nextest_entry / "cargo-nextest").exists(),
                                f"SPEC gate-nextest: the pinned runner was removed: case {case}")
            if code:
                self.assertFalse((out / "gate.json").exists(), f"case {case}")
                continue
            self.assertEqual(dict(line.split("=", 1) for line in seen.read_text().split())["required"], v,
                             f"SPEC gate-nextest: the tier isn't required to run the pinned cargo-nextest: case {case}")
            result = json.loads((out / "gate.json").read_text())
            self.assertEqual({k: result[k] for k in ("tier", "tree", "code", "cpu", "tracked_changes", "job",
                                                     "fleet_host", "summary")},
                             {"tier": "push", "tree": tree, "code": 0, "cpu": "znver3", "tracked_changes": "",
                              "job": f"gate-{case}", "fleet_host": "shared-host", "summary": True})
            self.assertEqual(result["attempt"], (out / "attempt").read_text().strip())
            self.assertRegex(result["identity"],
                             r"^rustc-1\.98\.1-abcdef123456 flags=-C_target-cpu=native tools=[0-9a-f]{12}$")
            self.assertEqual(result["steps"], [{"name": "fmt", "code": 0, "seconds": 1}])
            said = dict(line.split("=", 1) for line in seen.read_text().split())
            # The sweep after the run, not before.
            self.assertEqual(said["old"], "there")
            self.assertFalse(old.exists(), "the stale entry wasn't swept after the run")
            # A target of the gates' own in the cache, not target-<release>, which /verify's builds
            # from other checkouts shared until 26 Oct 2026 (cargo decides freshness by mtimes).
            target = Path(said["target"])
            self.assertTrue(target.parent == cache and target.name != "target-1.98.1",
                            f"SPEC gate-target: the gate builds in {target}")


class WindowsCheck(Repo):
    """scripts/check.sh windows COMMIT, with the stand-in fleet."""

    def check(self, commit):
        return subprocess.run([BASH, "scripts/check.sh", "windows", commit], cwd=self.repo, capture_output=True,
                              text=True, env=self.env, timeout=120)

    def submitted(self):
        return sorted(self.fake.glob("job-*.toml"))

    def test_it_is_the_commits_own_job_on_a_host_that_can_run_the_suite(self):
        """Without a verdict there is no pass, and the exit says so (75, not a failure's 1): the job
        is cancelled and nothing runs here. The job is COMMIT's own (its checkout, its launcher, its
        tree); it states what it needs (a Windows host with rustup, in the fleet's name `rust`, 6
        cores, its memory held to the ask, which has room for 4 compilers) and picks no host, nor a host named
        for the project."""
        older = self.commit("a.txt", "a changed\n")
        self.commit("b.txt", "b changed\n")
        self.fleet("pending")
        done = self.check(older)
        self.assertEqual((done.returncode, len(self.submitted()), (self.fake / "cancelled").exists()),
                         (75, 1, True), f"SPEC windows-no-verdict\n{done.stdout}{done.stderr}")
        self.assertNotIn("=== ", done.stdout, "a step ran here")
        text = self.submitted()[0].read_text()
        steps = json.loads(re.search(r"^steps = (.*)$", text, re.M).group(1))
        self.assertEqual(steps, [["powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File",
                                  "scripts/lib/windows-job.ps1", self.tree(older)]], "SPEC windows-job")
        for line in ('os = "windows"', 'kind = "owlrs.any"', 'has = ["rust"]', "cores = 6",
                     'CARGO_BUILD_JOBS = "4"', 'NEXTEST_TEST_THREADS = "6"', f'rev = "{older}"', "ram_gb = 9",
                     'NRESE_MEMORY_CAP_GB = "9"'):
            self.assertIn(line, text, "SPEC windows-job")
        self.assertNotIn("hosts =", text, "SPEC windows-job: the tool picked a host")

    def test_a_check_whose_host_was_lost_says_last_where_the_same_call_runs_next(self):
        """Spec (24 Dec 2026: a Windows host crashed under a merge check, and its caller had to find out where to go
        on): the fleet says the job ended with its host, so the check's last line names the hosts the fleet would
        run the same job on, as the next call takes them: never the lost one, one that can't run it, or one that is closed now
        (by a rule of the fleet, or unreachable), which is named apart. One that can't take it yet is named with the
        fleet's reason: a pause the fleet doesn't mark as one is seen there. Without such a host, or without the fleet's answer, it says that.
        A job that ended otherwise gets no such line, results or none."""
        tip = self.commit("a.txt", "a changed\n")
        fleet = (self.fake / "fleet").read_text()
        (self.fake / "fleet").write_text(fleet.replace(
            '  results) ', '  check) cp "$2" "$FAKE/checked"; [ -s "$FAKE/check.json" ] || exit 1; cat "$FAKE/check.json" ;;\n'
            '  results) [ "$3" != --json ] || { cat "$FAKE/ended.json"; exit; }; [ ! -e "$FAKE/none" ] || exit 1; '), newline="\n")
        lost, linux = {"host": "lost-host", "verdict": "later"}, {"host": "linux-host", "verdict": "never"}
        other = {"host": "other-host", "verdict": "open"}
        paused = {"host": "paused-host", "verdict": "later", "reason": "MANUAL-PAUSE by its owner:\n" + "x" * 90,
                  "reason_typed": {"code": "policy"}}
        ruled = {"host": "ruled-host", "verdict": "later", "reason_typed": {"code": "policy", "rule": "r1"}}
        down = {"host": "down-host", "verdict": "later", "reason_typed": {"code": "unreachable"}}
        self.env.update(NRESE_GATE_HOSTS="lost-host", NRESE_FLEET_SILENT_S="1")
        was, call = "lost-host was lost while it ran", "call again with NRESE_GATE_HOSTS='other-host'"
        for cause, offered, results, last in (
                ("host-lost", [lost, linux, other], True, f"{was}: {call}"),
                ("host-lost", [lost, linux, other], False, f"{was}: {call}"),
                ("host-lost", [lost, ruled, other, down], True, f"{was}: {call} (closed now: ruled-host down-host)"),
                ("host-lost", [lost, paused, ruled], True, f"{was}: call again with NRESE_GATE_HOSTS='paused-host' (paused-host not "
                 f"yet: MANUAL-PAUSE by its owner: {'x' * 63}; closed now: ruled-host)"),
                ("host-lost", [lost, ruled], True, f"{was}; closed now: ruled-host, and no other can run it"),
                ("host-lost", [lost, linux], True, f"{was}, and no other host of the fleet can run it"),
                ("host-lost", None, True, f"{was}; the fleet didn't say where else it can run"),
                ("exit:1", [lost, other], True, "no fleet verdict for"), ("exit:1", [lost, other], False, "no fleet verdict for")):
            with self.subTest(cause=cause, offered=offered and [h["host"] for h in offered], results=results):
                self.fleet("failed")
                (self.fake / "status").write_text(json.dumps({"state": "failed", "host": "lost-host"}))
                (self.fake / "none").unlink(missing_ok=True) if results else (self.fake / "none").touch()
                (self.fake / "ended.json").write_text(json.dumps({"result": {"cause": cause, "state": "failed"}, **(
                    {"path": (self.fake / "results").as_posix()} if results else {})}))
                (self.fake / "check.json").write_text(json.dumps({"jobs": [{"hosts": offered}]}) if offered else "")
                done = self.check(tip)
                self.assertEqual(done.returncode, 75, f"SPEC lost-host\n{done.stderr}")
                said = done.stderr.strip().splitlines()[-1]
                self.assertTrue(said.startswith(last) if cause == "exit:1" else said == last, f"SPEC lost-host: {last}\n{done.stderr}")
                if cause == "host-lost":
                    asked = (self.fake / "checked").read_text()
                    self.assertNotIn("hosts =", asked, "SPEC lost-host: asked only for the hosts the lost job was held to")
                    self.assertNotIn(re.search(r'^id = .*$', self.submitted()[-1].read_text(), re.M).group(0) + "\n", asked)

    def test_only_the_merge_checks_windows_part_is_a_merge_gate(self):
        """PR #69: every Windows check got the merge-gate class, a package's own proof included.
        It is one only when its caller says the commit goes to refactor/engine-v2 (NRESE_PUSH_REF)."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        self.check(tip)  # a package's proof: no ref named
        self.env["NRESE_PUSH_REF"] = "refs/heads/refactor/engine-v2"  # the merge check states it
        self.check(tip)
        classes = [re.findall(r"^priority_class = .*$", path.read_text(), re.M) for path in self.submitted()]
        self.assertEqual(classes, [[], ['priority_class = "merge-gate"']],
                         "SPEC merge-gate: through check.sh windows")

    def test_a_verified_result_passes_once_and_never_opens_a_push(self):
        """A whole, consistent Windows result for the tree passes and is remembered; it is the
        Windows part's pass only: a push of the same tree is gated as any push."""
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), [], tier="windows")
        done = self.check(tip)
        self.assertEqual(done.returncode, 0, f"SPEC windows-verified\n{done.stderr}")
        self.fleet("pending")
        again = self.check(tip)
        self.assertEqual((again.returncode, len(self.submitted())), (0, 1), f"SPEC windows-verified\n{again.stderr}")
        pushed = self.push(("refs/heads/pkg/x", tip, "refs/heads/pkg/x", tip))  # nothing new in its range
        self.assertEqual((pushed.returncode != 0, len(self.submitted())), (True, 2),
                         f"SPEC tier-key: the Windows pass let a push through\n{pushed.stderr}")

    def passed(self):
        """A commit that passed the Windows part: a crate naming one doc (as nrese-server compiles
        docs/ops/config-reference.md in), a doc nothing names, and files a crate's tests may read;
        the fleet answers no more."""
        for path, text in {"crates/x/src/lib.rs": 'pub const R: &str = include_str!("../../../docs/named.md");\n',
                           "docs/named.md": "read by code\n", "docs/note.md": "words only\n",
                           "Dockerfile": "ARG RUST_VERSION=1.98.1\n", "ops/compose.yml": "endpoint: /dataset/sparql\n"
                           }.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text, newline="\n")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-qm", "passed")
        passed = self.git(self.repo, "rev-parse", "HEAD")
        self.fleet("done", self.tree(passed), [], tier="windows")
        self.assertEqual(self.check(passed).returncode, 0)
        self.fleet("pending")
        return passed

    def changed(self, base, path):
        """A commit on BASE that changes PATH, checked out."""
        self.git(self.repo, "checkout", "-q", "--detach", base)
        (self.repo / path).write_text("changed\n", newline="\n")
        self.git(self.repo, "commit", "-qam", f"change {path}")
        return self.git(self.repo, "rev-parse", "HEAD")

    def test_a_commit_that_changes_only_docs_no_code_names_carries_the_pass(self):
        """A commit whose inputs are a passed commit's carries that pass with its record, and asks
        nothing of the fleet."""
        passed = self.passed()
        done = self.check(self.changed(passed, "docs/note.md"))
        self.assertEqual((done.returncode, len(self.submitted())), (0, 1), f"SPEC windows-carry\n{done.stderr}")
        self.assertIn(f"carried from {passed} fleet:gate-1@shared-host cpu=znver3", done.stdout, "SPEC windows-carry")

    def test_a_commit_that_changes_an_input_runs_again(self):
        """Rust code, any file but documentation (a crate's tests read the Dockerfile and ops/), and a
        doc that code names are inputs: a change to one runs the Windows part again, also
        when the user's settings decorate git's grep output or take files for binary."""
        for key in ("grep.lineNumber", "grep.column", "diff.default.binary"):
            self.git(self.repo, "config", "--global", key, "true")
        self.git(self.repo, "config", "--global", "color.grep", "always")
        passed = self.passed()
        for path in ("crates/x/src/lib.rs", "Dockerfile", "ops/compose.yml", "docs/named.md"):
            with self.subTest(path):
                before = len(self.submitted())
                done = self.check(self.changed(passed, path))
                self.assertEqual((done.returncode != 0, len(self.submitted())), (True, before + 1),
                                 f"SPEC windows-inputs: a change to {path} carried {passed}'s pass\n{done.stdout}")

    def test_a_commit_from_before_the_windows_tier_is_refused_before_any_job(self):
        self.git(self.repo, "rm", "-q", "scripts/lib/windows-job.ps1")
        self.git(self.repo, "commit", "-qm", "no windows tier")
        self.fleet("pending")
        done = self.check(self.git(self.repo, "rev-parse", "HEAD"))
        self.assertEqual((done.returncode, self.submitted(), "has no Windows tier" in done.stderr), (2, [], True),
                         f"SPEC windows-tier\n{done.stderr}")

    # PR #76: the Windows verdict didn't depend on the Python the suite ran with. Its pass
    # was keyed by the repository's inputs and toolchain alone, and once recorded, `check.sh windows`
    # exited 0 on it before any job, whichever Python (3.13 on one host, 3.14 on another), packages or
    # cached environment the suite had run with.

    def runtime(self, commit):
        """The Python runtime COMMIT declares and the key's name of it."""
        declared = self.declared(commit)
        self.assertIsNotNone(declared, "SPEC windows-runtime: the tree declares the Python runtime its Windows tier's"
                                       " suite runs with (scripts/lib/gate-key.sh gate_runtime)")
        return declared

    def test_a_pass_from_before_the_declared_runtime_is_never_carried(self):
        """A pass recorded before the tier declared its runtime (its key names none) ran with
        whichever Python its host had: the commit is checked again."""
        tip = self.commit("a.txt", "a changed\n")
        old = subprocess.run([BASH, "-c", '. scripts/lib/gate-key.sh && gate_key windows "inputs-$(windows_inputs "$1")"'
                              ' "$(git hash-object --stdin < /dev/null)" "$(gate_identity HEAD)"', "-", tip],
                             cwd=self.repo, capture_output=True, text=True, env=self.env, check=True).stdout.strip()
        common = Path(self.git(self.repo, "rev-parse", "--path-format=absolute", "--git-common-dir"))
        (common / "nrese-gate-passed").write_text(f"{old} | {tip} fleet:gate-0@shared-host cpu=znver3\n", newline="\n")
        self.fleet("pending")
        done = self.check(tip)
        self.assertEqual((done.returncode, len(self.submitted())), (75, 1),
                         f"SPEC windows-runtime: a pass from before the declared runtime was carried\n{done.stdout}")

    def test_a_result_under_another_runtime_is_no_verdict_and_no_pass(self):
        """A result whose suite ran with another Python than the commit declares, other packages, or
        no runtime stated (an older job's): no verdict, and nothing recorded, so the next check
        submits again."""
        tip = self.commit("a.txt", "a changed\n")
        declared, _ = self.runtime(tip)
        python, pins = declared.split("\n", 1)
        for case, runtime in (("another Python", f"python 3.14.0 (main) [MSC v.1944 64 bit (AMD64)]\n{pins}"),
                              ("other packages", f"{python}\nnumpy==2.4.6"), ("none stated", None)):
            with self.subTest(case):
                before = len(self.submitted())
                self.fleet("done", self.tree(tip), [], tier="windows", runtime=runtime)
                done = self.check(tip)
                self.assertEqual((done.returncode, len(self.submitted())), (75, before + 1),
                                 f"SPEC windows-runtime: {case} counted\n{done.stdout}{done.stderr}")
                self.assertIn("runtime", done.stdout + done.stderr, case)

    def test_a_commit_that_changes_its_declared_runtime_runs_again(self):
        """A valid pass, then a commit that changes only the declared runtime (the Python's build,
        a pin): it is checked again, never carried."""
        passed = self.commit("a.txt", "a changed\n")
        before = self.runtime(passed)
        self.fleet("done", self.tree(passed), [], tier="windows")
        self.assertEqual(self.check(passed).returncode, 0, "the valid pass")
        self.fleet("pending")
        build = "3.13.9 (tags/v3.13.9:0000000, Oct  1 2026, 00:00:00) [MSC v.1944 64 bit (AMD64)]"
        for path, change in (("scripts/lib/gate-tools.txt", lambda t: re.sub(r"^(python-windows \S+ \S+ ).*$",
                                                                              lambda m: m.group(1) + build, t, flags=re.M)),
                             ("benches/suite/requirements.txt", lambda t: t.replace("scipy==1.17.1", "scipy==1.17.2"))):
            with self.subTest(path):
                self.git(self.repo, "checkout", "-q", "--detach", passed)
                text = (self.repo / path).read_text()
                (self.repo / path).write_text(change(text), newline="")
                self.git(self.repo, "commit", "-qam", f"change {path}")
                changed = self.git(self.repo, "rev-parse", "HEAD")
                self.assertNotEqual(self.runtime(changed), before, path)
                count = len(self.submitted())
                done = self.check(changed)
                self.assertEqual((done.returncode, len(self.submitted())), (75, count + 1),
                                 f"SPEC windows-runtime: {path}'s change carried the pass\n{done.stdout}")

    def test_a_commit_that_declares_no_runtime_is_refused_before_any_job(self):
        tools = self.repo / "scripts/lib/gate-tools.txt"
        tools.write_text(re.sub(r"^python-windows .*\n", "", tools.read_text(), flags=re.M), newline="")
        self.git(self.repo, "commit", "-q", "--allow-empty", "-am", "no runtime declared")
        self.fleet("pending")
        done = self.check(self.git(self.repo, "rev-parse", "HEAD"))
        self.assertEqual((done.returncode, self.submitted(), "declares no Python runtime" in done.stderr),
                         (2, [], True), f"SPEC windows-runtime\n{done.stderr}")


class WindowsSelection(Repo):
    """The Windows part runs the suite contracts its range reaches (scripts/check.sh windows_contracts,
    benches/suite/tests/contracts.py), and its pass is keyed by them. Spec (the order for
    pkg/contracts-by-reads, 21 Nov 2026): "each contract declares what it reads, the gate runs it when
    one of those changed, and a contract that declares nothing always runs"; the full run stays where
    the selection can't be made. Here the line holds the selector and four contracts: test_a reads
    a.txt, test_b b.txt, test_d d.txt, and test_c declares nothing."""

    CONTRACTS = {"test_a.py": 'READS = ("a.txt",)\n', "test_b.py": 'READS = ("b.txt",)\n',
                 "test_c.py": "import os\n", "test_d.py": 'READS = ("d.txt",)\n'}

    def setUp(self):
        super().setUp()
        tests = self.repo / "benches/suite/tests"
        tests.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / "benches/suite/tests/contracts.py", tests / "contracts.py")
        for name, text in self.CONTRACTS.items():
            (tests / name).write_text(text, newline="\n")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-qm", "the contracts")
        self.git(self.repo, "push", "-q", "origin", "HEAD:refs/heads/refactor/engine-v2")
        self.base = self.git(self.repo, "rev-parse", "HEAD")

    check = WindowsCheck.check
    submitted = WindowsCheck.submitted

    def sent(self, job):
        """The contracts JOB (a submitted job file) asks the Windows part to run: None for all."""
        found = re.search(r'^NRESE_CONTRACTS = "(.*)"$', job.read_text(), re.M)
        return found.group(1).split() if found else None

    def key(self, commit, names):
        """The Windows pass key of COMMIT for a run of the contracts NAMES (none: all of them)."""
        # The list on stdin: an argument with line breaks doesn't reach Git Bash whole on Windows.
        return subprocess.run(
            [BASH, "-c", '. scripts/lib/gate-key.sh && h=$(git hash-object --stdin) && r=$(gate_runtime "$1") && '
             'gate_key windows "inputs-$(windows_inputs "$1")" "$h" "$(gate_identity "$1") $(gate_python "$r")"',
             "-", commit],
            input="".join(f"{n}\n" for n in names).encode(), cwd=self.repo, capture_output=True, env=self.env,
            check=True).stdout.decode().strip()

    def recorded(self):
        common = Path(self.git(self.repo, "rev-parse", "--path-format=absolute", "--git-common-dir"))
        passed = common / "nrese-gate-passed"
        return [line.split(" | ")[0] for line in passed.read_text().splitlines()] if passed.exists() else []

    def test_a_pass_of_every_contract_stands_for_any_selection(self):
        """SPEC case 1: a full pass (its list empty) covers any selection of the same inputs."""
        tip = self.commit("a.txt", "a changed\n")
        common = Path(self.git(self.repo, "rev-parse", "--path-format=absolute", "--git-common-dir"))
        (common / "nrese-gate-passed").write_text(f"{self.key(tip, [])} | {tip} fleet:gate-0@host-a cpu=znver3\n",
                                                  newline="\n")
        self.fleet("pending")
        done = self.check(tip)
        self.assertEqual((done.returncode, len(self.submitted())), (0, 0),
                         f"SPEC windows-select: a pass of every contract wasn't carried to a selection\n{done.stdout}{done.stderr}")
        self.assertIn(f"carried from {tip} fleet:gate-0", done.stdout)

    def test_a_pass_of_one_selection_never_carries_to_another(self):
        """SPEC case 2: the same commit (the same inputs) from two bases reaches two selections; a pass
        of the narrower one carries to the same selection only. The job is told what to run."""
        first = self.commit("b.txt", "b changed\n")
        tip = self.commit("a.txt", "a changed\n")
        self.env["NRESE_PUSH_BASE"] = first  # the range reaches test_a; test_c always runs
        self.fleet("done", self.tree(tip), ["test_a", "test_c"], tier="windows")
        done = self.check(tip)
        self.assertEqual(done.returncode, 0, f"the narrower selection's pass\n{done.stdout}{done.stderr}")
        self.assertEqual(self.sent(self.submitted()[0]), ["test_a", "test_c"], "SPEC windows-select: the job's list")
        self.assertIn(self.key(tip, ["test_a", "test_c"]), self.recorded(), "SPEC windows-select: keyed by it")
        self.fleet("pending")
        self.assertEqual(self.check(tip).returncode, 0, "SPEC windows-select: the same selection carries")
        self.env["NRESE_PUSH_BASE"] = self.base  # the range reaches test_a and test_b too
        wider = self.check(tip)
        self.assertEqual((wider.returncode, len(self.submitted())), (75, 2),
                         f"SPEC windows-select: a narrower selection's pass carried to a wider one\n{wider.stdout}")
        self.assertEqual(self.sent(self.submitted()[1]), ["test_a", "test_b", "test_c"], "SPEC windows-select")

    def test_without_a_base_or_a_selector_it_runs_every_contract_and_records_that(self):
        """SPEC case 3: no base (no NRESE_PUSH_BASE, no origin/refactor/engine-v2 here), a commit whose
        selector fails or that has none: the job is told nothing (all of them), and the pass is
        recorded as one of all of them."""
        broken = self.repo / "benches/suite/tests/contracts.py"
        cases = {
            "no base": lambda: self.git(self.repo, "update-ref", "-d", "refs/remotes/origin/refactor/engine-v2"),
            "a failing selector": lambda: broken.write_text("raise SystemExit(3)\n", newline="\n"),
            "no selector": lambda: broken.unlink(),
        }
        for n, (case, make) in enumerate(cases.items()):
            with self.subTest(case):
                self.git(self.repo, "checkout", "-q", "--detach", self.base)
                make()
                (self.repo / "a.txt").write_text(f"a changed {n}\n", newline="\n")
                self.git(self.repo, "commit", "-qam", case)
                tip = self.git(self.repo, "rev-parse", "HEAD")
                self.fleet("done", self.tree(tip), [], tier="windows")
                done = self.check(tip)
                self.assertEqual(done.returncode, 0, f"SPEC windows-select: {case}: a run of all of them isn't its "
                                 f"verdict\n{done.stdout}{done.stderr}")
                self.assertIsNone(self.sent(self.submitted()[-1]), f"SPEC windows-select: {case}: not all of them")
                self.assertIn(self.key(tip, []), self.recorded(), f"SPEC windows-select: {case}: not recorded as all")
                self.git(self.repo, "update-ref", "refs/remotes/origin/refactor/engine-v2", self.base)

    def test_the_hook_selects_from_the_pushed_range(self):
        """The hook tells the Windows part the base the remote has, as it tells the push tier."""
        first = self.commit("b.txt", "b changed\n")
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("done", self.tree(tip), ["a.txt"], separate=True)
        self.fleet("done", self.tree(tip), ["test_a", "test_c"], tier="windows", separate=True)
        pushed = self.push(("refs/heads/v2", tip, "refs/heads/refactor/engine-v2", first))
        windows = [p for p in self.submitted() if "windows-job.ps1" in p.read_text()]
        self.assertEqual((pushed.returncode, [self.sent(p) for p in windows]), (0, [["test_a", "test_c"]]),
                         f"SPEC windows-select: by the hook\n{pushed.stdout}{pushed.stderr}")


class WindowsJob(Repo):
    """scripts/lib/windows-job.sh, the Windows part's step on its host, in the job's checkout of the
    commit: it readies the host and runs the tree's own check.sh windows, with stand-ins for the
    tree's build and test tools and for the toolchain."""

    def test_it_runs_the_trees_own_windows_tier_and_says_what_it_was(self):
        stubs = self.root / "stubs"
        stubs.mkdir()
        # rustup's proxies where STUB_MISSING names what the host lacks of the tree's toolchain
        # (`toolchain`: all of it; `clippy`: the component) until rustup installs it (STUB_INSTALLED, a
        # file): the proxy installs it (STUB_NO_TOOLCHAIN, a file, says so) unless RUSTUP_AUTO_INSTALL=0.
        # rustup itself records each call in STUB_RUSTUP_LOG; its `toolchain install` installs, or
        # fails where STUB_RUSTUP_FAIL is set.
        lacks = ('  [ "$RUSTUP_AUTO_INSTALL" != 0 ] || exit 1\n'
                 '  : > "$STUB_NO_TOOLCHAIN"\n'
                 'fi\n')
        # One workspace package; `cargo nextest` runs the cargo-nextest on PATH, as cargo finds it.
        (stubs / "cargo").write_text(
            '#!/bin/sh\nif [ "$1" = metadata ]; then echo \'{"packages": [{"name": "x"}]}\'; exit 0; fi\n'
            '[ "$1" != nextest ] || exec cargo-nextest "$@"\n'
            '[ "$1" = clippy ] || exit 1\n'
            'if [ -n "$STUB_MISSING" ] && [ ! -e "$STUB_INSTALLED" ]; then\n' + lacks
            + 'echo "clippy 0.1.98"\n', newline="\n")
        (stubs / "rustc").write_text(
            '#!/bin/sh\nif [ "$STUB_MISSING" = toolchain ] && [ ! -e "$STUB_INSTALLED" ]; then\n' + lacks
            + f'exec "{(self.fake / "bin" / "rustc").as_posix()}" "$@"\n', newline="\n")
        (stubs / "rustup").write_text(
            '#!/bin/sh\necho "$*" >> "$STUB_RUSTUP_LOG"\n[ -z "$STUB_RUSTUP_FAIL" ] || exit 1\n'
            '[ "$1 $2" != "toolchain install" ] || : > "$STUB_INSTALLED"\n', newline="\n")
        for name in ("cargo", "rustc", "rustup"):
            (stubs / name).chmod(0o755)
        # The tree's cargo-guarded.sh: needs a usable stdin, as Python's subprocess and coreutils do,
        # says where it builds and what it ran, and fails as STUB_FAIL says (<its first argument>:<exit>).
        guarded = ('#!/bin/sh\ncase "$1" in --print-rustflags) echo "-C target-cpu=native"; exit 0 ;; esac\n'
                   f'"{Path(sys.executable).as_posix()}" -c "import os; os.fstat(0)" || exit 9\n'
                   'printf %s "$CARGO_TARGET_DIR" > "$FLEET_OUT/target-dir"\n'
                   'echo "$*" >> "$FLEET_OUT/guarded"\n'
                   # clippy as cargo runs it: not without the component.
                   '[ "$1" != clippy ] || [ -z "$STUB_MISSING" ] || [ -e "$STUB_INSTALLED" ] || exit 101\n'
                   '[ "${STUB_FAIL%%:*}" != "$1" ] || exit "${STUB_FAIL#*:}"\n')
        # The tree's pinned toolchain, and the cache's lock where there is no flock (Git Bash).
        for rel, body in {"scripts/cargo-guarded.sh": guarded, "scripts/fetch-w3c-tests.sh": "exit 0\n",
                          "benches/suite/tests/isolation.py": "import sys\nsys.exit(0)\n",
                          "rust-toolchain.toml": '[toolchain]\nchannel = "1.98.1"\n',
                          "benches/suite/suitekit/lock.py": (ROOT / "benches/suite/suitekit/lock.py").read_text()}.items():
            (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / rel).write_text(body, newline="\n")
        (self.repo / "scripts/cargo-guarded.sh").chmod(0o755)
        # The pinned cargo-nextest: one executable, answering as STUB_NEXTEST says (by default with the
        # pinned version; `other`: another version; `failing`: the pinned one, but the command fails;
        # `split`: not inside the tier's run; `swapped`: another version inside it). Two archives of it as
        # get.nexte.st serves them (curl copies STUB_ARCHIVE): the tree pins the first and the executable
        # it holds by their sha256 (cargo-nextest-windows); the second holds that same executable and a
        # file more, so only the archive's own sha256 tells it apart.
        tools_txt = self.repo / "scripts/lib/gate-tools.txt"
        pinned_nextest = re.search(r"^cargo-nextest (\S+)$", tools_txt.read_text(), re.M).group(1)
        v = pinned_nextest
        runner = ('#!/bin/sh\ncase "$STUB_NEXTEST" in\n'
                  '  other) echo "cargo-nextest 0.9.1 (stand-in)" ;;\n'
                  f'  failing) echo "cargo-nextest {v}"; exit 1 ;;\n'
                  f'  split) [ -z "$NRESE_ON_BUILD_HOST" ] || exit 1; echo "cargo-nextest {v} (stand-in)" ;;\n'
                  f'  swapped) [ -n "$NRESE_ON_BUILD_HOST" ] && v=0.9.1 || v={v}; echo "cargo-nextest $v (stand-in)" ;;\n'
                  f'  *) echo "cargo-nextest {v} (stand-in)" ;;\nesac\n')
        good_archive, bad_archive, good_sum, exe_sum = nextest_archives(self.root, runner)
        self.assertEqual(pin_nextest(tools_txt, "windows", good_sum, exe_sum), 1,
                         "the tree pins the Windows archive of cargo-nextest and its executable by their sha256")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", "the commit under test")
        tree = self.tree("HEAD")
        empty = self.git(self.repo, "hash-object", "/dev/null")
        declared = self.declared()
        self.assertIsNotNone(declared, "SPEC windows-runtime: the tree declares the Python runtime its suite runs with")
        runtime, name = declared
        # The Python the tree declares (python-windows), installed in the host's cache already: it
        # reports the declared build. No other can be had here (curl fails).
        cache, seen = self.root / "cache", self.root / "suite-python"
        version, sha, build = re.search(r"^python-windows (\S+) (\S+) (.*)$",
                                        (self.repo / "scripts/lib/gate-tools.txt").read_text(), re.M).groups()
        base = cache / f"python-{version}-{sha[:12]}" / "tools"
        base.mkdir(parents=True)
        (base / "python.exe").write_text(f"#!/bin/sh\nprintf '%s\\n' '{build}'\n", newline="\n")
        (base / "python.exe").chmod(0o755)
        (stubs / "curl").write_text(CURL_ARCHIVE, newline="\n")
        (stubs / "curl").chmod(0o755)
        # The suite's own Python environment in the host's cache, made already (the tree's
        # requirements' and declared runtime's): it runs with the declared runtime, and its python
        # says what it runs.
        requirements = self.git(self.repo, "hash-object", "benches/suite/requirements.txt")
        own = cache / f"py-{requirements[:12]}-{name.removeprefix('python=')}" / "bin"
        own.mkdir(parents=True)
        (own / "runtime").write_text(f"{runtime}\n", newline="\n")
        (own / "python").write_text(f'#!/bin/sh\n[ "$1" != - ] || exec cat "{(own / "runtime").as_posix()}"\n'
                                    f'echo "$*" >> "{seen.as_posix()}"\n'
                                    f'exec "{Path(sys.executable).as_posix()}" "$@"\n', newline="\n")
        (own / "python").chmod(0o755)
        # The console's Node the tree pins (scripts/lib/gate-tools.txt node), in the host's cache
        # already, as gate-node.sh lays it out on this platform, with its record of the archive: its
        # node reports the pinned version, and npm and npx (the tier's console step) succeed.
        platform = "win-x64" if os.name == "nt" else "linux-x64"
        node_version, node_sha = re.search(rf"^node (\S+) .*?\b{platform} (\S+)",
                                           (self.repo / "scripts/lib/gate-tools.txt").read_text(), re.M).groups()
        node_entry = cache / f"node-{node_version}-{node_sha[:12]}"
        node_bin = node_entry if platform == "win-x64" else node_entry / "bin"
        node_bin.mkdir(parents=True)
        pinned_npm = self.root / "pinned-npm"
        for tool, body in {"node": f"echo v{node_version}\n", "npm": f'echo "$*" >> "{pinned_npm.as_posix()}"\n',
                           "npx": "exit 0\n"}.items():
            (node_bin / tool).write_text(f"#!/bin/sh\n{body}", newline="\n")
            (node_bin / tool).chmod(0o755)
        # The records gate-node.sh keeps of the verified archive and of the payload unpacked from it, made
        # as its unpack makes them (gate_node_seal).
        subprocess.run([BASH, "-c", '. scripts/lib/gate-node.sh && gate_node_seal "$@"', "-", node_entry.as_posix(),
                        platform, node_version, node_sha], cwd=self.repo, check=True, capture_output=True,
                       env=self.env, timeout=60)
        # The contracts its gate sent, with the pinned cargo-nextest in the cache (each case below lays out its own).
        nextest_entry = cache / "tools" / f"nextest-{pinned_nextest}-{good_sum[:12]}"
        nextest_entry.mkdir(parents=True)
        (nextest_entry / "cargo-nextest").write_text(runner, newline="\n")
        (nextest_entry / "cargo-nextest").chmod(0o755)
        self.selected_run(stubs, cache, tree, seen, pinned_npm)
        # The toolchain: there; missing, or there without clippy (another job installed the release with
        # a minimal profile), and rustup installs it; or missing and rustup can't install it.
        there, missing, no_clippy, uninstallable = None, ("toolchain", ""), ("clippy", ""), ("toolchain", "1")
        # The cargo-nextest the tree pins, in the host's cache as the job lays it out
        # (tools/nextest-<version>-<archive sha256, 12>), answering as named (STUB_NEXTEST above): with the
        # pinned version; another; the pinned one, but the command fails; or none there, and an archive to
        # fetch (the pinned one, or another) or none. `split`: the pinned one, answering the job's check and
        # not the run's (or gone in between); `swapped`: another version answering inside the run (one put
        # first on cargo's path in between). `tampered`: an entry whose executable isn't the pinned one,
        # with the pinned archive to fetch. `host-own`: the pinned entry, and a runner of the host's own in
        # $CARGO_HOME/bin, which cargo would run first.
        pinned, other, failing, absent, split, swapped = "pinned", "other", "failing", None, "split", "swapped"
        tampered, host_own = "tampered", "host-own"
        cargo_home, tampered_ran = self.root / "cargo-home", self.root / "tampered-ran"
        cases = [  # tree sent, STUB_FAIL, stdin closed, toolchain, Python gone, nextest -> exit, a record, stdin
            (tree, "", False, there, False, pinned, 0, True, "valid"),
            ("0" * 40, "", False, there, False, pinned, 3, False, None),         # another tree checked out: no verdict
            (tree, "build:101", False, there, False, pinned, 1, True, "valid"),  # a step fails: the tree fails
            # A lint of code only Windows compiles (cfg(windows)) fails the tree there (PR #68:
            # the Windows tier built and tested it, and linted nothing).
            (tree, "clippy:101", False, there, False, pinned, 1, True, "valid"),
            (tree, "build:75", False, there, False, pinned, 75, True, "valid"),  # the PC guard stopped a build: no verdict
            (tree, "", True, there, False, pinned, 0, True, "invalid"),          # no usable stdin (fleet I14): said, steps get /dev/null
            # A host the fleet places it on by `rust` (rustup) without the tree's pinned release: the job
            # installs that release through rustup, and runs.
            (tree, "", False, missing, False, pinned, 0, True, "valid"),
            # The release there without clippy: installed too, never a failed tree.
            (tree, "", False, no_clippy, False, pinned, 0, True, "valid"),
            (tree, "", False, uninstallable, False, pinned, 3, False, None),     # and if it can't be had: no verdict
            # No pinned cargo-nextest, and none can be had: no verdict, never cargo test crate by crate.
            (tree, "", False, there, False, absent, 3, False, None),
            # None there, fetched: the archive the tree pins by its sha256 is installed and runs; another
            # archive, holding a runner of the pinned version all the same, installs nothing: no verdict.
            (tree, "", False, there, False, good_archive, 0, True, "valid"),
            (tree, "", False, there, False, bad_archive, 3, False, None),
            # One of another version, or one whose version command fails: not used, fetched again: no verdict.
            (tree, "", False, there, False, other, 3, False, None),
            (tree, "", False, there, False, failing, 3, False, None),
            # Accepted by the job, then not answering inside the run: no verdict, never cargo test.
            (tree, "", False, there, False, split, 3, False, None),
            (tree, "", False, there, False, swapped, 3, False, None),
            # An entry whose executable isn't the pinned one is never run: made again from the pinned
            # archive, which runs.
            (tree, "", False, there, False, tampered, 0, True, "valid"),
            # A runner of the host's own where cargo looks first: no verdict, before anything is installed
            # (the toolchain is missing here, and rustup isn't called).
            (tree, "", False, missing, False, host_own, 3, False, None),
            # The declared Python isn't here and can't be had (the host's own ran the suite): no verdict.
            (tree, "", False, there, True, pinned, 3, False, None),
        ]
        for case, (sent, fail, closed, toolchain, gone, nextest, code, recorded, stdin) in enumerate(cases):
            out = self.root / f"out-{case}"
            out.mkdir()
            if gone:
                shutil.rmtree(base.parent)
            shutil.rmtree(nextest_entry, ignore_errors=True)
            shutil.rmtree(cargo_home, ignore_errors=True)
            (cargo_home / "bin").mkdir(parents=True)
            fetched = nextest if isinstance(nextest, Path) else good_archive if nextest == tampered else None
            if isinstance(nextest, str):
                nextest_entry.mkdir(parents=True)
                body = runner + (f': > "{tampered_ran.as_posix()}"\n' if nextest == tampered else "")
                (nextest_entry / "cargo-nextest").write_text(body, newline="\n")
                (nextest_entry / "cargo-nextest").chmod(0o755)
            if nextest == host_own:
                (cargo_home / "bin" / "cargo-nextest.exe").write_text(runner, newline="\n")
            proxied, rustup = self.root / f"proxied-{case}", self.root / f"rustup-{case}"
            lacking, rustup_fails = toolchain or ("", "")
            run = ("exec 0<&-; " if closed else "") + 'exec bash "$@"'
            done = subprocess.run(
                [BASH, "-c", run, "-", "scripts/lib/windows-job.sh", sent], cwd=self.repo,
                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120,
                env={**self.env, "PATH": stubs.as_posix() + os.pathsep + self.env["PATH"], "FLEET_OUT": str(out),
                     "FLEET_JOB": f"win-{case}", "FLEET_STEP": "1", "FLEET_HOST": "win-host", "STUB_FAIL": fail,
                     "STUB_MISSING": lacking, "STUB_INSTALLED": (self.root / f"installed-{case}").as_posix(),
                     "STUB_NO_TOOLCHAIN": proxied.as_posix(),
                     "STUB_RUSTUP_LOG": rustup.as_posix(), "STUB_RUSTUP_FAIL": rustup_fails,
                     "NRESE_GATE_CACHE": cache.as_posix(), "STUB_ARCHIVE": fetched.as_posix() if fetched else "",
                     "STUB_NEXTEST": nextest if nextest in (other, failing, split, swapped) else "",
                     "CARGO_HOME": cargo_home.as_posix(),
                     "CARGO_TARGET_DIR": (self.root / "shared-target").as_posix()})  # a host's shared one
            self.assertEqual(done.returncode, code, f"SPEC windows-run: case {case}\n{done.stdout}{done.stderr}")
            if nextest == tampered:
                self.assertFalse(tampered_ran.exists(), f"SPEC windows-nextest: a cached runner not the pinned one ran: case {case}")
            if fetched is bad_archive:
                self.assertEqual([p.name for p in nextest_entry.parent.glob("nextest-*")], [],
                                 f"SPEC windows-nextest: an archive other than the pinned one was installed: case {case}")
            self.assertFalse(proxied.exists(), "SPEC windows-toolchain: rustup's proxy installed a toolchain")
            # rustup only to install the tree's pinned release, and only where it is missing: never
            # `default`, `update`, `self update` or `uninstall` (the host's rustup home is shared).
            calls = rustup.read_text().splitlines() if rustup.exists() else []
            self.assertEqual(calls, [] if toolchain is there or nextest == host_own else
                             ["toolchain install 1.98.1 --no-self-update --profile minimal --component rustfmt,clippy"],
                             f"SPEC windows-toolchain: case {case}")
            if not recorded and nextest in (split, swapped):
                ran = (out / "guarded").read_text().splitlines()
                self.assertFalse((out / "gate.json").exists(), f"SPEC windows-nextest: case {case}")
                self.assertEqual([c for c in ran if c.split()[0] in ("test", "nextest") and "--doc" not in c.split()],
                                 [], f"SPEC windows-nextest: tests ran without the pinned nextest: case {case}")
                continue
            if not recorded:
                self.assertFalse((out / "gate.json").exists() or (out / "check.log").exists(), f"case {case}")
                continue
            built = Path((out / "target-dir").read_text())
            self.assertTrue(built.name == "target" and os.path.samefile(built.parent, self.repo),
                            f"SPEC windows-target: built in {built}, not its checkout's own target directory")
            result = json.loads((out / "gate.json").read_text())
            self.assertEqual(
                {k: result[k] for k in ("tier", "tree", "list_hash", "code", "stdin", "tracked_changes", "job",
                                        "fleet_host", "summary")},
                {"tier": "windows", "tree": tree, "list_hash": empty, "code": code, "stdin": stdin,
                 "tracked_changes": "", "job": f"win-{case}", "fleet_host": "win-host", "summary": True},
                f"SPEC windows-record: case {case}")
            failed = dict([fail.split(":")]) if fail else {}
            if code == 75:  # no step after it: no other could make a verdict of it
                self.assertEqual([(s["name"], s["code"]) for s in result["steps"]], [("W3C data", 0), ("build", 75)],
                                 f"SPEC windows-run: case {case}")
                continue
            self.assertEqual([(s["name"], s["code"]) for s in result["steps"]],
                             [("W3C data", 0), ("build", int(failed.get("build", 0))),
                              ("clippy", int(failed.get("clippy", 0))), ("test", 0), ("doc tests", 0),
                              ("crate scan", 0), ("suite contracts", 0), ("console dependencies", 0),
                              ("console typecheck", 0), ("console tests", 0)],
                             f"SPEC windows-run: case {case}")
            ran_tests = [(c.split()[0], "--doc" in c.split()) for c in (out / "guarded").read_text().splitlines()
                         if c.split()[0] in ("test", "nextest")]
            self.assertEqual(ran_tests, [("nextest", False), ("test", True)],
                             f"SPEC windows-nextest: the tests ran under cargo nextest, cargo test only for the doc"
                             f" tests: case {case}")
            self.assertEqual(result["nextest"].split()[:2], ["cargo-nextest", pinned_nextest],
                             f"SPEC windows-nextest: the record names the nextest it ran: case {case}")
            self.assertEqual(result["attempt"], (out / "attempt").read_text().strip())
            self.assertRegex(result["identity"],
                             rf"^rustc-1\.98\.1-abcdef123456 flags=-C_target-cpu=native tools=[0-9a-f]{{12}} {name}$",
                             "SPEC windows-runtime: the identity names the declared runtime, as the pass's key does")
            self.assertEqual(result["runtime"], runtime, "SPEC windows-runtime: the record states what the suite ran with")
            ran = seen.read_text() if seen.exists() else ""
            self.assertIn("benches/suite/tests/isolation.py", ran,
                          f"SPEC windows-python: the suite contracts ran with the host's Python: case {case}")
            seen.unlink()
            self.assertIn("ci --no-audit --no-fund", pinned_npm.read_text() if pinned_npm.exists() else "",
                          f"SPEC windows-node: the console step ran with the pinned Node's npm: case {case}")
            pinned_npm.unlink()

    def selected_run(self, stubs, cache, tree, seen, pinned_npm):
        """The contracts its gate sent (NRESE_CONTRACTS, pkg/contracts-by-reads): those alone run, the
        crate scan its own step, and the record's list is theirs, which the gate checks it against."""
        out = self.root / "out-selected"
        out.mkdir()
        done = subprocess.run(
            [BASH, "scripts/lib/windows-job.sh", tree], cwd=self.repo, stdin=subprocess.DEVNULL, capture_output=True,
            text=True, timeout=120,
            env={**self.env, "PATH": stubs.as_posix() + os.pathsep + self.env["PATH"], "FLEET_OUT": str(out),
                 "FLEET_JOB": "win-selected", "FLEET_STEP": "1", "FLEET_HOST": "win-host",
                 "STUB_RUSTUP_LOG": (self.root / "rustup-selected").as_posix(), "NRESE_GATE_CACHE": cache.as_posix(),
                 "NRESE_CONTRACTS": "crate_scan test_a test_c"})
        self.assertEqual(done.returncode, 0, f"{done.stdout}{done.stderr}")
        result = json.loads((out / "gate.json").read_text())
        listed = subprocess.run(["git", "hash-object", "--stdin"], input=b"crate_scan\ntest_a\ntest_c\n",
                                capture_output=True, cwd=self.repo, env=self.env, check=True).stdout.decode().strip()
        self.assertEqual(result["list_hash"], listed, "SPEC windows-select: the record names the list it ran")
        self.assertIn(("crate scan", 0), [(s["name"], s["code"]) for s in result["steps"]], "SPEC windows-select")
        ran = seen.read_text().splitlines()
        self.assertIn("benches/suite/tests/isolation.py crate_scan", ran, "SPEC windows-select: the crate scan")
        self.assertIn("benches/suite/tests/isolation.py test_a test_c", ran, "SPEC windows-select: those alone")
        self.assertFalse(any("discover" in line for line in ran), "SPEC windows-select: all of them ran")
        seen.unlink()
        pinned_npm.unlink()


class SuitePython(unittest.TestCase):
    """scripts/lib/suite-python.sh, the gate jobs' one step for the suite's Python packages: an
    environment of their own per version of the requirements, made from the host's Python under the
    cache's lock, aside, and moved into place whole, so that no job meets another's half-made one or
    loses the one it uses to another."""

    def setUp(self):
        if BASH is None:
            self.skipTest("needs bash")
        temp = tempfile.TemporaryDirectory(prefix="nrese-suite-python-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.cache, self.seen = self.root / "cache", self.root / "seen"
        requirements = self.root / "requirements.txt"
        requirements.write_text("scipy==1.17.1\n", newline="\n")
        # The host's Python: `-m venv DIR` makes DIR/bin/python (itself; with LAYOUT=windows
        # DIR/Scripts/python.exe, and Scripts/python as Git Bash finds python.exe), whose runtime
        # (a script on stdin, suite_python_runtime) is REPORTS, where set; its `-m pip install`
        # fails where FAIL is set, and anything else (suitekit/lock.py, where there is no flock) is the
        # real Python's. WAITING, where set, is made as the job comes to the cache's lock: here, or in
        # flock's stand-in where there is a flock.
        self.host = self.root / "python"
        self.host.write_text('#!/bin/sh\ncase "$1 $2" in\n'
                             '  "-m venv") echo "$1 $2" >> "$SEEN"\n'
                             '    if [ "$LAYOUT" = windows ]; then\n'
                             '      mkdir -p "$3/Scripts" && cp "$0" "$3/Scripts/python.exe" && cp "$0" "$3/Scripts/python"\n'
                             '    else mkdir -p "$3/bin" && cp "$0" "$3/bin/python"\n'
                             '      [ -z "$REPORTS" ] || printf "%s\\n" "$REPORTS" > "$3/bin/python.reports"; fi ;;\n'
                             '  "-m pip") echo "$1 $2" >> "$SEEN"; [ -z "$FAIL" ] ;;\n'
                             '  "- ") cat "$0.reports" ;;\n'
                             '  *) [ -z "$WAITING" ] || : > "$WAITING"; exec "$PYTHON" "$@" ;;\nesac\n',
                             newline="\n")
        self.host.chmod(0o755)
        self.path = os.environ.get("PATH", "")
        flock = shutil.which("flock")
        if flock:
            stand_in = self.root / "stand-ins" / "flock"
            stand_in.parent.mkdir()
            stand_in.write_text(f'#!/bin/sh\n[ -z "$WAITING" ] || : > "$WAITING"\nexec "{flock}" "$@"\n',
                                newline="\n")
            stand_in.chmod(0o755)
            self.path = f"{stand_in.parent}{os.pathsep}{self.path}"
        # HOOK, where set: a file of functions the shell takes first, to look on.
        self.command = [BASH, "-c", '. "${HOOK:-/dev/null}" && . scripts/lib/suite-python.sh && suite_python "$@"', "-",
                        self.cache.as_posix(), requirements.as_posix(), self.host.as_posix()]
        digest = subprocess.run(["git", "hash-object", str(requirements)], capture_output=True, text=True,
                                check=True).stdout.strip()
        self.env = self.cache / f"py-{digest[:12]}"

    def environment(self, **extra: str) -> dict:
        # The suite's git policy (isolation.inherit), none of a calling gate's or job's settings.
        return isolation.inherit(*LEAKS, **{"PATH": self.path, "SEEN": self.seen.as_posix(),
                                            "PYTHON": sys.executable, **extra})

    def made(self, *runtime: str, **extra: str) -> subprocess.CompletedProcess:
        return subprocess.run([*self.command, *runtime], cwd=ROOT, capture_output=True, text=True, timeout=60,
                              env=self.environment(**extra))

    def assert_used_now(self, entry: Path, since: float):
        """ENTRY's mark says that it was used between SINCE and now, in whole seconds."""
        self.assertTrue(int(since) <= int((entry / ".last-used").read_text()) <= time.time(), "SPEC tools-marked")

    def left(self) -> list:
        """The environments in the cache, whole or half."""
        return sorted(p.name for p in self.cache.glob("py-*"))

    def test_an_environment_is_made_once_and_only_whole(self):
        done = self.made(FAIL="1")
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("the suite's Python packages didn't install", done.stderr)
        self.assertEqual(self.left(), [], "SPEC suite-python: a failed install leaves no environment, whole or half")
        began = time.time()
        done = self.made()
        self.assertEqual((done.returncode, Path(done.stdout.strip())), (0, self.env / "bin"), done.stderr)
        self.assertEqual(self.left(), [self.env.name], "SPEC suite-python: the environment, moved into place")
        self.assert_used_now(self.env, began)  # whoever takes it, the first too, marks it as used
        (self.env / ".last-used").write_text("1\n")
        began = time.time()
        made_once = self.seen.read_text()
        self.assertEqual((self.made().stdout.strip(), self.seen.read_text()), (done.stdout.strip(), made_once),
                         "SPEC suite-python: an environment there is used as it is, never made again")
        self.assert_used_now(self.env, began)

    def test_an_entrys_mark_is_whole_at_every_moment_or_the_entry_isnt_handed_out(self):
        """Spec (23 Dec 2026: the gates' sweep reads a mark at any moment, and takes an empty or missing one for the
        folder's own date): while a job renews the mark of an environment 30 days old, it is whole before and after
        each write and move (HOOK's echo and mv look). One that can't be written gives no environment and says
        why; an environment gone meanwhile is made again."""
        self.assertEqual(self.made().returncode, 0)
        mark, looks, hook = self.env / ".last-used", self.root / "looks", self.root / "hook.sh"
        mark.write_text(f"{int(time.time())}\n")
        os.utime(self.env, (time.time() - 30 * 86400,) * 2)
        hook.write_text('look() { if [ -s "$MARK" ]; then builtin echo whole; else builtin echo torn; fi >> "$LOOKS"; }\n'
                        'echo() { look; builtin echo "$@"; }\nmv() { look; command mv "$@"; local s=$?; look; return $s; }\n',
                        newline="\n")
        watched = {"HOOK": hook.as_posix(), "MARK": mark.as_posix(), "LOOKS": looks.as_posix()}
        with self.subTest("whole while it is renewed"):
            done = self.made(**watched)
            self.assertEqual((done.returncode, set(looks.read_text().split())), (0, {"whole"}),
                             f"SPEC mark-whole\n{done.stderr}")
        mark.unlink()
        mark.mkdir()  # nothing can be written there
        with self.subTest("it can't be written"):
            done = self.made()
            self.assertEqual((done.returncode, done.stdout, "can't be marked" in done.stderr), (1, "", True),
                             f"SPEC mark-or-nothing\n{done.stderr}")
            self.assertEqual(self.left(), [self.env.name], "SPEC mark-or-nothing: and nothing is left beside it")
        mark.rmdir()
        hook.write_text('mv() { [ -e "$LOOKS" ] || { : > "$LOOKS"; rm -rf "${MARK%/*}"; }; command mv "$@"; }\n', newline="\n")
        looks.unlink()
        self.seen.unlink()
        done = self.made(**watched)
        self.assertEqual((done.returncode, self.seen.read_text(), self.left()), (0, "-m venv\n-m pip\n", [self.env.name]),
                         f"SPEC mark-gone\n{done.stderr}")

    def test_a_job_that_waited_for_the_lock_uses_the_environment_made_meanwhile(self):
        """A job that found no environment removed the one another job
        had made meanwhile, while that job was about to use it."""
        waiting = self.root / "waiting"
        with lock(self.cache / "py.lock"):  # another job, making it
            job = subprocess.Popen(self.command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   text=True, env=self.environment(WAITING=waiting.as_posix()))
            self.addCleanup(job.kill)
            deadline = time.monotonic() + 30  # a bound for a job that never comes to the lock
            while not waiting.exists() and job.poll() is None and time.monotonic() < deadline:
                time.sleep(0.05)
            self.assertTrue(waiting.exists(), "SPEC suite-python: a job that finds none waits for the cache's lock")
            (self.env / "bin").mkdir(parents=True)
            shutil.copy(self.host, self.env / "bin" / "python")
            (self.env / "theirs").touch()
        out, err = job.communicate(timeout=60)
        self.assertEqual((job.returncode, Path(out.strip())), (0, self.env / "bin"), err)
        self.assertTrue((self.env / "theirs").exists(),
                        "SPEC suite-python: then uses the one made meanwhile, never removing it")
        self.assertFalse(self.seen.exists(), "SPEC suite-python: and makes none itself")

    def test_what_a_killed_job_left_goes_under_the_lock(self):
        """A job killed while making one left its `.partial-*`, which
        nothing removed (no cache sweep runs on Windows)."""
        (self.cache / f"{self.env.name}.partial-a1b2c3" / "Lib").mkdir(parents=True)
        (self.cache / f"{self.env.name}.partial-d4e5f6").write_text("")  # a mark it was writing
        (self.env / "Lib").mkdir(parents=True)  # and one without a Python, no environment
        done = self.made()
        self.assertEqual((done.returncode, Path(done.stdout.strip())), (0, self.env / "bin"), done.stderr)
        self.assertEqual(self.left(), [self.env.name],
                         "SPEC suite-python: what a killed job left goes, once the next job holds the lock")

    def test_on_windows_its_python3_is_the_suites_too(self):
        """The environment's programs held python.exe alone, so a script's or a test's `python3`
        reached the host's, on one Windows host the Store's stub (windows-job-python, 31 Oct 2026). The
        environment carries python3.exe, a copy of its launcher, and one made without it is made again."""
        scripts = self.env / "Scripts"
        scripts.mkdir(parents=True)
        shutil.copy(self.host, scripts / "python.exe")  # one made before, without python3.exe
        done = self.made(LAYOUT="windows")
        self.assertEqual((done.returncode, Path(done.stdout.strip())), (0, scripts), done.stderr)
        self.assertTrue((scripts / "python3.exe").exists(), "SPEC suite-python: python3 is the suite's on Windows")
        self.assertEqual((scripts / "python3.exe").read_bytes(), (scripts / "python.exe").read_bytes(),
                         "SPEC suite-python: python3.exe is the environment's own launcher")

    def test_with_a_declared_runtime_only_an_environment_running_with_it_is_the_suites(self):
        """PR #76: an environment was taken by its requirements and a Python's being in
        it, whatever Python and packages it ran with. With a declared runtime (gate_runtime) one that
        runs with another is made again, and one made that doesn't run with it either is refused."""
        declared = "python 3.13.3 (stand-in)\nscipy==1.17.1"
        # bytes: a text-mode pipe on Windows would add CR, which the environment's key has none of
        digest = subprocess.run(["git", "hash-object", "--stdin"], input=f"{declared}\n".encode(), capture_output=True,
                                check=True).stdout.decode().strip()
        env = self.cache / f"{self.env.name}-{digest[:12]}"
        (env / "bin").mkdir(parents=True)
        shutil.copy(self.host, env / "bin" / "python")
        (env / "bin" / "python.reports").write_text("python 3.14.0 (another)\nscipy==1.17.1\n", newline="\n")
        done = self.made(declared, REPORTS=declared)
        self.assertEqual((done.returncode, Path(done.stdout.strip())), (0, env / "bin"),
                         f"SPEC suite-python: the declared runtime's environment\n{done.stderr}")
        self.assertEqual(((env / "bin" / "python.reports").read_text(), self.seen.read_text()),
                         (f"{declared}\n", "-m venv\n-m pip\n"),
                         "SPEC suite-python: one running with another runtime is made again")
        # A Python whose environments run with another runtime than the one declared: refused.
        done = self.made("python 3.13.3 (stand-in)\nscipy==1.17.2", REPORTS=declared)
        self.assertNotEqual(done.returncode, 0, f"SPEC suite-python: an environment not of the declared runtime\n"
                                                f"{done.stdout}")
        self.assertIn("doesn't run with the declared Python", done.stderr)
        self.assertEqual(self.left(), [env.name], "SPEC suite-python: and nothing of it is left")

    def test_the_declared_windows_python_is_python_orgs_package_by_its_sha256(self):
        """suite_python_windows: python.org's NuGet package of the declared version, taken only with
        the declared sha256, unpacked once under the lock; one that doesn't report the declared build
        is fetched again."""
        build = "3.13.3 (stand-in build) [MSC v.1943 64 bit (AMD64)]"
        package = self.root / "python.nupkg"
        with zipfile.ZipFile(package, "w") as z:
            z.writestr("tools/python.exe", f"#!/bin/sh\nprintf '%s\\n' '{build}'\n")
            z.writestr("python.nuspec", "<package/>\n")
        sha = hashlib.sha256(package.read_bytes()).hexdigest()
        # curl copies the package (and says which it was asked for), unzip unpacks it with Python's zipfile.
        fetch = self.root / "fetch"
        fetch.mkdir()
        for name, body in {"curl": 'while [ $# -gt 1 ]; do [ "$1" != -o ] || out=$2; shift; done\n'
                                   'echo "$1" >> "$SEEN"\ncp "$PACKAGE" "$out"\n',
                           "unzip": '"$PYTHON" -m zipfile -e "$2" "$4" && chmod +x "$4/tools/python.exe"\n'}.items():
            (fetch / name).write_text(f"#!/bin/sh\n{body}", newline="\n")
            (fetch / name).chmod(0o755)
        python = self.cache / f"python-3.13.3-{sha[:12]}" / "tools" / "python.exe"

        def windows(declared_sha):
            return subprocess.run(
                [BASH, "-c", '. scripts/lib/suite-python.sh && suite_python_windows "$@"', "-", self.cache.as_posix(),
                 "3.13.3", declared_sha, build], cwd=ROOT, capture_output=True, text=True, timeout=60,
                env=self.environment(PATH=f"{fetch.as_posix()}{os.pathsep}{self.path}", PACKAGE=package.as_posix(),
                                     NRESE_PYTHON=self.host.as_posix()))

        done = windows("0" * 64)
        self.assertNotEqual(done.returncode, 0, "SPEC suite-python: a package not of the declared sha256 was taken")
        self.assertEqual(sorted(p.name for p in self.cache.glob("python-*")), [],
                         f"SPEC suite-python: nothing of it is left\n{done.stderr}")
        url = "https://api.nuget.org/v3-flatcontainer/python/3.13.3/python.3.13.3.nupkg\n"
        for attempt in ("fetched", "there"):
            began = time.time()
            done = windows(sha)
            self.assertEqual((done.returncode, Path(done.stdout.strip())), (0, python),
                             f"SPEC suite-python: python.org's package, {attempt}\n{done.stderr}")
            self.assertEqual(self.seen.read_text(), url * 2, f"SPEC suite-python: fetched once ({attempt})")
            self.assert_used_now(python.parents[1], began)
            (python.parents[1] / ".last-used").write_text("1\n")
        python.write_text("#!/bin/sh\necho 3.12.0\n", newline="\n")  # no longer the declared build
        done = windows(sha)
        self.assertEqual((done.returncode, self.seen.read_text().count(url)), (0, 3),
                         f"SPEC suite-python: one not reporting the declared build is fetched again\n{done.stderr}")
        # `exec "$1"`, not a lone `"$1"`: Git Bash started by Windows' Python takes that one's quotes apart.
        self.assertEqual(subprocess.run([BASH, "-c", 'exec "$1"', "-", python.as_posix()], capture_output=True,
                                        text=True).stdout.strip(), build)


if __name__ == "__main__":
    unittest.main()
