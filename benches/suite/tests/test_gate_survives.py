"""A gate whose follower died (scripts/lib/fleet-gate.sh): its job is noted before it is submitted, and the next
call for the same gate takes it up in place of submitting another. The newest job of a gate decides.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_gate_survives.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for (the ruling of 23 Dec 2026).
"""

import json
from pathlib import Path
import re
import shutil
import subprocess
import unittest

import test_push_gate as fixture  # the scratch repository and the fleet stand-in (its tests aren't rerun here)

READS = (".gitattributes", ".githooks/pre-push", "benches/hosts.toml", "benches/suite/suitekit/",
         "benches/suite/tests/test_push_gate.py", "rust-toolchain.toml", "scripts/cargo-guarded.sh", "scripts/check.sh",
         "scripts/lib/*", "scripts/ratchet.py")

LINE = "refs/heads/refactor/engine-v2"
FAILING = {"code": 1, "steps": [{"name": "test", "code": 1, "seconds": 1}]}
# In every script: a second of its own for each job's id ($SECOND: that one), a kill -9 of the follower ($KILL_BY:
# by that signal) at the fleet call $KILL_AT; once results are asked for with $FAKE/twin there, a newer job of the same gate noted,
# gate-9; between two polls the answer $FAKE/next, if there, becomes job $NEXT's; and with $FAKE/known there
# the fleet knows each job by its own id from its submission.
SHIM = r"""
date() {
  [ "$*" = +%s ] || { command date "$@"; return; }
  echo "${SECOND:-$((1000 + $(cat "$FAKE/n" 2> /dev/null || echo 0)))}"
}
sleep() { [ ! -e "$FAKE/next" ] || mv "$FAKE/next" "$FAKE/status-$NEXT"; command sleep "$@"; }
timeout() {
  [ -z "${KILL_AT:-}" ] || [[ "$* " != *"/fleet $KILL_AT "* ]] || { kill "-${KILL_BY:-9}" $$; exit 1; }
  if [ -e "$FAKE/twin" ] && [[ $* == *"/fleet results "* ]]; then
    rm "$FAKE/twin"
    sed -n '$s/ | [^ ]* / | gate-9 /p' .git/nrese-gate-submitted > "$FAKE/line"
    cat "$FAKE/line" >> .git/nrese-gate-submitted
  fi
  if [ -e "$FAKE/known" ] && [[ $* == *"/fleet submit "* ]]; then
    local n=gate-$(($(cat "$FAKE/n") + 1)) id
    id=$(sed -n 's/^id = "\(.*\)"/\1/p' "${!#}")
    cp "$FAKE/status-$n" "$FAKE/status-$id" && cp -r "$FAKE/results-$n" "$FAKE/results-$id"
  fi
  command timeout "$@"
}
"""


@unittest.skipUnless(fixture.BASH, "the gate is a bash script")
class Survives(fixture.Repo):
    """check.sh by hand, with the stand-in fleet that keeps several jobs: it calls them gate-1, gate-2, ... to
    the call that submitted them, and knows each by its own id once a test says how it stands."""

    def setUp(self):
        super().setUp()
        self.tip = self.commit("a.txt", "a changed\n")
        (self.fake / "fleet").write_text(fixture.FleetGate.MULTI, newline="\n")
        (self.root / "empty-policy" / "hosts.toml").write_text("[host.zzkeyzz]\n" + fixture.FLEET_LISTS, newline="\n")
        (self.root / "shim.sh").write_text(SHIM, newline="\n")
        self.env.update(BASH_ENV=(self.root / "shim.sh").as_posix(), NRESE_FLEET_SILENT_S="5")

    def call(self, tier="push", ref="", kill="", **env):
        """(exit, what it said) of check.sh TIER, for a commit that goes to REF; killed at the call KILL."""
        done = subprocess.run([fixture.BASH, "scripts/check.sh", tier], cwd=self.repo, text=True,
                              capture_output=True, stdin=subprocess.DEVNULL, timeout=120,
                              env={**self.env, "NRESE_PUSH_REF": ref, "KILL_AT": kill, **env})
        return done.returncode, done.stdout + done.stderr

    def sent(self):
        """The jobs submitted, in order, as they were written."""
        paths = sorted(self.fake.glob("job-*.toml"), key=lambda path: int(path.stem[4:]))
        return [path.read_text() for path in paths]

    def left(self, **call):
        """The id of a job whose follower was killed right after it submitted it."""
        n = len(self.sent()) + 1
        self.stands(f"gate-{n}", "pending")
        self.call(**{"kill": f"status gate-{n}", "NRESE_GATE_MAX_S": "10", **call})
        self.assertEqual(len(self.sent()), n, "the fixture's follower submitted no job")
        return re.search(r'^id = "(.*)"$', self.sent()[-1], re.M).group(1)

    def stands(self, job, state, **ended):
        """JOB's state (None: the fleet doesn't say), and with ENDED how it ended without results."""
        (self.fake / f"status-{job}").write_text(json.dumps({"state": state, "host": "shared-host"}))
        if ended:
            (self.fake / f"ended-{job}").write_text(json.dumps({"error": f"{job} has no results yet", "result": ended}))

    def followed(self, job, **call):
        """The call that finds JOB running, and between two polls as it stands now."""
        (self.fake / f"status-{job}").rename(self.fake / "next")
        (self.fake / f"status-{job}").write_text(json.dumps({"state": "running", "host": "shared-host"}))
        return self.call(NEXT=job, **call)

    def ends(self, job, state, host="shared-host", **result):
        """JOB ended with a whole record of the tip's push gate for a.txt, changed by RESULT."""
        listed = self.git(self.repo, "hash-object", self.listed("a.txt\n"))
        identity = subprocess.run([fixture.BASH, "-c", ". scripts/lib/gate-key.sh && gate_identity HEAD"],
                                  cwd=self.repo, capture_output=True, text=True, env=self.env).stdout.strip()
        fixture.FleetGate.job(self, job.removeprefix("gate-"), host, state,
                              **{"list_hash": listed, "identity": identity, **result})

    def listed(self, text):
        (self.root / "listed").write_text(text, newline="\n")
        return (self.root / "listed").as_posix()

    def passes(self):
        """Where each recorded pass ran."""
        path = self.repo / ".git" / "nrese-gate-passed"
        return [line.split(" | ")[1] for line in path.read_text().splitlines()] if path.exists() else []

    def forget(self):
        """Every job, note and pass so far."""
        for path in [*self.fake.glob("*gate-*"), *self.fake.glob("job-*"), self.fake / "n",
                     *(self.repo / ".git").glob("nrese-gate-*")]:
            shutil.rmtree(path) if path.is_dir() else path.unlink(missing_ok=True)

    def cancelled(self):
        return (self.fake / "cancelled").exists()

    def test_the_next_call_records_the_pass_of_a_killed_followers_job(self):
        job = self.left()
        self.assertEqual((self.passes(), self.cancelled()), ([], False))
        self.ends(job, "done")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), self.passes()),
                         (0, 1, [f"{self.tip} fleet:{job}@shared-host cpu=znver3"]), f"SPEC taken-up\n{said}")

    def test_a_follower_that_is_ended_or_hears_nothing_leaves_its_job_to_the_next_call(self):
        # Spec (24 Dec 2026: a check withdrawn from the queue starts again at its end, and an agent's task ends after two
        # hours): off a terminal, a push gate's or quick check's follower that is told to end, or whose fleet is silent past
        # the cap, cancels nothing, and the next call takes the job up. The Windows part's still cancels its own, and so does
        # a forced rerun's, whose repeat takes no job up and would leave one more each time.
        for tier, how in (("push", "TERM"), ("quick", "TERM"), ("push", "silent"), ("quick", "silent"), ("windows", "TERM"),
                          ("push", "TERM, forced")):
            with self.subTest(tier=tier, how=how):
                self.forget()
                (self.fake / "cancelled").unlink(missing_ok=True)
                self.stands("gate-1", None if how == "silent" else "pending")
                ended = {"NRESE_FLEET_SILENT_S": "1"} if how == "silent" else {"kill": "status gate-1", "KILL_BY": "TERM"}
                cancels = tier == "windows" or "forced" in how
                if "forced" in how:
                    ended["NRESE_GATE_RERUN"] = "1"
                code, said = self.call(tier, **ended)
                self.assertEqual((code, len(self.sent()), self.cancelled()), (75, 1, cancels), f"SPEC left\n{said}")
                if not cancels:
                    self.assertIn("the next call takes it up", said, "SPEC left")
                    self.ends(re.search(r'^id = "(.*)"$', self.sent()[-1], re.M).group(1), "done", tier=tier)
                    code, said = self.call(tier)
                    self.assertEqual((code, len(self.sent()), len(self.passes())), (0, 1, 1), f"SPEC left\n{said}")

    def test_a_job_taken_up_and_then_lost_with_its_host_says_so_last(self):
        # Spec (24 Dec 2026): the call that took it up has no job of its own to ask the fleet about, so it advises no
        # host, and the next call submits the job again.
        job = self.left(tier="windows")
        self.stands(job, "failed", cause="host-lost")
        code, said = self.followed(job, tier="windows", NRESE_FLEET_SILENT_S="1")
        self.assertEqual((code, said.strip().splitlines()[-1], len(self.sent())),
                         (75, "shared-host was lost while it ran: the next call submits it again", 1), f"SPEC lost-taken-up\n{said}")
        self.call("windows", kill="status gate-2")
        self.assertEqual(len(self.sent()), 2, "SPEC lost-taken-up: the next call")

    def test_a_job_noted_and_never_submitted_is_submitted(self):
        self.call(kill="submit")
        self.assertTrue((self.repo / ".git" / "nrese-gate-submitted").exists(), "SPEC noted-first")
        self.ends("gate-1", "done")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), len(self.passes())), (0, 1, 1), f"SPEC noted-unsubmitted\n{said}")

    def test_a_windows_job_is_taken_up_for_its_own_tree_only(self):
        # Two trees with the same Windows inputs (a document no code names) share a pass, never a waiting job.
        self.stands(self.left(tier="windows"), "running")
        (self.repo / "docs").mkdir(exist_ok=True)
        (self.repo / "docs" / "note.md").write_text("words only\n", newline="\n")
        self.git(self.repo, "add", "-A")
        self.git(self.repo, "commit", "-qm", "a document")
        self.stands("gate-2", "blocked")
        _, said = self.call("windows", NRESE_GATE_MAX_S="10")
        self.assertEqual(len(self.sent()), 2, f"SPEC own-tree\n{said}")

    def test_a_pass_found_from_another_commit_of_the_tree_names_the_commit_it_ran_on(self):
        self.ends(self.left(), "done")
        self.git(self.repo, "commit", "-q", "--allow-empty", "-m", "the same tree")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), [where.split()[0] for where in self.passes()]), (0, 1, [self.tip]),
                         f"SPEC its-commit\n{said}")

    def test_the_newest_job_decides_until_its_repair_is_stated(self):
        self.ends(self.left(), "done")
        self.ends(self.left(NRESE_GATE_RERUN="1"), "failed", **FAILING)
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), self.passes()), (1, 2, []), f"SPEC newest-decides\n{said}")
        self.ends("gate-3", "done")
        code, said = self.call(NRESE_GATE_REPAIR="the host's disk; evidence: its log")
        self.assertEqual((code, len(self.sent()), len(self.passes())), (0, 3, 1), f"SPEC newest-repaired\n{said}")

    def test_a_pass_isnt_recorded_once_a_newer_job_of_its_gate_failed(self):
        # A twin submitted while this call's job ran. Not known to the fleet: its call never submitted it. One
        # that started and whose results are gone is as little a pass as one the fleet doesn't answer for.
        for twin, want in (("failed", 75), ("lost", 75), ("silent", 75), ("running", 0), ("never", 0), ("unknown", 0)):
            with self.subTest(twin):
                self.forget()
                self.ends("gate-1", "done")
                if twin == "failed":
                    self.ends("gate-9", "failed", **FAILING)
                elif twin in ("lost", "never"):
                    self.stands("gate-9", "failed", cause="exit:1" if twin == "lost" else "start-deadline")
                elif twin != "unknown":
                    self.stands("gate-9", None if twin == "silent" else twin)
                (self.fake / "twin").touch()
                code, said = self.call()
                self.assertEqual((code, len(self.passes())), (want, int(want == 0)), f"SPEC newer-failed\n{said}")

    def test_neither_a_confirmation_nor_a_replacement_hides_a_newer_failure(self):
        # Another call's job fails while this call has its first; then this call's second one passes.
        for name in ("confirmation", "replacement"):
            with self.subTest(name):
                self.forget()
                if name == "confirmation":
                    self.ends("gate-1", "failed", host="dev-host", **FAILING)
                    self.ends("gate-2", "done")
                else:
                    self.ends(self.left(), "done", tree="0" * 40)
                    self.ends("gate-2", "done")
                self.ends("gate-9", "failed", **FAILING)
                (self.fake / "twin").touch()
                code, said = self.call()
                self.assertEqual((code, len(self.sent()), self.passes()), (75, 2, []), f"SPEC hidden-failure\n{said}")

    def test_a_calls_own_failure_doesnt_hold_the_pass_that_re_checks_it(self):
        # The job taken up has no record that counts, its replacement fails on an unconfirmed host, and the
        # confirmation passes.
        self.ends(self.left(), "done", tree="0" * 40)
        self.ends("gate-2", "failed", host="dev-host", **FAILING)
        self.ends("gate-3", "done")
        (self.fake / "known").touch()
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), len(self.passes())), (0, 3, 1), f"SPEC own-failure\n{said}")

    def test_a_torn_note_doesnt_hide_the_next_one(self):
        self.ends(self.left(), "done")
        with (self.repo / ".git" / "nrese-gate-submitted").open("a", newline="\n") as notes:
            notes.write("push " + self.tree(self.tip)[:17])
        self.ends(self.left(NRESE_GATE_RERUN="1"), "failed", **FAILING)
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), self.passes()), (1, 2, []), f"SPEC torn-note\n{said}")

    def test_two_calls_in_one_second_have_two_jobs(self):
        # Their last part has six digits or more: the fleet leaves such a part out of the name it finds a
        # gate's earlier runs by.
        ids = [self.left(NRESE_GATE_RERUN="1", SECOND="1798059999") for _ in range(2)]
        self.assertEqual(len(set(ids)), 2, f"SPEC own-id: {ids}")
        for job in ids:
            self.assertRegex(job, rf"^gate-push-{self.tree(self.tip)[:10]}-1798059999-\d{{6,}}$", "SPEC own-id")

    def test_a_gate_is_found_under_flags_with_backslashes(self):
        self.env["RUSTFLAGS"] = "-Lnative=C:\\temp\\lib"
        self.ends(self.left(), "failed", **FAILING)
        code, said = self.call()
        self.assertEqual((code, len(self.sent())), (1, 1), f"SPEC literal-key\n{said}")

    def test_a_status_call_that_failed_is_no_answer(self):
        job = self.left()
        self.stands(job, "cancelled")
        (self.fake / f"failing-{job}").touch()
        self.stands("gate-2", "blocked")
        code, said = self.call()
        self.assertEqual((code, len(self.sent())), (75, 1), f"SPEC failed-call\n{said}")

    def test_a_pass_the_fleets_silence_kept_from_the_list_is_found_by_the_next_call(self):
        # First the fleet doesn't answer for a twin, then for the job itself: nothing is recorded and nothing
        # submitted. Once it answers (the twin never became a job), the finished job is taken up.
        self.ends("gate-1", "done")
        self.stands("gate-9", None)
        (self.fake / "twin").touch()
        first = self.call()
        job = re.search(r'^id = "(.*)"$', self.sent()[0], re.M).group(1)
        (self.fake / "status-gate-9").unlink()
        self.stands(job, None)
        second = self.call()
        self.assertEqual((first[0], second[0], self.passes(), len(self.sent())), (75, 75, [], 1),
                         f"SPEC silence-keeps\n{first[1]}{second[1]}")
        self.ends(job, "done")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), self.passes()),
                         (0, 1, [f"{self.tip} fleet:{job}@shared-host cpu=znver3"]), f"SPEC silence-keeps\n{said}")

    def test_only_a_record_that_is_no_verdict_lets_the_next_call_submit_its_own(self):
        # Taken up: a valid failure stops the call. A job that started and lost its results, or whose record
        # is another tree's, gives no verdict, so a new job runs.
        for name, state, record, want in (("failed", "failed", FAILING, (1, 1)), ("lost", "failed", None, (75, 2)),
                                          ("another tree's", "done", {"tree": "0" * 40}, (75, 2)),
                                          ("another's failure", "failed", {**FAILING, "tree": "0" * 40}, (75, 2))):
            with self.subTest(name):
                self.forget()
                job = self.left()
                if record is None:
                    self.stands(job, state, cause="exit:1")
                else:
                    self.ends(job, state, **record)
                self.stands("gate-2", "blocked")
                code, said = self.call()
                self.assertEqual((code, len(self.sent()), self.passes()), (*want, []), f"SPEC no-verdict-only\n{said}")

    def test_a_landing_doesnt_take_a_pass_from_a_borrowed_lane(self):
        self.ends(self.left(), "done", lane="borrowed")
        self.stands("gate-2", "blocked")
        code, said = self.call(ref=LINE)
        self.assertEqual((code, self.passes(), len(self.sent())), (75, [], 2), f"SPEC borrowed-never-lands\n{said}")

    def test_a_failure_in_a_borrowed_lane_stops_a_landing_too(self):
        self.ends(self.left(), "failed", lane="borrowed", **FAILING)
        code, said = self.call(ref=LINE)
        self.assertEqual((code, len(self.sent())), (1, 1), f"SPEC borrowed-failure\n{said}")

    def test_after_a_cancelled_job_the_next_call_submits_and_the_first_says_who_cancelled_it(self):
        self.stands(self.left(), "cancelled")
        self.stands("gate-2", "cancelled", by="t3:another")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), "cancelled by t3:another" in said), (75, 2, True),
                         f"SPEC cancelled\n{said}")

    def test_a_job_cancelled_while_a_second_caller_follows_it_is_submitted_by_the_next(self):
        job = self.left()
        self.stands(job, "cancelled", by="t3:another")
        code, said = self.followed(job)
        self.assertEqual((code, len(self.sent()), "cancelled by t3:another" in said, self.cancelled()),
                         (75, 1, True, False), f"SPEC cancelled-followed\n{said}")
        self.stands("gate-2", "blocked")
        _, said = self.call()
        self.assertEqual(len(self.sent()), 2, f"SPEC cancelled-followed\n{said}")

    def test_a_job_the_fleet_ended_at_its_start_deadline_is_no_failure_of_the_tree(self):
        # What the fleet answers then (seen in a run of 23 Dec 2026): failed, this cause, no results.
        self.stands(self.left(), "failed", cause="start-deadline")
        self.stands("gate-2", "failed", cause="start-deadline")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), "didn't answer" in said), (75, 2, False),
                         f"SPEC start-deadline\n{said}")

    def test_a_second_caller_follows_and_never_cancels(self):
        job = self.left()
        for state in ("pending", "running"):  # past its start window (0 s), past its limit
            with self.subTest(state):
                self.stands(job, state)
                code, said = self.call(NRESE_GATE_MAX_S="1", NRESE_GATE_EST_MIN="0")
                self.assertEqual((code, len(self.sent()), self.cancelled()), (75, 1, False),
                                 f"SPEC never-cancels\n{said}")
        self.ends(job, "done")
        code, said = self.followed(job)
        self.assertEqual((code, len(self.sent()), self.passes(), self.cancelled()),
                         (0, 1, [f"{self.tip} fleet:{job}@shared-host cpu=znver3"], False), f"SPEC follows\n{said}")

    def test_a_landing_follows_only_a_job_of_its_own_class(self):
        for state in ("pending", "running"):
            with self.subTest(state):
                before = len(self.sent())
                self.stands(self.left(NRESE_GATE_RERUN="1"), state)  # a package's
                landing = self.left(ref=LINE)
                self.assertIn('priority_class = "merge-gate"', self.sent()[-1])
                self.stands(landing, state)
                _, said = self.call(ref=LINE, NRESE_GATE_MAX_S="1")
                self.assertEqual(len(self.sent()), before + 2, f"SPEC own-class\n{said}")

    def test_a_job_carries_the_latest_start_its_follower_waits_for(self):
        # The start window, or where a start the fleet expects may hold it open, the limit less the estimate; a
        # minute at least (the fleet refuses 0).
        del self.env["NRESE_GATE_START_S"]
        for tier, env, want in (("push", {"NRESE_GATE_START_S": "2400", "NRESE_GATE_MAX_S": "3000"}, 40),
                                ("push", {"NRESE_GATE_START_S": "100", "NRESE_GATE_MAX_S": "100"}, 2),
                                ("push", {"NRESE_GATE_START_S": "0", "NRESE_GATE_MAX_S": "10"}, 1),
                                ("windows", {}, 141)):  # 10,800 s less 39 min; its window is 30 min
            with self.subTest(tier=tier, **env):
                self.stands(f"gate-{len(self.sent()) + 1}", "blocked")
                _, said = self.call(tier, NRESE_GATE_RERUN="1", **env)
                self.assertIn(f"\nstart_deadline_min = {want}\n", self.sent()[-1], "SPEC latest-start")
                self.assertIn(f"a start deadline of {want} min", said, "SPEC latest-start")

    def test_a_confirming_run_taken_up_names_the_run_it_re_checks(self):
        self.ends("gate-1", "failed", host="dev-host", **FAILING)
        self.call(kill="status gate-2")
        confirming = re.search(r'^id = "(.*)"$', self.sent()[-1], re.M).group(1)
        self.ends(confirming, "done")
        code, said = self.call()
        self.assertEqual((code, len(self.sent()), self.passes()),
                         (0, 2, [f"{self.tip} fleet:{confirming}@shared-host cpu=znver3 re-checking "
                                 "fleet:gate-1@dev-host (failed there)"]), f"SPEC taken-up-recheck\n{said}")

    def test_a_confirming_run_taken_up_from_an_unconfirmed_host_is_no_pass(self):
        self.ends("gate-1", "failed", host="dev-host", **FAILING)
        self.call(kill="status gate-2")
        self.ends(re.search(r'^id = "(.*)"$', self.sent()[-1], re.M).group(1), "done", host="dev-host-wsl")
        code, said = self.call()
        self.assertEqual((code, self.passes()), (75, []), f"SPEC unconfirmed-confirms\n{said}")

    def test_a_gate_that_doesnt_say_where_it_ran_is_no_pass(self):
        # The gate exits 0 and leaves nothing, or its place without the commit it ran on.
        for written in ("", "fleet:gate-1@shared-host cpu=znver3\\n"):
            with self.subTest(written=written):
                (self.repo / "scripts/lib/fleet-gate.sh").write_text(f"printf '{written}' > \"$6\"\n", newline="\n")
                code, said = self.call()
                self.assertEqual((code, self.passes()), (75, []), f"SPEC no-place-no-pass\n{said}")


if __name__ == "__main__":
    unittest.main()
