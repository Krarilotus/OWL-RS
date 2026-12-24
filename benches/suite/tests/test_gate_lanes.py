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
import subprocess
import time
import unittest

import test_push_gate as fixture  # the push gate's scratch repository and fleet stand-in (its tests aren't rerun here)
import test_quick_check as quick  # the gate job's host

READS = (".githooks/pre-push", "benches/suite/suitekit/", "benches/suite/tests/test_push_gate.py",
         "benches/suite/tests/test_quick_check.py",
         "rust-toolchain.toml", "scripts/cargo-guarded.sh", "scripts/check.sh", "scripts/lib/*", "scripts/ratchet.py")

ZERO = fixture.ZERO
LINE, MAIN = "refs/heads/refactor/engine-v2", "refs/heads/main"


class BorrowedPass(fixture.Repo):
    """The hook and check.sh with the stand-in fleet, whose push gate ran in the lane its record names."""

    def answer(self, tip, files, lane=None):
        """The fleet passes TIP's push tier for FILES, run in LANE (None: its own), and its Windows part."""
        self.fleet("done", self.tree(tip), files, separate=True)
        record = self.fake / "push" / "results" / "out" / "gate.json"
        record.write_text(json.dumps({**json.loads(record.read_text()), "lane": lane}))
        self.fleet("done", self.tree(tip), tier="windows", separate=True)

    def gated(self, ref, tip, base):
        """A push of TIP to REF from BASE: (its exit is 0, the push gates it submitted, what it said)."""
        before = set(self.fake.glob("job-*.toml"))
        done = self.push((ref, tip, ref, base))
        jobs = [path.read_text() for path in set(self.fake.glob("job-*.toml")) - before]
        return done.returncode == 0, sum("windows-job.ps1" not in job for job in jobs), done.stdout + done.stderr

    def passes(self):
        path = Path(self.git(self.repo, "rev-parse", "--absolute-git-dir")) / "nrese-gate-passed"
        lines = path.read_text().splitlines() if path.exists() else []
        return [line.split(" | ")[0].split() for line in lines if line.startswith("push ")]

    def test_a_pass_from_a_borrowed_lane_serves_a_package_and_never_a_landing(self):
        # Spec (23 Dec 2026, hole 2): such a pass lets a package's push through and is remembered for its exact
        # files and for fewer; a push that lands, or one to main, exact or fewer, is gated again, and lands on
        # its own lane's pass. Scripts from before the lanes, which look for `<key> |`, don't find the marked one.
        first = self.commit("a.txt", "a changed\n")
        tip = self.commit("b.txt", "b changed\n")
        self.answer(tip, ["a.txt", "b.txt"], "borrowed")
        package = [self.gated("refs/heads/pkg/x", tip, ZERO)]
        self.fleet("pending", separate=True)
        package += [self.gated("refs/heads/pkg/y", tip, ZERO), self.gated("refs/heads/pkg/x", tip, first)]
        self.assertEqual([p[:2] for p in package], [(True, 1), (True, 0), (True, 0)], f"SPEC borrowed-serves-a-package\n{package}")
        for ref, base in ((LINE, self.base), (LINE, first), (MAIN, self.base), (MAIN, first)):
            with self.subTest(ref=ref, files="all" if base == self.base else "fewer"):
                landing = self.gated(ref, tip, base)
                self.assertEqual(landing[:2], (False, 1), f"SPEC borrowed-never-lands\n{landing[2]}")
        self.assertEqual([key[-1] for key in self.passes()], ["borrowed"], "SPEC borrowed-unseen-by-older-scripts")
        self.answer(tip, ["a.txt", "b.txt"])
        own = self.gated(LINE, tip, self.base)
        self.fleet("pending", separate=True)
        again = self.gated(LINE, tip, self.base)
        self.assertEqual((own[:2], again[:2]), ((True, 1), (True, 0)), f"SPEC own-lane-lands\n{own[2]}{again[2]}")

    def test_a_landings_own_gate_that_ran_in_a_borrowed_lane_is_no_verdict(self):
        # Spec (as above): nor does either take the result of its own job when that ran in a borrowed lane.
        tip = self.commit("a.txt", "a changed\n")
        self.answer(tip, ["a.txt"], "borrowed")
        for ref in (LINE, MAIN):
            with self.subTest(ref=ref):
                landing = self.gated(ref, tip, self.base)
                self.assertEqual((landing[0], self.passes()), (False, []), f"SPEC borrowed-never-lands\n{landing[2]}")

    def test_a_pass_that_cant_say_where_it_ran_is_none(self):
        # Spec (review of 23 Dec 2026, 1): the file that says where a gate ran, and so in which lane, can't be
        # made (check.sh's second mktemp of the gate fails): no pass is kept, which would have lost its mark.
        full = self.root / "full.sh"
        full.write_text('mktemp() { [ "${0##*/}" != check.sh ] || [ -z "${list:-}" ] || [ -n "${where+x}" ] || return 1\n'
                        '  command mktemp "$@"; }\n', newline="\n")
        tip = self.commit("a.txt", "a changed\n")
        self.answer(tip, ["a.txt"], "borrowed")
        self.env["BASH_ENV"] = full.as_posix()
        lost = self.gated("refs/heads/pkg/x", tip, ZERO)
        self.assertEqual((self.passes(), lost[:2]), ([], (False, 1)), f"SPEC borrowed-keeps-its-mark\n{lost[2]}")

    def test_a_package_may_borrow_and_a_landing_is_not_told(self):
        # Spec (as above): the submitter's variable reaches a package's gate, so it may borrow, and never a
        # landing's or main's, which waits for its own lane; unset, no gate is told.
        tip = self.commit("a.txt", "a changed\n")
        self.fleet("pending")
        for value in ("", "1"):
            self.env["NRESE_GATE_BORROW"] = value
            for ref, base in (("refs/heads/pkg/x", ZERO), (LINE, self.base), (MAIN, self.base)):
                self.gated(ref, tip, base)
        jobs = [(self.fake / f"job-{n}.toml").read_text() for n in range(6)]
        self.assertEqual(['NRESE_GATE_BORROW = "1"' in job for job in jobs], [False] * 3 + [True, False, False],
                         "SPEC landing-never-borrows")


@unittest.skipUnless(quick.BASH and shutil.which("flock"), "the gate job runs on Linux fleet hosts (flock)")
class Lanes(quick.GateHost):
    """Gates beside each other on one host. A gate's own lane is taken by a stand-in that holds its lock."""

    def setUp(self):
        super().setUp()
        self.lanes = {"quick-2": self.cache / "quick-2", "quick": self.cache / "quick", "push": self.cache}
        (self.stubs / "df").write_text('#!/bin/sh\n[ ! -e "$SEEN-quick" ] && [ ! -e "$SEEN-push" ] || FREE_GB=${FREE_AFTER:-${FREE_GB:-}}  # once its check ran\n'
                                       '[ "${FREE_GB:-}" != none ] || exit 1\nprintf "head\\n/dev/x 1 1 %s 1%% /\\n" $((${FREE_GB:-500} * 1048576))\n')
        (self.stubs / "du").write_text('#!/bin/sh\ncase "$2" in */quick-2/target-quick-1.98.1) echo "$((${HELD_GB:-0} * 1048576)) $2" ;; esac\n')
        for name in ("df", "du"):
            (self.stubs / name).chmod(0o755)
        (self.stubs / "rustup").write_text(  # HOLD_SETUP: a gate held while it readies its tools, until killed
            '#!/bin/sh\n[ -n "${HOLD_SETUP:-}" ] || exit 0\n: > "$HOLD_SETUP"\nexec sleep 30\n')
        cargo = (self.stubs / "cargo").read_text()
        (self.stubs / "cargo").write_text(
            cargo.replace("#!/bin/sh\n", '#!/bin/sh\ncase $1 in +*) echo "$1"; exit ;; esac\n'))
        check = (self.repo / "scripts/check.sh").read_text()
        for rel, text in {
                # Its stores in memory; once let go, the nightly and the Node its steps would run.
                "scripts/check.sh": check.replace(
                    'if [ -n "${HOLD', 'echo "memory=$NRESE_TEST_MEMORY_ROOT" >> "$s"\nif [ -n "${HOLD').replace(
                    'echo "deny=', 'echo "nightly=$(cargo +nightly)" >> "$s"\necho "node=$(node 2>&1)" >> "$s"\n'
                                   'echo "deny='),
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
        """A gate that keeps what it saw under NAME; HOLD: in its check, until NAME-hold.go is there."""
        held = {"HOLD": str(self.root / f"{name}-hold")} if hold else {}
        job = self.start(mode, files, SEEN=str(self.root / name), **held, **env)
        if hold:
            self.assertTrue(self.appeared(self.root / f"{name}-hold.ready"), f"{name}: no check\n{self.log()}")
        return job

    def log(self):
        return (self.root / f"job-{self.jobs}.log").read_text()

    def record(self):
        """The newest gate's, or None."""
        path = self.root / f"out-{self.jobs}" / "gate.json"
        return json.loads(path.read_text()) if path.exists() else None

    def ran(self, name, mode):
        """The lane every entry of the gate NAME lay in, and all it saw."""
        saw = dict(line.split("=", 1) for line in (self.root / f"{name}-{mode}").read_text().splitlines())
        lanes = {next(lane for lane, home in self.lanes.items() if Path(saw[k]).resolve().is_relative_to(home.resolve()))
                 for k in ("target", "wt", "files", "python")}
        return " and ".join(sorted(lanes)), saw

    def test_a_gate_whose_lane_is_taken_borrows_the_other_only_when_told_and_free(self):
        # Spec (23 Dec 2026, "The lane"): told so (NRESE_GATE_BORROW), a push gate and a quick check run in
        # the other's lane, all they write in it, and their record says so. Not told, or with both lanes
        # taken, they wait for their own, as today, and so does the nightly run, told or not. A quick check
        # has a second lane of its own, which it takes first, told or not, and no other gate ever does.
        for mode, borrow, taken, lane in (
                ("push", "", ["push"], "push"), ("quick", "", ["quick"], "quick-2"), ("nightly", "1", ["push"], "push"),
                ("quick", "", ["quick", "quick-2"], "quick"), ("quick", "1", ["quick"], "quick-2"),
                ("push", "1", ["push", "quick"], "push"), ("push", "1", ["push"], "quick"),
                ("quick", "1", ["quick", "quick-2"], "push")):
            with self.subTest(mode=mode, borrow=borrow, taken=taken):
                releases = [self.locked(self.lanes[name] / "lock")[0] for name in taken]
                job = self.gate("one", mode, NRESE_GATE_BORROW=borrow)
                if lane == taken[0]:
                    deadline = time.monotonic() + 30
                    while "waiting for it" not in self.log() and job.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.05)
                    self.assertIn("waiting for it", self.log(), "SPEC lane-waits")
                    releases[0]()
                self.assertEqual(self.ended(job), 0, f"SPEC lane-borrowed\n{self.log()}")
                self.assertEqual((self.ran("one", mode)[0], self.record()["lane"]),
                                 (lane, None if lane.startswith(mode) or lane == taken[0] else "borrowed"), "SPEC lane-borrowed")
                for release in releases:
                    release()

    def test_a_check_in_the_second_quick_lane_keeps_it_to_its_end(self):
        # Spec (24 Dec 2026, a reader: its lock went when the tools' was taken, and a third check changed the tree under
        # it): while a check works there no other gets that lane's lock; once it has ended, one does.
        self.locked(self.lanes["quick"] / "lock")
        second = self.gate("second", "quick", hold=True)
        probe = ["flock", "-n", str(self.lanes["quick-2"] / "lock"), "true"]
        during = subprocess.run(probe).returncode
        (self.root / "second-hold.go").touch()
        self.assertEqual((self.ended(second), self.ran("second", "quick")[0]), (0, "quick-2"), self.log())
        self.assertEqual((during, subprocess.run(probe).returncode), (1, 0), "SPEC second-lane-held")

    def test_the_second_quick_lane_is_used_only_where_the_disk_has_room(self):
        # Spec (24 Dec 2026): its build grows to 40 GB and a build refuses to run with less than 20 GB free. With less
        # than 60 a check waits for the first lane; with 60 it makes a second where none is. What this toolchain's build
        # there holds already counts as room, or the build itself would shut the lane; never the 20.
        release, _ = self.locked(self.lanes["quick"] / "lock")
        waits = self.gate("low", "quick", FREE_GB="59")
        self.assertIsNone(self.ended(waits, 2), f"SPEC lane-room\n{self.log()}")
        self.assertEqual(self.ended(self.gate("built", "quick", FREE_GB="25", HELD_GB="35")), 0, self.log())
        self.assertEqual(self.ran("built", "quick")[0], "quick-2", "SPEC lane-room")
        self.assertIsNone(self.ended(self.gate("full", "quick", FREE_GB="19", HELD_GB="45"), 2), f"SPEC lane-room\n{self.log()}")
        shutil.rmtree(self.lanes["quick-2"])
        self.gate("room", "quick", FREE_GB="60")
        self.assertTrue(self.appeared(self.lanes["quick-2"] / "lock"), f"SPEC lane-room\n{self.log()}")
        release()
        self.assertEqual(self.ended(waits), 0)
        self.assertEqual(self.ran("low", "quick")[0], "quick", "SPEC lane-room")

    def test_the_second_quick_lane_leaves_its_host_what_its_owner_keeps_free(self):
        # Spec (24 Dec 2026: the lane took 33 GB of a host that has to keep 200 free): the cache's keep-free-gb takes the
        # place of the 20: that much is free now, and still once the build has its 40, of which what is there counts. A
        # file that holds no number, or a disk that doesn't answer, shuts the lane.
        self.locked(self.lanes["quick"] / "lock")
        for keep, free, held, open_ in (("200\n", 239, 0, False), ("200\n", 240, 0, True), ("200\n", 206, 34, True),
                                        ("200\n", 205, 34, False), ("200\n", 200, 45, True), ("200\n", 199, 45, False),
                                        ("5\n", 59, 0, False), ("two hundred\n", 500, 0, False), ("", 500, 0, False),
                                        ("9223372036854775808\n", 500, 0, False), ("200\n", "none", 34, False)):
            with self.subTest(keep=keep, free=free, held=held):
                (self.cache / "keep-free-gb").write_text(keep)
                job = self.gate("floor", "quick", FREE_GB=str(free), HELD_GB=str(held))
                if open_:
                    self.assertEqual((self.ended(job), self.ran("floor", "quick")[0]), (0, "quick-2"), f"SPEC host-floor\n{self.log()}")
                else:
                    deadline = time.monotonic() + 30
                    while "waiting for it" not in self.log() and job.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.05)
                    self.assertIn("waiting for it", self.log(), "SPEC host-floor")
                    os.killpg(job.pid, signal.SIGKILL)
                    job.wait(timeout=30)

    def test_a_second_quick_lane_is_given_back_where_the_host_is_short_of_disk(self):
        # Spec (24 Dec 2026): only a check that runs there swept the lane, so its build stayed for good. Where the disk is
        # under what its owner keeps free, the next quick check in the first lane, passed or not, removes the second's
        # builds, of any toolchain, and nothing else. Never under a check that works there, nor where the owner's number or
        # the disk can't be read; and not for a lack of room for a new build alone, which would build it anew in turn.
        second, first = self.lanes["quick-2"], self.lanes["quick"]
        builds = [second / name for name in ("target-quick-1.98.1", "target-quick-1.97.0")]
        others = [first / "target-quick-1.97.0", second / f"py-{self.empty[:12]}", second / "lock"]
        for keep, free, busy, fails, stays in (("200\n", "199", False, "", False), ("200\n", "199", False, "1", False),
                                               ("200\n", "200", False, "", True), ("200\n", "199", True, "", True),
                                               ("two hundred\n", "1", False, "", True), ("", "1", False, "", True),
                                               ("200\n", "none", False, "", True), (None, "19", False, "", False),
                                               (None, "20", False, "", True)):
            with self.subTest(keep=keep, free=free, busy=busy, fails=fails):
                (self.cache / "keep-free-gb").unlink(missing_ok=True)
                if keep is not None:
                    (self.cache / "keep-free-gb").write_text(keep)
                for build in [*builds, others[0]]:
                    build.mkdir(exist_ok=True)
                    (build / ".last-used").write_text(str(int(time.time())))
                others[2].touch()
                release = self.locked(others[2])[0] if busy else lambda: None
                code = self.ended(self.gate("first", "quick", FREE_GB=free, CHECK_FAILS=fails))
                self.assertEqual((code, self.ran("first", "quick")[0]), (1 if fails else 0, "quick"), self.log())
                self.assertEqual([build.exists() for build in builds], [stays, stays], f"SPEC lane-given-back\n{self.log()}")
                self.assertEqual([other.exists() for other in others], [True] * 3, "SPEC lane-given-back: more than its builds")
                self.assertEqual(list(second.glob("*.gone")), [], "SPEC lane-given-back: half a build left")
                release()

    def test_a_second_quick_lane_is_given_back_by_whichever_gate_ends(self):
        # Spec (24 Dec 2026): a host under its floor may get no further quick check, so the one that ran in the second lane
        # and brought the disk under it gives the lane back itself, and so does a push gate.
        (self.cache / "keep-free-gb").write_text("200\n")
        build = self.lanes["quick-2"] / "target-quick-1.98.1"
        for mode, lane in (("quick", "quick-2"), ("push", "push")):
            with self.subTest(mode=mode):
                build.mkdir(exist_ok=True)
                release = self.locked(self.lanes["quick"] / "lock")[0]
                self.assertEqual(self.ended(self.gate("last", mode, FREE_GB="250", FREE_AFTER="199")), 0, self.log())
                self.assertEqual((self.ran("last", mode)[0], build.exists()), (lane, False), f"SPEC lane-given-back\n{self.log()}")
                release()

    def test_no_gate_changes_what_another_runs_with(self):
        # Spec (hole 1): a push that changes the console runs in the borrowed lane; meanwhile the push lane's
        # own gate, one not told of lanes as an older script isn't, pins other tools, changes no console and
        # sweeps over budget. The first still runs the nightly, the cargo-nextest and the Node it pinned. While
        # it works no other gate gets the borrowed lane's lock; once it has ended, one does.
        self.pin_all("0.9.1", "nightly-A")
        release, _ = self.locked(self.lanes["push"] / "lock")
        first = self.gate("first", files=["apps/nrese-console/a.ts"], hold=True, NRESE_GATE_BORROW="1")
        release()
        self.pin_all("0.9.2", "nightly-B")
        self.assertEqual(self.ended(self.gate("second", NRESE_HOST_CACHE_GB="0")), 0, self.log())
        probe = ["flock", "-n", str(self.lanes["quick"] / "lock"), "true"]
        during = subprocess.run(probe).returncode
        (self.root / "first-hold.go").touch()
        self.assertEqual(self.ended(first), 0)
        self.assertEqual((during, subprocess.run(probe).returncode), (1, 0), "SPEC lane-held")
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
                self.assertIsNone(self.record(), "SPEC lane-killed")
                if where == "check":  # a killed gate can't remove its stores in memory
                    shutil.rmtree(self.ran(where, "push")[1]["memory"], ignore_errors=True)
                self.commit("a.txt", f"after {where}\n")
                self.sent = self.tree("HEAD")
                self.assertEqual(self.ended(self.gate(f"after-{where}", NRESE_GATE_BORROW="1")), 0, self.log())
                self.assertEqual((self.record()["tree"], self.record()["tracked_changes"],
                                  self.ran(f"after-{where}", "push")[0]), (self.sent, "", "quick"), "SPEC lane-killed")


if __name__ == "__main__":
    unittest.main()
