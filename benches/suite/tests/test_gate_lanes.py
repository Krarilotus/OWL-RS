"""Two Linux gates side by side on one host (scripts/lib/gate-job.sh, NRESE_GATE_BORROW): a push gate whose
own lane is taken runs in quick's, and a quick check in push's. A lane is its lock and all a gate writes
under it. A pass from a borrowed lane is marked, and a push that lands doesn't take it.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_gate_lanes.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import json
import os
from pathlib import Path
import shutil
import signal
import time
import unittest

import test_push_gate as fixture  # the push gate's scratch repository and fleet stand-in (its tests aren't rerun here)
import test_quick_check as quick  # the gate job's host

READS = (".githooks/pre-push", "benches/suite/suitekit/", "benches/suite/tests/test_push_gate.py",
         "benches/suite/tests/test_quick_check.py",
         "rust-toolchain.toml", "scripts/cargo-guarded.sh", "scripts/check.sh", "scripts/lib/*", "scripts/ratchet.py")

ZERO = fixture.ZERO
LINE = "refs/heads/refactor/engine-v2"


class BorrowedPass(fixture.Repo):
    """The hook and check.sh with the stand-in fleet, whose push gate ran in the lane its record names."""

    def answer(self, tip, files, lane=None):
        """The fleet passes TIP's push tier for FILES, run in LANE (None: its own), and its Windows part."""
        self.fleet("done", self.tree(tip), files, separate=True)
        record = self.fake / "push" / "results" / "out" / "gate.json"
        record.write_text(json.dumps({**json.loads(record.read_text()), "lane": lane}))
        self.fleet("done", self.tree(tip), tier="windows", separate=True)

    def gated(self, ref, tip, base):
        """A push of TIP to REF from BASE: (its exit is 0, the push gates submitted so far, what it said)."""
        done = self.push((ref, tip, ref, base))
        jobs = [path.read_text() for path in self.fake.glob("job-*.toml")]
        return done.returncode == 0, sum("windows-job.ps1" not in job for job in jobs), done.stdout + done.stderr

    def passes(self):
        path = Path(self.git(self.repo, "rev-parse", "--absolute-git-dir")) / "nrese-gate-passed"
        lines = path.read_text().splitlines() if path.exists() else []
        return [line.split(" | ")[0].split() for line in lines if line.startswith("push ")]

    def test_a_pass_from_a_borrowed_lane_serves_a_package_and_never_a_landing(self):
        # Spec (23 Dec 2026, hole 2): such a pass lets a package's push through and is remembered for its exact
        # files and for fewer; a push that lands, exact or fewer, is gated again, and lands on its own lane's
        # pass. Scripts from before the lanes, which look for `<key> |`, don't find the marked one.
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        self.answer(tip, ["a.txt", "b.txt"], "borrowed")
        package = [self.gated("refs/heads/pkg/x", tip, ZERO)]
        self.fleet("pending", separate=True)
        package += [self.gated("refs/heads/pkg/y", tip, ZERO), self.gated("refs/heads/pkg/x", tip, first)]
        self.assertEqual([p[:2] for p in package], [(True, 1)] * 3, f"SPEC borrowed-serves-a-package\n{package}")
        for submitted, base in ((2, self.base), (3, first)):
            landing = self.gated(LINE, tip, base)
            self.assertEqual(landing[:2], (False, submitted), f"SPEC borrowed-never-lands\n{landing[2]}")
        self.assertEqual([key[-1] for key in self.passes()], ["borrowed"], "SPEC borrowed-unseen-by-older-scripts")
        self.answer(tip, ["a.txt", "b.txt"])
        own = self.gated(LINE, tip, self.base)
        self.fleet("pending", separate=True)
        again = self.gated(LINE, tip, self.base)
        self.assertEqual((own[:2], again[:2]), ((True, 4), (True, 4)), f"SPEC own-lane-lands\n{own[2]}{again[2]}")

    def test_a_landings_own_gate_that_ran_in_a_borrowed_lane_is_no_verdict(self):
        # Spec (as above): nor does a landing take the result of its own job when that ran in a borrowed lane.
        tip = self.commit("a.txt", "a changed\n")
        self.answer(tip, ["a.txt"], "borrowed")
        landing = self.gated(LINE, tip, self.base)
        self.assertEqual((landing[0], self.passes()), (False, []), f"SPEC borrowed-never-lands\n{landing[2]}")

    def test_a_package_may_borrow_and_a_landing_is_not_told(self):
        # Spec (as above): the submitter's variable reaches a package's gate, so it may borrow, and never a
        # landing's, which waits for its own lane; unset, no gate is told.
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        for value in ("", "1"):
            self.env["NRESE_GATE_BORROW"] = value
            for ref, base in (("refs/heads/pkg/x", ZERO), (LINE, self.base)):
                self.gated(ref, tip, base)
        jobs = [(self.fake / f"job-{n}.toml").read_text() for n in range(4)]
        self.assertEqual(['NRESE_GATE_BORROW = "1"' in job for job in jobs], [False, False, True, False],
                         "SPEC landing-never-borrows")


@unittest.skipUnless(quick.BASH and shutil.which("flock"), "the gate job runs on Linux fleet hosts (flock)")
class Lanes(quick.GateHost):
    """Gates beside each other on one host. A gate's own lane is taken by a stand-in that holds its lock."""

    def setUp(self):
        super().setUp()
        self.lanes = {"push": self.cache, "quick": self.cache / "quick"}
        (self.stubs / "rustup").write_text(  # HOLD_SETUP: a gate held while it readies its tools, until killed
            '#!/bin/sh\n[ -n "${HOLD_SETUP:-}" ] || exit 0\n: > "$HOLD_SETUP"\nexec sleep 30\n')
        cargo = (self.stubs / "cargo").read_text()
        (self.stubs / "cargo").write_text(
            cargo.replace("#!/bin/sh\n", '#!/bin/sh\ncase $1 in +*) echo "$1"; exit ;; esac\n'))
        check = (self.repo / "scripts/check.sh").read_text()
        for rel, text in {
                # Once let go, the nightly and the Node its steps would run.
                "scripts/check.sh": check.replace('echo "deny=', 'echo "nightly=$(cargo +nightly)" >> "$s"\n'
                                                  'echo "node=$(node 2>&1)" >> "$s"\necho "deny='),
                "scripts/miri.sh": "cargo +nightly miri test\n",
                "scripts/lib/gate-node.sh": 'gate_node() {\n  local bin=$1/node-1/bin\n  mkdir -p "$bin"\n'
                                            '  printf "#!/bin/sh\\necho pinned\\n" > "$bin/node"\n'
                                            '  chmod +x "$bin/node"; echo "$bin"\n}\n'}.items():
            (self.repo / rel).write_text(text)
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-q", "-m", "a console and Miri")
        self.sent = self.tree("HEAD")

    def pin_all(self, nextest, nightly):
        self.pin(nextest)
        with (self.repo / "scripts/lib/gate-tools.txt").open("a") as tools:
            tools.write(f"miri {nightly}\n")

    def gate(self, name, mode="push", files=(), hold=False, **env):
        """A gate that keeps what it saw under NAME; HOLD: until go(NAME), once it has reached its check."""
        held = {"HOLD": str(self.root / f"{name}-hold")} if hold else {}
        job = self.start(mode, files, SEEN=str(self.root / name), **held, **env)
        if hold:
            self.assertTrue(self.appeared(self.root / f"{name}-hold.ready"), f"{name}: no check\n{self.log()}")
        return job

    def log(self):
        return (self.root / f"job-{self.jobs}.log").read_text()

    def ran(self, name, mode):
        """The lane every entry of the gate NAME lay in, and all it saw."""
        saw = dict(line.split("=", 1) for line in (self.root / f"{name}-{mode}").read_text().splitlines())
        lanes = {"quick" if Path(saw[k]).resolve().is_relative_to(self.lanes["quick"].resolve()) else "push"
                 for k in ("target", "wt", "files", "python")}
        return " and ".join(sorted(lanes)), saw

    def test_a_gate_whose_lane_is_taken_borrows_the_other_only_when_told(self):
        # Spec (23 Dec 2026, "The lane"): told so (NRESE_GATE_BORROW), a push gate and a quick check run in
        # the other's lane, all they write in it, and their record says so; not told, they wait for their own,
        # as today, and so does the nightly run, told or not.
        for mode, own, borrow in (("push", "push", "1"), ("quick", "quick", "1"), ("push", "push", ""),
                                  ("quick", "quick", ""), ("nightly", "push", "1")):
            with self.subTest(mode=mode, borrow=borrow):
                release, _ = self.locked(self.lanes[own] / "lock")
                name = f"{mode}{borrow}"
                job = self.gate(name, mode, NRESE_GATE_BORROW=borrow)
                borrows = borrow and mode != "nightly"
                if not borrows:
                    self.waits(job)
                    release()
                self.assertEqual(self.ended(job), 0, f"SPEC lane-borrowed\n{self.log()}")
                lane = json.loads((self.root / f"out-{self.jobs}" / "gate.json").read_text())["lane"]
                want = {"push": "quick", "quick": "push"}[own] if borrows else own
                self.assertEqual((self.ran(name, mode)[0], lane), (want, "borrowed" if borrows else None),
                                 "SPEC lane-borrowed")
                release()

    def waits(self, job):
        """The newest JOB says that it waits for its lock."""
        deadline = time.monotonic() + 30
        while "waiting for it" not in self.log() and job.poll() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertIn("waiting for it", self.log(), "SPEC lane-waits")

    def test_with_both_lanes_taken_it_waits_for_its_own(self):
        # Spec (as above): it runs in its own lane once that is free, the other still taken.
        release, _ = self.locked(self.lanes["push"] / "lock")
        self.locked(self.lanes["quick"] / "lock")
        job = self.gate("late", NRESE_GATE_BORROW="1")
        self.waits(job)
        release()
        self.assertEqual((self.ended(job), self.ran("late", "push")[0]), (0, "push"), f"SPEC lane-own\n{self.log()}")

    def test_no_gate_changes_what_another_runs_with(self):
        # Spec (hole 1): a push that changes the console runs in the borrowed lane; meanwhile the push lane's
        # own gate, one not told of lanes as an older script isn't, pins other tools, changes no console and
        # sweeps over budget. The first still runs the nightly, the cargo-nextest and the Node it pinned.
        self.pin_all("0.9.1", "nightly-A")
        release, _ = self.locked(self.lanes["push"] / "lock")
        first = self.gate("first", files=["apps/nrese-console/a.ts"], hold=True, NRESE_GATE_BORROW="1")
        release()
        self.pin_all("0.9.2", "nightly-B")
        self.assertEqual(self.ended(self.gate("second", NRESE_HOST_CACHE_GB="0")), 0, self.log())
        (self.root / "first-hold.go").touch()
        self.assertEqual(self.ended(first), 0)
        got = {name: (lane, saw["nightly"], saw["nextest"]) for name in ("first", "second")
               for lane, saw in [self.ran(name, "push")]}
        self.assertEqual((got, self.ran("first", "push")[1]["node"]),
                         ({"first": ("quick", "+nightly-A", "0.9.1"), "second": ("push", "+nightly-B", "0.9.2")},
                          "pinned"), "SPEC lane-tools")

    def test_after_a_killed_gate_the_lane_checks_the_next_tree_and_only_that(self):
        # Spec (the review, 13): a gate killed while it readies its tools or in its check, a tracked file
        # changed, leaves no result; the next one in that lane checks its own tree, unchanged.
        self.locked(self.lanes["push"] / "lock")
        for where in ("setup", "check"):
            with self.subTest(where):
                at = self.root / f"{where}-reached"
                killed = self.gate(where, hold=where == "check", NRESE_GATE_BORROW="1",
                                   **({"HOLD_SETUP": str(at)} if where == "setup" else {}))
                self.assertTrue(where == "check" or self.appeared(at), self.log())
                (self.lanes["quick"] / "wt" / "a.txt").write_text("a killed gate's\n")
                os.killpg(killed.pid, signal.SIGKILL)
                killed.wait(timeout=30)
                self.assertFalse((self.root / f"out-{self.jobs}" / "gate.json").exists(), "SPEC lane-killed")
                self.commit("a.txt", f"after {where}\n")
                self.sent = self.tree("HEAD")
                self.assertEqual(self.ended(self.gate(f"after-{where}", NRESE_GATE_BORROW="1")), 0, self.log())
                record = json.loads((self.root / f"out-{self.jobs}" / "gate.json").read_text())
                self.assertEqual((record["tree"], record["tracked_changes"], self.ran(f"after-{where}", "push")[0]),
                                 (self.sent, "", "quick"), "SPEC lane-killed")

    def test_the_hosts_cache_may_hold_a_hundred_gigabytes(self):
        # Spec (hole 3): two lanes of 40 GB each fit: an entry used a day ago stays in a cache of 90 GB and
        # goes from one of 110. (A file gb-N counts as N GB: os.lstat, as the sweep asks it.)
        (self.root / "sitecustomize.py").write_text(
            "import os, types\nreal = os.lstat\ndef lstat(path):\n    st, name = real(path), os.path.basename(path)\n"
            "    return types.SimpleNamespace(st_dev=st.st_dev, st_ino=st.st_ino, st_blocks=int(name[3:]) * 2**21)"
            " if str(name).startswith('gb-') else st\nos.lstat = lstat\n")
        old = self.cache / "py-old"
        for gb, stays in ((90, True), (110, False)):
            old.mkdir()
            (old / f"gb-{gb}").touch()
            (old / ".last-used").write_text(str(time.time() - 86400))
            self.assertEqual(self.ended(self.gate(f"at-{gb}", PYTHONPATH=str(self.root))), 0, self.log())
            self.assertEqual(old.exists(), stays, f"SPEC host-budget: {gb} GB")
            shutil.rmtree(old, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
