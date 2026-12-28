"""The quiet slot's watcher (scripts/lib/quiet-watch.py): what is the measurement, and what
gets stopped while it runs.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import contextlib
import importlib.util
import json
import os
import tempfile
import unittest
import unittest.mock
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

READS = ("benches/suite/suitekit/__init__.py", "benches/suite/suitekit/lock.py",
         "benches/suite/suitekit/ns.py", "scripts/lib/quiet-watch.py")

spec = importlib.util.spec_from_file_location(
    "quiet_watch", Path(__file__).resolve().parents[3] / "scripts" / "lib" / "quiet-watch.py")
watch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(watch)

ME, OTHER, ROOT = 1000, 1001, 0
# pid: (ppid, uid, cpu ticks, name): the queue runner (10) starts the measurement (20), which
# runs perf_lab (21); beside them this job's own leftover build (30, 31), another job's build
# under the same user (32), a process of ours whose environment can't be read (33), one in the
# job's slice (34), an idle shell (40), a colleague's browser (50) and dockerd (60).
TABLE = {10: (1, ME, 0, "python3"), 20: (10, ME, 0, "fast.py"), 21: (20, ME, 0, "perf_lab"),
         30: (1, ME, 0, "cargo"), 31: (30, ME, 0, "rustc"), 32: (1, ME, 0, "rustc"), 33: (1, ME, 0, "unpack"),
         34: (1, ME, 0, "load"), 40: (1, ME, 0, "bash"), 50: (1, OTHER, 0, "firefox"), 60: (1, ROOT, 0, "dockerd")}
ENVIRON = {31: {"FLEET_JOB": "job-a"}, 32: {"FLEET_JOB": "job-b"}, 34: {}, 40: {}, 50: {}, 60: {}}
CGROUP = {34: "0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/fleet-job-a.slice/step.scope\n"}


@contextlib.contextmanager
def pidfds(sent: list, fail=None):
    """os.pidfd_open and signal.pidfd_send_signal stood in for: a real descriptor (of os.devnull)
    per opened pid, each signal but 0 recorded as (pid, signal); fail(pid, signal) may raise."""
    fds = {}

    def opened(pid):
        fd = os.open(os.devnull, os.O_RDONLY)
        fds[fd] = pid
        return fd

    def send(fd, sig):
        if fail:
            fail(fds[fd], sig)
        if sig:
            sent.append((fds[fd], sig))
    with patch.object(watch.os, "pidfd_open", opened, create=True), \
            patch.object(watch.signal, "pidfd_send_signal", send, create=True):
        yield


def later(busy: dict[int, int]) -> dict:
    """The table after one second, `busy` pid -> ticks used meanwhile."""
    return {pid: (ppid, uid, ticks + busy.get(pid, 0), name) for pid, (ppid, uid, ticks, name) in TABLE.items()}


class Watch(unittest.TestCase):
    def test_the_measurement_is_the_root_and_all_it_runs_never_its_ancestors_neighbours(self):
        mine, ancestors = watch.family(TABLE, 20)
        self.assertEqual(mine, {20, 21})
        self.assertEqual(ancestors, {10})

    def test_only_work_positively_the_jobs_own_is_suspended_never_by_its_user_id(self):
        """COT-13 (20 Oct 2026): every busy process of the user was stopped, another agent's
        build included. Owned is the slot's FLEET_JOB, its slice, its namespace's containers."""
        ticks = watch.TICKS
        now = later({21: 4 * ticks, 31: 2 * ticks, 32: 2 * ticks, 33: 2 * ticks, 34: 2 * ticks,
                     40: ticks // 100, 50: 3 * ticks, 60: ticks})
        mine, ancestors = watch.family(now, 20)
        environ_of, cgroup_of = (lambda pid: ENVIRON.get(pid, {})), (lambda pid: CGROUP.get(pid, ""))
        owner = watch.Owner({"FLEET_JOB": "job-a", "FLEET_SLICE": "fleet-job-a.slice"}, namespace="job-a")
        owned, unowned_cores, unowned = watch.busy(TABLE, now, 1.0, mine | ancestors, owner, environ_of, cgroup_of)
        # The job's own build and the process in its slice; another job's, an unreadable one,
        # a colleague's and root's are left running and count as load.
        self.assertEqual((sorted(owned), sorted(unowned)), ([31, 34], [32, 33, 50, 60]))
        self.assertAlmostEqual(unowned_cores, 8.0, places=1)
        # A slot that knows no owner (no FLEET_JOB, no slice: a manual run) suspends nothing,
        # whatever the uid, nor pauses a container, not even one labelled with the checkout's own
        # namespace (it did). Built as the watcher builds it.
        nobody = watch.Owner({})
        self.assertEqual(watch.busy(TABLE, now, 1.0, mine | ancestors, nobody, environ_of, cgroup_of)[0], [])
        self.assertEqual([owner.owns_container(label) for label in ("job-a", "job-b", "")], [True, False, False])
        checkout = watch.job_namespace({})
        self.assertTrue(checkout)
        self.assertEqual([nobody.owns_container(label) for label in (checkout, "")], [False, False])
        self.assertEqual(watch.Owner({"FLEET_JOB": "job-a"}).namespace, "job-a")

    @unittest.skipUnless(hasattr(watch.signal, "SIGCONT"), "POSIX signals (the watcher runs on Linux)")
    def test_a_resume_settles_only_what_it_continued_or_proved_gone_and_the_watch_fails_on_the_rest(self):
        """An EPERM on SIGCONT, or a stat that couldn't be read, counted as
        settled: the record of a process left stopped was deleted, and the watch exited 0."""
        with tempfile.TemporaryDirectory() as tmp:
            frozen = Path(tmp) / "frozen"
            frozen.write_text("pid 31 777 boot-1\npid 41 555 boot-1\npid 51 666 boot-1\npid 61 888 boot-0\n")

            def started(pid):
                if pid == 51:
                    raise PermissionError("injected: unreadable stat")
                return {31: "777", 41: None}.get(pid)

            def eperm(pid, sig):
                if sig:
                    raise PermissionError("injected EPERM")
            with patch.object(watch, "started", started), patch.object(watch, "boot_id", lambda: "boot-1"), \
                    pidfds([], fail=eperm):
                left = watch.resume(Path(tmp))
            # 31 couldn't be continued, 51 couldn't be inspected: kept; 41 is gone, 61 of another boot.
            self.assertEqual(left, ["pid 31 777 boot-1", "pid 51 666 boot-1"])
            self.assertEqual(frozen.read_text(), "pid 31 777 boot-1\npid 51 666 boot-1\n")
            with patch.object(watch, "processes", side_effect=[{}, {}]), patch.object(watch.time, "sleep"), \
                    patch.object(watch, "resume", return_value=["container stuck"]), \
                    patch.object(watch, "job_namespace", return_value=None):
                self.assertEqual(watch.watch(Path(tmp), 12345, "token"), 1)

    def test_a_docker_that_doesnt_answer_fails_the_resume_and_keeps_its_line(self):
        """docker unpause had no time limit; a wedged daemon held the slot's
        lock (and a block's recovery) forever."""
        bounds = []

        def wedged(args, **kwargs):
            bounds.append(kwargs.get("timeout"))
            raise watch.subprocess.TimeoutExpired(args, kwargs.get("timeout"))
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "frozen").write_text("container abc\n")
            with patch.object(watch.subprocess, "run", wedged):
                self.assertEqual(watch.resume(Path(tmp)), ["container abc"])
            self.assertEqual(((Path(tmp) / "frozen").read_text(), bounds), ("container abc\n", [watch.DOCKER_S]))

    @unittest.skipUnless(hasattr(watch.signal, "SIGSTOP"), "POSIX signals (the watcher runs on Linux)")
    def test_no_suspension_follows_a_journal_whose_directory_couldnt_be_synced(self):
        """A failed directory sync of a new journal was swallowed and the process
        stopped all the same: a power loss could lose the only record of it."""
        import stat
        owner, mine = watch.Owner({"FLEET_JOB": "job-a"}), (lambda pid: {"FLEET_JOB": "job-a"})
        real = os.fsync

        def failing(fd):
            if stat.S_ISDIR(os.fstat(fd).st_mode):
                raise OSError("injected: directory sync failed")
            return real(fd)
        with tempfile.TemporaryDirectory() as tmp:
            sent = []
            with pidfds(sent), patch.object(watch.os, "fsync", failing), patch.object(watch, "started", lambda pid: "777"):
                self.assertFalse(watch.suspend(31, Path(tmp) / "frozen", "boot-1", set(), owner, environ_of=mine))
            self.assertEqual(sent, [])

    @unittest.skipUnless(hasattr(watch.signal, "SIGSTOP"), "POSIX signals (the watcher runs on Linux)")
    def test_a_directory_sync_that_keeps_failing_stops_every_later_suspension_too(self):
        """After a failed first sync the journal file existed, so the next
        suspension skipped the directory sync and stopped the process; so did the next container."""
        import stat
        owner, mine = watch.Owner({"FLEET_JOB": "job-a"}), (lambda pid: {"FLEET_JOB": "job-a"})
        real, syncs = os.fsync, []

        def failing(fd):
            if stat.S_ISDIR(os.fstat(fd).st_mode):
                syncs.append(fd)
                raise OSError("injected: the directory sync keeps failing")
            return real(fd)
        with tempfile.TemporaryDirectory() as tmp:
            sent = []
            with pidfds(sent), patch.object(watch.os, "fsync", failing), patch.object(watch, "started", lambda pid: "777"):
                args = (31, Path(tmp) / "frozen", "boot-1", set(), owner)
                attempts = [watch.suspend(*args, environ_of=mine) for _ in range(2)]
            self.assertEqual((attempts, len(syncs), sent), ([False, False], 2, []))
        with tempfile.TemporaryDirectory() as tmp:
            calls = []

            def docker(args, **kwargs):
                calls.append(args)
                return watch.subprocess.CompletedProcess(args, 0, "", "")
            measurement = {20: (0, 0, 0, "measurement")}
            with patch.object(watch.os, "fsync", failing), patch.object(watch.time, "sleep"), \
                    patch.object(watch.signal, "signal"), patch.object(watch.subprocess, "run", docker), \
                    patch.object(watch, "processes", side_effect=[measurement, measurement, {}]), \
                    patch.object(watch, "Owner", return_value=watch.Owner({"FLEET_JOB": "job-a"}, namespace="job-a")), \
                    patch.object(watch, "containers", return_value=[("abc", "job-a", False, "one"), ("def", "job-a", False, "two")]), \
                    patch.object(watch, "resume", return_value=[]):
                watch.watch(Path(tmp), 20, "token")
            self.assertEqual([c for c in calls if c[:2] == ["docker", "pause"]], [])

    @unittest.skipUnless(hasattr(watch.signal, "SIGSTOP"), "POSIX signals (the watcher runs on Linux)")
    def test_an_unknown_boot_proves_nothing_gone_and_suspends_nothing(self):
        """An unreadable boot id became "?", unequal to the recorded boot, so the
        record of a process still stopped was dropped without looking at it."""
        owner, mine = watch.Owner({"FLEET_JOB": "job-a"}), (lambda pid: {"FLEET_JOB": "job-a"})
        with tempfile.TemporaryDirectory() as tmp:
            frozen = Path(tmp) / "frozen"
            for unknown in (None, "?"):
                frozen.write_text("pid 31 777 boot-1\npid 32 888 ?\n")
                sent = []
                with patch.object(watch, "boot_id", lambda: unknown), patch.object(watch, "started", lambda pid: "777"), \
                        pidfds(sent):
                    self.assertEqual(watch.resume(Path(tmp)), ["pid 31 777 boot-1", "pid 32 888 ?"])
                    self.assertFalse(watch.suspend(41, Path(tmp) / "new", unknown, set(), owner, environ_of=mine))
                self.assertEqual((sent, frozen.read_text(), (Path(tmp) / "new").exists()),
                                 ([], "pid 31 777 boot-1\npid 32 888 ?\n", False))
            # A recorded "?" boot stays unknown under a known one too.
            with patch.object(watch, "boot_id", lambda: "boot-1"), pidfds([]):
                self.assertEqual(watch.resume(Path(tmp)), ["pid 32 888 ?"])

    @unittest.skipUnless(hasattr(watch.signal, "SIGSTOP"), "POSIX signals (the watcher runs on Linux)")
    def test_signals_go_through_a_handle_proven_to_hold_the_recorded_process_never_by_bare_pid(self):
        """The start time was read, then kill(pid) sent: a pid reused between
        the two got SIGSTOP or SIGCONT. Every signal now goes through a pidfd whose process was
        alive after its identity and ownership were read; without pidfds, nothing is signalled."""
        owner = watch.Owner({"FLEET_JOB": "job-a"})
        mine = lambda pid: {"FLEET_JOB": "job-a"}  # noqa: E731
        with tempfile.TemporaryDirectory() as tmp:
            frozen = Path(tmp) / "frozen"
            for dies_after_read, expect_stop in ((False, True), (True, False)):
                sent, bare = [], []

                def exits(pid, sig, dies=dies_after_read):
                    if dies and sig == 0:
                        raise ProcessLookupError  # the handle's process exited after its stat was read
                with pidfds(sent, fail=exits), patch.object(watch.os, "kill", lambda *a: bare.append(a)), \
                        patch.object(watch, "boot_id", lambda: "boot-1"), \
                        patch.object(watch, "started", lambda pid: "777"):
                    stopped = watch.suspend(31, frozen, "boot-1", set(), owner, environ_of=mine)
                    frozen.write_text("pid 31 777 boot-1\n")
                    left = watch.resume(Path(tmp))
                self.assertEqual((stopped, [s for _, s in sent], bare, left),
                                 (expect_stop, [watch.signal.SIGSTOP, watch.signal.SIGCONT] if expect_stop else [],
                                  [], []))
            # No pidfds here: nothing is stopped, and a recorded process isn't continued blindly.
            frozen.write_text("pid 31 777 boot-1\n")

            def none(pid):
                raise AttributeError("no pidfd_open")
            with patch.object(watch.os, "pidfd_open", none, create=True), patch.object(watch, "started", lambda pid: "777"), \
                    patch.object(watch, "boot_id", lambda: "boot-1"), patch.object(watch.os, "kill", lambda *a: bare.append(a)):
                self.assertFalse(watch.suspend(31, frozen, "boot-1", set(), owner, environ_of=mine))
                self.assertEqual(watch.resume(Path(tmp)), ["pid 31 777 boot-1"])
            self.assertEqual(bare, [])

    @unittest.skipUnless(hasattr(watch.signal, "SIGCONT"), "POSIX signals (the watcher runs on Linux)")
    def test_a_journal_is_replaced_whole_or_not_at_all_and_its_directory_synced(self):
        """The unsettled lines were written over the journal in place, so a
        crash midway left it empty, and the next resume deleted it and reported success."""
        with tempfile.TemporaryDirectory() as tmp:
            frozen = Path(tmp) / "frozen"
            synced = []
            with patch.object(watch, "fsync_dir", lambda d: synced.append(Path(d)), create=True):
                watch.journal(frozen, "pid 51")  # no start time: never settled
                watch.journal(frozen, "container abc")
            self.assertEqual(synced, [Path(tmp), Path(tmp)])  # after each append
            whole = frozen.read_text()

            def crash(src, dst):
                raise OSError("injected crash before the rename")
            with patch.object(watch.subprocess, "run", lambda *a, **k: watch.subprocess.CompletedProcess(a, 0, "", "")), \
                    patch.object(watch.os, "replace", crash):
                with self.assertRaises(OSError):
                    watch.resume(Path(tmp))
            self.assertEqual(frozen.read_text(), whole)  # the old journal, whole
            self.assertEqual(sorted(p.name for p in Path(tmp).iterdir()), ["frozen"])
            with patch.object(watch.subprocess, "run", lambda *a, **k: watch.subprocess.CompletedProcess(a, 0, "", "")), \
                    patch.object(watch, "fsync_dir", lambda d: synced.append(Path(d)), create=True):
                self.assertEqual(watch.resume(Path(tmp)), ["pid 51"])
            self.assertEqual((frozen.read_text(), synced[-1]), ("pid 51\n", Path(tmp)))

    @unittest.skipUnless(hasattr(watch.signal, "SIGSTOP"), "POSIX signals (the watcher runs on Linux)")
    def test_the_journal_comes_first_and_a_resume_continues_only_the_process_it_recorded(self):
        """COT-14 (20 Oct 2026): the suspension came before its record, and the record was a bare
        pid: a watcher killed between them stranded the process, and a resume could continue a
        reused pid. A line that can't be settled stays for the next holder."""
        owner, mine = watch.Owner({"FLEET_JOB": "job-a"}), (lambda pid: {"FLEET_JOB": "job-a"})
        with tempfile.TemporaryDirectory() as tmp:
            frozen = Path(tmp) / "frozen"
            seen = []

            def journalled(pid, sig):  # what the journal holds when the signal is sent
                if sig:
                    seen.append((pid, sig, frozen.read_text()))
            with patch.object(watch, "started", lambda pid: "777"), pidfds([], fail=journalled):
                self.assertTrue(watch.suspend(31, frozen, "boot-1", set(), owner, environ_of=mine))
            self.assertEqual(seen, [(31, watch.signal.SIGSTOP, "pid 31 777 boot-1\n")])
            # 31 is still the process recorded; 41's pid now names another (other start time);
            # 51 has no start time (an older watcher's line); container def won't unpause.
            frozen.write_text("pid 31 777 boot-1\npid 41 555 boot-1\npid 51\ncontainer abc\ncontainer def\n")
            sent, unpaused = [], []

            def docker(args, **_):
                unpaused.append(args[-1])
                return SimpleNamespace(returncode=0 if args[-1] == "abc" else 1, stderr="cannot unpause")
            with patch.object(watch, "started", lambda pid: {31: "777", 41: "999"}.get(pid)), \
                    patch.object(watch, "boot_id", lambda: "boot-1"), pidfds(sent), \
                    patch.object(watch.subprocess, "run", docker):
                left = watch.resume(Path(tmp))
            self.assertEqual(sent, [(31, watch.signal.SIGCONT)])
            self.assertEqual(unpaused, ["abc", "def"])
            self.assertEqual(left, ["pid 51", "container def"])
            self.assertEqual(frozen.read_text(), "pid 51\ncontainer def\n")


@unittest.skipUnless(Path("/proc").is_dir(), "the watcher watches /proc (Linux)")
class Verdict(unittest.TestCase):
    """The watch's verdict over samples taken every PERIOD_S: a fake process table, one table per
    sample, in which a colleague's process (50, unowned) burns 2 cores in the samples `loaded`."""

    def verdict(self, samples: int, loaded: set[int]) -> dict:
        tables, ticks = [TABLE], 0
        for k in range(1, samples + 1):
            ticks += 4 * watch.TICKS if k in loaded else 0  # 2 cores over a 2 s period
            tables.append({**TABLE, 50: (1, OTHER, ticks, "firefox")})
        clock = iter(range(0, 1000, 2))
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(watch, "processes", side_effect=[*tables, {}]), \
                patch.object(watch.time, "sleep"), patch.object(watch.time, "monotonic", lambda: float(next(clock))), \
                patch.object(watch.signal, "signal"), patch.object(watch, "containers", return_value=[]), \
                patch.object(watch, "Owner", return_value=watch.Owner({})):
            self.assertEqual(watch.watch(Path(tmp), 20, "token"), 0)
            return json.loads((Path(tmp) / "verdict.json").read_text(encoding="utf-8"))

    def test_unowned_work_above_a_core_in_more_than_a_tenth_of_the_samples_reads_disturbed(self):
        """Spec (benches/PROTOCOL.md, the disturbed block; timing-guard acceptance 1): work that isn't
        the job's, above a core in more than a tenth of the samples, makes the watch read disturbed;
        the same load in 1 of 10 samples (a tenth, not more) reads quiet."""
        self.assertEqual(self.verdict(10, {2, 5, 8})["verdict"], "disturbed")
        self.assertEqual(self.verdict(10, {5})["verdict"], "quiet")

    def beside(self, running: list[str], busy: dict[int, float], ends: int = 99) -> dict:
        """The verdict over ten samples with an engine (70) in a container, an unlabelled container's process (80) and a
        process that only names the engine's container (90), each using `busy` cores; `running`: docker ps's lines; from
        sample `ends` on, a process is gone before its cgroup is read."""
        engine, other = "a" * 64, "b" * 64
        cgroups = {70: f"0::/system.slice/docker-{engine}.scope\n", 80: f"0::/docker/{other}\n", 90: f"0::/user.slice/{engine[:12]}\n"}
        names = {70: "engine", 80: "postgres", 90: "stress"}
        tables = [{**TABLE, **{pid: (1, ROOT, int(k * 2 * busy.get(pid, 0) * watch.TICKS), name) for pid, name in names.items()}}
                  for k in range(11)]
        clock, table = iter(range(0, 1000, 2)), unittest.mock.Mock(side_effect=[*tables, {}])
        with tempfile.TemporaryDirectory() as tmp, patch.object(watch, "processes", table), \
                patch.object(watch, "cgroup_of", lambda pid: cgroups.get(pid, "") if table.call_count <= ends else ""), \
                patch.object(watch.time, "sleep"), patch.object(watch.time, "monotonic", lambda: float(next(clock))), \
                patch.object(watch.signal, "signal"), patch.object(watch, "Owner", return_value=watch.Owner({})), \
                patch.object(watch.subprocess, "run", return_value=SimpleNamespace(returncode=0, stdout="\n".join(running))):
            self.assertEqual(watch.watch(Path(tmp), 20, "tok"), 0)
            return json.loads((Path(tmp) / "verdict.json").read_text(encoding="utf-8"))

    def test_the_measured_engine_in_its_own_container_is_no_foreign_work_and_whatever_is_is_named(self):
        """A container's processes descend from Docker, not from the measurement: the engine under measurement read as
        work not ours, and every measurement in a container as disturbed. Its own is what carries the slot's token, nothing else."""
        ours, theirs = "a" * 64 + "\ttok\t\tour-engine", "b" * 64 + "\t\t\tdatabase"
        found = self.beside([ours, theirs], {70: 8})
        self.assertEqual((found["verdict"], found["unowned_share"], found["disturbers"]), ("quiet", 0.0, {}))
        # An engine that ends while the sample is taken is still the one seen before.
        self.assertEqual(self.beside([ours, theirs], {70: 8}, ends=8)["disturbers"], {})
        # The same with another container's process or a plain one beside it: disturbed, and by whom, the most first.
        found = self.beside([ours, theirs], {70: 8, 80: 3, 90: 2})
        self.assertEqual((found["verdict"], found["disturbers"]), ("disturbed", {"postgres in database": 60, "stress": 40}))
        # Without the token, or with another slot's, or where Docker names no container, the engine is as foreign as any.
        for running in ([ours.replace("tok", ""), theirs], [ours.replace("tok", "tok-2"), theirs], []):
            with self.subTest(running=running):
                self.assertEqual(self.beside(running, {70: 8})["verdict"], "disturbed")

    def test_of_the_job_s_containers_only_those_that_aren_t_measured_are_paused(self):
        """The measured engine is the job's own, as a container it left running is: the slot's token alone tells them apart."""
        running, calls = "a" * 64 + "\ttok\tjob-a\tengine\n" + "b" * 64 + "\t\tjob-a\tleft-over\n", []

        def docker(args, **_):
            calls.append(args)
            return SimpleNamespace(returncode=0, stdout=running if args[1] == "ps" else "", stderr="")
        clock = iter(range(0, 1000, 2))
        with tempfile.TemporaryDirectory() as tmp, patch.object(watch, "processes", side_effect=[TABLE, TABLE, {}]), \
                patch.object(watch, "cgroup_of", return_value=""), patch.object(watch.subprocess, "run", docker), \
                patch.object(watch.time, "sleep"), patch.object(watch.time, "monotonic", lambda: float(next(clock))), \
                patch.object(watch.signal, "signal"), \
                patch.object(watch, "Owner", return_value=watch.Owner({"FLEET_JOB": "job-a"}, namespace="job-a")):
            self.assertEqual(watch.watch(Path(tmp), 20, "tok"), 0)
        self.assertEqual([args[-1] for args in calls if args[1] == "pause"], ["b" * 64])

    def test_a_watch_that_took_no_sample_is_unwatched_never_quiet(self):
        """Spec (timing-guard proposal §2, the watcher's holes): a measurement that ended before the
        first sample was seen by nobody; it read quiet unseen. Its record says watcher version 2."""
        found = self.verdict(0, set())
        self.assertEqual(found["verdict"], "unwatched")
        self.assertEqual((found["watcher"], found["samples"]), (2, 0))

    def test_a_watch_stopped_during_its_first_sleep_takes_no_sample(self):
        """Spec (timing-guard review r1, S1): SIGTERM means the timed work has ended. A watcher
        stopped while asleep took one more sample of what ran after it (its root still alive, waiting
        for the watcher) and could call a block quiet that it never saw."""
        handler = {}

        def stopped(_period):  # SIGTERM arrives during the sleep
            handler["term"](watch.signal.SIGTERM, None)
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(watch, "processes", side_effect=[TABLE, TABLE, {}]), \
                patch.object(watch.time, "sleep", stopped), \
                patch.object(watch.signal, "signal", lambda sig, f: handler.update(term=f)), \
                patch.object(watch, "containers", return_value=[]), \
                patch.object(watch, "Owner", return_value=watch.Owner({})):
            self.assertEqual(watch.watch(Path(tmp), 20, "token"), 0)
            found = json.loads((Path(tmp) / "verdict.json").read_text(encoding="utf-8"))
        self.assertEqual((found["verdict"], found["samples"]), ("unwatched", 0))


if __name__ == "__main__":
    unittest.main()
