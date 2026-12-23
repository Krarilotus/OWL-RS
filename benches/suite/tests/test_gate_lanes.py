"""Two Linux gates side by side on one host (scripts/lib/gate-job.sh, NRESE_GATE_BORROW): a push gate whose
own lane is taken runs in quick's, and a quick check in push's. A lane is its lock and all a gate writes
under it. A pass from a borrowed lane is marked, and a push that lands doesn't take it.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_gate_lanes.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""

import json
from pathlib import Path
import unittest

import test_push_gate as fixture  # the push gate's scratch repository and fleet stand-in (its tests aren't rerun here)

READS = (".githooks/pre-push", "benches/suite/suitekit/", "benches/suite/tests/test_push_gate.py",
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


if __name__ == "__main__":
    unittest.main()
