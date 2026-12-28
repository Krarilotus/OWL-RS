"""Programs over a released version, built once per host and kept (benches/kept/kept.sh).

Spec: benches/kept/README.md. Cargo and rustc are stand-ins: what the keeper builds, when, and what it hands out.

Run: python benches/suite/tests/isolation.py test_kept
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import isolation

READS = ("benches/kept/", "benches/count/night.py", "benches/count/night.toml", "benches/count/report.py", "benches/suite/suitekit/lock.py", "scripts/lib/disk.sh",
         "scripts/lib/gate-key.sh", "scripts/lib/gate-publish.sh", "scripts/lib/ns.sh", "scripts/lib/source-at.sh",
         "scripts/lib/suite-python.sh", "scripts/tests-ran.sh")
ROOT = Path(__file__).resolve().parents[3]
BASH = shutil.which("bash")
TOOLS = [read for read in READS if not read.endswith("night.toml")]

# A workspace with one program of its own, and what a folder beside it is asked for: `metadata` names the targets, `build`
# writes a program that says what it was built from. No variable of the job's reaches it: what a test wants of it stands in a
# file beside it (`orders`), as do its calls and the environment it was given.
CARGO = """#!/usr/bin/env python
import json, os, pathlib, sys
here, args, beside = pathlib.Path.cwd(), sys.argv[1:], pathlib.Path(__file__).parent
orders = json.loads((beside / "orders").read_text())
folder = (here / "src/main.rs").exists()
name = "a-kit" if folder else "nrese-store"
if folder and (here / "Cargo.toml").read_text().split().count("[workspace]") != 1:
    sys.exit("error: current package believes it's in a workspace when it's not")
if args[0] == "metadata":
    if "--no-deps" not in args and "RESOLVES" in orders:
        with open("Cargo.lock", "a") as lock:
            lock.write(orders["RESOLVES"])
    targets = [{"kind": ["bin"], "name": "kit"}] if folder else [{"kind": ["lib"], "name": "perf_lab"}, {"kind": ["example"], "name": "perf_lab"}]
    print(json.dumps({"packages": [{"name": name, "targets": targets}]}))
    sys.exit()
with open(beside / "calls", "a") as calls:
    print(*args, file=calls)
(beside / "environment").write_text(json.dumps(dict(os.environ)))
if args[0] in orders.get("FAILS", ""):
    sys.exit("error: no such type")
if args[0] == "test":
    print(f"test result: ok. {orders.get('RUN', 1)} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s")
    sys.exit()
crate = (here / ("../crates/lib.rs" if folder else "crates/lib.rs")).read_text().strip()
own = (here / "src/main.rs").read_text().strip() if folder else "its own"
built = pathlib.Path(os.environ["CARGO_TARGET_DIR"]) / "built"
built.parent.mkdir(parents=True, exist_ok=True)
built.write_text(f'''#!/bin/sh\\ncat << 'END'\\n{crate}, {own}\\nEND\\n''', newline="\\n")
built.chmod(0o755)
print(json.dumps({"reason": "compiler-artifact", "executable": None}))
print(json.dumps({"reason": "compiler-artifact", "executable": str(built)}))
"""
RUSTC = """#!/bin/sh
case "$*" in
  *target-cpus*) [ "${RUSTUP_TOOLCHAIN:-1.0.0}" = 1.0.0 ] && echo "    native  - the CPU of this host (currently ${CPU:-znver4})." ;;
  *) printf 'rustc 1\\nrelease: %s\\ncommit-hash: 0123456789abcdef\\n' "${RUSTC_RELEASE:-1.0.0}" ;;
esac
"""
LOCK = 'version = 4\n\n[[package]]\nname = "rayon"\nversion = "1.0.0"\nsource = "registry"\n'
RELEASE = {"Cargo.toml": "[workspace]\n", "Cargo.lock": LOCK, "crates/lib.rs": "the release's crate\n",
           "rust-toolchain.toml": '[toolchain]\nchannel = "1.0.0"\n', "scripts/lib/gate-tools.txt": "none\n",
           "benches/suite/requirements.txt": "none\n"}


@unittest.skipUnless(BASH, "the keeper is a bash script")
class Keeper(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nrese-kept-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        (bin_dir / "cargo.py").write_text(CARGO, newline="\n")
        for name, text in {"cargo": '#!/bin/sh\nexec "$NRESE_PYTHON" "${0%/*}/cargo.py" "$@"\n', "rustc": RUSTC,
                           "cc": "#!/bin/sh\necho cc 1\n"}.items():
            (bin_dir / name).write_text(text, newline="\n")
            (bin_dir / name).chmod(0o755)
        self.beside, self.cache = bin_dir, self.root / "cache"
        self.order()
        self.env = isolation.inherit("NRESE_", "FLEET_", "CARGO_", "RUST", PATH=bin_dir.as_posix() + os.pathsep + os.environ["PATH"],
                                     NRESE_PYTHON=sys.executable,
                                     NRESE_GATE_CACHE=self.cache.as_posix(), NRESE_KEPT_FREE_GB="0", PYTHONDONTWRITEBYTECODE="1")
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "-q")
        self.release = self.commit(RELEASE)
        tree = self.git("rev-parse", "HEAD^{tree}")
        for read in TOOLS:
            copy = shutil.copytree if read.endswith("/") else shutil.copy
            (self.repo / read).parent.mkdir(parents=True, exist_ok=True)
            copy(ROOT / read, self.repo / read)
        self.head = self.commit({"crates/lib.rs": "a later crate\n", "benches/count/night.toml":
                                 f'[release]\nname = "v1"\ncommit = "{self.release}"\ntree = "{tree}"\n'})
        self.kit = self.root / "a-kit"
        (self.kit / "src").mkdir(parents=True)
        (self.kit / "Cargo.toml").write_text("[package]\n")
        (self.kit / "src/main.rs").write_text("the kit\n")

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

    def order(self, **orders):
        (self.beside / "orders").write_text(json.dumps(orders))

    def start(self, *args, **env):
        return subprocess.Popen([BASH, (self.repo / "benches/kept/kept.sh").as_posix(), *args], cwd=self.root, text=True,
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env={**self.env, **env})

    def ask(self, *args, **env):
        """(exit, the path printed, the log)"""
        run = self.start(*args, **env)
        out, log = run.communicate(timeout=60)
        return run.returncode, out.strip(), log

    def says(self, path):
        return subprocess.run([BASH, "-c", 'exec "$1"', "-", path], capture_output=True, text=True, timeout=20).stdout.strip()

    def builds(self):
        calls = self.beside / "calls"
        return calls.read_text().splitlines() if calls.exists() else []


class KeptOnce(Keeper):
    def test_a_program_is_built_from_the_release_s_own_source_once(self):
        # Asked by the release's name, by its commit or by another commit with its tree, it is one program.
        same = self.git("commit-tree", f"{self.release}^{{tree}}", "-m", "the same tree")
        paths = set()
        for version in ("v1", self.release, same):
            code, path, log = self.ask(version, "perf_lab")
            self.assertEqual((code, self.says(path)), (0, "the release's crate, its own"), f"SPEC kept-version {version}\n{log}")
            paths.add(path)
        self.assertEqual((len(paths), len(self.builds())), (1, 1), "SPEC kept-once")
        self.assertIn("-p nrese-store --example perf_lab", self.builds()[0])
        self.assertEqual([p.name for p in self.cache.glob("kept/*/*") if p.is_dir() and p.name not in path], [], "SPEC kept-clean")

    def test_a_folder_is_laid_beside_the_release_s_crates(self):
        code, path, log = self.ask("v1", self.kit.as_posix())
        self.assertEqual((code, self.says(path)), (0, "the release's crate, the kit"), f"SPEC kept-folder\n{log}")
        # One with a [workspace] line of its own, too. Its prepare.sh may change the crates first, in the release's
        # source and nowhere else.
        (self.kit / "Cargo.toml").write_text("[package]\n\n[workspace]\n")
        (self.kit / "prepare.sh").write_text("echo 'a changed crate' > crates/lib.rs\n", newline="\n")
        code, path, log = self.ask("v1", self.kit.as_posix())
        self.assertEqual((code, self.says(path)), (0, "a changed crate, the kit"), f"SPEC kept-prepare\n{log}")
        self.assertEqual(self.git("status", "--porcelain"), "", "SPEC kept-prepare: the checkout is untouched")

    def test_a_program_that_changed_is_built_again_and_the_log_says_so(self):
        _, path, _ = self.ask("v1", "perf_lab")
        with open(path, "a") as program:
            program.write("\n")
        code, again, log = self.ask("v1", "perf_lab")
        self.assertEqual((code, again, len(self.builds())), (0, path, 2), f"SPEC kept-damaged\n{log}")
        self.assertEqual((self.says(path), "isn't what was kept" in log), ("the release's crate, its own", True), log)

    def test_two_jobs_at_once_build_it_once(self):
        runs = [self.start("v1", "perf_lab") for _ in range(2)]
        said = [run.communicate(timeout=60) for run in runs]
        self.assertEqual(([run.returncode for run in runs], len({out for out, _ in said}), len(self.builds())), ([0, 0], 1, 1),
                         f"SPEC kept-together\n{said}")


class KeptClosed(Keeper):
    def test_the_job_s_environment_does_not_reach_a_build(self):
        # Spec (review, 28 Dec 2026): only what the key holds gets in. RUSTUP_TOOLCHAIN outranks the release's own toolchain file,
        # CC and CFLAGS reach the C code, NRESE_BUILD_REVISION is compiled into the server; and where RUSTFLAGS isn't set at all,
        # cargo takes a host's own.
        _, path, _ = self.ask("v1", "perf_lab")
        shutil.rmtree(self.cache)
        job = {"RUSTUP_TOOLCHAIN": "nightly", "CC": "clang", "CFLAGS": "-O0", "NRESE_BUILD_REVISION": "another", "RUSTC_WRAPPER": "sccache",
               "CARGO_PROFILE_RELEASE_LTO": "off", "CARGO_BUILD_JOBS": "3"}
        code, again, log = self.ask("v1", "perf_lab", **job)
        self.assertEqual((code, again), (0, path), f"SPEC kept-closed: the same entry\n{log}")
        given = json.loads((self.beside / "environment").read_text())
        self.assertEqual({name: given.get(name) for name in (*job, "RUSTFLAGS")},
                         {**dict.fromkeys(job), "RUSTUP_TOOLCHAIN": "1.0.0", "CARGO_BUILD_JOBS": "3", "RUSTFLAGS": ""}, "SPEC kept-closed")

    def test_a_folder_s_own_tests_run_before_its_program_is_kept(self):
        # In the build's target and profile; one that has none is built alone. After a red one there is no program.
        self.ask("v1", self.kit.as_posix())
        self.assertEqual([call.split()[0] for call in self.builds()], ["build"], "SPEC kept-tests: none")
        (self.kit / "tests").mkdir()
        (self.kit / "tests/kit.rs").write_text("a test\n")
        for orders, why in (({"FAILS": "test"}, "error: no such type"), ({"RUN": 0}, "none ran")):
            self.order(**orders)
            code, path, log = self.ask("v1", self.kit.as_posix(), "lab")
            self.assertEqual((code != 0, path, why in log), (True, "", True), f"SPEC kept-tests: {why}\n{log}")
        self.order()
        code, path, log = self.ask("v1", self.kit.as_posix(), "lab")
        self.assertEqual((code, self.says(path)), (0, "the release's crate, the kit"), f"SPEC kept-tests: green\n{log}")
        self.assertEqual([(call.split()[0], "--profile lab" in call) for call in self.builds()[1:]],
                         [("build", True), ("test", True)] * 3, "SPEC kept-tests")


class KeptApart(Keeper):
    def test_what_a_program_is_made_of_names_it(self):
        paths = [self.ask("v1", self.kit.as_posix())[1]]
        # Cargo reads the settings in its home, and those in the user's where that is another place.
        (self.root / "home/.cargo").mkdir(parents=True)
        (self.root / "home/.cargo/config.toml").write_text("[target.x]\nlinker = 'z'\n")
        (self.root / "cargo").mkdir()
        (self.root / "cargo/config.toml").write_text("[target.x]\nlinker = 'y'\n")
        for args, env in (((), {"RUSTC_RELEASE": "1.0.1"}), ((), {"CPU": "znver5"}), ((), {"RUSTFLAGS": "--cfg other"}), (("lab",), {}),
                          ((), {"CARGO_HOME": (self.root / "cargo").as_posix()}),
                          ((), {"CARGO_HOME": (self.root / "cargo").as_posix(), "HOME": (self.root / "home").as_posix()})):
            paths.append(self.ask("v1", self.kit.as_posix(), *args, **env)[1])
        (self.kit / "src/main.rs").write_text("the kit, changed\n")
        paths.append(self.ask("v1", self.kit.as_posix())[1])
        self.assertEqual((len(set(paths)), len(self.builds())), (8, 8), "SPEC kept-key: toolchain, CPU, flags, profile, cargo's settings, source")
        self.assertIn("--profile lab", self.builds()[4])

    def test_what_can_change_is_refused_and_nothing_is_built(self):
        # A commit that is no release, a program nobody has, and a crate that the release's lock doesn't pin: it would be
        # another one on another day.
        unpinned = '\n[[package]]\nname = "new"\nversion = "1.0.0"\nsource = "registry"\n'
        linked = self.root / "linked"
        shutil.copytree(self.kit, linked)
        cases = [((self.head, "perf_lab"), {}, "no release"), (("v1", "no_such"), {}, "no program no_such"),
                 (("v1", self.kit.as_posix()), {"RESOLVES": unpinned}, "new 1.0.0")]
        try:
            (linked / "outside").symlink_to(self.kit / "Cargo.toml")
            cases.append((("v1", linked.as_posix()), {}, "symbolic link"))  # what it names isn't in the key
        except OSError:
            pass  # a Windows user without the right to make one
        for args, orders, why in cases:
            with self.subTest(why):
                self.order(**orders)
                code, path, log = self.ask(*args)
                self.assertEqual((code != 0, path, self.builds(), why in log), (True, "", [], True), f"SPEC kept-refused\n{log}")

    def test_a_build_that_fails_leaves_no_program_and_shows_its_error(self):
        self.order(FAILS="build")
        code, path, log = self.ask("v1", "perf_lab")
        self.assertEqual((code != 0, path, "error: no such type" in log), (True, "", True), f"SPEC kept-failed\n{log}")
        self.order()
        self.assertEqual(self.ask("v1", "perf_lab")[0], 0, "SPEC kept-failed: the next job builds it")


if __name__ == "__main__":
    unittest.main()
