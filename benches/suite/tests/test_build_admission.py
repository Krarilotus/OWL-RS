"""Build admission (scripts/cargo-guarded.sh): a cargo run waits for a slot and until its declared
memory peak fits above the floor, never building anyway, and for no earlier run that can't start
itself; its wait is bounded, terminal or not; a request that can never fit is refused at once; a
dead holder is reclaimed by its identity; and a run says
it was stopped by the development machine's guard only when the guard stopped a process of its own build.
A review's probes are here, each with
the behaviour it asked for.

Run: python -m unittest discover -s benches/suite/tests -p test_build_admission.py
"""

import contextlib
import ctypes
import hashlib
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

import isolation

READS = ("scripts/cargo-guarded.sh", "scripts/lib/disk.sh", "scripts/lib/memory-cap.ps1",
         "scripts/lib/prune-stale.py", "scripts/lib/target-cpu.sh", "scripts/tests-ran.sh")

ROOT = Path(__file__).resolve().parents[3]
BASH = shutil.which("bash")
GB =1024 * 1024  # kB


def owned(command, **popen):
    """`command` started with all it will start in one unit the test can end: a process group on
    POSIX; on Windows a job object, joined before it runs (started suspended). Ending the bash
    alone left its slot poll's `sleep` in the test's directory, which Windows then can't remove
    (found by PR 27's commit hook, 26 Oct 2026). Returns (process, end): end kills them all and
    returns once none is left."""
    if os.name != "nt":
        process = subprocess.Popen(command, start_new_session=True, **popen)

        def end():
            with contextlib.suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        return process, end
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateJobObjectW.restype = kernel32.OpenProcess.restype = ctypes.c_void_p
    job = ctypes.c_void_p(kernel32.CreateJobObjectW(None, None))
    process = subprocess.Popen(command, creationflags=0x00000004, **popen)  # CREATE_SUSPENDED
    handle = ctypes.c_void_p(kernel32.OpenProcess(0x1F0FFF, False, process.pid))
    if not kernel32.AssignProcessToJobObject(job, handle) or ctypes.WinDLL("ntdll").NtResumeProcess(handle):
        raise OSError(ctypes.get_last_error(), "the build's job object")
    kernel32.CloseHandle(handle)

    def end():
        kernel32.TerminateJobObject(job, 1)
        counts = (ctypes.c_uint32 * 12)()  # JOBOBJECT_BASIC_ACCOUNTING_INFORMATION; [10] ActiveProcesses
        deadline = time.monotonic() + 30
        while kernel32.QueryInformationJobObject(job, 1, counts, ctypes.sizeof(counts), None) and counts[10]:
            if time.monotonic() > deadline:
                raise RuntimeError("the build's processes didn't end in 30 s")
            time.sleep(0.05)
        process.wait()
        kernel32.CloseHandle(job)
    return process, end


class Thinning(unittest.TestCase):
    def test_the_newest_build_of_each_test_and_example_stays_and_the_older_ones_go(self):
        # Spec (scripts/lib/prune-stale.py; 23 Dec 2026, hole 3: examples were 22 of a gate target's 58 GB):
        # in deps and in examples, the older of two builds of one source goes with its dep-info; the newest
        # stays, as does another crate's of the same name.
        with tempfile.TemporaryDirectory(prefix="nrese-thinning-") as temp:
            left = set()
            for folder in ("deps", "examples"):
                at = Path(temp) / "debug" / folder
                at.mkdir(parents=True)
                for digit, source, age in (("1", "crates/a/it.rs", 200), ("2", "crates/a/it.rs", 100),
                                           ("3", "crates/b/it.rs", 300)):
                    build = f"it-{digit * 16}"
                    (at / build).write_text("a program")
                    (at / f"{build}.d").write_text(f"/t/{build}: {source} crates/a/more.rs\n")
                    os.utime(at / f"{build}.d", (time.time() - age,) * 2)
                    left |= {f"{folder}/{build}", f"{folder}/{build}.d"} if digit != "1" else set()
            subprocess.run([sys.executable, str(ROOT / "scripts/lib/prune-stale.py"), temp], check=True,
                           capture_output=True, timeout=60)
            found = {f"{p.parent.name}/{p.name}" for p in Path(temp).glob("debug/*/*")}
            self.assertEqual(found, left, "SPEC thinning")


class Admission(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nrese-admission-test-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "repo"
        for rel in ("scripts/cargo-guarded.sh", "scripts/lib/disk.sh", "scripts/lib/target-cpu.sh",
                    "scripts/lib/prune-stale.py", "scripts/lib/memory-cap.ps1"):
            (self.repo / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / rel, self.repo / rel)
        self.stubs = self.root / "stubs"
        self.stubs.mkdir()
        # cargo: says when it started and with how many jobs, runs a while, and ends with $CODE.
        # The guard's notices (an intent, then STOPPED or STOP-FAILED), by NOTICE: late, the machine
        # turns busy and a completed stop of this build's process comes a second after cargo ended;
        # other, a completed stop of another build's; failed, an intent for this build whose stop
        # fails two seconds later; intent, an intent that never completes.
        self.stub("cargo", 'echo "$(date +%s%N) $CARGO_BUILD_JOBS" > "$OUT/$RUN.started"\n'
                           'sleep "${SLEEP:-0}"\n'
                           'log() { echo "$(date +%s) $*" >> "$GUARD/killed.log"; }\n'
                           'intent() { log "KILLED-BY-GUARD 4242 rustc.exe 4242@1 jobs=$1"; }\n'
                           'case "${NOTICE:-}" in\n'
                           '  late) echo busy > "$GUARD/BUSY"\n'
                           '    (sleep 1; intent "$NRESE_BUILD_JOB"; log GUARD-STOPPED 4242@1) > /dev/null 2>&1 & ;;\n'
                           '  other) intent nrese-build-another; log GUARD-STOPPED 4242@1 ;;\n'
                           '  failed) intent "$NRESE_BUILD_JOB"; (sleep 2; log GUARD-STOP-FAILED 4242@1) > /dev/null 2>&1 & ;;\n'
                           '  intent) intent "$NRESE_BUILD_JOB" ;;\n'
                           '  after) intent "$NRESE_BUILD_JOB"; (/usr/bin/sleep 3; log GUARD-STOPPED 4242@1) > /dev/null 2>&1 & ;;\n'
                           'esac\n'
                           'echo "$(date +%s%N)" > "$OUT/$RUN.ended"\nexit "${CODE:-0}"')
        self.stub("nproc", "echo 32")  # 12 compiler jobs by default
        self.guard = self.root / "guard"
        self.guard.mkdir()
        self.out = self.root / "out"
        self.out.mkdir()
        self.free(24)
        self.disk(400)

    def stub(self, name, body):
        (self.stubs / name).write_text("#!/bin/sh\n" + body + "\n")
        (self.stubs / name).chmod(0o755)

    def disk(self, gb):
        (self.root / "diskfree").write_text(f"{gb}\n")

    def free(self, gb):
        (self.root / "meminfo").write_text(f"MemTotal: {64 * GB} kB\nMemFree: {gb * GB} kB\n")

    def env(self, run, **env):
        base = isolation.inherit("NRESE_", "CARGO_", "FLEET_")
        merged = {**base, "HOME": str(self.root), "PATH": f"{self.stubs}{os.pathsep}{os.environ['PATH']}",
                "OUT": str(self.out), "RUN": run, "GUARD": str(self.guard),
                "NRESE_BUILD_SLOT_DIR": str(self.root / "slots"), "NRESE_GUARD_BUSY": str(self.guard / "BUSY"),
                "NRESE_GUARD_KILLED": str(self.guard / "killed.log"), "NRESE_MEMINFO": str(self.root / "meminfo"),
                "NRESE_BUILD_FLOOR_GB": "16", "NRESE_MEMORY_CAP_GB": "0", "NRESE_MIN_FREE_GB": "0",
                "NRESE_TARGET_BUDGET_GB": "1000", "CARGO_TARGET_DIR": str(self.root / "target"),
                "NRESE_QUIET_DIR": str(self.root / "no-quiet-slot"), "NRESE_BUILD_SLOT_WAIT_S": "600",
                "NRESE_BUILD_SLOT_POLL_S": "1",
                "NRESE_GUARD_DISKFREE": str(self.root / "diskfree"), **env}
        # None: not set at all (the script's own default).
        return {k: v for k, v in merged.items() if v is not None}

    def start(self, run, stderr=subprocess.DEVNULL, **env):
        # What a build says, whatever the host's language: PowerShell's own errors come in the
        # console's code page, which the locale's encoding may not decode (a German Windows's), and a
        # failed decode left `communicate` with no stderr at all.
        build, end = owned([BASH, "scripts/cargo-guarded.sh", "build"], cwd=self.repo, env=self.env(run, **env),
                           stdout=subprocess.DEVNULL, stderr=stderr, text=True, encoding="utf-8", errors="replace")
        self.addCleanup(end)
        return build

    def started(self, run, within):
        deadline = time.time() + within
        while time.time() < deadline:
            if (self.out / f"{run}.started").exists():
                return (self.out / f"{run}.started").read_text().split()
            time.sleep(0.2)
        return None

    def late_writer_done(self):
        # The stub's late writer (NOTICE=after) ends before the test does: Windows can't remove a
        # directory a process still writes to.
        deadline = time.time() + 15
        while "GUARD-STOPPED" not in (self.guard / "killed.log").read_text() and time.time() < deadline:
            time.sleep(0.2)

    def ended(self, run):
        return int((self.out / f"{run}.ended").read_text())

    def test_a_build_that_fits_above_the_floor_runs_though_the_machine_is_busy(self):
        # BUSY stayed set for hours under the agents' own load. 12 GB
        # free, the default 8 GB floor: room for a 3 GB peak, not for a 5 GB one.
        (self.guard / "BUSY").write_text("12.0 GB RAM, 394 GB disk free")
        self.free(12)
        floor = {"NRESE_BUILD_FLOOR_GB": None, "NRESE_GUARD_THRESHOLDS": str(self.root / "no-thresholds")}
        fits = self.start("a", NRESE_BUILD_PEAK_GB="3", **floor)
        self.assertIsNotNone(self.started("a", within=60), "held by BUSY though it fits")
        self.assertEqual(fits.wait(timeout=120), 0)
        waiting = self.start("b", NRESE_BUILD_PEAK_GB="5", NRESE_BUILD_SLOT_WAIT_S="15", **floor)
        self.assertEqual(waiting.wait(timeout=120), 75)  # ends by itself: no process left in the directory
        self.assertFalse((self.out / "b.started").exists())

    def test_no_run_starts_below_the_guards_disk_line_busy_or_not(self):
        # Ignoring BUSY ignored the guard's disk kill line (100 GB
        # on C:). Memory fits; C: has 90 GB free: no build; at 400 GB the same run builds.
        (self.guard / "BUSY").write_text("24.0 GB RAM, 90 GB disk free")
        self.disk(90)
        floor = {"NRESE_BUILD_FLOOR_GB": None, "NRESE_GUARD_THRESHOLDS": str(self.root / "no-thresholds")}
        low = self.start("low", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1", NRESE_BUILD_SLOT_WAIT_S="15", **floor)
        _, err = low.communicate(timeout=60)
        self.assertEqual(low.returncode, 75, err)
        self.assertIn("below its kill line of 100 GB", err)
        self.assertFalse((self.out / "low.started").exists())
        self.disk(400)
        fits = self.start("fits", NRESE_BUILD_PEAK_GB="1", **floor)
        self.assertEqual(fits.wait(timeout=120), 0)
        self.assertIsNotNone(self.started("fits", within=1))

    @unittest.skipUnless(shutil.which("mkfifo"), "a disk reading that never comes (a FIFO)")
    def test_a_disk_reading_that_never_comes_ends_at_the_deadline_and_holds_no_one(self):
        # The disk query ran unbounded inside the admission lock: a stalled one held its hook and
        # every hook behind it. A FIFO no one writes stands for it.
        fifo = self.root / "stalled"
        subprocess.run(["mkfifo", str(fifo)], check=True)
        stalled = self.start("stalled", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1", NRESE_BUILD_SLOT_WAIT_S="3",
                             NRESE_GUARD_DISKFREE=str(fifo), NRESE_GUARD_DISK_TIMEOUT_S="1")
        beside = self.start("beside", NRESE_BUILD_PEAK_GB="1")
        _, err = stalled.communicate(timeout=60)
        self.assertEqual(stalled.returncode, 75, err)
        self.assertFalse((self.out / "stalled.started").exists())
        self.assertEqual(beside.wait(timeout=120), 0)
        self.assertIsNotNone(self.started("beside", within=1), "held up by a stalled disk reading")

    def thresholds(self, text):
        path = self.root / "thresholds"
        path.write_text(text)
        return {"NRESE_BUILD_FLOOR_GB": None, "NRESE_GUARD_THRESHOLDS": str(path)}

    @unittest.skipUnless(shutil.which("mkfifo"), "disk readings that keep running out (a FIFO)")
    def test_disk_readings_slower_than_a_poll_end_at_the_deadline(self):
        # A reading older than a poll was retried before the
        # deadline was looked at, so readings that kept taking longer than a poll retried forever. Each
        # here takes its 3 s timeout (a FIFO no one writes), the poll is 1 s, the limit 2 s.
        fifo = self.root / "slow"
        subprocess.run(["mkfifo", str(fifo)], check=True)
        run = self.start("slow", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1", NRESE_BUILD_SLOT_WAIT_S="2",
                         NRESE_BUILD_SLOT_POLL_S="1", NRESE_GUARD_DISKFREE=str(fifo), NRESE_GUARD_DISK_TIMEOUT_S="3")
        _, err = run.communicate(timeout=90)
        self.assertEqual(run.returncode, 75, err)
        self.assertFalse((self.out / "slow.started").exists())

    @unittest.skipUnless(shutil.which("mkfifo"), "a thresholds file that never answers (a FIFO)")
    def test_a_thresholds_file_that_never_answers_is_no_file(self):
        # The thresholds read had no bound; a stalled one held the run before it ever queued.
        fifo = self.root / "thresholds-stalled"
        subprocess.run(["mkfifo", str(fifo)], check=True)
        run = self.start("t", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1", NRESE_BUILD_FLOOR_GB=None,
                         NRESE_GUARD_THRESHOLDS=str(fifo), NRESE_GUARD_THRESHOLDS_TIMEOUT_S="1")
        _, err = run.communicate(timeout=90)
        self.assertEqual(run.returncode, 0, err)
        self.assertIsNotNone(self.started("t", within=1), "today's lines, so it fits")

    def test_the_floor_and_the_disk_line_come_from_the_guards_thresholds_file(self):
        # IB0612-8d33: the guard writes its lines; admission never reads its
        # PowerShell. A 6 GB kill line: a 10 GB floor, 13 GB free; a 200 GB disk line: 210 GB needed.
        self.free(13)
        floor = self.thresholds("ram_soft_gb=16 disk_soft_gb=150 ram_kill_gb=6 disk_kill_gb=200\n")
        fits = self.start("a", NRESE_BUILD_PEAK_GB="3", **floor)
        self.assertEqual(fits.wait(timeout=120), 0)
        self.assertIsNotNone(self.started("a", within=1), "3 GB above a 10 GB floor with 13 GB free")
        waiting = self.start("b", NRESE_BUILD_PEAK_GB="4", NRESE_BUILD_SLOT_WAIT_S="15", **floor)
        self.assertEqual(waiting.wait(timeout=120), 75)  # ends by itself: no process left in the directory
        self.assertFalse((self.out / "b.started").exists(), "4 GB above a 10 GB floor with 13 GB free")
        self.disk(205)
        low = self.start("c", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1", NRESE_BUILD_SLOT_WAIT_S="15", **floor)
        _, err = low.communicate(timeout=60)
        self.assertEqual(low.returncode, 75, err)
        self.assertIn("below its kill line of 200 GB", err)

    def test_an_unreadable_thresholds_file_takes_todays_lines_and_says_so(self):
        # Anything but the guard's one line of four numbers is no file: an 8 GB floor, and the wait
        # names the file. 11 GB free: a 4 GB peak doesn't fit.
        self.free(11)
        floor = self.thresholds("ram_kill_gb=12\n")
        run = self.start("a", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="4", NRESE_BUILD_SLOT_WAIT_S="15", **floor)
        _, err = run.communicate(timeout=60)
        self.assertEqual(run.returncode, 75, err)
        self.assertIn("above the 8 GB floor", err)
        self.assertIn("thresholds file", err)
        self.assertIn("missing or unreadable", err)

    def test_a_lock_held_past_the_deadline_admits_nothing_and_ends_at_the_deadline(self):
        # The first acquisition waited for the lock without a
        # deadline, then admitted on a disk reading taken before the wait. Another live process holds
        # the lock for 8 s while C: falls from 110 GB to 99; the run (1 s limit) must end before then.
        self.disk(110)
        identity = self.live_identity()
        lock = self.root / "slots" / ".lock"
        lock.mkdir(parents=True)
        (lock / "holder").write_text(identity + "\n")
        run = self.start("a", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1", NRESE_BUILD_SLOT_WAIT_S="1",
                         NRESE_GUARD_DISK_TIMEOUT_S="1", NRESE_GUARD_THRESHOLDS=str(self.root / "no-thresholds"),
                         NRESE_BUILD_FLOOR_GB=None)
        # Once it has queued (a loaded machine takes seconds to get there), C: falls; it must then end
        # within its deadline while the lock is still held.
        deadline = time.time() + 60
        while not list((self.root / "slots" / "queue").glob("*")) and run.poll() is None and time.time() < deadline:
            time.sleep(0.1)
        self.disk(99)
        deadline = time.time() + 30
        while run.poll() is None and time.time() < deadline:
            time.sleep(0.2)
        ended_while_locked = run.poll() is not None
        shutil.rmtree(lock)
        _, err = run.communicate(timeout=60)
        self.assertTrue(ended_while_locked, "it waited for the lock past its deadline")
        self.assertEqual(run.returncode, 75, err)
        self.assertFalse((self.out / "a.started").exists(), "admitted below the guard's disk line")

    def test_room_that_appears_after_the_deadline_admits_nothing(self):
        # A sleep running past the deadline, then room: the run must end, not build.
        self.free(10)
        run = self.start("late", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="2", NRESE_BUILD_SLOT_WAIT_S="2",
                         NRESE_BUILD_SLOT_POLL_S="5")
        # Its wait starts with its ticket (a loaded machine takes seconds to get there); the room
        # comes a second after its 2 s deadline, before its 5 s sleep would have ended.
        deadline = time.time() + 60
        while not list((self.root / "slots" / "queue").glob("*")) and time.time() < deadline:
            time.sleep(0.1)
        time.sleep(3)
        self.free(64)
        _, err = run.communicate(timeout=60)
        self.assertEqual(run.returncode, 75, err)
        self.assertFalse((self.out / "late.started").exists())

    def test_a_run_that_cannot_start_holds_up_no_one_behind_it_who_can(self):
        # 20 Oct 2026 (16:52, 18:11): a run that couldn't start headed the line and stalled every
        # hook behind it. 24 GB free, a 16 GB floor: 8 GB of room; the first asks 12 GB, the next 2.
        self.start("big", NRESE_BUILD_PEAK_GB="12")
        deadline = time.time() + 30
        while not list((self.root / "slots" / "queue").glob("*")) and time.time() < deadline:
            time.sleep(0.2)
        small = self.start("small", NRESE_BUILD_PEAK_GB="2")
        self.assertIsNotNone(self.started("small", within=60), "held up by a run that can't start")
        self.assertEqual(small.wait(timeout=120), 0)
        self.assertFalse((self.out / "big.started").exists())

    def test_without_the_guards_thresholds_file_the_floor_is_8_gb(self):
        self.free(12)
        floor = {"NRESE_BUILD_FLOOR_GB": None, "NRESE_GUARD_THRESHOLDS": str(self.root / "no-thresholds")}
        fits = self.start("a", NRESE_BUILD_PEAK_GB="4", **floor)
        self.assertIsNotNone(self.started("a", within=60))
        self.assertEqual(fits.wait(timeout=120), 0)
        waiting = self.start("b", NRESE_BUILD_PEAK_GB="5", NRESE_BUILD_SLOT_WAIT_S="15", **floor)
        self.assertEqual(waiting.wait(timeout=120), 75)  # ends by itself: no process left in the directory
        self.assertFalse((self.out / "b.started").exists())

    def test_a_build_runs_with_the_jobs_memory_allows_and_the_next_waits_for_its_peak(self):
        # 24 GB free, a 16 GB floor: 8 GB of room; 12 jobs would peak at 9.2 GB, 10 at 8.0 GB.
        first = self.start("a", SLEEP="6")
        self.assertEqual(self.started("a", within=60)[1], "10")
        second = self.start("b")
        self.assertEqual(first.wait(timeout=120), 0)
        self.assertEqual(second.wait(timeout=120), 0)
        self.assertGreater(int(self.started("b", within=1)[0]), self.ended("a"), "b ran beside a's declared peak")
        # Room for fewer than 2 jobs: no build, however long it waits.
        self.free(18)
        self.start("c")
        self.assertIsNone(self.started("c", within=8))

    def test_no_more_runs_than_slots_however_much_memory_is_free(self):
        self.free(64)
        first = self.start("a", SLEEP="4", NRESE_BUILD_SLOTS="1", NRESE_BUILD_PEAK_GB="1")
        self.assertIsNotNone(self.started("a", within=60))
        second = self.start("b", NRESE_BUILD_SLOTS="1", NRESE_BUILD_PEAK_GB="1")
        self.assertEqual(first.wait(timeout=120), 0)
        self.assertEqual(second.wait(timeout=120), 0)
        self.assertGreater(int(self.started("b", within=1)[0]), self.ended("a"))

    def test_a_request_that_can_never_fit_is_refused_at_once_and_holds_no_one_up(self):
        never = self.start("a", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="100")
        _, err = never.communicate(timeout=60)
        self.assertEqual(never.returncode, 2)
        self.assertIn("more than this machine can ever give it", err)
        follower = self.start("b", NRESE_BUILD_PEAK_GB="1")
        self.assertIsNotNone(self.started("b", within=60))
        self.assertEqual(follower.wait(timeout=120), 0)

    def test_a_holder_that_is_gone_is_reclaimed_even_when_its_pid_lives_on(self):
        # A live process whose pid a crashed holder had: its identity (pid and start time) differs.
        sleeper = subprocess.Popen([BASH, "-c", "sleep 120 & echo $!; wait"], stdout=subprocess.PIPE, text=True)
        self.addCleanup(lambda: (sleeper.kill(), sleeper.wait()))
        pid = sleeper.stdout.readline().strip()
        self.addCleanup(lambda: subprocess.run([BASH, "-c", f"kill {pid} 2> /dev/null"]))
        # The holder named by its pid alone (before identities: kill -0 says it lives) and by its pid
        # with another start time; and one whose pid is gone.
        for holder in (pid, f"{pid}@1", "99999999@1"):
            stale = self.root / "slots" / "run" / holder
            stale.mkdir(parents=True)
            (stale / "peak").write_text("999999")
        build = self.start("a")
        self.assertIsNotNone(self.started("a", within=60))
        self.assertEqual(build.wait(timeout=120), 0)
        self.assertEqual(list((self.root / "slots" / "run").iterdir()), [])

    def live_identity(self):
        # A live process's identity (pid and start time, as the script names holders), ended with all it
        # started (Git's bash launcher leaves its shell running when only the launcher is killed).
        holder, end = owned([BASH, "-c", 'read -r -a s < /proc/$$/stat; echo "$$@${s[21]}"; for i in $(seq 60); do sleep 1; done'],
                            stdout=subprocess.PIPE, text=True)
        self.addCleanup(lambda: (end(), holder.stdout.close()))
        return holder.stdout.readline().strip()

    def test_a_run_whose_peak_is_gone_when_read_holds_nothing_and_the_build_goes_on(self):
        # A run that ends removes its slot without the admission lock (cleanup), so another
        # build can find its peak file and then fail to read it; under `set -e` that build died with
        # exit 1 and its cargo never ran (a Windows gate on 17 Nov: 13 test binaries). A live holder
        # whose peak exists but can't be read (a directory) stands for the one removed in between.
        slot = self.root / "slots" / "run" / self.live_identity()
        (slot / "peak").mkdir(parents=True)
        build = self.start("a", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="1")
        _, err = build.communicate(timeout=120)
        self.assertIsNotNone(self.started("a", within=1), err)
        self.assertEqual(build.returncode, 0, err)

    def test_a_run_that_dies_before_cargo_says_which_call_and_where(self):
        # The script ended with exit 1 and only bash's own line; a gate step then read like a
        # failed cargo run. A slot directory under a file can't be made: the script names its call
        # and the command that failed.
        (self.root / "a-file").write_text("")
        build = self.start("a", stderr=subprocess.PIPE, NRESE_BUILD_SLOT_DIR=str(self.root / "a-file" / "slots"))
        _, err = build.communicate(timeout=120)
        self.assertIn("cargo-guarded.sh (cargo build): stopped at line", err)
        self.assertIn("mkdir -p", err)
        self.assertNotEqual(build.returncode, 0, err)
        self.assertFalse((self.out / "a.started").exists())

    def test_a_run_of_tests_is_counted_and_nothing_else_is(self):
        # Spec: this cargo says no count, so a run of tests fails (4), or as it failed; no other command does.
        shutil.copy(ROOT / "scripts/tests-ran.sh", self.repo / "scripts/tests-ran.sh")
        for args, code, want in (("--locked test", 0, 4), ("nextest --profile x run", 0, 4), ("nextest run", 0, 4), ("+nightly miri test -q", 0, 4),
                                 ("test --doc", 101, 101), ("test --no-run", 0, 0), ("nextest list", 0, 0), ("test -- --list", 0, 0), ("build", 0, 0)):
            done = subprocess.run([BASH, "scripts/cargo-guarded.sh", *args.split()], cwd=self.repo, timeout=60,
                                  env=self.env("t", CODE=str(code)), capture_output=True, encoding="utf-8", errors="replace")
            self.assertEqual((done.returncode, "TESTS RUN" in done.stdout), (want, want != 0), f"SPEC {args}: {done.stderr}")

    def test_only_a_completed_stop_of_its_own_build_counts_and_a_late_one_is_waited_for(self):
        for notice, code in (("late", 75), ("other", 127), ("failed", 127), ("intent", 127)):
            (self.guard / "BUSY").unlink(missing_ok=True)
            (self.guard / "killed.log").unlink(missing_ok=True)
            build = self.start(f"said-{notice}", stderr=subprocess.PIPE, NOTICE=notice, CODE="127",
                               # 10 s: the late stop comes after 1 s, but a loaded Git Bash took
                               # over 4 s to show it (20 Oct 2026, full suite, 2 of 3 runs).
                               NRESE_GUARD_NOTICE_WAIT_S="10")
            _, err = build.communicate(timeout=120)
            self.assertEqual(build.returncode, code, (notice, err))
            self.assertEqual("stopped by the PC guard" in err, code == 75, (notice, err))

    def test_a_completion_seen_after_the_deadline_does_not_count(self):
        # A turn of the wait that runs late (sleep 1 taking 4 s) must not stretch a
        # 2 s deadline to take in a completion published at 3 s.
        self.stub("sleep", '[ "$1" = 1 ] && exec /usr/bin/sleep 4; exec /usr/bin/sleep "$@"')
        build = self.start("said-after", stderr=subprocess.PIPE, NOTICE="after", CODE="127",
                           NRESE_GUARD_NOTICE_WAIT_S="2")
        _, err = build.communicate(timeout=120)
        self.assertEqual(build.returncode, 127, err)
        self.assertNotIn("stopped by the PC guard", err)
        self.late_writer_done()

    def test_even_the_first_look_at_the_notices_counts_only_before_the_deadline(self):
        # The first scan of the guard's notices taking 4 s (an awk that is slow only
        # for them) must not take in a completion published at 3 s against a 2 s deadline.
        self.stub("awk", 'case "$*" in *"-v s="*) /bin/sleep 4 ;; esac\nexec /usr/bin/awk "$@"')
        build = self.start("said-after", stderr=subprocess.PIPE, NOTICE="after", CODE="127",
                           NRESE_GUARD_NOTICE_WAIT_S="2")
        _, err = build.communicate(timeout=120)
        self.assertEqual(build.returncode, 127, err)
        self.assertNotIn("stopped by the PC guard", err)
        self.late_writer_done()

    @unittest.skipUnless(shutil.which("powershell"), "the memory cap's helper is Windows'")
    def test_a_broken_cap_helper_is_built_again_and_a_cap_never_silently_dropped(self):
        script = self.repo / "scripts/lib/memory-cap.ps1"
        # A copy of the script of its own (a comment of its own): its own cache entry, never the
        # one every build here uses.
        script.write_text(script.read_text() + f"\n# test {self.root.name}\n")
        digest = hashlib.sha256(script.read_bytes()).hexdigest()[:12]
        cached = Path(tempfile.gettempdir()) / "nrese-memory-cap" / f"memory-cap-{digest}.exe"
        cached.parent.mkdir(exist_ok=True)
        self.addCleanup(lambda: cached.unlink(missing_ok=True))
        cached.write_bytes(b"not a program")
        build = self.start("corrupt", stderr=subprocess.PIPE, NRESE_MEMORY_CAP_GB="32")
        _, err = build.communicate(timeout=300)
        self.assertEqual(build.returncode, 0, err)
        self.assertIsNotNone(self.started("corrupt", within=1), "no build after the helper was rebuilt")
        self.assertNotEqual(cached.read_bytes(), b"not a program", "the broken helper stayed")
        # A helper that can't be built: with a cap asked for, no build.
        script.write_text(script.read_text() + "\n} this script does not parse {\n")
        build = self.start("uncapped", stderr=subprocess.PIPE, NRESE_MEMORY_CAP_GB="32")
        _, err = build.communicate(timeout=300)
        self.assertEqual(build.returncode, 1, err)
        self.assertIn("memory cap could not be applied (scripts/lib/memory-cap.ps1): not building", err)
        self.assertIsNone(self.started("uncapped", within=1))

    def test_a_wait_without_a_terminal_ends_failing_with_its_reason_and_nothing_built(self):
        # A hook has no terminal and no one to interrupt it: it fails, it never hangs or builds.
        build = self.start("a", stderr=subprocess.PIPE, NRESE_BUILD_PEAK_GB="12", NRESE_BUILD_SLOT_WAIT_S="15")
        _, err = build.communicate(timeout=60)
        self.assertEqual(build.returncode, 75, err)
        self.assertIn("not built: no room to build after", err)
        self.assertIn("it may peak at 12 GB", err)
        self.assertFalse((self.out / "a.started").exists())
        self.assertEqual(list((self.root / "slots" / "queue").glob("*")), [])


if __name__ == "__main__":
    unittest.main()
