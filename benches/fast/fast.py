#!/usr/bin/env python3
"""The fast suite: many small performance cases, each 10-300 s, all of them in under an
hour, run like unit tests for performance (README.md here; the cases: benches/cases/).

    python benches/fast/fast.py list                     the cases, their semantics and comparators
    python benches/fast/fast.py build                    perf lab and DL tools, Linux, in a capped container
    python benches/fast/fast.py run [--cases A,B] [--areas X,Y] [--reps 2] [--label L]
    python benches/fast/fast.py compare BASE.json NEW.json
    python benches/fast/fast.py prepare [--cases A,B]   a release gate's data, once, by one generator (native)
    python benches/fast/fast.py compete [--cases A,B] [--systems S,T]   NRESE beside its comparators
    python benches/fast/fast.py table [--baseline R] [--write]   the cases as CATALOG.md's table
    python benches/fast/fast.py clean [--build] [--data]  this checkout's scratch; --build its containers and
                                                          build volume (a job's cleanup); --data the shared data volume

`run` generates each case's data once (deterministic; kept in the fast volume, hosts.toml),
runs each case in its own container under the case's memory cap, checks the answers
before a time counts, asserts the plan or engine path the case must take, and writes
benches/baselines/fast/<date>-<label>.json. Repetitions are interleaved: every case once,
then every case again. `compare` reports regressions and wins beyond a bootstrap 95 %
confidence interval of the ratio of medians.

The build runs scripts/cargo-guarded.sh inside the pinned Rust image, into this
checkout's own target volume (suitekit/ns.py: the job's namespace), with CARGO_BUILD_JOBS and
NRESE_MEMORY_CAP_GB from the environment (defaults 4 and 8) and the container capped
to match.
"""
from __future__ import annotations

import argparse
import contextlib
import datetime
import functools
import hashlib
import json
import math
import os
import random
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import threading
import tomllib
import uuid
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / "benches" / "suite"))
from suitekit import cases as cases_registry, clib, hosts, manifest, paired, processes  # noqa: E402
from suitekit.runtime import anon_kernel_bytes, end_scope, scope_argv, stat_fields  # noqa: E402
from suitekit.compare import (KEPT_POINTS, UNSTABLE_PEAK, bootstrap_ratio, client_throughput,  # noqa: E402,F401
                              compare_reports, counter_changes, load_report, peak_spread, pooled,
                              process_peak, series_ratios, spread, statistic, thin)
# Every record says the generation of its timing units (compare.units_check() normalises or refuses
# a mix).
from suitekit.compare import SERIES_UNITS  # noqa: E402
from suitekit.workloads import fast_data_name  # noqa: E402
from suitekit import ns  # noqa: E402

# The volumes (benches/hosts.toml [volumes]; NRESE_FAST_VOLUME and NRESE_BENCH_VOLUME name others).
def data_volume() -> str:
    return hosts.volume("fast")


def bench_volume() -> str:
    return hosts.volume("data")

# This checkout's own build volume, and its containers' and scratch's names: the job's
# namespace (suitekit/ns.py); the Cargo registry is a cache every job shares.
TARGET_VOLUME = ns.name("target", ROOT)
CARGO_VOLUME = ns.shared("cargo")
OWNER = "fast"
# Its scratch in the shared fast volume.
VOLUME_SCRATCH = f"/fast/scratch/{ns.name('scratch', ROOT)}"
# The host lock under which shared fast data is made (generated or concatenated): one job at a time.
FAST_LOCK = ns.lock_dir() / "fast-data.lock"
SCRATCH = ROOT / "tmp" / "fast"
# The full reports, outside git (the same path on the development machine and the shared host).
REPORTS = Path(os.environ.get("NRESE_BENCH_REPORTS") or Path.home() / "nrese-bench" / "reports") / "fast"
CASE_TIMEOUT_S = 900
# A tool handed the case's limit stopped itself up to 1.7 s past it (the tableau, October 2026).
TOOL_GRACE_S = 10
# A DL tool's process is killed after this at most, however many files it is handed: each within its
# limit, they could take days. One file's limit is never cut. The catalogue's longest needs minutes.
TOOL_KILL_S = 3600
ENV = {**os.environ, "MSYS_NO_PATHCONV": "1"}


def rust_image() -> str:
    channel = re.search(r'channel = "(.*)"', (ROOT / "rust-toolchain.toml").read_text()).group(1)
    return os.environ.get("RUST_IMAGE", f"rust:{channel}-bookworm")


def pinned(tag: str) -> str:
    """The image ID this job runs for `tag`, pinned at its start (pin_images): a retag meanwhile
    can't change what a later case or side runs; a tag not pinned is an error, never run."""
    return ns.image_id(tag, ROOT)


def programs(cases) -> list[str]:
    """The programs of a build that a run of `cases` starts: the perf lab, which makes their data too, and their tools."""
    tools = {**paired.BINARIES, **dict.fromkeys(ENDPOINT_TOOLS, "release/nrese-server")}
    return sorted({tools["perf_lab"], *(tools[c["tool"]] for c in cases if "tool" in c)})


def pin_images(tags, programs=()) -> None:
    """At the start, before anything is timed: every image the run's containers use, pulled if
    missing and resolved to its ID for the whole job (ns.pin_images); one that can't be stops it.
    So does a build named by the job, where one of `programs` wouldn't start in the Rust image (clib.py)."""
    try:
        ns.pin_images(tags, ROOT, run=docker)
        clib.refuse_newer(programs, rust_image(), ROOT, OWNER)
    except (ns.ImageError, clib.TooNew) as error:
        sys.exit(str(error))


def host_path(path: Path) -> str:
    return path.as_posix()


def load_cases() -> list[dict]:
    """Every case of every group (benches/cases/, suitekit/cases.py)."""
    return cases_registry.load()


def select(cases: list[dict], args) -> list[dict]:
    if args.cases is not None and not args.cases.strip(","):
        # An empty selection (a gate's plan that couldn't be read) is an error, never every case.
        sys.exit("--cases names no case")
    if args.cases:
        wanted = args.cases.split(",")
        unknown = set(wanted) - {c["name"] for c in cases}
        if unknown:
            sys.exit(f"unknown cases: {', '.join(sorted(unknown))}")
        cases = [c for c in cases if c["name"] in wanted]
    if getattr(args, "areas", None):
        cases = [c for c in cases if c["area"] in args.areas.split(",")]
    return cases


# --- where cases run -------------------------------------------------------------------------

# docker: each case in a container of the pinned Rust image, its files in the volumes above.
# native: each case a host process in a capped user scope (systemd-run), on a host without
# Docker (benches/hosts.toml): the binaries a build host made (NRESE_FAST_BIN, laid out as a
# target directory), the datasets from the verified inputs (read-only), generated data in a
# directory of the host's (NRESE_FAST_DATA), peak memory from the scope's cgroup.
RUNTIME = os.environ.get("NRESE_FAST_RUNTIME")


def runtime() -> str:
    return RUNTIME or ("native" if hosts.lacking(["docker"]) else "docker")

FAST_DATA = Path(os.environ.get("NRESE_FAST_DATA") or Path.home() / "nrese-bench" / "fast-data")
# A container path at the start of a word: the native runtime's directory for it.
CONTAINER_PATH = re.compile(r"(?<![\w./:-])(/target|/fast|/data|/src|/out|/inputs|/ore)(?=/|\s|'|\"|;|$)")
# The scope's peak, printed by the native runtime's wrapper after the command.
SCOPE_PEAK = re.compile(r"^fast-scope-peak (\d+)$", re.M)
# The scope's pressure stall totals (PSI, µs): time its tasks waited for a CPU, for I/O (the page
# cache missing), for memory (reclaim). What a process met that another didn't, per case.
SCOPE_PRESSURE = re.compile(r"^fast-scope-pressure((?: \w+=\d*)*)$", re.M)


def native_dirs() -> dict[str, Path]:
    """The native runtime's directory for each container path."""
    binaries = os.environ.get("NRESE_FAST_BIN")
    if not binaries:
        raise RuntimeError("missing input: the native runtime needs NRESE_FAST_BIN, a build host's target "
                           "directory (release/examples/perf_lab, release/nrese-server, ...)")
    data = hosts.input_path("general")
    return {"/target": Path(binaries), "/fast": FAST_DATA, "/data": data or FAST_DATA / "no-datasets",
            "/src": ROOT, "/out": SCRATCH, "/inputs": fast_inputs() or FAST_DATA / "no-inputs",
            "/ore": ore_dir() or FAST_DATA / "no-ore"}


def native(text: str, dirs: dict[str, Path] | None = None) -> str:
    """`text` with its container paths as the native runtime's directories."""
    dirs = dirs or native_dirs()
    return CONTAINER_PATH.sub(lambda m: dirs[m.group(1)].as_posix(), text)


def files(script: str) -> subprocess.CompletedProcess:
    """A shell script over the fast data (/fast), the datasets (/data, read-only) and the
    verified inputs (/inputs, read-only): in an Alpine container, or natively."""
    if runtime() == "native":
        FAST_DATA.mkdir(parents=True, exist_ok=True)
        return hosts.launch(subprocess.run, ["sh", "-c", native(script)], capture_output=True, text=True, encoding="utf-8",
                              errors="replace")
    mounts = ["-v", f"{data_volume()}:/fast", "-v", f"{bench_volume()}:/data:ro"]
    if fast_inputs() is not None:
        mounts += ["-v", f"{host_path(fast_inputs())}:/inputs:ro"]
    return docker([*run_args(), "--rm", *mounts, "alpine", "sh", "-c", script])


def run_args(name: str | None = None, memory: str | None = None, cpus: str | None = None) -> list[str]:
    """`docker run` for every container fast.py and compete.py start: the suite's one launcher (ns.run_args).
    In a fleet job declaring its containers, each carries the job's label and the declared memory and CPUs,
    and a container asking another size is refused before it starts (the fleet would stop the step at it).
    Under fast's quiet slot (its token in ENV), each is the measurement's own."""
    token = {"NRESE_QUIET_TOKEN": ENV["NRESE_QUIET_TOKEN"]} if ENV.get("NRESE_QUIET_TOKEN") else {}
    return ns.run_args(ROOT, OWNER, name, memory, environ={**os.environ, **token}, cpus=cpus)


def cpus() -> str | None:
    """Every measured container's CPUs, where a run gives all the same (DOCKER_CPUS, as the suite)."""
    return os.environ.get("DOCKER_CPUS")


def docker(args: list[str], timeout: float | None = None, capture: bool = True) -> subprocess.CompletedProcess:
    return hosts.launch(subprocess.run, [ns.executable(), *args], capture_output=capture, text=True, timeout=timeout, environ=ENV,
                          encoding="utf-8", errors="replace")


def capped(gb: float) -> float:
    """A container's memory within a machine's ceiling for the whole run (FAST_MAX_GB, as on
    a shared PC), whatever a case asks for."""
    limit = os.environ.get("FAST_MAX_GB")
    return min(gb, float(limit)) if limit else gb


def queue_label() -> list[str]:
    """A queue job's containers: its host's guard stops them with the job (the measurement queue before the fleet)."""
    return ["--label", f"nrese.queue={os.environ['QUEUE_JOB']}"] if os.environ.get("QUEUE_JOB") else []


# Where each slot's reading is kept, a line a slot (compete.py: watch.jsonl beside its record); None: with the case's record alone.
SLOT_LOG: Path | None = None


@contextlib.contextmanager
def quiet_slot(what: str):
    """Holds the machine's quiet slot (scripts/quiet-slot.sh: one timing at a time, no build of
    ours running, new builds waiting) while the block runs. A shell holds it until its stdin
    closes, so waiting for the slot doesn't count against a case's timeout and the slot is
    freed if this process dies. NRESE_QUIET_SLOT=0 skips it (counts need no slot, and it only
    means no slot: run_case() then watches the case itself). The yielded dict gets the slot
    watcher's reading (watch_record()) when the slot is released; with no slot it stays empty."""
    reading: dict = {}
    if os.environ.get("NRESE_QUIET_SLOT") == "0":
        yield reading
        return
    kept = Path(tempfile.gettempdir()) / f"nrese-quiet-verdict-{os.getpid()}.json"
    kept.unlink(missing_ok=True)
    bash = os.environ.get("NRESE_BASH") or (r"C:\Program Files\Git\bin\bash.exe" if os.name == "nt" else "bash")
    holder = hosts.launch(subprocess.Popen, [bash, str(ROOT / "scripts" / "quiet-slot.sh"), "bash", "-c",
                               'echo "held $NRESE_QUIET_TOKEN"; read _', what],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                          environ={**ENV, "NRESE_QUIET_VERDICT": str(kept)})
    said = holder.stdout.readline().split()
    if not said or said[0] != "held":
        holder.kill()
        raise RuntimeError(f"quiet slot not taken for {what}")
    # The slot's token labels the measurement's containers: the slot's watcher pauses others.
    ENV["NRESE_QUIET_TOKEN"] = said[1] if len(said) > 1 else ""
    try:
        yield reading
    finally:
        ENV.pop("NRESE_QUIET_TOKEN", None)
        holder.stdin.close()
        holder.wait(timeout=60)
        reading.update(watch_record(kept, "case", unwatchable(slot=True)))
        kept.unlink(missing_ok=True)
        if SLOT_LOG:
            with open(hosts.evidence_path(SLOT_LOG), "a", encoding="utf-8") as log:
                log.write(json.dumps({"what": what, **reading}) + "\n")


def unwatchable(slot: bool = False) -> str | None:
    """Why what this process times can't be watched here, if it can't. The Docker runtime's own
    containers aren't the measurement's process family: the watcher knows them by a slot's token alone."""
    return ("docker runtime" if runtime() != "native" and not slot
            else "GATE_QUIET=0" if not slot and os.environ.get("GATE_QUIET") == "0"
            else None if Path("/proc").is_dir() else "not Linux")


def watch_record(verdict: Path, scope: str, why: str | None = None) -> dict:
    """A watch as a pass or a record keeps it (benches/fast/README.md, `watch`): the watcher's
    verdict.json, or "unwatched" and why (`why`, or no verdict written: the watcher failed)."""
    try:
        found = {} if why else json.loads(verdict.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        found = {}
    watch = {"verdict": found.get("verdict", "unwatched"), "watcher": found.get("watcher", 1) if found else 2,
             "scope": scope, "samples": found.get("samples", 0), "unowned_share": found.get("unowned_share", 0.0), **({"disturbers": found["disturbers"]} if found.get("disturbers") else {})}
    if watch["verdict"] == "unwatched":
        watch["why"] = why or found.get("why") or "the watcher wrote no verdict"
    return watch


# The watches running in this process, by scope: a case inside a watched block isn't watched again.
WATCHING: set[str] = set()
# Without NRESE_QUIET_STATE, a watch's directory is QUIET_HOME/<its pid>: one root per user, so the
# next run finds and settles what a killed run's watcher left suspended.
QUIET_HOME = REPORTS.parent / "quiet-watch"
# A watch directory's files (quiet-watch.py's, and watched()'s watcher.pid): settling removes only these.
WATCH_FILES = ("frozen", "verdict.json", "watch.log", "watcher.pid")


def claim(left: Path) -> Path | None:
    """A dead run's watch directory (QUIET_HOME/<runner pid>[.<claimer pid>...]) renamed to this run's claim
    (its name and this pid: unique), once its runner and any earlier claimer are gone and then its watcher
    (watcher.pid, read only after them: a runner alive then may still record it) (alive: /proc/<pid>);
    None for a link or no such directory, a link at its claim's name, while one lives, or when another run's rename came first."""
    pids = left.name.split(".")
    if left.is_symlink() or not left.is_dir() or not all(p.isdigit() for p in pids):
        return None
    if any(Path(f"/proc/{p}").exists() for p in pids):
        return None
    if (left / "frozen").is_symlink():  # no watch's journal: left where it is, never claimed again and again
        print(f"watch: {left / 'frozen'} is a link, not a watch's journal: left there")
        return None
    watcher: list[str] = []
    with contextlib.suppress(OSError):
        watcher = (left / "watcher.pid").read_text(encoding="utf-8").split()
    if any(Path(f"/proc/{p}").exists() for p in watcher):
        return None
    if left.with_name(f"{left.name}.{os.getpid()}").is_symlink():  # evidence_path would follow it
        print(f"watch: {left}.{os.getpid()} is a link: {left} left there")
        return None
    with contextlib.suppress(OSError):
        return left.rename(hosts.evidence_path(left.with_name(f"{left.name}.{os.getpid()}")))
    return None


@contextlib.contextmanager
def watched(scope: str):
    """Watches what this process times (scripts/lib/quiet-watch.py, its root this process: all it
    runs is the measurement; the job's own other busy work is suspended meanwhile). The yielded
    dict gets the reading (watch_record()) when the watch ends. NRESE_QUIET_STATE is the watcher's
    directory (release-gate.sh's, whose resume checks read it); without it, QUIET_HOME/<pid>,
    removed after. A dead watcher's suspensions there (and, without NRESE_QUIET_STATE, in the
    directories of runs no longer alive) are resumed first; any the watch leaves raise."""
    reading: dict = {}
    if why := unwatchable():
        yield reading
        reading.update(watch_record(Path(), scope, why))
        return
    named = os.environ.get("NRESE_QUIET_STATE")
    state = Path(named) if named else QUIET_HOME / str(os.getpid())
    state.mkdir(parents=True, exist_ok=True)
    script = str(ROOT / "scripts" / "lib" / "quiet-watch.py")
    dead = [] if named else [c for d in QUIET_HOME.iterdir() if d != state and (c := claim(d))]
    for left in [state, *dead]:
        if (left / "frozen").is_symlink():
            if left == state:
                raise RuntimeError(f"{left / 'frozen'} is a link, not a watch's journal")
            print(f"watch: {left / 'frozen'} is a link, not a watch's journal: left there")
            continue
        if (left / "frozen").is_file() and hosts.launch(subprocess.run, [sys.executable, script, str(left), "--resume"],
                                                        check=False).returncode:
            raise RuntimeError(f"an earlier watcher's suspensions couldn't be resumed ({left / 'frozen'})")
        if left != state:
            for name in WATCH_FILES:
                (left / name).unlink(missing_ok=True)
            if any(left.iterdir()):
                print(f"watch: {left} holds files no watch writes: left there")
            else:
                left.rmdir()
    for old in ("verdict.json", "watch.log"):
        (state / old).unlink(missing_ok=True)
    token = os.environ.get("NRESE_QUIET_TOKEN") or f"{scope}-{os.getpid()}"
    hosts.evidence_path(state / "watcher.pid")  # refused before the watcher starts, not after
    watcher = hosts.launch(subprocess.Popen, [sys.executable, script, str(state), str(os.getpid()), token])
    try:
        hosts.evidence_path(state / "watcher.pid").write_text(str(watcher.pid), encoding="utf-8")
    except BaseException:
        watcher.terminate()
        watcher.wait()
        raise
    WATCHING.add(scope)
    try:
        yield reading
    finally:
        WATCHING.discard(scope)
        watcher.terminate()
        # Its verdict counts only after a clean exit: a watcher that failed may have written one from
        # an incomplete watch, and one stopped before it set its handler (a block shorter than its
        # start) saw nothing. Both read unwatched.
        code = watcher.wait()
        reading.update(watch_record(state / "verdict.json", scope, f"watcher failed (exit {code})" if code else None))
        log = state / "watch.log"
        print(f"watch: {(log.read_text(encoding='utf-8').splitlines() or [''])[-1] if log.is_file() else '-'}")
        # Its journal, whatever its exit, says what it left suspended.
        if (state / "frozen").exists():
            raise RuntimeError(f"the watcher left suspensions ({state / 'frozen'})")
        if not named:
            shutil.rmtree(state, ignore_errors=True)


def container(kind: str, cap_gb: float, command: list[str], env: dict | None = None,
              timeout: float | None = CASE_TIMEOUT_S, measured: bool = True) -> tuple[int, str, str, float]:
    """Runs `command` under a memory cap without swap, in the Rust image or natively; (exit
    code, stdout, stderr, wall seconds). Exit 137: killed at the cap. Its name: `kind` in the
    job's namespace. `measured`: a case's invocation, whose memory reading is required (process)."""
    name = ns.name(f"fast-{kind}", ROOT)
    cap_gb = capped(cap_gb)
    SCRATCH.mkdir(parents=True, exist_ok=True)
    if runtime() == "native":
        return process(name, cap_gb, command, env, timeout, measured)
    memory, declared = f"{cap_gb}g", ns.declared_memory()
    if not measured and declared:
        memory = declared  # an unmeasured container (a generator's) measures nothing: it takes what the job declares
    argv = [*run_args(name, memory, cpus()), "--rm", *queue_label(),
            "-v", f"{ns.target_mount(TARGET_VOLUME)}:/target:ro", "-v", f"{data_volume()}:/fast",
            "-v", f"{bench_volume()}:/data:ro", "-v", f"{host_path(ROOT)}:/src:ro",
            "-v", f"{host_path(SCRATCH)}:/out"]
    for key, value in (env or {}).items():
        argv += ["-e", f"{key}={value}"]
    argv += [pinned(rust_image()), *command]
    started = time.monotonic()
    try:
        done = docker(argv, timeout=timeout)
    except subprocess.TimeoutExpired:
        docker(["rm", "-f", name])
        return 124, "", f"timed out after {timeout} s", time.monotonic() - started
    return done.returncode, done.stdout, done.stderr, time.monotonic() - started


# The scope's anonymous and kernel memory at its peak (research round 8: the gate's Linux memory
# metric; memory.peak also counts the file cache the case's reads were charged, which depends on
# what the host had cached). cgroup v2 keeps no such peak: a thread outside the measured process
# samples memory.stat, every millisecond for the scope's first quarter second and every 50 ms
# after, so a spike shorter than the period can be missed. At 50 ms throughout, a case of a few
# tens of milliseconds got one reading at a random moment or none (F2, 13 Nov 2026: main's
# ql-memberships-reuse, 0.05 s, none in four of six passes). The reading itself
# (anon_kernel_bytes) is suitekit/runtime.py's, which the suite's Docker runtime reads too.
SCOPE_ANON_KERNEL = re.compile(r"^fast-anon-kernel-peak (\d+)$", re.M)
# A native case's scope when its time limit came (scope_at_timeout()): its anon + kernel memory and
# its cap, in bytes, and the share of the last 10 s all its tasks stalled on memory, in %.
SCOPE_AT_TIMEOUT = re.compile(r"^fast-scope-at-timeout (\d+) (\d+) (\d+(?:\.\d+)?)$", re.M)
# The process's transparent huge pages, reported only (no hypothesis; 14 Nov 2026: a slower
# clients-lookups in F2 that no later run reproduced, and the host's state then unrecorded). From
# the same memory.stat reads, without walking a process's mappings under its mmap lock as
# smaps_rollup does: the anonymous huge pages charged to the scope, at their sampled peak, and the
# huge pages faulted and collapsed into it. That is the scope's, not one process's AnonHugePages
# near its end: it holds the wrapper's and a setup's charges too (a setup's peak stays the peak),
# and leaves out what a process was charged before it entered the scope. A case's process
# allocates after its exec, inside the scope, so for it the two are close. After the scope's
# first quarter second, once a second: each process new in the scope, its THP_enabled. A process
# is its pid and name: a shell that execs its last command (a setup's `setup && case`) becomes the
# case's process under the same pid.
SCOPE_THP = re.compile(r"^fast-scope-thp (\{.*\})$", re.M)
# A classifier process's wall time (series `wall`, ms), from the shell's clock just before and
# after it in the case's scope: its whole run, its start, its --repeat runs and its exit included,
# without the tool's own timers. A phase too short for the tool's 0.1 ms step is left out of the
# case's comparison (`phases`) and still counts here (14 Nov 2026: nothing unobserved). bash 5's
# EPOCHREALTIME: the realtime clock in microseconds, its decimal point the locale's.
PROCESS_WALL = re.compile(r"^fast-process-wall (\S+) (\S+)\n?", re.M)


def process_wall_ms(stderr: str) -> tuple[str, float | None]:
    """`stderr` without the shell's clock line, and the process's wall time in ms between its two
    readings (None without both, or with a clock that went back)."""
    found = PROCESS_WALL.findall(stderr)
    try:
        start, end = (float(x.replace(",", ".")) for x in found[-1])
    except (IndexError, ValueError):
        return PROCESS_WALL.sub("", stderr), None
    return PROCESS_WALL.sub("", stderr), round((end - start) * 1000, 3) if end > start else None


def thp_modes(group: Path, known: set) -> list[dict]:
    """Each process in a cgroup not in `known` ((pid, name)): its pid, name and THP_enabled
    (/proc/PID/status; 0 under prctl(PR_SET_THP_DISABLE), which its children inherit and an exec
    keeps). A process gone before its status is read, or a kernel without the field: none."""
    out = []
    for pid in (group / "cgroup.procs").read_text().split():
        with contextlib.suppress(OSError, ValueError):
            status = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
            name = status.get("Name", "").strip()
            if "THP_enabled" in status and (int(pid), name) not in known:
                out.append({"pid": int(pid), "name": name, "thp_enabled": int(status["THP_enabled"])})
    return out


class AnonKernelSampler(threading.Thread):
    """Samples a scope's anon + kernel memory until stopped; `peak`: the largest seen. The scope's
    cgroup directory is what the command's wrapper writes to `where` once it runs in it. Until it
    is found and for `dense_s` after, it looks every `dense_period_s`; then every `period_s`. It
    keeps off `avoid`, the case's pinned CPUs (taskset notation), where it can run elsewhere."""

    def __init__(self, where: Path, period_s: float = 0.05, dense_period_s: float = 0.001, dense_s: float = 0.25,
                 avoid: str | None = None):
        super().__init__(daemon=True)
        self.where, self.period_s, self.peak, self.thp = where, period_s, None, {}
        self.dense_period_s, self.dense_s, self.avoid = dense_period_s, dense_s, avoid
        self.modes_period_s = 1.0
        self.halt = threading.Event()

    def run(self):
        if self.avoid and hasattr(os, "sched_setaffinity"):
            # Linux: pid 0 is the calling thread, so this thread alone moves.
            with contextlib.suppress(OSError, ValueError):
                avoided = {c for part in self.avoid.split(",")
                           for c in range(int(part.split("-")[0]), int(part.split("-")[-1]) + 1)}
                if others := os.sched_getaffinity(0) - avoided:
                    os.sched_setaffinity(0, others)
        stat, found, looked = None, None, -math.inf
        while not self.halt.is_set():
            try:
                if stat is None:
                    group = self.where.read_text().strip() if self.where.is_file() else ""
                    stat = Path(group) / "memory.stat" if group else None
                    found = time.monotonic() if stat else None
                fields = stat_fields(stat.read_text()) if stat else {}
                value = anon_kernel_bytes(fields) if stat else None
            except OSError:
                value = None
            if value is not None:
                self.peak = max(self.peak or 0, value)
                if "anon_thp" in fields:
                    self.thp["anon_thp_peak_bytes"] = max(self.thp.get("anon_thp_peak_bytes", 0), int(fields["anon_thp"]))
                self.thp.update({k: int(fields[k]) for k in ("thp_fault_alloc", "thp_collapse_alloc") if k in fields})
            dense = found is None or time.monotonic() - found < self.dense_s
            if value is not None and not dense and time.monotonic() - looked >= self.modes_period_s:
                looked = time.monotonic()
                with contextlib.suppress(OSError, ValueError):
                    for mode in thp_modes(stat.parent, {(m["pid"], m["name"]) for m in self.thp.get("thp_enabled", [])}):
                        self.thp.setdefault("thp_enabled", []).append({**mode, "seen_s": round(looked - found, 2)})
            self.halt.wait(self.dense_period_s if dense else self.period_s)

    def stop(self) -> int | None:
        self.halt.set()
        self.join(timeout=2)
        return self.peak


def process(name: str, cap_gb: float, command: list[str], env: dict | None = None,
            timeout: float | None = CASE_TIMEOUT_S, measured: bool = True) -> tuple[int, str, str, float]:
    """`container` natively: the command, its container paths mapped (native_dirs), in a user
    scope capped at `cap_gb` without swap (as Docker's --memory and --memory-swap). A wrapper
    shell in the scope prints the scope's memory.peak after the command (`fast-scope-peak`
    on stderr), also after a kill at the cap. A `measured` command that succeeds without an
    anon + kernel reading fails."""
    dirs = native_dirs()
    FAST_DATA.mkdir(parents=True, exist_ok=True)
    unit = f"{name}-{os.getpid()}-{int(time.monotonic() * 1000)}"
    # The process's initial stack sits below its environment: a pad of random size each process
    # moves it (Mytkowicz et al., ASPLOS 2009), on top of address randomisation.
    pad = {"NRESE_LAYOUT_PAD": "x" * random.SystemRandom().randrange(0, 4096)}
    wrapper = ('g=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup); echo "$g" > "$FAST_SCOPE_DIR"; "$@"; rc=$?; '
               'echo "fast-scope-peak $(cat "$g/memory.peak" 2>/dev/null)" >&2; p=; '
               'for r in cpu io memory; do p="$p $r=$(sed -n "s/^some .*total=//p" "$g/$r.pressure" 2>/dev/null)"; done; '
               'echo "fast-scope-pressure$p" >&2; exit $rc')
    # At the cap the kernel kills the command alone (OOMPolicy=continue): the wrapper then still prints the peak.
    # Pinned (pinned_cpus) the command and all it starts stay on one L3 and NUMA node.
    cpus = pinned_cpus()
    argv = [*scope_argv(unit, f"{int(cap_gb * 1024)}m"), *(["taskset", "-c", cpus] if cpus else []),
            "sh", "-c", wrapper, "sh", *(native(c, dirs) for c in command)]
    started = time.monotonic()
    cleanup_error = ""
    where = FAST_DATA / f".scope-{unit}"
    sampler = AnonKernelSampler(where, avoid=cpus)
    sampler.start()
    at_timeout = ""
    try:
        done = hosts.launch(subprocess.run, argv, capture_output=True, text=True, timeout=timeout, encoding="utf-8",
                              errors="replace", environ={**ENV, **pad, "FAST_SCOPE_DIR": str(where),
                                                     **{k: str(v) for k, v in (env or {}).items()}},
                              pass_fds=tuple(map(int, os.environ.get("SUITE_LEASE_FDS", "").split())))
    except subprocess.TimeoutExpired:
        # Read now, while what the scope holds is still in it (the cleanup below ends it).
        at_timeout = scope_at_timeout(where)
        done =subprocess.CompletedProcess(argv, 124, "", f"timed out after {timeout} s")
    finally:
        anon_kernel = sampler.stop()
        where.unlink(missing_ok=True)
        # Nothing outlives its case: what the scope still holds (a child the command left) goes.
        try:
            end_scope(unit)
        except Exception as error:
            cleanup_error = f"scope cleanup failed ({unit}): {error}"
            # Report a secondary cleanup failure without replacing an in-flight exception.
            print(cleanup_error, file=sys.stderr)
    # The peak first: a record's note is the last line of stderr, the command's own.
    peaks = SCOPE_PEAK.findall(done.stderr)
    pressures = SCOPE_PRESSURE.findall(done.stderr)
    err = SCOPE_PRESSURE.sub("", SCOPE_PEAK.sub("", done.stderr)).rstrip("\n")
    err = ((f"fast-scope-peak {peaks[-1]}\n" if peaks else "")
           + (f"fast-scope-pressure{pressures[-1]}\n" if pressures else "")
           + (f"fast-anon-kernel-peak {anon_kernel}\n" if anon_kernel else "")
           + at_timeout
           + (f"fast-scope-thp {json.dumps(sampler.thp, separators=(',', ':'))}\n" if sampler.thp else "") + err)
    # A command that succeeded has its scope's anon + kernel peak, or its case fails here, at once,
    # not as an incomplete memory series in the report.
    unread = "" if anon_kernel or done.returncode or not measured else "no anon+kernel reading of the case's scope"
    for note in (cleanup_error, unread):
        if note:
            err += "\n" + note
    return done.returncode or (1 if cleanup_error or unread else 0), done.stdout, err, time.monotonic() - started


def scope_at_timeout(where: Path) -> str:
    """The scope's state when the case's time limit came, read from the scope itself at that moment
    (the cgroup directory the wrapper wrote to `where`): `fast-scope-at-timeout` with its anon + kernel
    memory, its memory.max and its memory `full avg10` (cases.held_at_cap()). Empty when any of them
    can't be read: no reading is never a scope held at its cap."""
    try:
        group = where.read_text().strip()
        if not group:
            return ""
        group = Path(group)
        used = anon_kernel_bytes((group / "memory.stat").read_text())
        cap = int((group / "memory.max").read_text().strip())
        stall = re.search(r"^full avg10=(\d+(?:\.\d+)?) ", (group / "memory.pressure").read_text(), re.M)
    except (OSError, ValueError):
        return ""
    return f"fast-scope-at-timeout {used} {cap} {stall.group(1)}\n" if used and stall else ""


def scope_peak_mib(stderr: str) -> int | None:
    """The native runtime's scope peak, in MiB, if the wrapper printed it."""
    found = SCOPE_PEAK.findall(stderr or "")
    return int(found[-1]) // 1048576 if found else None


def scope_stalls_ms(stderr: str) -> dict | None:
    """The native runtime's pressure stalls of the scope, ms per resource, if printed."""
    found = SCOPE_PRESSURE.findall(stderr or "")
    if not found:
        return None
    pairs = (item.split("=") for item in found[-1].split())
    return {k: round(int(v) / 1000, 1) for k, v in pairs if v.isdigit()} or None


def binaries() -> dict:
    return manifest.binaries(native_dirs()["/target"], os.environ.get("NRESE_FAST_REVISION", ""))


# --- build -----------------------------------------------------------------------------------

BUILD = [
    ["-p", "nrese-store", "--example", "perf_lab", "--example", "ql_print_check"],
    ["-p", "nrese-dl", "--example", "tableau_consistency", "--example", "context_classify"],
    ["-p", "nrese-reasoner", "--example", "classify"],
    ["-p", "nrese-server"],
]


def build(args) -> int:
    if runtime() == "native":
        sys.exit("the native runtime builds nothing: a build host's binaries come in NRESE_FAST_BIN "
                 "(scripts/cargo-guarded.sh build --release --locked with the packages of fast.py BUILD)")
    if os.environ.get("NRESE_TARGET_VOLUME"):
        sys.exit("a named build (NRESE_TARGET_VOLUME) is timed as it is: fast.py builds nothing")
    pin_images([rust_image()])
    jobs =os.environ.get("CARGO_BUILD_JOBS", "4")
    cap = os.environ.get("NRESE_MEMORY_CAP_GB", "8")
    docker(ns.volume("create", TARGET_VOLUME, ROOT, OWNER))
    print(f"build volume {TARGET_VOLUME} (fast.py clean --build removes it)", flush=True)
    for packages in BUILD:
        command = [*run_args(ns.name("fast-build", ROOT), f"{cap}g", jobs), "--rm", "-v", f"{host_path(ROOT)}:/src:ro", "-v", f"{TARGET_VOLUME}:/target",
                   "-v", f"{CARGO_VOLUME}:/usr/local/cargo/registry", "-e", "CARGO_TARGET_DIR=/target",
                   "-e", f"CARGO_BUILD_JOBS={jobs}", "-e", f"NRESE_MEMORY_CAP_GB={cap}", "-w", "/src", pinned(rust_image()),
                   "bash", "scripts/cargo-guarded.sh", "build", "--release", "--locked", "--quiet", *packages]
        print("build:", " ".join(packages), flush=True)
        done = docker(command, capture=False)
        if done.returncode != 0:
            return done.returncode
    return 0


# --- data ------------------------------------------------------------------------------------

def data_file(spec: str) -> str:
    """The container path of a data spec: `volume:FILE` from the dataset volume, `ore:ID`
    an ORE ontology converted to N-Triples, `concat:A+B` the specs' files concatenated, or a
    generated file in the fast suite's volume."""
    if spec.startswith("ore:"):
        return f"/fast/ore/{spec[len('ore:'):]}.nt"
    if spec.startswith("concat:"):
        return "/fast/concat-" + "-".join(fast_data_name(p).removesuffix(".nt") for p in spec[7:].split("+")) + ".nt"
    return ("/data/" if spec.startswith("volume:") else "/fast/") + fast_data_name(spec)


# Verified inputs on this host (benches/hosts.toml; the variables override): the ORE corpus,
# and a read-only copy of the data volume's converted ontologies and reference taxonomies.
def ore_dir() -> Path | None:
    return hosts.input_path("ore")


def fast_inputs() -> Path | None:
    return hosts.input_path("fast")



def seed_from_inputs(target: str) -> bool:
    """Copies `/fast/<relative>` and its sidecars (`<relative>.*`: the generator's answers,
    commit files) from the verified inputs into the fast data when it lacks the file and the
    inputs have it; whether the fast data has it now."""
    if files(f"test -s {target}").returncode == 0:
        return True
    relative = target.removeprefix("/fast/")
    if fast_inputs() is None or not (fast_inputs() / relative).is_file():
        return False
    print(f"  copying {relative} from {fast_inputs()}", flush=True)
    parent = Path(target).parent.as_posix()
    files(f"mkdir -p {parent} && for f in /inputs/{relative} /inputs/{relative}.*; do "
          f"[ -e \"$f\" ] && cp -r \"$f\" {parent}/; done; true")
    return files(f"test -s {target}").returncode == 0


# A release gate's passes (release_gate.py): `run --prepared` reads data `prepare` made with
# one generator, the gate's, before any pass, and generates nothing itself (a pass on an
# engine's binaries would otherwise generate with that engine's perf lab: main's has no
# generator, an older one may generate other data). `--no-routes` and `--empty-queries` run a
# perf lab older than the harness (main's): no route report, `--queries` required.
OPTIONS = {"prepared": False, "routes": True, "empty_queries": False}
PREPARED = "PREPARED.json"

# The release gate's measurement of each case (`--measure benches/fast/measure.toml`, written by
# release_gate.py calibrate from the gate's own noise): the perf lab's runs and warm-ups a
# process, and the case's repetitions (fresh processes for the perf lab, files a process for
# the DL tools), the same for every side of a gate whatever the case's own arguments say.
# `batch`: executions a timed sample (perf_lab --batch), of the queries `batch_queries` names
# (all without), applied only with `run --batch`, when every side's perf lab has it (the
# gate's CAPABILITIES).
# `processes`: a DL tool's fresh processes a pass, pooled (its `repeat` runs inside one process;
# a process's memory layout, hence its time, differs from the next one's).
MEASURE: dict[str, dict] = {}
MEASURED_KEYS = ("runs", "warmup", "repeat", "batch", "batch_queries", "processes")


def load_measure(path: Path) -> tuple[dict[str, dict], str]:
    """The calibration's cases (only the keys fast.py applies) and the file's SHA-256."""
    data = path.read_bytes()
    cases = tomllib.loads(data.decode("utf-8")).get("case", {})
    return ({name: {k: (v if k == "batch_queries" else int(v)) for k, v in entry.items() if k in MEASURED_KEYS}
             for name, entry in cases.items()}, hashlib.sha256(data).hexdigest())


def with_flag(args: list[str], flag: str, value) -> list[str]:
    """`args` with `flag VALUE`: the existing value replaced (every occurrence), else appended."""
    out, found = list(args), False
    for i, a in enumerate(out[:-1]):
        if a == flag:
            out[i + 1], found = str(value), True
    return out if found else out + [flag, str(value)]


def measured(case: dict) -> dict:
    """The case as the calibration measures it (MEASURE): the case itself without an entry."""
    m = MEASURE.get(case["name"])
    if not m:
        return case
    case = dict(case)
    if case.get("tool", "perf_lab") == "perf_lab":
        args = list(case.get("args", []))
        for key in ("runs", "warmup") + (("batch", "batch_queries") if OPTIONS.get("batch") else ()):
            if key in m:
                value = ",".join(m[key]) if key == "batch_queries" else m[key]
                args = with_flag(args, "--" + key.replace("_", "-"), value)
        case["args"] = args
    for key in ("repeat", "processes"):
        if key in m:
            case[key] = m[key]
    return case


def warm_inputs(case: dict) -> int:
    """Reads a warm case's input files once before its timing, so that every pass meets them
    in the page cache whatever ran before (a large case evicting them, the first pass after
    prepare); the bytes read. Cold runs empty the cache themselves (drop_page_cache)."""
    if runtime() != "native" or any(m in EMPTIED for m in case.get("page_cache", ["warm"])):
        return 0
    total = 0
    for path in input_files(case):
        try:
            with path.open("rb") as stream:
                while chunk := stream.read(1 << 22):
                    total += len(chunk)
        except OSError:
            continue  # a missing file is the case's own failure to report
    return total


def pinned_cpus() -> str | None:
    """The CPUs timings run on (taskset notation): NRESE_FAST_CPUS, else the host
    configuration's `cpus` (benches/hosts.toml: one L3 and NUMA node), else unpinned."""
    if os.environ.get("NRESE_FAST_CPUS") is not None:
        return os.environ["NRESE_FAST_CPUS"] or None
    found = hosts.current()
    config = hosts.configuration(found[0]) if found else None
    return (config or {}).get("cpus")


# release-gate.sh admits a harness's blocks only from this check on (a timed block runs only on a host in its
# declared state): an older harness would time a host in any state.
HOST_DECLARATION = 1
# The cases a gate names to run once more per side at each block's end with their sweep reversed (block()).
REVERSED = "GATE_REVERSED"


def declared_state() -> dict | None:
    """What this host declares for timing (hosts.toml `config` in force now): its `governor` and the
    `background` processes it keeps; {} for a configuration that declares neither; None where this
    host or its configuration can't be resolved (a job without the overlay): fails closed."""
    found = hosts.current()
    config = hosts.configuration(found[0]) if found else None
    if config is None:
        return None
    return {k: config[k] for k in ("governor", "background") if k in config}


def on_linux() -> bool:
    return Path("/proc/self").exists()


def host_state(any_runtime: bool = False) -> dict | None:
    """The host's state now (scripts/hosts/hygiene.py): frequency policy, THP, load, others
    busy, and how it differs from what the host declares (`undeclared`; absent where the
    declaration can't be resolved); None off Linux (and, unless `any_runtime`, in a container runtime)."""
    if (runtime() != "native" and not any_runtime) or not on_linux():
        return None
    cpus = pinned_cpus()
    declared = declared_state()
    done = hosts.launch(subprocess.run, [sys.executable, str(ROOT / "scripts" / "hosts" / "hygiene.py"),
                           *(["--cpus", cpus] if cpus else []), "--sample-s", "1",
                           *(["--declared", json.dumps(declared)] if declared is not None else [])],
                          capture_output=True, text=True, timeout=60)
    try:
        state = json.loads(done.stdout)
    except ValueError:
        return {"problems": [f"hygiene.py failed: {done.stderr.strip()[-200:]}"]}
    if declared is None:
        state.setdefault("problems", []).append("no declaration resolved for this host (hosts.toml config, its overlay)")
    return state


def undeclared_host(state: dict | None) -> str:
    """Why timings may not run on this host as `state` found it (empty when they may): each way it
    differs from its declaration, or that its state couldn't be read against it (fail closed)."""
    if not state or "undeclared" not in state:
        problems = "; ".join((state or {}).get("problems", []))
        return "its state couldn't be read against its declaration" + (f" ({problems})" if problems else "")
    return "; ".join(state["undeclared"])


@hosts.run_snapshot
def host_check(args) -> int:
    """`host-check`: the host's state (hygiene.py, against its declaration) written to --out (else
    printed), for a timed job's own record; exit 75 when the host isn't in its declared state. The
    state is private host evidence: never written into the public checkout (hosts.evidence_path)."""
    state = host_state(any_runtime=True)
    text = json.dumps(state, indent=1)
    if args.out:
        try:
            # Private whoever runs it: a session with neither the fleet nor the overlay too.
            hosts.evidence_path(args.out, True, ROOT).write_text(text, encoding="utf-8")
        except ValueError as error:
            print(f"host-check: {error}", file=sys.stderr)
            return 2
    else:
        print(text)
    if why := undeclared_host(state):
        print(f"host-check: the host is not in its declared state: {why}", file=sys.stderr)
        return 75
    return 0


def ensure_data(spec: str) -> dict:
    """Generates `spec` once (or takes it from the verified inputs); its `expect` (the
    generator's own answers)."""
    if spec.startswith("volume:") or spec == "none":
        return {}
    if spec.startswith("ore:"):
        ensure_ore(spec[len("ore:"):])
        return {}
    if spec.startswith("concat:"):
        target = data_file(spec)
        parts = " ".join(f"'{data_file(part)}'" for part in spec[len("concat:"):].split("+"))
        if OPTIONS["prepared"]:
            if files(f"test -s {target}").returncode != 0:
                raise RuntimeError(f"missing input: {spec} was not prepared (fast.py prepare)")
            return {}
        # Into the shared volume whole, one job at a time per host (FAST_LOCK): another job may
        # be reading or making the same file. It is its parts' as they are now: their SHA-256 lie
        # beside it (TARGET.parts, a sidecar, prepared and shared with it), and one made from other
        # bytes, here or by another gate through the shared index, is made again (PR #64: a part restored to its freeze left the concatenation of its altered bytes).
        # The old
        # sums go before the new file and the new sums last, so a making killed at any step leaves
        # a file without sums, made again (killed between the file
        # and its sums, the old sums stood beside the new file, and matched once the part was
        # restored). A failed making leaves nothing beside it (a TARGET.* there is a sidecar).
        part = f"{target}.{ns.name('part', ROOT)}"
        with ns.lock(FAST_LOCK):
            done = files(f"set -e; trap \"rm -f '{part}' '{part}.parts'\" EXIT; for p in {parts}; do test -f \"$p\"; done\n"
                         f"sums=$(sha256sum {parts} | cut -d' ' -f1)\n"
                         f"[ -s '{target}' ] && [ \"$sums\" = \"$(cat '{target}.parts' 2>/dev/null)\" ] && exit 0\n"
                         f"cat {parts} > '{part}'; printf '%s\\n' \"$sums\" > '{part}.parts'\n"
                         f"rm -f '{target}.parts'; mv -f '{part}' '{target}'; mv -f '{part}.parts' '{target}.parts'")
        if done.returncode != 0:
            raise RuntimeError(f"missing input: {spec} wasn't made from its parts: {done.stderr.strip()[-200:]}")
        return {}
    path = data_file(spec)
    seed_from_inputs(path)
    found = files(f"cat {path}.expect.json")
    if found.returncode == 0 and found.stdout.strip():
        return json.loads(found.stdout)["expect"]
    if OPTIONS["prepared"]:
        raise RuntimeError(f"missing input: {spec} was not prepared (fast.py prepare)")
    kind, *params = spec.split()
    # One job at a time per host makes a shared file (FAST_LOCK), checked again under the lock;
    # it is generated into this job's staging directory beside it (the same file system) and
    # published whole: its side files and data first, the answers (.expect.json, what says a
    # file is there) last. A reader never sees a half-written file under its name.
    with ns.lock(FAST_LOCK):
        found = files(f"cat {path}.expect.json")
        if found.returncode == 0 and found.stdout.strip():
            return json.loads(found.stdout)["expect"]
        print(f"  generating {path}", flush=True)
        folder, name = path.rsplit("/", 1)
        stage = f"{folder}/.{ns.name('gen', ROOT)}"
        # Every path quoted: natively they are the data folder's, which can hold a space.
        script = (f"rm -rf '{stage}' && mkdir -p '{stage}' && /target/release/examples/perf_lab generate {kind} "
                  f"'{stage}/{name}' {' '.join(params)} > '{stage}/{name}.expect.json'"
                  f" && for f in '{stage}/{name}.'*; do case $f in *.expect.json) ;; *) mv -f \"$f\" '{folder}/' ;; esac; done"
                  f" && mv -f '{stage}/{name}' '{path}' && mv -f '{stage}/{name}.expect.json' '{path}.expect.json'"
                  f" && rm -rf '{stage}' && cat '{path}.expect.json'")
        code, out, err, _ = container("gen", 8, ["bash", "-c", script], measured=False)
    if code != 0:
        raise RuntimeError(f"generating {spec} failed: {err[-500:]}")
    return json.loads(out)["expect"]


@functools.cache
def dl_image() -> str:
    """The DL kit's reference image (benches/reasoning/dl), or its verified preserved alias here; the one a job
    built for itself, where it names it (NRESE_DL_IMAGE)."""
    return os.environ.get("NRESE_DL_IMAGE") or hosts.image("nrese-bench/dl-reference")


def ensure_ore(name: str):
    """An ORE 2015 ontology (functional syntax, from the corpus cache; CC BY-NC-ND, never
    committed) converted once to N-Triples by the DL kit's runner, for the NRESE tools."""
    target = f"/fast/ore/{name}.nt"
    if seed_from_inputs(target):
        return
    if ore_dir() is None or not (ore_dir() / f"{name}.owl").exists():
        raise RuntimeError(f"missing input: {name}.owl, ORE 2015 corpus at {ore_dir() or 'no path'} "
                           "(benches/hosts.toml inputs.ore, or NRESE_ORE_DIR)")
    if runtime() == "native":
        raise RuntimeError(f"missing input: ore/{name}.nt (the native runtime converts no ontology: the DL kit's "
                           "converter runs in Docker; the verified inputs, hosts.toml inputs.fast, hold the converted ones)")
    print(f"  converting {name} to N-Triples", flush=True)
    script = (f"mkdir -p /fast/ore && cp /ore/{name}.owl /fast/ore/{name}.owl && "
              f"printf '{name}\\tconvert\\tntriples\\t/fast/ore/{name}.owl\\n' > /fast/ore/{name}.manifest.tsv")
    docker([*run_args(), "--rm", "-v", f"{data_volume()}:/fast", "-v", f"{host_path(ore_dir())}:/ore:ro", "alpine", "sh", "-c", script])
    docker([*run_args(memory="10g"), "--rm", "-v", f"{data_volume()}:/fast", pinned(dl_image()), "batch",
            f"/fast/ore/{name}.manifest.tsv", f"/fast/ore/{name}.results.tsv", "/fast/ore", "600"], timeout=900)
    files(f"rm -f /fast/ore/{name}.owl /fast/ore/{name}.manifest.tsv /fast/ore/{name}.results.tsv")
    if files(f"test -s {target}").returncode != 0:
        raise RuntimeError(f"converting {name} failed")


def vector_queries(expect: dict, exact: bool) -> Path:
    """The vector cases' queries, written from the generator's query vectors."""
    directory = SCRATCH / "queries" / ("vectors-exact" if exact else "vectors")
    directory.mkdir(parents=True, exist_ok=True)
    option = " ; nrv:exact true" if exact else ""
    for q in range(5):
        (directory / f"knn-{q}.rq").write_text(
            "PREFIX e: <http://example.org/fast/>\nPREFIX nrv: <urn:nrese:vector:>\n"
            f"SELECT ?item WHERE {{ ?item e:kind e:k3 ; e:embedding ?v .\n"
            f"  SERVICE nrv:search {{ ?v nrv:near \"{expect[f'query_{q}']}\"^^nrv:vector ; nrv:k 10{option} ;"
            " nrv:rank ?r } }\nORDER BY ?r\n", encoding="utf-8")
    return directory


def parse_queries() -> Path:
    """Large and deeply nested queries for the parse-and-rewrite cases (deterministic)."""
    directory = SCRATCH / "queries" / "parse"
    directory.mkdir(parents=True, exist_ok=True)
    for old in directory.glob("*.rq"):
        old.unlink()
    for name, text in parse_query_definitions().items():
        (directory / f"{name}.rq").write_text("PREFIX e: <http://example.org/fast/>\n" + text + "\n", encoding="utf-8")
    return directory


def parse_query_definitions() -> dict:
    return {
        "values-5000": "SELECT ?u ?n WHERE { VALUES ?u { " + " ".join(f"e:u{i}" for i in range(5000))
                       + " } ?u e:name ?n }",
        "bgp-1000": "SELECT * WHERE { " + " ".join(f"?x{i} e:follows ?x{i + 1} ." for i in range(1000)) + " }",
        "union-500": "SELECT ?x WHERE { " + " UNION ".join(f"{{ ?x e:city e:c{i} }}" for i in range(500)) + " }",
        "optional-120-nested": "SELECT * WHERE { ?x0 e:follows ?x1 "
                               + "".join(f"OPTIONAL {{ ?x{i} e:follows ?x{i + 1} " for i in range(1, 120))
                               + "}" * 119 + " }",
        "subqueries-50-deep": "SELECT ?x WHERE { " + "{ SELECT ?x WHERE { " * 50 + "?x e:follows e:u1 "
                              + "} } " * 50 + "}",
        "filter-or-2000": "SELECT ?u WHERE { ?u e:age ?a FILTER(" + " || ".join(f"?a = {i}" for i in range(2000)) + ") }",
        "path-alternatives-300": "SELECT ?y WHERE { e:u1 (" + "|".join(f"e:p{i}" for i in range(300)) + ")+ ?y }",
        "expression-depth-120": "SELECT ?v WHERE { ?u e:age ?a BIND(" + "(" * 120 + "?a" + " + 1)" * 120 + " AS ?v) }",
        # The parser's checks one path at a time: groups nested with a BIND and a LATERAL each (the scope
        # check), VALUES with many names, a projection and GROUP BY over many names, one aggregate used
        # again, and variables whose leading underscores collide with the prefix of generated names.
        "lateral-binds-40": "SELECT * WHERE { ?s0 e:follows ?o0 "
                            + "".join(f"{{ ?s{i} e:follows ?o{i} BIND(?o{i - 1} AS ?b{i}) LATERAL {{ ?o{i} e:name ?n{i} }} "
                                      for i in range(1, 41))
                            + "}" * 40 + " }",
        "values-names-500": "SELECT * WHERE { VALUES (" + " ".join(f"?v{i}" for i in range(500)) + ") { ("
                            + " ".join(str(i) for i in range(500)) + ") } }",
        "group-by-names-300": "SELECT " + " ".join(f"?x{i}" for i in range(300)) + " WHERE { "
                              + " ".join(f"?u e:p{i} ?x{i} ." for i in range(300)) + " } GROUP BY "
                              + " ".join(f"?x{i}" for i in range(300)),
        "aggregate-again-300": "SELECT ?u (COUNT(?f) AS ?c) WHERE { ?u e:follows ?f } GROUP BY ?u HAVING ("
                               + " && ".join(f"COUNT(?f) > {i}" for i in range(300)) + ")",
        "underscore-names-300": "SELECT * WHERE { "
                                + " ".join(f"?{'_' * 20}v{i} e:follows [ e:name ?n{i} ] ." for i in range(300)) + " }",
        # Groups that each begin a scope check: OPTIONALs nested 60 deep, three BINDs after each.
        "optional-three-binds-60": "ASK { " + optional_binds(60, 3) + " }",
    }


def optional_binds(depth: int, binds: int) -> str:
    """`{ ?s ?p ?o OPTIONAL { ... } BIND(1 AS ?bK) ... }`, `depth` levels, `binds` BINDs after each OPTIONAL."""
    unit = "{ ?s ?p ?x }"
    for k in range(depth, 0, -1):
        unit = "{ ?s ?p ?o OPTIONAL " + unit + "".join(f" BIND({n + 1} AS ?{'bcd'[n]}{k})" for n in range(binds)) + " }"
    return unit


def cache_log(entries: int = 1000, seed: int = 7) -> Path:
    """A repeating query log over the social network, replayed in order (one file per
    entry, `--warmup 0 --runs 1`): as in a real endpoint's log, a few queries recur often
    (ranks drawn by a power law) and a long tail of parameterised lookups seldom does."""
    directory = SCRATCH / "queries" / "cache-log"
    directory.mkdir(parents=True, exist_ok=True)
    for old in directory.glob("*.rq"):
        old.unlink()
    prefix = "PREFIX e: <http://example.org/fast/>\nPREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n"
    rng = random.Random(seed)
    zipf = lambda n: min(n - 1, int(n ** rng.random()) - 1)  # noqa: E731
    templates = [
        lambda: f"SELECT ?p ?o WHERE {{ e:u{zipf(300000)} ?p ?o }}",
        lambda: f"SELECT ?f WHERE {{ ?f e:follows e:u{zipf(300000)} }}",
        lambda: f"SELECT ?u ?n WHERE {{ ?u e:city e:c{zipf(1000)} ; e:name ?n }} LIMIT 100",
        lambda: f"SELECT (COUNT(*) AS ?n) WHERE {{ ?p e:tag e:t{zipf(2000)} }}",
        lambda: f"SELECT ?p ?s WHERE {{ ?p e:author e:u{zipf(300000)} ; e:score ?s }}",
    ]
    heavy = [
        "SELECT ?t (COUNT(*) AS ?n) WHERE { ?p e:tag ?t } GROUP BY ?t ORDER BY DESC(?n) LIMIT 20",
        "SELECT ?c (COUNT(*) AS ?n) WHERE { ?p e:likes ?u . ?u e:city ?c } GROUP BY ?c ORDER BY DESC(?n) LIMIT 10",
        "SELECT (COUNT(*) AS ?n) WHERE { ?a e:follows ?b . ?b e:follows ?c . ?c e:follows ?a }",
        "SELECT ?t (AVG(?s) AS ?avg) WHERE { ?p e:tag ?t ; e:score ?s } GROUP BY ?t HAVING (COUNT(*) > 100)",
    ]
    for i in range(entries):
        roll = rng.random()
        text = heavy[zipf(len(heavy))] if roll < 0.05 else templates[zipf(len(templates))]()
        (directory / f"{i:05d}.rq").write_text(prefix + text + "\n", encoding="utf-8")
    return directory


def queries_path(case: dict, expect: dict) -> str | None:
    name = case.get("queries", "")
    if not name:
        return None
    if name.startswith("@vectors"):
        return f"/out/queries/{name[1:]}"
    if name == "@parse":
        parse_queries()
        return "/out/queries/parse"
    if name == "@cache-log":
        cache_log()
        return "/out/queries/cache-log"
    if name.startswith("@"):
        # Another kit's query set: benches/competitors/queries/NAME, or, natively, a generated
        # set kept with the data (NRESE_FAST_QUERY_SETS/NAME: WatDiv's, never committed; their
        # SHA-256 in benches/sparql/queries.sha256, checked by release-gate.sh prepare).
        kept = os.environ.get("NRESE_FAST_QUERY_SETS")
        if kept and runtime() == "native" and (Path(kept) / name[1:]).is_dir():
            return (Path(kept) / name[1:]).as_posix()
        return f"/src/benches/competitors/queries/{name[1:]}"
    if name in ("lubm", "owl2bench"):
        return f"/src/benches/reasoning/queries/{name}"
    return f"/src/benches/fast/queries/{name}"


# --- one case --------------------------------------------------------------------------------

def substitute(values: list[str], data: str, scratch: str) -> list[str]:
    return [v.replace("{data}", data).replace("{scratch}", scratch) for v in values]


SETTINGS_LINE = re.compile(r'^settings (".*")\r?\n?', re.M)


def settings_line(stderr: str) -> tuple[str, str | None]:
    """`stderr` without a DL tool's `settings` line, and the settings it says it runs with (None: it says none, as
    those of v1.5.0). Taken out so that no word of it is read as the run's own."""
    found = SETTINGS_LINE.search(stderr)
    return SETTINGS_LINE.sub("", stderr), json.loads(found[1]) if found else None


def process_says(settings: str | None, digits: list) -> list[dict]:
    """What one of a case's pooled processes says of itself (suitekit/paired.py said()): the settings it ran with, and the
    decimals its times are printed with, an entry each where they differ. None of either: an older tool."""
    return [{"settings": settings, "time_digits": int(d) if d else None} for d in dict.fromkeys(digits) or [None]]


def parse_tableau(stdout: str, stderr: str = "") -> list[dict]:
    """tableau_consistency's lines: file, answer, `key=value` metrics, reason. Its stderr says each run's times once
    more, to the nanosecond (`times`, file, metrics); a tool that doesn't has its stdout's three decimals."""
    finer: dict[str, list[str]] = {}
    for line in stderr.splitlines():
        if line.startswith("times\t") and line.count("\t") == 2:
            finer.setdefault(line.split("\t")[1], []).append(line.split("\t")[2])
    rows = []
    for line in stdout.splitlines():
        parts = line.split("\t")
        if len(parts) < 3:
            continue
        row = {"file": parts[0], "answer": parts[1]}
        times = finer.get(parts[0])
        for pair in [*parts[2].split(), *(times.pop(0).split() if times and parts[1] != "parse-error" else [])]:
            key, _, value = pair.partition("=")
            try:
                row[key] = float(value)
            except ValueError:
                row[key] = value
        rows.append(row)
    return rows


def profile_line(stderr: str, stdout: str, prefix: str = "profile ") -> dict:
    for line in reversed((stderr + "\n" + stdout).splitlines()):
        if line.startswith(prefix):
            out = {}
            for pair in line[len(prefix):].split():
                key, _, value = pair.partition("=")
                try:
                    out[key] = float(value)
                except ValueError:
                    out[key] = value
            return out
    return {}


class OldAnswers(RuntimeError):
    """Generated data whose known answers, an older generator's, lack the one a case asks for."""


def run_case(case: dict, label: str, rep: int, sweep_order: str | None = None) -> dict:
    """Runs a case once; the record: status, metric, samples, memory, checks, routes. `sweep_order` "reversed":
    its sweep entries in reverse (reversed_plan())."""
    case = measured(case)
    expect = ensure_data(case["data"])
    alt_expect = ensure_data(case["data_alt"]) if case.get("data_alt") else {}
    for path, want in case.get("check", {}).items():
        # The file is found by its name; without the answer asked for, a right one would read as wrong.
        spec, known = (case["data_alt"], alt_expect) if path.startswith("alt.") else (case["data"], expect)
        if isinstance(want, str) and want.startswith("expect.") and want.removeprefix("expect.") not in known:
            raise OldAnswers(f"missing input: {data_file(spec)}.expect.json, an older generator's, doesn't hold "
                             f"{want.removeprefix('expect.')}; without that file the data is made again")
    for extra in case.get("extra", []):
        ensure_data(extra)
    data = data_file(case["data"])
    if case.get("queries", "").startswith("@vectors"):
        vector_queries(expect, exact=case["queries"] == "@vectors-exact")
    # Times count only from the machine's quiet slot, held for this case's repetitions alone,
    # so other agents' builds wait for one case, not for the whole run.
    # Watched: by the slot's watcher, else (no slot) by its own, unless its block's watch covers it.
    waited = time.monotonic()
    with quiet_slot(f"fast {case['name']}") as slot:
        waited = time.monotonic() - waited
        own = (contextlib.nullcontext({}) if os.environ.get("NRESE_QUIET_SLOT") != "0" or "block" in WATCHING
               else watched("case"))
        with own as watch:
            warmed = warm_inputs(case)
            record = measure(case, label, rep, expect, alt_expect, data, sweep_order=sweep_order)
            # Not in a gate's pass (--prepared): the rerun past the limit times nothing the gate
            # judges, and took a quarter of a pass (dl-transitive-400: 226 of 1,018 s, 19 Oct 2026).
            if rep == 1 and case.get("frontier") and record["status"] in LIMITS and not OPTIONS["prepared"]:
                record["frontier"] = frontier(case, label, rep, expect, alt_expect, data)
    if slot or watch:
        record["watch"] = slot or watch
    record["slot_wait_s"] = round(waited, 1)
    # How the case was measured: the calibration's settings, if it has an entry, and the bytes
    # of input read into the page cache first.
    record["measurement"] = {**MEASURE.get(case["name"], {}), "warmed_mib": warmed >> 20}
    return record


# A run that ended at one of these stopped at a limit of the case (its memory cap, its time),
# not with a wrong answer.
LIMITS = ("memory-limit", "timeout", "gave-up", "query-memory-limit", "not-answered")


def frontier(case: dict, label: str, rep: int, expect: dict, alt_expect: dict, data: str) -> dict:
    """A case stopped at its limit, run once more past it (`frontier`: a larger `cap_gb`, a
    longer `timeout_s`), so that its record says what it needs rather than only that it
    didn't fit: that run's status, metric, peak and checks. Not a timing of the case."""
    relaxed = {**case, **case["frontier"]}
    print(f"      at its limit: once more with {', '.join(f'{k} = {v}' for k, v in case['frontier'].items())}",
          flush=True)
    record = measure(relaxed, label, rep, expect, alt_expect, data)
    return {"settings": case["frontier"], "status": record["status"], "metric": record.get("metric"),
            "peak_mib": record.get("peak_mib"), "phase_peaks": record.get("phase_peaks"),
            "checks": record.get("checks"), "notes": record.get("notes", [])[:2]}


HARNESS_FAILURES = ("missing input", "Unable to find image", "No such image", "pull access denied",
                    "No such container", "quiet slot not taken")


def verdict(case: dict, record: dict) -> dict:
    """What a run says, whatever was expected: `ok`; `wrong` (a check or a route failed);
    `incomplete` (stopped at a limit, or without its input); `unsupported`; or `failed`.
    `whose`: the product's, or the harness's (an input or image missing). A known issue the
    case declares (`known`) is named when the run repeats it."""
    status = record["status"]
    kind = {"ok": "ok", "wrong": "wrong", "off-route": "wrong", "unsupported": "unsupported"}.get(
        status, "incomplete" if status in LIMITS else "failed")
    notes = " ".join(record.get("notes", []))
    if kind == "ok":
        whose = "-"
    elif any(marker in notes for marker in HARNESS_FAILURES):
        kind, whose = "incomplete", "harness"
    else:
        # A failure without a known cause (an exit status) is nobody's yet: its notes say more.
        whose = "unknown" if kind == "failed" else "product"
    out = {"verdict": kind, "whose": whose}
    if kind != "ok" and cases_registry.as_declared(record) and case.get("known"):
        out["issue"] = case["known"]
    return out


SH = "<http://www.w3.org/ns/shacl#"
# A record's subject (an IRI or a blank node: a triple term is only ever an object, RDF 1.2) and
# predicate (an IRI), as N-Triples terms, its whitespace a space or a tab; nothing after them
# (the object, a literal) is read.
NT_HEAD = re.compile(r'[ \t]*(<[^\x00-\x20<>"{}|^`\\]*>|_:[^ \t]+)[ \t]+(<[^\x00-\x20<>"{}|^`\\]*>)[ \t]')


def shacl_report_counts(text: str) -> dict[str, int] | None:
    """A SHACL validation report's (N-Triples, as nrese-rdf-io writes it) sh:value and
    sh:resultPath triples: its results' values and paths (SHACL 1.0 §5.3.2). Records end only at
    a physical newline: the writer escapes every control character in a literal (ntriples.rs
    `quoted`), but not U+2028, U+2029 or U+0085, at which str.splitlines() would also split.
    None: a record that isn't N-Triples as written, counts unknown, never guessed."""
    values = paths = 0
    for record in text.split("\n"):
        if not record.strip(" \t\r") or record.lstrip(" \t").startswith("#"):
            continue
        head = NT_HEAD.match(record)
        if head is None:
            return None
        values += head.group(2) == f"{SH}value>"
        paths += head.group(2) == f"{SH}resultPath>"
    return {"values": values, "paths": paths}


def log_answers(result: dict) -> str | None:
    """A replayed log's answers in one digest (`log.answers`): every entry's name, its rows and,
    where it answers one row, its first value, as the perf lab reports them for any case, so that
    checking them runs nothing more. None where an entry failed, or without --routes (no values)."""
    queries = result.get("queries") or []
    if not OPTIONS["routes"] or not queries or any("error" in q for q in queries):
        return None
    text = "".join(f"{q['name']}\t{q['rows']}\t{q.get('value', '')}\n" for q in queries)
    return hashlib.sha256(text.encode()).hexdigest()[:16]


# A query's whole answer by its digest: as written, or its rows in any order.
WRITTEN = ("answers", "bag")


def bag_digest(path: Path) -> str:
    """A written answer by its sorted rows, behind its header where it has one: TSV has, `?s` ..., a
    CONSTRUCT's N-Triples have none."""
    lines = path.read_bytes().splitlines(keepends=True)
    head = 0 if lines and lines[0].startswith((b"<", b"_:")) else 1
    return hashlib.sha256(b"".join([*lines[:head], *sorted(lines[head:])])).hexdigest()[:16]


def refusals_unjudged(checks: list[dict], refused: dict) -> list[dict]:
    """The checks, but a digest over the answer of a query refused at its memory limit unjudged (ok
    None): there is no answer to be wrong. A refused query's own checks (`q.NAME...`) are left to
    failing(). The run still fails for the refusal."""
    unanswered = {f"{kind}.{name}" for name in refused for kind in WRITTEN} | ({"log.answers"} if refused else set())
    return [{**c, "ok": None, "note": "not answered: refused at its memory limit"} if c["path"] in unanswered else c
            for c in checks]


def shacl_report_reading(path: Path) -> tuple[dict[str, int] | None, str]:
    """An invocation's SHACL report's counts (shacl_report_counts()), or None and why they're
    unknown: every way of not getting them (none written, not UTF-8, a failed read, not N-Triples
    as written) is the one unreadable state, never an exception out of measure()."""
    try:
        text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None, "the invocation wrote no SHACL report"
    except UnicodeDecodeError as error:
        return None, f"its SHACL report isn't UTF-8 (byte {error.start}: {error.reason})"
    except OSError as error:
        return None, f"its SHACL report couldn't be read ({error.strerror or error})"
    counts = shacl_report_counts(text)
    return counts, "" if counts is not None else "its SHACL report isn't N-Triples as written"


def perf_lab_settings(name: str, case: dict, command: list[str], timeout_s: int | None) -> str | None:
    """The settings a perf-lab process prints for a case's arguments (its report's `settings`), before it reads any
    data; None from one that prints none (an older perf lab refuses the argument)."""
    path = SCRATCH / f"{case['name']}.json"
    path.unlink(missing_ok=True)
    container(name, case["cap_gb"], command, case.get("env"), timeout=timeout_s)
    if not path.is_file():
        return None
    result = json.loads(path.read_text(encoding="utf-8"))
    path.unlink()
    return result.get("settings")


def measure(case: dict, label: str, rep: int, expect: dict, alt_expect: dict, data: str,
            sweep_order: str | None = None) -> dict:
    """run_case's measurement, its data ready: the record."""
    name = case["name"]
    tool = case.get("tool", "perf_lab")
    out_json = f"/out/{case['name']}.json"
    record = {"case": case["name"], "rep": rep, "status": "ok", "notes": []}
    scratch = f"{VOLUME_SCRATCH}/{case['name']}"
    repeat = int(case.get("repeat", 1))
    # Each measured invocation gets the case's wall limit; 0 means unlimited in both runtimes.
    timeout_s = case.get("timeout_s", CASE_TIMEOUT_S) or None
    result: dict = {}
    observations = []
    if OPTIONS.get("settings") and tool != "perf_lab":
        # Without its files: a tool that doesn't know --settings takes it for one, and would time the others.
        asked = {"tableau": ["tableau_consistency", "--timeout", str(case.get("timeout_s", 300)), "--memory-mib",
                             str(int(case["cap_gb"] * 1024))], "classify-horn": ["context_classify"]}.get(tool)
        if asked is None:
            return {**record, "settings": [None]}
        _, _, err, _ = container(name, case["cap_gb"], [f"/target/release/examples/{asked[0]}", *asked[1:], "--settings"],
                                 timeout=timeout_s)
        return {**record, "settings": [settings_line(err)[1]]}
    if tool == "perf_lab":
        base = ["/target/release/examples/perf_lab", "--label", label,
                *(["--routes"] if OPTIONS["routes"] else []), "--json", out_json]
        if not OPTIONS["routes"]:
            record["notes"].append("routes unchecked: this perf lab has no --routes")
        loads = [] if "setup" in case or case["data"] == "none" else \
            [x for f in [case["data"], *case.get("extra", [])] for x in ("--load", data_file(f))]
        if case.get("tool_loads") is False:
            loads = []
        # The canonicalisation case reads its files itself.
        if any(a == "--canonicalize" for a in case.get("args", [])):
            loads = []
        queries = queries_path(case, expect)
        if not queries and OPTIONS["empty_queries"]:
            # An older perf lab requires --queries: an empty directory, no query run.
            (SCRATCH / "queries" / "empty").mkdir(parents=True, exist_ok=True)
            queries = "/out/queries/empty"
        if timed_metric(case) != case["metric"]:
            record["notes"].append(f"timed by its load: its metric ({case['metric']}) is the suite driver's")
        command = [*base, *loads, *(["--queries", queries] if queries else []),
                   *substitute(case.get("args", []), data, scratch)]
        # A case with shapes writes each invocation's last validation's report (every perf lab of
        # engine-v2 can) to a path of that invocation's own, so that what the results hold is counted,
        # not only how many (shacl_report_counts()); removed however the invocation ends.
        shapes = "--shapes" in case.get("args", [])
        owner = uuid.uuid4().hex[:12]
        made: list[Path] = []
        script = ""
        # `fresh_scratch`: every process starts with an empty scratch (a load into a new store
        # each repetition, never into the one an earlier process filled).
        fresh = f"rm -rf '{scratch}' && mkdir -p '{scratch}' && " if case.get("fresh_scratch") else ""
        if "setup" in case:
            setup = ["/target/release/examples/perf_lab", *substitute(case["setup"], data, scratch)]
            script = f"rm -rf '{scratch}' && mkdir -p '{scratch}' && {' '.join(setup)} >/dev/null 2>&1 && "
        # A case that checks whole answers (`answers.NAME`, `bag.NAME`) has each written, one more
        # execution of the query after its timed ones; no other case does.
        # The vector cases' recall is read from the written answers too.
        whole = any(path.split(".")[0] in WRITTEN for path in case.get("check", {}))
        vectors = case.get("queries", "").startswith("@vectors")
        clear = ""
        if whole or vectors:
            command += ["--results", f"/out/results/{case['name']}"]
            # An earlier process's answers are never this one's. The container clears them: under Docker they are
            # its user's, not the host's to remove. Where it can't, the perf lab doesn't run and the case fails.
            # Quoted, as every path of the command: natively it is the checkout's, which can hold a space.
            clear = f"rm -rf '/out/results/{case['name']}' && "
        if OPTIONS.get("settings"):  # `settings`: each sweep entry's process prints its own and stops
            return {**record, "settings": [perf_lab_settings(name, case, [*command, *entry, "--settings"], timeout_s)
                                           for entry in case.get("sweep", [[]])]}
        samples_runs = []
        code = 0
        err = ""
        wall = 0.0
        sweep = case.get("sweep", [[]])
        modes, why = page_cache_modes(case)
        if why:
            record["notes"].append(why)
        record["page_cache"] = modes
        # Warm and cold alternate, so that drift over the case touches both alike.
        runs = invocation_plan(case, modes)
        if sweep_order == "reversed":
            runs = reversed_plan(runs)
        if runs and runs[0]["cache"] in EMPTIED:
            # The first process runs the setup and is neither emptied nor read back: never a
            # warm process recorded under an emptied mode's name (the registry names it too).
            record["status"] = "failed"
            record["notes"].append(f"page cache {modes}: a list with an emptied mode starts with warm "
                                   "(the first process runs the setup and meets the cache warm)")
            runs = []
        try:
            for index, identity in enumerate(runs):
                entry, mode = sweep[identity["sweep"]], identity["cache"]
                if mode in EMPTIED and index > 0 and not drop_page_cache(record):
                    break
                if mode == "store-cold" and index > 0 and not warm_binary(record):
                    break
                report_nt = SCRATCH / f"{case['name']}-{owner}-{index}.shacl.nt"
                if shapes and report_nt.exists():  # not this invocation's: never counted, never removed
                    record["status"] = "failed"
                    record["notes"].append(f"a SHACL report was already at {report_nt.name}: not this run's")
                    break
                reporting = ["--shacl-report", f"/out/{report_nt.name}"] if shapes else []
                if shapes:
                    made.append(report_nt)
                # The setup (a store on disk) runs once; each repeat is a fresh process opening it.
                shell = clear + fresh + (script if index == 0 else "") + " ".join(f"'{c}'" for c in [*command, *reporting, *substitute(entry, data, scratch)])
                code, _, err, w = container(name, case["cap_gb"], ["bash", "-c", shell], case.get("env"), timeout=timeout_s)
                wall += w
                path = SCRATCH / f"{case['name']}.json"
                if not path.exists():
                    record["status"] = "failed"
                    record["notes"].append("invocation did not produce its JSON report")
                    break
                result = json.loads(path.read_text(encoding="utf-8"))
                path.unlink()
                if shapes and isinstance(result.get("shacl"), dict):
                    counts, why = shacl_report_reading(report_nt)
                    if counts is None:
                        # Couldn't be read, not "not reported": its checks fail whatever --routes says
                        # (check() left an absent value unchecked without routes).
                        why += ": values and paths not counted"
                        record["notes"].append(why)
                        result["_unreadable"] = {"shacl.values": why, "shacl.paths": why}
                    else:
                        result["shacl"].update(counts)
                result["_sweep"] = " ".join(entry)
                result["_page_cache"] = mode
                if vectors and code == 0:
                    errors = {q["name"]: str(q["error"])[:300] for q in result.get("queries") or [] if "error" in q}
                    if errors:
                        # No recall without every answer. A refusal is named as one below; any other
                        # error fails the run, as the perf lab's exit did before it went on past one.
                        result["_unanswered"] = dict.fromkeys(("recall", "recall_worst"),
                                                              f"not answered: {', '.join(sorted(errors))}")
                        if failed := sorted(errors.keys() - refused_queries(result).keys()):
                            record["status"] = "failed"
                            record["notes"] += [f"{q}: {errors[q]}" for q in failed]
                    else:
                        result.update(vector_recall(case, expect))
                if case.get("queries") == "@cache-log":
                    result["log"] = {"answers": log_answers(result)}
                if whole:
                    written = {p.stem: p for p in (SCRATCH / "results" / case["name"]).glob("*.out")}
                    result["answers"] = {q: file_digest(p)[:16] for q, p in written.items()}
                    result["bag"] = {q: bag_digest(p) for q, p in written.items() if f"bag.{q}" in case["check"]}
                observation = invocation_observation(case, result, err, identity)
                if refused := refused_queries(result):
                    observation["refused"] = refused
                observation["exit"] = code
                observation["checks"] = refusals_unjudged([check(p, w, result, expect, alt_expect)
                                                           for p, w in case.get("check", {}).items()], refused)
                observation["routes"] = [route(p, w, result) for p, w in case.get("route", {}).items()]
                observations.append(observation)
                samples_runs.append(result)
                if code != 0 or record["status"] == "failed":
                    break
        finally:
            for report_nt in made:  # only the paths this measurement named, each its own invocation's
                report_nt.unlink(missing_ok=True)
        if "setup" in case or fresh:
            container(name, 1, ["rm", "-rf", scratch], measured=False)
        if samples_runs:
            result = samples_runs[-1]
            if len(samples_runs) > 1:
                result = {**result, "_repeats": samples_runs}
        record["wall_s"] = round(wall, 2)
        if code != 0:
            record["status"] = classify_failure(code, err, result)
            record["notes"].append(err.strip().splitlines()[-1][:300] if err.strip() else f"exit {code}")
    elif tool == "tableau":
        files = [data] * repeat + ([data_file(case["data_alt"])] * repeat if case.get("data_alt") else [])
        timeout = str(case.get("timeout_s", 300))
        # The engine's budgets are the case's limits, as any system's in its container: the
        # time limit and the container's memory as the run's envelope, nothing tighter.
        envelope = str(int(case["cap_gb"] * 1024))
        command = ["/target/release/examples/tableau_consistency", "--timeout", timeout,
                   "--memory-mib", envelope, *files]
        # The tool stops itself at its limit and says so (`gave-up`); its clock starts after
        # reading and normalising, each file's anew. The harness's kill is the backstop, that limit
        # and TOOL_GRACE_S for every file, TOOL_KILL_S at most: a tool that ignores it still ends
        # as `timeout`.
        one = int(timeout) + TOOL_GRACE_S
        backstop = timeout_s and max(timeout_s, one, min(one * len(files), TOOL_KILL_S))
        # Fresh processes (`processes`), their rows pooled; a failing one ends the case.
        rows, says, wall = [], [], 0.0
        for _ in range(int(case.get("processes", 1))):
            code, out, err, w = container(name, case["cap_gb"], command, timeout=backstop)
            err, said = settings_line(err)
            ran = parse_tableau(out, err)
            rows += ran
            says += process_says(said, [r.get("time_digits") for r in ran if r["answer"] != "parse-error"])
            wall += w
            if code != 0:
                break
        # The tool names each file as it was given: natively, by its host path.
        named = native(data) if runtime() == "native" else data
        main = [r for r in rows if r["file"] == named]
        alt = [r for r in rows if r["file"] != named]

        stops = ("gave-up", "timeout", "unsupported")

        def right(row: dict, path: str) -> bool:
            """A row's answer, checked as the case checks its file's (`answer`, `alt.answer`)."""
            got = {"answer": row["answer"], "alt": {"answer": row["answer"]}}
            return all(check(p, w, got, expect, alt_expect)["ok"] is not False
                       for p, w in case.get("check", {}).items() if p == path)

        # Every row's answer is checked, each file's as the case checks it, not each file's first
        # alone. A completed wrong answer in either file makes the case wrong (no stop hides one);
        # else a stop at a limit in either makes it gave-up (below); only checked rows are samples,
        # and the result's figures are an accepted row's.
        files = ((main, "answer"), (alt, "alt.answer"))
        wrong = [(r, p) for rs, p in files for r in rs if r["answer"] not in stops and not right(r, p)]
        stopped = [r for rs, _ in files for r in rs if r["answer"] in stops]
        timed = [r for rs, p in files for r in rs if r["answer"] not in stops and right(r, p)]
        result = dict(next((r for r in main if r in timed), main[0])) if main else {}
        result["processes"] = says
        result["samples_ms"] = [r.get("whole_ms", 0.0) for r in timed]
        # The pipeline's phases, one series each (reading, normalising, then the tableau's), and
        # each file's whole run, `wall`: the tool's clock from reading the file to its answer, every
        # phase inside it, the cover of a phase too short for the counter (release_gate.COVER).
        result["phase_samples"] = {phase: [r[f"{phase}_ms"] for r in timed if isinstance(r.get(f"{phase}_ms"), float)]
                                   for phase in DL_PHASES}
        result["phase_samples"][cases_registry.WHOLE_RUN] = [r["whole_ms"] for r in timed
                                                              if isinstance(r.get("whole_ms"), float)]
        result["whole_ms"] = statistics.median(result["samples_ms"]) if timed else None
        if alt:
            result["alt"] = {"answer": alt[0]["answer"]}
        # Each file's first wrong answer, for the case's checks to judge it wrong (record["checks"], below).
        for row, path in reversed(wrong):
            (result["alt"] if path == "alt.answer" else result)["answer"] = row["answer"]
        record["wall_s"] = round(wall, 2)
        if code != 0 or not rows:
            record["status"] = classify_failure(code, err, result)
            record["notes"].append(err.strip()[-300:])
        elif stopped and not wrong:
            record["status"] = "gave-up"
    elif tool in ("classify-el", "classify-horn"):
        binary = "classify" if tool == "classify-el" else "context_classify"
        out_tsv = f"/out/{case['name']}.tsv"
        # The shell reads its clock just before and after the classifier process (PROCESS_WALL).
        command = ["bash", "-c", f"s=$EPOCHREALTIME; /target/release/examples/{binary} --out {out_tsv} --repeat {repeat}"
                                 f" {data}; c=$?; echo \"fast-process-wall $s $EPOCHREALTIME\" >&2; [ $c = 0 ] || exit $c;"
                                 f" sha256sum {out_tsv} | cut -c1-16 && wc -l < {out_tsv}"]
        # Fresh processes (`processes`): each one's profile, pooled below, and its answer; the last one's is the result's.
        profiles, says, answers, wall = [], [], [], 0.0
        for _ in range(int(case.get("processes", 1))):
            code, out, err, w = container(name, case["cap_gb"], command, timeout=timeout_s)
            err, process_wall = process_wall_ms(err)
            err, said = settings_line(err)
            profiles.append({**profile_line(err, out), **({"wall": process_wall} if process_wall else {})})
            says += process_says(said, [profiles[-1].get("time_digits")])
            lines = out.split()
            if code == 0 and len(lines) >= 2:
                answers.append((lines[-2], int(lines[-1])))
            wall += w
            if code == 0 and not process_wall:
                code, err = 1, f"{err}\nno wall time of the classifier process (fast-process-wall)"
            if code != 0:
                break
        result = {**profiles[-1], "processes": says}
        if code == 0 and answers:
            result["hash"], result["subsumptions"] = answers[-1]
            result["taxonomies"] = sorted({f"{n} subsumptions, hash {h}" for h, n in answers})
        # The context core's profile has `total`; the EL classifier's, its phases.
        phases = ("read", "normalise", "prepare", "saturate", "assemble", "write")
        total = result.get("total")
        if total is None and all(isinstance(result.get(k), float) for k in phases):
            total = sum(result[k] for k in phases)
        totals = [pr.get("total") if pr.get("total") is not None else
                  (sum(pr[k] for k in phases) if all(isinstance(pr.get(k), float) for k in phases) else None)
                  for pr in profiles]
        result["samples_ms"] = [x for x in totals if x is not None]
        result["whole_ms"] = statistics.median(result["samples_ms"]) if result["samples_ms"] else total
        result["phase_samples"] = {k: [pr[k] for pr in profiles if isinstance(pr.get(k), float)] for k in
                                   ("read", "owl", "normalise", "compile", "prepare", "saturate", "assemble", "write",
                                    "wall") if isinstance(result.get(k), float)}
        record["wall_s"] = round(wall, 2)
        if code != 0:
            record["status"] = classify_failure(code, err, result)
            record["notes"].append(err.strip()[-300:])
        elif case.get("reference"):
            if seed_from_inputs(case["reference"]):
                result["taxonomy_equal"] = same_taxonomy(case)
            else:  # no oracle is a missing input, not a wrong answer
                record["status"] = "failed"
                record["notes"].append(f"missing input: reference taxonomy {case['reference']} "
                                       "(fast.py compete writes it; benches/hosts.toml inputs.fast)")
    elif tool in ENDPOINT_TOOLS:
        # Fresh servers (`processes`), each in the case's scope and each its own observation: its
        # request (curl's time_total; the server's start and, for a classification, the load outside
        # it), its answer as the case checks it, its scope's peak (the load included). One wrong
        # answer makes the case wrong; a process without an answer ends it, its checks unchecked.
        times, loads, wall, judged, asked = [], [], 0.0, [], ENDPOINT_TOOLS[tool]
        for i in range(int(case.get("processes", 1))):
            command = ["bash", "-c", endpoint_script(data, free_port(), f"/out/{name}", tool)]
            code, out, err, w = container(name, case["cap_gb"], command, timeout=timeout_s)
            wall += w
            found = ENDPOINT_REQUEST.findall(err)
            loads += [float(seconds) * 1000 for seconds in ENDPOINT_LOAD.findall(err)]
            one: dict = {}
            if code == 0 and not found:
                code, err = 1, f"{err}\nno {asked} request (fast-endpoint-request)"
            if code != 0 and (code in (124, 137) or not found):  # the case's limit, or never asked
                record["status"] = classify_failure(code, err, {})
                record["notes"].append(err.strip()[-300:])
            elif code != 0:  # the request itself failed (curl's exit): no answer
                record["status"] = NOT_ANSWERED
                record["notes"].append(f"not answered: the request failed (curl exit {code}, HTTP {found[-1][0]})")
            elif (answer := (endpoint_word if tool == "endpoint-consistency" else endpoint_answer)(
                    int(found[-1][0]), SCRATCH / f"{name}.json"))[0] is None:
                record["status"] = NOT_ANSWERED
                record["notes"].append(answer[1])
            elif case.get("reference") and not seed_from_inputs(case["reference"]):
                record["status"] = "failed"
                record["notes"].append(f"missing input: reference taxonomy {case['reference']}")
            else:
                times.append(float(found[-1][1]) * 1000)
                if tool == "endpoint-consistency":
                    one = {"answer": answer[0]}
                else:
                    pairs = closed(answer[0])
                    (SCRATCH / f"{name}.tsv").write_text("".join(f"{a}\t{b}\n" for a, b in pairs), encoding="utf-8")
                    one = {"subsumptions": len(pairs), "engine": answer[1], **({"taxonomy_equal": same_taxonomy(case)} if case.get("reference") else {})}
                judged.append(one)
                one = {**one, "phase_samples": {"request": [times[-1]]}}
            observations.append({**invocation_observation(case, one, err, {"sweep": 0, "repeat": i, "cache": "warm"}),
                                 "exit": code, "checks": [check(p, want, one, expect, alt_expect)
                                                          for p, want in case.get("check", {}).items()] if one else []})
            if record["status"] != "ok":
                break
        result = {"samples_ms": times, "phase_samples": {"request": times},
                  "whole_ms": statistics.median(times) if times else None,
                  "load_ms": statistics.median(loads) if loads else None,
                  **next((one for one in judged if any(check(p, want, one, expect, alt_expect)["ok"] is False
                                                       for p, want in case.get("check", {}).items())), judged[-1] if judged else {})}
        record["wall_s"] = round(wall, 2)
    if tool != "perf_lab" and tool not in ENDPOINT_TOOLS:
        observations.append({**invocation_observation(case, result, err, invocation_plan(case)[0]), "exit": code})
    record.update(invocation_observation(case, result, err, {}))
    record.pop("identity")
    record["observations"] = observations
    if case.get("metric") == "cold_ms":
        record["cache_peaks"] = {}
        for observation in observations:
            record["cache_peaks"].setdefault(observation["identity"]["cache"], []).append(observation["peak_mib"])
    record["checks"] = [check(path, want, result, expect, alt_expect) for path, want in case.get("check", {}).items()]
    record["checks"] = refusals_unjudged(record["checks"], observations[-1].get("refused", {}) if observations else {})
    if record["status"] == NOT_ANSWERED or (tool in ENDPOINT_TOOLS and not result["samples_ms"]):
        # No answer to judge: its checks are neither right nor wrong (an observation's judged ones stay).
        record["checks"] = [{**c, "ok": None, "note": "not answered"} for c in record["checks"]]
    record["routes"] = [route(path, want, result) for path, want in case.get("route", {}).items()]
    wanted = case.get("outcome", "ok")
    # A query refused at its memory limit, in any invocation: the record names it whatever its
    # status (another failure may decide that), and the run fails for it whatever the case declares
    # (not_as_expected; release_gate.state), as no case can declare a refusal.
    refused = {q: e for o in observations for q, e in o.get("refused", {}).items()}
    if refused:
        record["refused"] = refused
        record["notes"] += [f"{q}: refused at its memory limit: {e}" for q, e in sorted(refused.items())]
    if record["status"] == "ok":
        # A check the tool can't report (ok None: --no-routes) is unchecked, not failed. A refused
        # query's checks and routes fail for want of an answer, not for a wrong one: they don't make
        # the run wrong, the refusal makes it QUERY_MEMORY_LIMIT, below a wrong answer of another.
        last = observations[-1].get("refused", {}) if observations else {}
        wrong = failing(record["checks"], last) + [c for o in observations
                                                   for c in failing(o.get("checks", []), o.get("refused", {}))]
        if wrong:
            record["status"] = "wrong"
        elif refused:
            record["status"] = QUERY_MEMORY_LIMIT
        elif any(r["ok"] is False for r in record["routes"] + [r for o in observations for r in o.get("routes", [])]):
            record["status"] = "off-route"
    if record["status"] in ("ok", "off-route") and all(c["ok"] is None for c in record["checks"]):
        # No check, or none that this run could read. A family's own case may lack the reason too.
        record["notes"].append(cases_registry.timed_only(
            case, f"its checks went unread, {record['checks'][0]['note']}" if record["checks"] else ""))
    record["expected_outcome"] = wanted
    record["verdict"] = verdict(case, record)
    record["result"] = slim(result)
    # Each fresh process's result, not only the last's: every phase keeps its spread.
    if "_repeats" in result:
        record["repetitions"] = [slim(r) for r in result["_repeats"]]
    return record


def invocation_plan(case: dict, modes: list[str] | None = None) -> list[dict]:
    """Process identities, distinct from repeats performed inside a single process. A sweep's entries take
    turns, each once per repeat: its result is their difference, and a slow spell on the host is no entry's."""
    if case.get("tool", "perf_lab") != "perf_lab":
        return [{"sweep": 0, "repeat": 0, "cache": "warm"}]
    return [{"sweep": s, "repeat": r, "cache": m}
            for r in range(int(case.get("repeat", 1))) for s in range(len(case.get("sweep", [[]])))
            for m in (modes if modes is not None else case.get("page_cache", ["warm"]))]


def reversed_plan(runs: list[dict]) -> list[dict]:
    """A case's processes with its sweep entries in reverse order in every repeat, each entry's own in their order (the
    first process stays warm: it runs the setup), each marked `order = reversed`: a gate's named case, run once
    more per side beside its rows (block(), GATE_REVERSED)."""
    return [{**i, "order": "reversed"} for i in sorted(runs, key=lambda i: (i["repeat"], -i["sweep"]))]


def invocation_observation(case: dict, result: dict, stderr: str, identity: dict) -> dict:
    """Small measurement projection; raw answers stay with the existing answer recorder."""
    phases = {k: v.get("peak_mib") for k, v in (result.get("phases") or {}).items()}
    peak = process_peak(result.get("peak_mib"), phases)
    levels = client_throughput(result)
    return {"identity": identity, "samples": {**samples(case, result), **ready_series(case, result)},
            "estimator": estimator(result),
            **({"batched": batched} if (batched := {q["name"]: q["batch"] for r in result.get("_repeats", [result])
                                                    for q in r.get("queries", []) if q.get("batch")}) else {}),
            "metric": metric_value(case, result), "counters": counters(case, result),
            **({"throughput": levels} if levels else {}),
            "rows": {q["name"]: q.get("rows") for q in result.get("queries", []) if "name" in q},
            "phase_peaks": phases, "peak_mib": peak, "memory_kind": "lifetime" if peak else "unknown",
            "cgroup_peak_mib": result.get("cgroup_peak_mib") or scope_peak_mib(stderr),
            **({"anon_kernel_peak_bytes": int(found[-1])} if (found := SCOPE_ANON_KERNEL.findall(stderr or "")) else {}),
            **({"at_timeout": {"anon_kernel_bytes": int(found[-1][0]), "max_bytes": int(found[-1][1]),
                               "memory_full_avg10": float(found[-1][2])}}
               if (found := SCOPE_AT_TIMEOUT.findall(stderr or "")) else {}),
            **({"thp": json.loads(found[-1])} if (found := SCOPE_THP.findall(stderr or "")) else {}),
            **({"peak_live_requested_bytes": result["peak_live_requested_bytes"]}
               if isinstance(result.get("peak_live_requested_bytes"), int) else {}),
            **({"peak_kind": result["peak_kind"]} if result.get("peak_kind") else {}),
            # What the tool says of itself (suitekit/paired.py): the settings it ran with, and how many decimals of a
            # millisecond its times are printed with. A tool that says neither is an older one.
            **({"settings": result["settings"]} if result.get("settings") else {}),
            **({"time_digits": int(result["time_digits"])} if result.get("time_digits") else {}),
            **{k: result[k] for k in ("processes", "taxonomies") if result.get(k)},
            **({"stall_ms": stalls} if (stalls := scope_stalls_ms(stderr)) else {})}


def estimator(result: dict) -> str:
    """How a process's query series were measured: every timed run (`samples`), or, from a
    perf lab that reports only each query's p50, min and max (main's, f9b515e8), one value per
    process (`process-p50`): its p50, the median the newer perf lab also reports
    (`times[len / 2]` in both). A comparison with such a side compares process p50s on
    both sides (release_gate.py), never its p50 against the other's raw samples."""
    queries = [q for q in result.get("queries", []) if "error" not in q]
    return "process-p50" if any("samples_ms" not in q and "p50_ms" in q for q in queries) else "samples"


def timed_metric(case: dict) -> str:
    """The metric a case is timed by here: its own; for a case of the suite driver's (its
    metric a description, BIBM's `ms per mix ...`) without queries here, its load."""
    metric = case["metric"]
    if " " in metric and not case.get("queries") and case.get("tool", "perf_lab") == "perf_lab":
        return "load_s"
    return metric


# "Loaded and ready" (D16-606, decided on 14 Nov 2026): a load case's load plus
# the planner statistics the load command builds before it returns (perf_lab's `statistics_ms`,
# timed apart from `load_s`, which stays as it is), where the side reports such a build; a side
# without one (main's has no such step) is ready when loaded. Compared against every build but the one entries
# call `base` (cases.py ENTRY_BUILDS): its perf_lab never builds them while its server does (0dcc8e70f), so its
# `ready` through perf_lab would leave out a step its product runs (release_gate.py family_of, compare_case).
READY = "ready"


def ready_timed(case: dict) -> bool:
    """A perf-lab case timed by its load: the cases with a `ready` series."""
    return case.get("tool", "perf_lab") == "perf_lab" and timed_metric(case) == "load_s"


def ready_name(case: dict, entry: str | None) -> str:
    """The `ready` series' name: per sweep entry (`ready ENTRY`) in a sweep."""
    return f"{READY} {entry or '-'}" if case.get("sweep") else READY


def ready_series(case: dict, result: dict) -> dict[str, list[float]]:
    """A load case's `ready` per process, in ms (per sweep entry, as `ready ENTRY`); none for another case."""
    if not ready_timed(case):
        return {}
    out: dict[str, list[float]] = {}
    for r in result.get("_repeats", [result]):
        if isinstance(r.get("load_s"), (int, float)):
            out.setdefault(ready_name(case, r.get("_sweep")), []).append(r["load_s"] * 1000 + (r.get("statistics_ms") or 0.0))
    return out


def ready_not_compared(dimension: str, side: str, names: frozenset[str]) -> str | None:
    """Why a `ready` dimension isn't compared against `side` (NAMES: cases.entry_names()); None for any other, or a
    side it is."""
    if dimension.split(" ")[0] != f"time/{READY}" or "base" not in names:
        return None
    return (f"not comparable against {side}: its perf lab leaves out the statistics build its server runs at load "
            "(load_s, the case's other series, compares the load proper)")


DL_PHASES = ("parse", "read", "normalise", "compile", "saturate", "blocking", "expand", "search", "datatypes")


# Deterministic work counters, recorded for every case and compared exactly: a change in
# them is a change in the work done, whatever the machine's noise.
COUNTERS = ("reason.new_facts", "reason.inferred", "reason.rounds",
            "commits.inferred_inserted", "commits.inferred_deleted", "commits.max_rounds",
            "held.index_mib", "held.dictionary_terms", "held.inferred",
            "clauses", "nodes_created", "branch_points", "backjumps", "clashes", "merges", "facts", "clauses_fired",
            "concepts", "contexts", "subsumers", "links", "conclusions", "duplicates", "dl_clauses", "functions",
            "shacl.results", "shacl.values", "shacl.paths", "kernel.rows", "held.index_bytes",
            "reason.bindings", "reason.probes", "reason.passes", "cache.hits", "subset_checks", "clauses_generated", "clauses_kept",
            "redundant_forward", "redundant_backward", "contexts_created", "hyper", "pred")


def counters(case: dict, result: dict) -> dict:
    out = {}
    for path in (*COUNTERS, *case.get("counters", [])):
        value = lookup(path, result)
        if isinstance(value, (int, float)) and not isinstance(value, bool):
            out[path] = value
    for q in result.get("queries", []):
        for field in ("steps", "rewrites"):
            if field in q:
                out[f"q.{q['name']}.{field}"] = q[field]
    for phase, values in (result.get("phases") or {}).items():
        for field in ("allocations", "requested_mib", "allocated_mib"):
            if field in values:
                out[f"phases.{phase}.{field}"] = values[field]
    return out


def same_taxonomy(case: dict) -> str | None:
    """Whether NRESE's closure (the classifier's `--out`) is the reference's taxonomy, in the
    DL kit's canonical form (benches/reasoning/dl/canonical.py `compare`): `"true"`,
    `"false"`, or `"signature-differs"` when the reference lacks classes NRESE classifies (it
    read a different ontology). The reference is a `.tax` file a reference reasoner wrote
    into the fast volume (`fast.py compete` keeps ELK's); None if it isn't there."""
    sys.path.insert(0, str(ROOT / "benches" / "reasoning" / "dl"))
    import canonical
    found = files(f"cat {case['reference']}")
    closure = SCRATCH / f"{case['name']}.tsv"
    if found.returncode != 0 or not closure.exists():
        return None
    (SCRATCH / f"{case['name']}.reference.tax").write_text(found.stdout, encoding="utf-8")
    pairs = [tuple(line.rstrip("\n").split("\t")[:2]) for line in open(closure, encoding="utf-8") if "\t" in line]
    return canonical.compare(found.stdout, pairs)


# The endpoint's classification (tool `endpoint-classify`): a fresh server per process, the case's
# data loaded by the Graph Store Protocol, then one `GET /dataset/classification`, timed. Every
# side's server gets this environment and no other NRESE setting (as the DL endpoint
# measurement, 14 Nov 2026): an in-memory store without reasoning, limits wide enough for the case.
ENDPOINT_ENV = {"NRESE_STORE_MODE": "in-memory", "NRESE_REASONING_MODE": "disabled",
                "NRESE_QUERY_TIMEOUT_MS": "300000", "NRESE_GRAPH_WRITE_TIMEOUT_MS": "300000",
                "NRESE_MAX_RDF_UPLOAD_BYTES": str(1 << 30)}
# What each tool asks such a server. `endpoint-consistency` serves under OWL 2 DL: the server decides the
# ontology's consistency in the load, one write, which is the request timed; then it is asked for its word.
ENDPOINT_TOOLS = {"endpoint-classify": "classification", "endpoint-consistency": "consistency"}
ENDPOINT_REQUEST = re.compile(r"^fast-endpoint-request (\d{3}) (\S+)$", re.M)
ENDPOINT_LOAD = re.compile(r"^fast-endpoint-load \d{3} (\S+)$", re.M)
# An answer the server didn't give: not 200, or marked refused, undecided or incomplete. No answer
# to judge, so never a wrong one and never a pass (as QUERY_MEMORY_LIMIT); no case declares it.
NOT_ANSWERED = "not-answered"


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def endpoint_script(data: str, port: int, out: str, tool: str = "endpoint-classify") -> str:
    """The shell that serves `data` on `port` and asks the tool's question once: the load's and the timed
    request's status and seconds on stderr (ENDPOINT_LOAD, ENDPOINT_REQUEST), its answer in `out`.json."""
    base, word = f"http://127.0.0.1:{port}", tool == "endpoint-consistency"
    said = "-w 'fast-endpoint-request %{http_code} %{time_total}\\n'"
    env = " ".join(f"{k}={v}" for k, v in {**ENDPOINT_ENV, **({"NRESE_REASONING_MODE": "owl2-dl"} if word else {}), "NRESE_BIND_ADDR": f"127.0.0.1:{port}"}.items())
    return (f"for v in $(compgen -e | grep '^NRESE_' | grep -vx NRESE_LAYOUT_PAD); do unset $v; done; "
            f"env {env} /target/release/nrese-server > {out}-server.log 2>&1 & pid=$!; "
            "trap 'kill $pid 2>/dev/null; wait $pid' EXIT; "
            f"for i in $(seq 600); do curl -sf -o /dev/null --max-time 5 {base}/readyz && break; kill -0 $pid "
            "2>/dev/null || { echo 'endpoint: the server ended before it was ready' >&2; exit 3; }; sleep 0.1; done; "
            f"c=$(curl -sS -o {out}-load.txt --max-time 300 -X PUT -H 'Content-Type: application/n-triples' "
            f"--data-binary @{data} '{base}/dataset/data?default' -w '%{{http_code}} %{{time_total}}'); "
            "case ${c%% *} in 2??) ;; *) echo \"endpoint: the load answered $c\" >&2; exit 4;; esac; echo \"fast-endpoint-load $c\" >&2; "
            + (f"echo \"fast-endpoint-request $c\" >&2; curl -sSf -o {out}.json --max-time 30 {base}/dataset/info" if word else
               f"curl -sS -o {out}.json --max-time 310 {said} '{base}/dataset/classification' >&2"))


def endpoint_word(http: int, path: Path) -> tuple[str | None, str]:
    """The server's word on its data's consistency (`/dataset/info`), or None and why it has none."""
    try:
        word = json.loads(path.read_text(encoding="utf-8"))["consistency"]
        path.unlink()
    except (OSError, ValueError, KeyError, TypeError) as error:
        return None, f"not answered: no word can be read ({error!r}, the load HTTP {http})"
    return (word, "") if word in ("consistent", "inconsistent") else (None, f"not answered: {word}")


def endpoint_answer(http: int, path: Path) -> tuple[list | None, str]:
    """The pairs a `/dataset/classification` answer states, one form for every side's server, and the engine it names; or
    None and why it is no answer: not 200, unreadable, undecided (`consistent` null), or marked
    incomplete (`complete` false or `incomplete` reasons: engine-v2's; `skipped` axioms: main's).
    Its pairs: `subsumptions`, `unsatisfiable` below owl:Nothing, and `equivalent_to_thing` above
    owl:Thing, a field only engine-v2's server has: an answer without it states no such class."""
    if http != 200:
        return None, f"not answered: HTTP {http}"
    try:
        body = json.loads(path.read_text(encoding="utf-8"))
        path.unlink()
    except (OSError, ValueError) as error:
        return None, f"not answered: the answer can't be read ({error})"
    lists = ("subsumptions", "unsatisfiable", "equivalent_to_thing")
    if not (isinstance(body, dict) and isinstance(body.get("subsumptions"), list)
            and all(isinstance(body.get(k, []), list) for k in lists)
            and all(isinstance(p, list) and len(p) == 2 for p in body["subsumptions"])):
        return None, f"not answered: not a classification answer ({json.dumps(body)[:200]})"
    marks = {k: body[k] for k in ("complete", "incomplete", "skipped", "consistent") if k in body}
    if marks.get("complete") is False or marks.get("incomplete") or marks.get("skipped") \
            or ("consistent" in marks and marks["consistent"] is None):
        return None, f"not answered: marked incomplete {json.dumps(marks)[:300]}"
    thing, nothing = "http://www.w3.org/2002/07/owl#Thing", "http://www.w3.org/2002/07/owl#Nothing"
    return ([tuple(p) for p in body.get("subsumptions", [])] + [(c, nothing) for c in body.get("unsatisfiable", [])]
            + [(thing, c) for c in body.get("equivalent_to_thing", [])]), str(body.get("engine", ""))


def closed(pairs: list) -> list:
    """The transitive closure of `pairs` (neither server says whether its pairs are closed)."""
    above: dict = {}
    for a, b in pairs:
        if a != b:
            above.setdefault(a, set()).add(b)
    out = []
    for a, direct in above.items():
        seen, todo = set(), list(direct)
        while todo:
            b = todo.pop()
            if b not in seen:
                seen.add(b)
                todo.extend(above.get(b, set()) - seen)
        out += [(a, b) for b in seen if b != a]
    return out


# A query the engine refused at its memory limit, as perf_lab reports it: the query's error, the
# engine's message for it (nrese-exec `BudgetExceeded`, its own budget's or the shared one's, with
# its amounts or, to a reader of some graphs, without; nrese-store `ProcessMemoryLimit`). Not the
# message that the process's memory couldn't be read: no limit was reached (nrese-store
# `is_memory_limit`).
QUERY_REFUSAL = re.compile(r"(?:query memory budget exceeded|the server's query memory is in use): (?:"
                           r"(?:\d+ MiB in use, (?:\d+ MiB more requested|more requested than memory can address), )?"
                           r"limit (?:\d+ MiB|unlimited)"
                           r"|(?:more than )?\d+ rows of \d+ columns asked for, room for \d+ rows \(\d+ MiB in use, limit)"
                           r"|stopped at the process's memory limit \(\d+ MiB\)")
# A run in which the engine refused a query at its memory limit (D16-596): no wrong answer, and no
# case's declared outcome (suitekit/cases.py OUTCOMES), so it fails wherever a wrong answer does.
QUERY_MEMORY_LIMIT = "query-memory-limit"


def refused_queries(result: dict) -> dict[str, str]:
    """The queries of a perf_lab result that the engine refused at its memory limit, and why."""
    return {str(q.get("name")): str(q["error"])[:300] for q in result.get("queries") or []
            if isinstance(q, dict) and QUERY_REFUSAL.search(str(q.get("error") or ""))}


def failing(items: list[dict], refused: dict) -> list[dict]:
    """The failed checks (or routes), but a refused query's: it has no answer to be wrong."""
    return [c for c in items if c["ok"] is False
            and not (c["path"].startswith("q.") and c["path"].split(".")[1] in refused)]


def classify_failure(code: int, err: str, result: dict) -> str:
    text = (err or "") + json.dumps(result.get("error", ""))
    # A kill, or the engine's own refusal: its process limit (`ProcessMemoryLimit`) or its shared
    # query budget (`MemoryLimit(BudgetExceeded …)`).
    if code == 137 or "memory limit" in text.lower() or "MemoryLimit" in text:
        return "memory-limit"
    if code == 124:
        return "timeout"
    if "unsupported:" in text:
        return "unsupported"
    return "failed"


def slim(result: dict) -> dict:
    """The result without per-sample arrays (they are kept in `samples`) and the settings (kept with each process)."""
    out = {}
    for key, value in result.items():
        if key in ("_repeats", "phase_samples", "processes", "settings", "taxonomies"):
            continue
        if key == "queries":
            out["queries"] = {q["name"]: {k: v for k, v in q.items() if k not in ("samples_ms", "name")}
                              for q in value}
        elif isinstance(value, dict):
            out[key] = {k: v for k, v in value.items() if k != "samples_ms"}
        elif key != "samples_ms":
            out[key] = value
    return out


def lookup(path: str, result: dict):
    """A value by its path: q.NAME.FIELD into the query list, else dotted keys."""
    if path.startswith("q."):
        _, name, field = path.split(".", 2)
        for q in result.get("queries", []):
            if q["name"] == name:
                # A field can go deeper: q.NAME.status.complete.
                value = q
                for part in field.split("."):
                    if not isinstance(value, dict) or part not in value:
                        return None
                    value = value[part]
                return value
        return None
    value = result
    for part in path.split("."):
        if not isinstance(value, dict) or part not in value:
            return None
        value = value[part]
    return value


def resolve(want, expect: dict):
    if isinstance(want, str) and want.startswith("expect."):
        return expect.get(want[len("expect."):])
    return want


def same(a, b) -> bool:
    try:
        return float(a) == float(b)
    except (TypeError, ValueError):
        return str(a).lower() == str(b).lower()


UNCHECKED = "not reported by this perf lab (no --routes): unchecked"


def check(path: str, want, result: dict, expect: dict, alt_expect: dict) -> dict:
    expected = resolve(want, alt_expect if path.startswith("alt.") else expect)
    got = lookup(path, result)
    shown = (want if isinstance(want, str) and (want[:2] in (">=", "<=") or want.startswith(("has ", "lacks ")))
             else expected)
    if got is None and path in (result.get("_unreadable") or {}):  # its source couldn't be read: fails
        return {"path": path, "expected": shown, "got": None, "ok": False, "note": result["_unreadable"][path]}
    if want == cases_registry.NOT_REPORTED:  # a release whose tools are silent here (cases.REPORTED_FROM): a value would be news
        return {"path": path, "expected": want, "got": got, "ok": got is None}
    if got is None and path in (result.get("_unanswered") or {}):  # no answer to judge: neither right nor wrong
        return {"path": path, "expected": shown, "got": None, "ok": None, "note": result["_unanswered"][path]}
    if got is None and not OPTIONS["routes"]:
        # A perf lab without --routes reports no query's value, status or operators: such a
        # check is unchecked (ok None), not a wrong answer; its rows still are checked.
        return {"path": path, "expected": shown, "got": None, "ok": None, "note": UNCHECKED}
    if isinstance(want, str) and (want[:2] in (">=", "<=") or want.startswith(("has ", "lacks "))):
        ok = compare_op(got, want)
    else:
        ok = got is not None and expected is not None and same(got, expected)
    return {"path": path, "expected": shown, "got": got, "ok": ok}


def compare_op(got, want: str) -> bool:
    op, _, value = want.partition(" ")
    if got is None:
        return False
    if op in ("has", "lacks"):
        # A list holds the value; a text contains it.
        present = value in got if isinstance(got, (list, str)) else value == got
        return present if op == "has" else not present
    try:
        g, v = float(got), float(value)
    except (TypeError, ValueError):
        return op == "==" and str(got).lower() == value.lower()
    return {"==": g == v, "<=": g <= v, ">=": g >= v}[op]


def route(path: str, want: str, result: dict) -> dict:
    got = lookup(path, result)
    if got is None and not OPTIONS["routes"]:
        return {"path": path, "expected": want, "got": None, "ok": None, "note": UNCHECKED}
    return {"path": path, "expected": want, "got": got, "ok": compare_op(got, want)}


def cold_series(result: dict, detailed: bool = False) -> dict[str, list[float]]:
    """cold_ms of each fresh process, by the page cache it met: `_` when the case ran in one
    mode, else its mode (`warm`, `cold`, `store-cold`)."""
    runs = result.get("_repeats", [result])
    modes = {r.get("_page_cache", "warm") for r in runs}
    out: dict[str, list[float]] = {}
    for r in runs:
        if detailed:
            mode = r.get("_page_cache", "warm")
            out.setdefault(f"{mode}/open", []).append(r["open_s"] * 1000 if "open_s" in r else None)
            for q in r.get("queries", []):
                for label, field in (("first", "first_ms"), ("repeat", "p50_ms")):
                    out.setdefault(f"{mode}/{q['name']}/{label}", []).append(q.get(field))
            continue
        value = cold_ms(r)
        if value is not None:
            out.setdefault("_" if len(modes) == 1 else r.get("_page_cache", "warm"), []).append(value)
    return out


# The modes that empty the page cache before a fresh process. `cold`: everything cold, the
# binary's code pages too. `store-cold`: the cache emptied, then the binary and the libraries it
# loads read back in, so the process meets its store cold and its code warm. A measured cold
# reopen's difference to v1.5.0 was the cold reopen's code pages; the store's open was equal.
EMPTIED = cases_registry.EMPTIED_CACHE


def page_cache_modes(case: dict) -> tuple[list[str], str]:
    """The page-cache modes a case runs in here (`page_cache`, default warm only), and why a
    declared one is left out: emptying the cache needs the host's command (hosts.toml
    config `cold_cache`); store-cold reads the binary from this host's disk (native runtime)."""
    wanted = case.get("page_cache", ["warm"])
    if any(m in wanted for m in EMPTIED) and not cold_cache_command():
        why = "page cache: warm only (this host's configuration names no cold_cache command, hosts.toml)"
        return [m for m in wanted if m not in EMPTIED] or ["warm"], why
    if "store-cold" in wanted and runtime() != "native":
        why = "page cache: store-cold left out (it reads the binary on this host's disk: native runtime only)"
        return [m for m in wanted if m != "store-cold"] or ["warm"], why
    return wanted, ""


@functools.cache
def cold_cache_command() -> str | None:
    found = hosts.current()
    config = hosts.configuration(found[0]) if found else None
    return (config or {}).get("cold_cache")


def drop_page_cache(record: dict) -> bool:
    """Empties the page cache (the host's cold_cache command); a failure ends the case's
    runs as a harness failure."""
    done = hosts.launch(subprocess.run, ["sh", "-c", cold_cache_command()], capture_output=True, text=True)
    if done.returncode != 0:
        record["status"] = "failed"
        record["notes"].append(f"missing input: the cold-cache command failed: {(done.stderr or '').strip()[:200]}")
    return done.returncode == 0


# ldd's lines: `libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x...)` and the loader's
# `/lib64/ld-linux-x86-64.so.2 (0x...)`; a library not found or the vDSO has no path. A path
# runs up to its load address, spaces included.
LDD_PATH = re.compile(r"(?:=>\s*|^\s*)(/.*?)\s+\(0x[0-9a-f]+\)\s*$", re.M)
# Library discovery's deadline: ldd answers in milliseconds; one that doesn't is stopped.
LDD_DEADLINE_S = 10


def note_once(record: dict, note: str):
    if note not in record["notes"]:
        record["notes"].append(note)


def loaded_libraries(binary: Path, record: dict) -> list[str]:
    """The libraries ldd names for `binary`: none, with a note, where ldd is missing or doesn't
    answer within LDD_DEADLINE_S (then stopped with its process group), or fails (a static binary)."""
    try:
        started = hosts.launch(subprocess.Popen, ["ldd", str(binary)], stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, text=True, start_new_session=True)
    except OSError as error:
        note_once(record, f"store-cold: no ldd here ({error.__class__.__name__}): the binary read alone")
        return []
    try:
        out, _ = started.communicate(timeout=LDD_DEADLINE_S)
    except subprocess.TimeoutExpired:
        processes.stop(started, grace_s=1)
        with contextlib.suppress(subprocess.TimeoutExpired):
            started.communicate(timeout=LDD_DEADLINE_S)  # reaped; what it held is closed
        note_once(record, f"store-cold: ldd gave no answer within {LDD_DEADLINE_S} s (stopped with its group): "
                          "the binary read alone")
        return []
    return LDD_PATH.findall(out) if started.returncode == 0 else []


def warm_binary(record: dict, tool: str = "perf_lab") -> bool:
    """Reads the case's binary and the libraries it loads whole into the emptied page cache
    (store-cold); a binary that can't be read ends the case's runs as a harness failure."""
    binary = native_dirs()["/target"] / "release" / "examples" / tool
    read = 0
    for path in [binary, *map(Path, loaded_libraries(binary, record))]:
        try:
            with path.open("rb") as stream:
                while stream.read(1 << 22):
                    pass
        except OSError as error:
            if path == binary:
                record["status"] = "failed"
                record["notes"].append(f"missing input: store-cold could not read the binary: {error}")
                return False
            continue  # a library it can't read: left out of the count
        read += path != binary
    note_once(record, f"store-cold: the binary and {read} libraries read in after each emptying")
    return True


def cold_ms(result: dict) -> float | None:
    """Opening the store and the first execution of each query, in ms."""
    if "open_s" not in result:
        return None
    firsts = [q.get("first_ms", q.get("p50_ms", 0.0)) for q in result.get("queries", []) if "error" not in q]
    return result["open_s"] * 1000.0 + sum(firsts)


def ms_scale(metric: str) -> float:
    """The factor from a metric's declared unit to the milliseconds every timed series and metric value
    is in: a field in seconds (its last name ends in `_s`: load_s, open_s, commits.whole_s) times 1000,
    anything else as it is (`commits.whole_s` reached the
    series in seconds, under the comparison's 2 ms floor). What such a field moves in: cases.seconds_step_ms()."""
    return 1000.0 if metric.rsplit(".", 1)[-1].endswith("_s") else 1.0


def metric_value(case: dict, result: dict):
    """The case's declared metric in this result, in milliseconds (ms_scale())."""
    case = {**case, "metric": timed_metric(case)}
    if case["metric"] == "cold_ms":
        # With more than one page-cache mode: the sum of the warm and cold medians. store-cold
        # has series of its own and stays out, so the headline is comparable across heads.
        total = None
        for mode, values in cold_series(result).items():
            if values and mode != "store-cold":
                total = (total or 0.0) + statistics.median(values)
        return total
    scale = ms_scale(case["metric"])
    value = lookup(case["metric"], result)
    if value is not None:
        value = value * scale
    if "_repeats" in result:
        runs = result["_repeats"]
        if scale == 1.0:
            # The last sweep entry's and page-cache mode's processes: another's time is another quantity.
            runs = [r for r in runs if all(r.get(k) == result.get(k) for k in ("_sweep", "_page_cache"))]
        values = [lookup(case["metric"], r) for r in runs]
        values = [v * scale for v in values if v is not None]
        value = statistics.median(values) if values else value
    return value


def samples(case: dict, result: dict) -> dict:
    """Per series, the measured samples (ms) the metric is a median or sum of medians of."""
    case = {**case, "metric": timed_metric(case)}
    metric = case["metric"]
    if result.get("client_sweep"):
        return {f"{level['clients']} clients p99": [level["p99_ms"]] for level in result["client_sweep"]}
    if case.get("sweep") and "_repeats" in result:
        scale = ms_scale(metric)
        series: dict[str, list[float]] = {}
        for r in result["_repeats"]:
            value = lookup(metric, r)
            if value is not None:
                series.setdefault(r.get("_sweep") or "-", []).append(value * scale)
        return series
    # The DL tools' series are their phases (case_manifest plans them so); a perf lab's phases
    # (its support mode) are not its series: those are the metric's (`_`) or the sweep's.
    if case.get("tool", "perf_lab") != "perf_lab" and result.get("phase_samples") and any(result["phase_samples"].values()):
        return {k: v for k, v in result["phase_samples"].items() if v}
    if metric == "cold_ms":
        return cold_series(result, detailed=True)
    if metric == "sum_p50_ms" and case.get("queries") == "@cache-log":
        # A replayed log is one timing, its sum of medians per process: its generated queries,
        # one execution each, are no series of their own (case_manifest plans `_`). Repeated
        # processes (`repeat`) give one value each.
        values = [metric_value(case, r) for r in result.get("_repeats", [result])]
        return {"_": [v for v in values if v is not None]} if any(v is not None for v in values) else {}
    if metric == "sum_p50_ms":
        # A perf lab without samples (main's): its p50, one value per process (estimator()).
        # Repeated processes (`repeat`) pool their samples: the pass's values are all of them.
        series: dict[str, list[float]] = {}
        for r in result.get("_repeats", [result]):
            for q in r.get("queries", []):
                if "error" not in q and ("samples_ms" in q or "p50_ms" in q):
                    series.setdefault(q["name"], []).extend(q["samples_ms"] if "samples_ms" in q else [q["p50_ms"]])
        return series
    section = metric.split(".")[0]
    # Repeated processes (`repeat`) pool their samples, as the queries' above.
    runs = result.get("_repeats", [result])
    # A section's samples are its own latency: they stand for the metric only where the metric is
    # that latency's median (`SECTION.p50_ms`). Another field of it (a read latency, a p99, a max) is
    # its own value, per process below (7 Nov 2026: C1's `commits.read_p50_ms` was
    # timed by its commits' samples, and a 2,500-fold read slowdown was in no hypothesis).
    if metric == f"{section}.p50_ms" and isinstance(result.get(section), dict) and "samples_ms" in result[section]:
        return {"_": [s for r in runs for s in (r.get(section) or {}).get("samples_ms", [])]}
    if "samples_ms" in result:
        return {"_": [s for r in runs for s in r.get("samples_ms", []) if s is not None]}
    if "_repeats" in result:
        values = [lookup(metric, r) for r in result["_repeats"]]
        scale = ms_scale(metric)
        return {"_": [v * scale for v in values if v is not None]}
    value = metric_value(case, result)
    return {"_": [value]} if value is not None else {}


def case_manifest(catalog: list[dict], root: Path = ROOT) -> dict:
    """Existing definitions and intended series, without preparing data or writing queries."""
    series, queries, clients, required_counters, cache_modes = {}, {}, {}, {}, {}
    for case in catalog:
        name, query = case["name"], case.get("queries", "")
        required_counters[name] = case.get("counters", [])
        if "--clients" in case.get("args", []):
            clients[name] = case["args"][case["args"].index("--clients") + 1].split(",")
        directory = (queries_path(case, {}) if case.get("metric") in ("sum_p50_ms", "cold_ms")
                     and not query.startswith(("@vectors", "@parse", "@cache-log")) else None)
        paths = sorted((root / directory.removeprefix("/src/")).glob("*.rq")) if directory else []
        # A query set kept with the data (NRESE_FAST_QUERY_SETS: WatDiv's) is outside the tree:
        # named by its set and file, the same on every host.
        queries.update({(p.relative_to(root).as_posix() if p.is_relative_to(root) else f"{query}/{p.name}"):
                        hashlib.sha256(p.read_bytes()).hexdigest() for p in paths})
        if case.get("sweep"):
            series[name] = [" ".join(s) or "-" for s in case["sweep"]]
        elif case.get("metric") == "sum_p50_ms":
            if query.startswith("@vectors"):
                series[name] = [f"knn-{q}" for q in range(5)]
            elif query == "@parse":
                series[name] = list(parse_query_definitions())
            elif query == "@cache-log":
                series[name] = ["_"]  # the replay is one timing (samples())
            else:
                # The set (not with --after-only), then again after each file of commits.
                args = case.get("args", [])
                after = [Path(file).stem for flag, file in zip(args, args[1:]) if flag == "--then-commits"]
                series[name] = [p.stem + state for state in [""] * ("--after-only" not in args) + [f"@{s}" for s in after] for p in paths]
        elif case.get("metric") == "cold_ms":
            modes = case.get("page_cache", ["warm"])
            cache_modes[name] = modes
            series[name] = [f"{m}/{part}" for m in modes
                            for part in ["open", *(f"{p.stem}/{phase}" for p in paths for phase in ("first", "repeat"))]]
        elif "--clients" in case.get("args", []):
            levels = case["args"][case["args"].index("--clients") + 1].split(",")
            series[name] = [f"{n} clients p99" for n in levels] if len(levels) > 1 else ["_"]
        elif case.get("tool", "perf_lab") == "perf_lab":
            series[name] = ["_"]
        if ready_timed(case):
            series[name] = [*series.get(name, []), *(ready_name(case, " ".join(s)) for s in case.get("sweep", [[]]))]
    fingerprint = hashlib.sha256(json.dumps([catalog, queries, series], sort_keys=True).encode()).hexdigest()
    return {"fingerprint": fingerprint, "series": series, "clients": clients,
            "counters": required_counters, "cache_modes": cache_modes,
            "invocations": {c["name"]: invocation_plan(c) for c in catalog}}


def vector_recall(case: dict, expect: dict) -> dict[str, float]:
    """The share of the true nearest the five queries found together (`recall`), and the worst query's own
    (`recall_worst`): one that lost half of its answers hides in the first."""
    found = []
    for q in range(5):
        path = SCRATCH / "results" / case["name"] / f"knn-{q}.out"
        if not path.exists():
            return {"recall": 0.0, "recall_worst": 0.0}
        got = {m.group(1) for m in re.finditer(r"(item\d+)>", path.read_text(encoding="utf-8"))}
        found.append(len(got & set(expect[f"nearest_{q}"])))
    return {"recall": sum(found) / 50.0, "recall_worst": min(found) / 10.0}


# --- run -------------------------------------------------------------------------------------

def input_files(case: dict) -> list[Path]:
    """The host files a case reads (native runtime): its data, alternative and extra data with
    their sidecars (the generator's answers, commit files), and its reference taxonomy."""
    out = []
    specs = [case["data"], *([case["data_alt"]] if case.get("data_alt") else []), *case.get("extra", [])]
    for spec in specs:
        if spec == "none":
            continue
        path = Path(native(data_file(spec)))
        out.append(path)
        if not spec.startswith("volume:") and path.parent.is_dir():
            out += sorted(p for p in path.parent.glob(path.name + ".*") if p.is_file())
    if case.get("reference"):
        out.append(Path(native(case["reference"])))
    return out


def file_digest(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


_DIGESTS: dict = {}


def case_inputs(case: dict) -> dict[str, str | None]:
    """The byte SHA-256 of every external file the case loads, as this run found it: exactly the
    keys suitekit.inputs.declared() gives (frozen datasets, converted ORE ontologies, a reference
    taxonomy, each concatenation), each resolved by data_file() as the run reads it; None where it
    isn't there or can't be read here (the Docker runtime's volume, a kind nothing resolves). From
    FAST_DATA/PREPARED.json where it holds the file unchanged, else hashed once a run. A record
    carries them so that a comparison can tell runs of the same input from others
    (compare.input_check())."""
    from suitekit import inputs
    if "prepared" not in _DIGESTS:
        try:
            _DIGESTS["prepared"] = json.loads((FAST_DATA / PREPARED).read_text(encoding="utf-8")).get("files", {})
        except (OSError, ValueError):
            _DIGESTS["prepared"] = {}
    out: dict[str, str | None] = {}
    keys = inputs.declared(case)
    for key in sorted(k for k in keys if inputs.kind(k) != "concat"):
        out[key] = loaded_digest(key)
    # A concatenation loads its parts in its order: the same parts in another order are other bytes.
    # Its fingerprint: its parts in order, each by its input's hash (a generated part
    # by its spec), keyed by the concatenation itself.
    for spec in sorted(k for k in keys if inputs.kind(k) == "concat"):
        parts = []
        for part in spec[len("concat:"):].split("+"):
            own = inputs.spec_keys(part)
            parts.append((part, out.get(own[0]) if own else part))
        out[spec] = (None if any(v is None for _, v in parts)
                     else hashlib.sha256("\n".join(f"{p}={v}" for p, v in parts).encode()).hexdigest())
    return out


def loaded_digest(key: str) -> str | None:
    """The SHA-256 of the file behind one inputs.declared() key, as this run reads it, or None."""
    from suitekit import inputs
    if key.startswith("reference:"):
        container = key[len("reference:"):]
    elif inputs.kind(key) == "ore":
        container = data_file(key)
    elif inputs.kind(key) == "unknown":
        return None  # a kind nothing here resolves: its bytes unknown
    else:
        container = data_file(f"volume:{key}")
    try:
        # The Docker runtime reads them from a volume this process can't hash: unknown, said so.
        path = Path(native(container)) if runtime() == "native" else None
        stat = path.stat() if path else None
    except (OSError, RuntimeError):
        stat = None
    if stat is None:
        return None
    cache = (path.as_posix(), stat.st_size, stat.st_mtime_ns)
    if cache not in _DIGESTS:
        was = _DIGESTS["prepared"].get(path.as_posix(), {})
        same = (was.get("bytes"), was.get("mtime_ns")) == (stat.st_size, stat.st_mtime_ns)
        try:
            _DIGESTS[cache] = was["sha256"] if same and was.get("sha256") else file_digest(path)
        except OSError:
            return None  # there but unreadable: unknown, and the run goes on
    return _DIGESTS[cache]


# One copy of a host's prepared data for every gate (NRESE_FAST_SHARED; release-gate.sh sets it):
# each file under FAST_DATA lives once, read-only, as SHARED/blobs/<sha256>, hardlinked into each
# gate's FAST_DATA, and SHARED/index/<generator>.json says which files a data file and its
# sidecars were, so that the next gate links them in instead of generating them again (the data
# is deterministic in the generator, perf_lab/generate.rs, and its parameters). The shared host kept a
# 6.1 GB copy per gate name (19 Oct 2026).
SHARED = Path(os.environ["NRESE_FAST_SHARED"]) if os.environ.get("NRESE_FAST_SHARED") else None


def generator_key(root: Path = ROOT) -> str:
    return file_digest(root / "crates" / "nrese-store" / "examples" / "perf_lab" / "generate.rs")[:16]


def spec_files(path: Path) -> list[Path]:
    """A data file and its sidecars (`FILE.*`: the generator's answers, commit files)."""
    return [path, *sorted(p for p in path.parent.glob(path.name + ".*") if p.is_file())] if path.parent.is_dir() else [path]


def adopt(path: Path, index: dict, shared: Path, data: Path) -> bool:
    """Links `path` and its sidecars in from the shared blobs, if the index has them all."""
    group = index.get(path.relative_to(data).as_posix())
    if not group or path.exists():
        return False
    links = [(data / rel, shared / "blobs" / sha) for rel, sha in group.items()]
    if not all(blob.is_file() for _, blob in links):
        return False
    for target, blob in links:
        target.parent.mkdir(parents=True, exist_ok=True)
        if not target.exists():
            os.link(blob, target)
    return True


def share(paths: list[Path], index: dict, shared: Path, data: Path) -> None:
    """Each file of `paths` under `data` into the shared blobs (read-only), hardlinked back; the
    index learns the group under its first file. A file on another filesystem stays unshared."""
    group = {}
    for path in paths:
        if not path.is_file() or path.is_symlink() or not path.resolve().is_relative_to(data.resolve()):
            continue
        sha = file_digest(path)
        blob = shared / "blobs" / sha
        blob.parent.mkdir(parents=True, exist_ok=True)
        try:
            if not blob.exists():
                os.link(path, blob)
                os.chmod(blob, 0o444)
            elif not os.path.samefile(blob, path):
                linked = path.with_name(path.name + ".sharing")
                os.link(blob, linked)
                os.replace(linked, path)
        except OSError:
            continue
        group[path.relative_to(data).as_posix()] = sha
    if group:
        index[next(iter(group))] = group


@hosts.run_snapshot
def prepare(args) -> int:
    """`prepare`: the selected cases' data, generated once by this perf lab (NRESE_FAST_BIN:
    the harness revision's, for every side of a gate), and FAST_DATA/PREPARED.json: every file
    the cases read, generated or a dataset, with its size, modification time and SHA-256.
    `run --prepared` then generates nothing and checks the files before and after its pass."""
    if runtime() != "native":
        sys.exit("prepare is the native runtime's (a release gate's host)")
    cases = select(load_cases(), args)
    entries, failed = {}, {}
    private = hosts.private_session()
    manifest_path = hosts.evidence_path(FAST_DATA / PREPARED, private, ROOT)
    index_path = SHARED / "index" / f"{generator_key()}.json" if SHARED else None
    if index_path:
        index_path = hosts.evidence_path(index_path, private, ROOT)
        index_part = hosts.evidence_path(index_path.with_suffix(".partial"), private, ROOT)
    index = json.loads(index_path.read_text(encoding="utf-8")) if index_path and index_path.is_file() else {}
    adopted = 0
    for case in cases:
        try:
            specs = [case["data"], *([case["data_alt"]] if case.get("data_alt") else []), *case.get("extra", [])]
            local = [Path(native(data_file(s))) for s in specs if s != "none" and not s.startswith("volume:")]
            if SHARED:
                adopted += sum(adopt(path, index, SHARED, FAST_DATA) for path in local)
            for spec in specs:
                ensure_data(spec)
            if case.get("reference") and not seed_from_inputs(case["reference"]):
                raise RuntimeError(f"missing input: reference taxonomy {case['reference']}")
            if SHARED:
                for path in local + ([Path(native(case["reference"]))] if case.get("reference") else []):
                    share(spec_files(path), index, SHARED, FAST_DATA)
            for path in input_files(case):
                if not path.is_file():
                    raise RuntimeError(f"missing input: {path}")
                if path.as_posix() not in entries:
                    stat = path.stat()
                    entries[path.as_posix()] = {"bytes": stat.st_size, "mtime_ns": stat.st_mtime_ns,
                                                "sha256": file_digest(path)}
            print(f"prepared {case['name']}", flush=True)
        except Exception as error:  # a case without its data is reported, the others prepared
            failed[case["name"]] = str(error)[:300]
            print(f"NOT prepared {case['name']}: {failed[case['name']]}", flush=True)
    if index_path:
        index_path.parent.mkdir(parents=True, exist_ok=True)
        hosts.evidence_path(index_part, private, ROOT).write_text(json.dumps(index, indent=0), encoding="utf-8")
        os.replace(index_part, hosts.evidence_path(index_path, private, ROOT))
        print(f"shared data ({SHARED}): {adopted} data files linked in, not generated")
    hosts.evidence_path(manifest_path, private, ROOT).write_text(json.dumps({"git": manifest.git(ROOT), "binaries": binaries(),
                                         "cases": [c["name"] for c in cases if c["name"] not in failed],
                                         "failed": failed, "files": entries}, indent=1), encoding="utf-8")
    print(f"{len(cases) - len(failed)} of {len(cases)} cases prepared, {len(entries)} files: {manifest_path}")
    return 1 if failed else 0


def prepared_inputs(cases: list[dict]) -> dict:
    """PREPARED.json, its SHA-256, and what stands in the way of a pass over `cases`: a case
    not prepared, a file changed since (size or modification time)."""
    path = FAST_DATA / PREPARED
    try:
        data = path.read_bytes()
        recorded = json.loads(data)
    except (OSError, ValueError) as error:
        return {"errors": [f"no prepared data ({path}: {error}); run fast.py prepare first"], "files": {}}
    errors = [f"{c['name']} was not prepared" for c in cases if c["name"] not in recorded["cases"]]
    errors += [f"{file} changed since it was prepared" for file in changed_inputs(recorded["files"])]
    return {"errors": errors, "files": recorded["files"], "sha256": hashlib.sha256(data).hexdigest()}


def changed_inputs(files: dict) -> list[str]:
    changed = []
    for file, was in files.items():
        try:
            stat = Path(file).stat()
        except OSError:
            changed.append(file)
            continue
        if (stat.st_size, stat.st_mtime_ns) != (was["bytes"], was["mtime_ns"]):
            changed.append(file)
    return changed


def not_as_expected(records: list[dict], off_route_ok: bool = False) -> list[dict]:
    """The runs that make `run` fail: each that didn't end as its case declares (cases.as_declared()),
    except, for an A/B's base (`off_route_ok`), a case off its expected route: measured
    without the operator the branch brings. Failed, wrong and missing runs always count, and so
    does a run in which a query was refused at its memory limit (`refused`), whatever its status:
    no case declares a refusal."""
    tolerated = {"off-route"} if off_route_ok else set()
    return [r for r in records
            if (not cases_registry.as_declared(r) and r["status"] not in tolerated) or r.get("refused")]


def suite_rows(report: dict, cases: list[dict]) -> list:
    """A run's records as the suite's result rows (suitekit/schema.py; `run --rows`, for a
    workload the suite runs through its catalogued cases: suitekit/workloads.py `catalogued`):
    per invocation a `query` row, item the case and its sweep entry, with its metric and peak,
    `wrong` where a check failed; and for a run that ended without its report, a `failed` or
    `timeout` row for that invocation, its status and known issue in the note."""
    from suitekit.schema import Result
    from suitekit.workloads import FAST_REGIMES
    by_name = {c["name"]: c for c in cases}
    base = dict(date=report["started"][:16], host=report["machine"].get("host", ""),
                runtime="process" if report["runtime"] == "native" else "docker", system="nrese",
                version=(report["git"].get("commit") or "-")[:12], publish="free", task="query")
    rows = []
    for record in report["records"]:
        case = by_name[record["case"]]
        where = dict(base, workload=case.get("workload", "fast"), tier=case.get("tier", case["name"]),
                     regime=FAST_REGIMES.get(case["semantics"], "custom"), run=record["rep"])
        sweep = case.get("sweep", [[]])
        observations = record.get("observations", [])
        for o in observations:
            checks = o.get("checks", [])
            refused = o.get("refused", {})
            status = ("wrong" if failing(checks, refused) else "failed" if refused
                      else "ok" if o.get("exit") == 0 else "failed")
            note = "; ".join([f"page cache {o['identity']['cache']}",
                              *(f"{q} refused at its memory limit" for q in sorted(refused)),
                              *(f"{c['path']} {c['got']} (expected {c['expected']})" for c in checks),
                              *(n for n in record.get("notes", []) if n.startswith("timed only"))])
            rows.append(Result(**where, item=" ".join([case["name"], *sweep[o["identity"]["sweep"]]]),
                               status=status, ms="" if o.get("metric") is None else o["metric"],
                               peak_mib=o.get("peak_mib") or "", note=note))
        if record["status"] in ("ok", "wrong", "off-route", QUERY_MEMORY_LIMIT):
            continue
        planned = invocation_plan(case, record.get("page_cache"))
        ended = planned[len(observations)] if len(observations) < len(planned) else None
        issue = record.get("verdict", {}).get("issue")
        note = "; ".join([*([f"page cache {ended['cache']}"] if ended else []), record["status"],
                          *([f"expected: {issue}"] if issue else []), *record.get("notes", [])])
        rows.append(Result(**where, item=" ".join([case["name"], *(sweep[ended["sweep"]] if ended else [])]),
                           status="timeout" if record["status"] == "timeout" else "failed", note=note[:300]))
    return rows


@hosts.run_snapshot
def run(args) -> int:
    if runtime() == "native":
        try:
            native_dirs()
        except RuntimeError as error:
            sys.exit(str(error))
    elif lacking := hosts.lacking(["docker"]):
        sys.exit(f"this host lacks {', '.join(lacking)} (benches/hosts.toml): NRESE_FAST_RUNTIME=native runs "
                 "the cases as host processes")
    catalog = load_cases()
    cases = select(catalog, args)
    OPTIONS.update(prepared=getattr(args, "prepared", False), routes=not getattr(args, "no_routes", False),
                   empty_queries=getattr(args, "empty_queries", False))
    # A timed gate's pass (scripts/release-gate.sh sets NRESE_TIMED_GATE) reads prepared data
    # only: it never makes data while it times (fast.py prepare does, before any pass).
    if os.environ.get("NRESE_TIMED_GATE") == "1" and not OPTIONS["prepared"]:
        sys.exit("a timed gate's pass reads prepared data only: fast.py prepare first, then run --prepared")
    MEASURE.clear()
    OPTIONS["measure"] = None
    OPTIONS["batch"] = getattr(args, "batch", False)
    OPTIONS["timing"] = getattr(args, "timing", None)
    if getattr(args, "measure", None):
        found, OPTIONS["measure"] = load_measure(Path(args.measure))
        MEASURE.update(found)
    OPTIONS["cpus"] = pinned_cpus() if runtime() == "native" else None
    prepared = None
    if OPTIONS["prepared"]:
        prepared = prepared_inputs(cases)
        if prepared["errors"]:
            print("\n".join(f"prepared data: {e}" for e in prepared["errors"]), file=sys.stderr)
            return 2
    label = args.label or (manifest.git(ROOT).get("commit") or "nrese")[:8]
    started = datetime.datetime.now()
    machine = manifest.machine(runtime(), ROOT)
    private = hosts.private_run(machine)
    out = hosts.evidence_path(Path(args.out) if args.out else REPORTS / f"{started:%Y-%m-%d}-{label}.json",
                              private, ROOT).resolve()
    home = (hosts.private_dir() or hosts.private_home()) if private else ROOT / "benches"
    baselines = Path(os.environ.get("NRESE_FAST_BASELINES") or home / "baselines" / "fast")
    compact_path = hosts.evidence_path(baselines / out.name, private, ROOT)
    rows = hosts.evidence_path(Path(args.rows), private, ROOT) if getattr(args, "rows", None) else None
    if runtime() != "native":
        ore = any(spec.startswith("ore:") for c in cases for spec in [c["data"], *c.get("extra", [])])
        pin_images([rust_image(), *([dl_image()] if ore else [])], programs(cases))
    out.parent.mkdir(parents=True, exist_ok=True)
    compact_path.parent.mkdir(parents=True, exist_ok=True)
    report = {"label": label, "started": started.isoformat(timespec="seconds"), "started_ns": time.time_ns(),
              "git": manifest.git(ROOT), "machine": machine, "runtime": runtime(),
              "reps": args.reps, "planned_cases": [c["name"] for c in cases],
              "all_cases": [c["name"] for c in catalog], "case_manifest": case_manifest(catalog),
              "options": dict(OPTIONS), "records": []}
    if prepared:
        report["prepared"] = {"manifest_sha256": prepared["sha256"], "files": len(prepared["files"])}
    # The host as the pass met it, and as it left it: a governor, boost or another user's work
    # that differs between passes is in the passes' own reports (release_gate.py reports it).
    report["host_state"] = host_state()
    if runtime() == "native":
        # What the binaries are: they come from a build host, not from this checkout.
        report["binaries"] = binaries()
    else:
        report["image"] = rust_image()
    order = list(cases)
    for rep in range(1, args.reps + 1):
        # Interleaved, each round in an order rotated by one.
        order = order[1:] + order[:1] if rep > 1 else order
        for case in order:
            t0 = time.monotonic()
            try:
                record = run_case(case, label, rep)
            except Exception as error:  # a case that breaks mustn't stop the suite
                record = {"case": case["name"], "rep": rep, "status": "failed", "notes": [str(error)[:300]],
                          "checks": [], "routes": [], "samples": {}, "metric": None,
                          "expected_outcome": case.get("outcome", "ok")}
            record["verdict"] = verdict(case, record)
            record["series_units"] = SERIES_UNITS
            # The case's own time, without the wait for the quiet slot.
            record["case_s"] = round(time.monotonic() - t0 - record.get("slot_wait_s", 0.0), 1)
            record["inputs"] = case_inputs(case)  # the frozen bytes it loaded (compare.input_check)
            report["records"].append(record)
            mark = "" if cases_registry.as_declared(record) else "  <<<"
            metric = record.get("metric")
            print(f"rep {rep} {case['name']:<24} {record['status']:<13} "
                  f"{(f'{metric:,.{1 if metric >= 10 else 4}f} ms' if isinstance(metric, (int, float)) else '-'):>14} "
                  f"peak {record.get('peak_mib') or '-':>6} MiB  {record['case_s']:>6.1f} s{mark}", flush=True)
            for c in record["checks"] + record["routes"]:
                if c["ok"] is False:
                    print(f"      {c['path']}: expected {c['expected']}, got {c['got']}")
            for note in record.get("notes", []):
                print(f"      {note}")
            v = record["verdict"]
            if v["verdict"] != "ok":
                print(f"      verdict: {v['verdict']} ({v['whose']})" + (f"; known: {v['issue']}" if v.get("issue") else ""))
            if record.get("frontier"):
                f = record["frontier"]
                print(f"      past its limit ({', '.join(f'{k} = {x}' for k, x in f['settings'].items())}): {f['status']}, "
                      f"metric {f['metric']}, peak {f['peak_mib']} MiB")
            hosts.evidence_path(out, private, ROOT).write_text(json.dumps(report, indent=1), encoding="utf-8")
    report["git_finished"] = manifest.git(ROOT)
    report["host_state_finished"] = host_state()
    if runtime() == "native":
        report["binaries_finished"] = binaries()
    if prepared:
        # The prepared data must be what it was at the start of the pass, file by file.
        report["prepared"]["changed"] = changed_inputs(prepared["files"])
    if runtime() != "native":
        report["images"] = ns.pinned(ROOT)  # what the cases ran: the job's image IDs
    report["finished_ns"] = time.time_ns()
    report["finished"] = datetime.datetime.now().isoformat(timespec="seconds")
    report["duration_s"] = round((datetime.datetime.now() - started).total_seconds(), 1)
    hosts.evidence_path(out, private, ROOT).write_text(json.dumps(report, indent=1), encoding="utf-8")
    kept = write_compact(out, compact_path)
    if rows:
        from suitekit.schema import Writer
        writer = Writer(rows)
        for row in suite_rows(report, cases):
            writer.write(row)
    bad = not_as_expected(report["records"], getattr(args, "off_route_ok", False))
    # A run of nothing measured nothing (an A/B's side whose binary refused every case).
    if not report["records"]:
        print("no case ran")
        return 1
    # Every case's verdict, the known issues included: an expected limit is still no answer.
    by_verdict: dict[str, set] = {}
    for r in report["records"]:
        v = r.get("verdict", {})
        by_verdict.setdefault(f"{v.get('verdict', '?')} ({v.get('whose', '?')})", set()).add(r["case"])
    for key in sorted(by_verdict, key=lambda k: (k.startswith("ok"), k)):
        names = sorted(by_verdict[key])
        print(f"{key}: {len(names)}" + ("" if key.startswith("ok") else ": " + ", ".join(names)))
    print(f"\n{len(report['records'])} runs of {len(cases)} cases in {report['duration_s'] / 60:.1f} min; "
          f"{len(bad)} not as expected; report: {out}; kept: {kept}")
    return 1 if bad else 0


def drawn(seed: str, *key) -> int:
    """A number drawn from a gate's seed for `key` (the same seed draws the same again)."""
    return int(hashlib.sha256(":".join(map(str, (seed, *key))).encode()).hexdigest()[:16], 16)


def palindrome(sides: list[str], block: int, seed: str | None = None) -> list[tuple[str, int]]:
    """A block's runs of one case: the sides, then the same mirrored (base, main, cand, cand,
    main, base), each side's two runs centred on the same instant whatever their durations. The
    orders form Latin squares: each run of k blocks (k sides; blocks 1..k, k+1..2k, ...) has every
    side open one block and hold each place once, its run 1 at place p and its run 2 at 2k+1-p,
    the square a rotation of the sides. Unseeded, block 1 is the sides as given and each later
    block of the square the next rotation; for two sides that is the old alternation. With a seed,
    each square relabels the sides and orders its rows at random (lks, 20 Oct 2026: an order fixed
    in advance can line up with whatever else repeats on the host).

    The mirror alone cancels a drift linear in time, not a first run's own cost. tf2-gate-1 (20 Oct
    2026, the timed host, M P N N P M in every block, M and P one build): the opener's run 1 was 15.8 %
    slower than its run 2 on olympics q06-text-filter p50 (t 6.5 over 6 blocks), the other places
    symmetric, so P read 7.4 % faster than M. A mirror alternating per pair of blocks kept the
    middle side out of the first place for good, A' in an A-B-B-A and main in the gate: a bias of
    a quarter of the first run's cost. Squares give every side the first place alike, so the gate
    runs a case in whole squares (release_gate.whole_squares()). Each entry: (side, its run 1 or 2)."""
    k = len(sides)
    square, row = divmod(block - 1, k)
    labels, rows = list(sides), list(range(k))
    if seed is not None:
        draw = random.Random(drawn(seed, "square", square))
        draw.shuffle(labels)
        draw.shuffle(rows)
    order = labels[rows[row]:] + labels[:rows[row]]
    return [(s, 1) for s in order] + [(s, 2) for s in order[::-1]]


def fresh_copies(sides: list[dict], into: Path) -> list[dict]:
    """The sides with their binaries copied anew under `into`: new files, read into new page-cache
    pages. lks-aa-20 (20 Oct 2026): a byte-identical copy of one build timed 4.8 % apart from it
    on creaders' read p50 in one session and 1.7 % the other way in the next, consistently in every
    block of the session; the offset belongs to the file's cached instance, and blocks timing the
    same instance share it. A copy per block draws it anew, so it is part of the blocks' variance
    and the blocks are independent units (and a confirmation round doesn't inherit round 1's)."""
    out = []
    for side in sides:
        if not SIDE_NAME.fullmatch(side["name"]):
            raise ValueError(f"a side's name is one path component: {side['name']!r}")
        target = into / side["name"]
        shutil.copytree(side["bin"], target, ignore=shutil.ignore_patterns(".refs", "*.partial-*"))
        perf_lab = target / "release" / "examples" / "perf_lab"
        out.append({**side, "bin": target.as_posix(), "built": side["bin"],
                    "inode": perf_lab.stat().st_ino if perf_lab.is_file() else None})
    return out


@contextlib.contextmanager
def block_copies(sides: list[dict], root: Path | None, block: int):
    """The sides as this block times them: with `root` (fast.py block --fresh-copies), copies
    (fresh_copies()) in a directory made for this block alone under it (mkdtemp, never one that
    was there), written back before timing, and that directory removed after the block, also
    when a copy fails. Nothing else under `root` is touched."""
    if root is None:
        yield sides
        return
    root.mkdir(parents=True, exist_ok=True)
    own = Path(tempfile.mkdtemp(prefix=f"block-{block}-", dir=root))
    try:
        copied = fresh_copies(sides, own)
        if hasattr(os, "sync"):
            os.sync()  # the copies written back now, not during the first case's runs
        yield copied
    finally:
        shutil.rmtree(own, ignore_errors=True)


SIDE_NAME = re.compile(r"[A-Za-z0-9_-]+")


def parse_side(spec: str) -> dict:
    """`NAME:BINDIR:REVISION[:FLAGS]`, FLAGS comma-separated: no-routes, empty-queries,
    timing=watchdog|spawn (the build's CAPABILITIES). NAME is one path component (block's copies
    are made under it)."""
    name, binaries, revision, *rest = spec.split(":", 3)
    if not SIDE_NAME.fullmatch(name):
        sys.exit(f"--side {spec}: the side's name must be letters, digits, - and _ (a path component)")
    flags = set((rest[0] if rest else "").split(",")) - {""}
    timing = next((f.split("=", 1)[1] for f in flags if f.startswith("timing=")), None)
    return {"name": name, "bin": binaries, "revision": revision, "routes": "no-routes" not in flags,
            "empty_queries": "empty-queries" in flags, "timing": timing}


def use_side(side: dict) -> None:
    """The runs that follow are the side's: its binaries (or this block's copy of them), revision
    and perf lab's options."""
    os.environ["NRESE_FAST_BIN"] = side["bin"]
    os.environ["NRESE_FAST_REVISION"] = side["revision"]
    OPTIONS.update(routes=side["routes"], empty_queries=side["empty_queries"], timing=side["timing"])


def clock_grid_ns(seen: list[int] | None = None) -> int | None:
    """The step this host's clock moves in (CLOCK_MONOTONIC, the tools' clock; Rust's Instant on Linux), in whole
    nanoseconds: the largest that 19 in 20 differences between readings (`seen`) are near a multiple of; None for a
    clock that didn't move. Not their common divisor: a clock of 10.02 ns steps reads 61 after 60, and would pass for
    one of 1 ns."""
    if seen is None:
        seen = []
        for i in range(10_000):
            for _ in range(i % 8):  # readings at an even pace would show the pace
                pass
            seen.append(time.monotonic_ns())
    moved = Counter(b - a for a, b in zip(seen, seen[1:]) if b != a)
    if not moved:
        return None

    often = max(moved, key=moved.get)

    def near(apart: int, k: int) -> bool:
        """The step tried is a k-th of the commonest difference, itself a whole nanosecond up to 1 off."""
        times = round(apart * k / often)
        return abs(apart - times * often / k) <= min(1 + times / k, often / k / 4)

    return next((round(often / k) for k in range(1, min(often, 1000) + 1)
                 if sum(n for apart, n in moved.items() if near(apart, k)) >= 0.95 * moved.total()), 1)


def settings(args) -> int:
    """`settings`: what each side's tools say they run with, per case and sweep entry, into --out: a paired look's
    check before its first block (release-gate.sh paired-ready). Nothing is timed and no data read."""
    if runtime() != "native":
        sys.exit("settings is the native runtime's (a release gate's host)")
    import release_gate
    if release_gate.paired.block_state(args.out.parent, 1):
        sys.exit(f"settings: the timing in {args.out.parent} has begun: the settings read before it stay")
    if "attempt" in (side["name"] for side in map(parse_side, args.side)):
        sys.exit("--side attempt: --out names the attempt so; another name")
    cases = select(load_cases(), args)
    OPTIONS.update(prepared=True, settings=True, cpus=pinned_cpus())
    attempt, _ = release_gate.newest_attempt(args.out.parent, "timed")
    out: dict = {"attempt": attempt and attempt["attempt"]}  # whose they are: another attempt's say nothing of this one
    for side in map(parse_side, args.side):
        use_side(side)
        for case in cases:
            expect = ensure_data(case["data"])
            found = measure(case, "settings", 1, expect, {}, data_file(case["data"]))
            out.setdefault(side["name"], {})[case["name"]] = found["settings"]
    hosts.evidence_path(args.out, True, ROOT).write_text(json.dumps(out, indent=1), encoding="utf-8")
    return 0


@hosts.run_snapshot
def block(args) -> int:
    """`block`: one block of a release gate: every case run on every side as a palindrome
    (palindrome()), the runs written as one report per side and run, `pass-<n>-<side>.json`
    (n: the run's place in the block, 6 (block - 1) + 1 ...), each record with its block, layout
    and nanosecond start and end. `--seed`: the orientation and the cases' order drawn from it;
    `--fresh-copies DIR`: every side's binaries timed from a copy made for this block
    (fresh_copies()), removed after it."""
    if runtime() != "native":
        sys.exit("block is the native runtime's (a release gate's host)")
    sides = [parse_side(s) for s in args.side]
    catalog = load_cases()
    cases = select(catalog, args)
    OPTIONS.update(prepared=True)
    MEASURE.clear()
    OPTIONS["measure"], OPTIONS["batch"] = None, getattr(args, "batch", False)
    if args.measure:
        found, OPTIONS["measure"] = load_measure(Path(args.measure))
        MEASURE.update(found)
    OPTIONS["cpus"] = pinned_cpus()
    prepared = prepared_inputs(cases)
    if prepared["errors"]:
        print("\n".join(f"prepared data: {e}" for e in prepared["errors"]), file=sys.stderr)
        return 2
    seed = args.seed
    order = palindrome([s["name"] for s in sides], args.block, seed)
    place = {run: len(order) * (args.block - 1) + i + 1 for i, run in enumerate(order)}
    if seed is not None:
        cases = list(cases)
        random.Random(drawn(seed, "cases", args.block)).shuffle(cases)
    with block_copies(sides, args.fresh_copies, args.block) as timed:
        return timed_block(args, timed, catalog, cases, prepared, order, place, seed, absent_sides(catalog, sides))


def absent_sides(catalog: list[dict], sides: list[dict]) -> dict[tuple[str, str], str]:
    """Each (case, baseline) the block doesn't run, and why (release_gate.declared_absent): the
    catalogue's product gaps and the owner's absences in this tree's policy file."""
    import release_gate
    path = ROOT / release_gate.POLICY_FILE
    policy = release_gate.load_policy(path.read_text(encoding="utf-8")) if path.is_file() else release_gate.NO_POLICY
    return release_gate.declared_absent(catalog, policy, {s["name"]: s["revision"] for s in sides if s["name"] != "cand"},
                                        release_gate.stated_releases())


@hosts.run_snapshot
def timed_block(args, sides: list[dict], catalog: list[dict], cases: list[dict], prepared: dict,
                order: list[tuple[str, int]], place: dict, seed: str | None,
                absent: dict[tuple[str, str], str] | None = None) -> int:
    """The block's runs; a side ABSENT for a case isn't run: its record says so, in its place. A host
    not in its declared state (undeclared_host()) runs none: exit 75, no pass written."""
    from release_gate import round_inputs, stated_releases

    releases = stated_releases()  # never the candidate's: it is held to the case's own `check` alone
    state = host_state()
    if why := undeclared_host(state):
        print(f"block {args.block}: refused, the host is not in its declared state: {why}", file=sys.stderr)
        return 75

    absent = absent or {}
    by_name = {s["name"]: s for s in sides}
    started = time.time_ns()
    machine = manifest.machine(runtime())
    timing_inputs = round_inputs(os.environ.get("GATE_HOST") or machine.get("fleet_host") or machine["host"])
    private = hosts.private_run(machine) or timing_inputs["overlay"] is not None
    paths = {(name, run): hosts.evidence_path(args.out / f"pass-{place[(name, run)]}-{name}.json", private, ROOT)
             for name, run in order}
    common = {"started": datetime.datetime.now().isoformat(timespec="seconds"), "git": manifest.git(ROOT),
              "machine": machine, "timing_inputs": timing_inputs, "runtime": runtime(), "reps": 1, "block": args.block,
              "layout": args.layout, "planned_cases": [c["name"] for c in cases], "seed": seed,
              "orientation": [name for name, run in order if run == 1],
              "case_manifest": case_manifest(catalog), "host_state": state, "clock_grid_ns": clock_grid_ns(),
              "prepared": {"manifest_sha256": prepared["sha256"], "files": len(prepared["files"])}}
    reports = {}
    for name, run in order:
        use_side(by_name[name])
        reports[(name, run)] = {**common, "label": f"gate-{place[(name, run)]}-{name}", "side": name, "run": run,
                                "options": dict(OPTIONS), "binaries": binaries(), "records": [],
                                "instance": {k: by_name[name].get(k) for k in ("built", "inode")}}
    args.out.mkdir(parents=True, exist_ok=True)
    # One watch over the block, whoever runs it (the gate, abba, a set's job), stopped before the
    # reports are written: its reading is every pass's `watch`. release-gate.sh refuses a harness
    # whose fast.py lacks the next line.
    with watched("block") as watch:
        for case in cases:
            for name, run in order:
                use_side(by_name[name])
                t0 = time.monotonic()
                start_ns = time.time_ns()
                if why := absent.get((case["name"], name)):
                    record = {"case": case["name"], "rep": 1, "status": "absent", "notes": [why], "checks": [],
                              "routes": [], "samples": {}, "metric": None, "expected_outcome": "absent",
                              "verdict": {"verdict": "absent", "whose": "-"}}
                else:
                    try:
                        held = cases_registry.held_to(case, releases.get(name))
                        record = run_case(held, f"gate-{args.block}-{name}", 1)
                        if held is not case:
                            record["held_to"] = releases[name]
                    except Exception as error:  # a case that breaks mustn't stop the block
                        record = {"case": case["name"], "rep": 1, "status": "failed", "notes": [str(error)[:300]],
                                  "checks": [], "routes": [], "samples": {}, "metric": None,
                                  "expected_outcome": case.get("outcome", "ok")}
                    record["verdict"] = verdict(case, record)
                record["series_units"] = SERIES_UNITS
                record["case_s"] = round(time.monotonic() - t0 - record.get("slot_wait_s", 0.0), 1)
                record["inputs"] = case_inputs(case)  # the frozen bytes it loaded (compare.input_check)
                record.update(started_ns=start_ns, finished_ns=time.time_ns(), block=args.block, layout=args.layout,
                              side=name, run=run)
                reports[(name, run)]["records"].append(record)
                print(f"block {args.block} {case['name']:<24} {name:<5} {run} {record['status']:<13} "
                      f"{record['case_s']:>6.1f} s", flush=True)
        # The cases the gate names (GATE_REVERSED) once more per side, after every row's run, their sweep entries
        # reversed: kept beside the pass's records, never one of them (release_gate.py sweep_orders()).
        named = set(filter(None, os.environ.get(REVERSED, "").split(",")))
        for case in (c for c in cases if c["name"] in named):
            for name in [n for n, run in order if run == 1]:
                start_ns = time.time_ns()
                if len(case.get("sweep", [[]])) < 2:
                    record = {"case": case["name"], "status": "not run", "notes": ["one sweep entry: nothing to reverse"]}
                elif why := absent.get((case["name"], name)):
                    record = {"case": case["name"], "status": "absent", "notes": [why]}
                else:
                    use_side(by_name[name])
                    try:
                        record = run_case(cases_registry.held_to(case, releases.get(name)),
                                          f"gate-{args.block}-{name}-reversed", 1, sweep_order="reversed")
                    except Exception as error:  # beside the rows: it mustn't stop the block
                        record = {"case": case["name"], "status": "failed", "notes": [str(error)[:300]]}
                record.update(order="reversed", started_ns=start_ns, finished_ns=time.time_ns(), side=name)
                reports[(name, 1)].setdefault("beside", []).append(record)
                print(f"block {args.block} {case['name']:<24} {name:<5} reversed {record['status']}", flush=True)
    finished ={"git_finished": manifest.git(ROOT), "host_state_finished": host_state(), "watch": watch}
    if os.environ.get("NRESE_QUIET_STATE"):
        # The gate's retry reads the block's verdict beside its passes (release-gate.sh block).
        state, sidecar = Path(os.environ["NRESE_QUIET_STATE"]), args.out / f"quiet-block-{args.block}"
        hosts.evidence_path(sidecar.with_suffix(".json"), private, ROOT).write_text(json.dumps(watch), encoding="utf-8")
        if (state / "watch.log").is_file():
            shutil.copyfile(state / "watch.log", hosts.evidence_path(sidecar.with_suffix(".log"), private, ROOT))
    changed = changed_inputs(prepared["files"])
    bad = 0
    for (name, run), report in reports.items():
        use_side(by_name[name])
        records = report["records"]
        report.update(finished, binaries_finished=binaries(), finished=datetime.datetime.now().isoformat(timespec="seconds"),
                      started_ns=min((r["started_ns"] for r in records), default=started),
                      finished_ns=max((r["finished_ns"] for r in records), default=time.time_ns()))
        report["prepared"] = {**report["prepared"], "changed": changed}
        hosts.evidence_path(paths[(name, run)], private, ROOT).write_text(json.dumps(report, indent=1), encoding="utf-8")
        bad += len(not_as_expected(records))
    print(f"block {args.block}: {len(cases)} cases x {len(order)} runs, layout {args.layout}; {bad} runs not as expected; "
          f"watch {watch.get('verdict')}")
    return 1 if bad else 0


# --- what is kept ----------------------------------------------------------------------------



def write_compact(full: Path, target: Path) -> Path:
    """The compact record of a full report, for the repository: the run's commit, machine
    and configuration; per case and repetition its status, checks, routes, counters, metric,
    peaks and time, and each series as KEPT_POINTS order statistics (for compare's bootstrap);
    and where the full report is, with its hash."""
    data = full.read_bytes()
    report = json.loads(data)
    private = hosts.private_run(report.get("machine") or {})
    home = Path.home()
    where = f"~/{full.relative_to(home).as_posix()}" if full.is_relative_to(home) else full.as_posix()
    keep = unnamed({k: v for k, v in report.items() if k != "records"})
    keep["full_report"] = {"path": where, "host": (report.get("machine") or {}).get("host"), "bytes": len(data),
                           "sha256": hashlib.sha256(data).hexdigest()}
    keep["records"] = [compact_record(r) for r in report["records"]]
    hosts.evidence_path(target, private, ROOT).write_text(json.dumps(keep, indent=1), encoding="utf-8")
    return hosts.evidence_path(target, private, ROOT)


def unnamed(kept: dict) -> dict:
    """`kept` without the names its watch gives of what else ran: other people's work, never the repository's."""
    return {**kept, "watch": {k: v for k, v in kept["watch"].items() if k != "disturbers"}} if kept.get("watch") else kept


def compact_record(r: dict) -> dict:
    """A record without its raw result, long check values shortened, its series thinned."""
    def short(c: dict) -> dict:
        got = c.get("got")
        if len(json.dumps(got)) > 160:
            got = f"<{type(got).__name__} of {len(got) if hasattr(got, '__len__') else '?'}>"
        return {**c, "got": got}
    out = unnamed({k: v for k, v in r.items() if k not in ("result", "samples", "checks", "routes")})
    out["checks"] = [short(c) for c in r.get("checks", [])]
    out["routes"] = [short(c) for c in r.get("routes", [])]
    out["samples"] = {k: thin(sorted(v for v in vs if v is not None), KEPT_POINTS)
                      for k, vs in (r.get("samples") or {}).items()}
    return out


def compare(args) -> int:
    """`compare BASE NEW`: the one compare (benches/suite/suitekit/compare.py) on two reports."""
    min_ms = getattr(args, "min_ms", 2.0)
    if not math.isfinite(min_ms) or min_ms < 0:
        raise ValueError("--min-ms must be finite and nonnegative")
    return compare_reports(load_report(Path(args.base)), load_report(Path(args.new)), min_ms,
                           getattr(args, "allow_host_change", False))


# --- list, clean -----------------------------------------------------------------------------

def list_cases(args) -> int:
    for c in select(load_cases(), args):
        systems = ", ".join(c.get("systems", [])) or "NRESE only"
        turf = f"  [home turf: {c['home_turf']}]" if c.get("home_turf") else ""
        print(f"{c['name']:<24} {c['area']:<12} {c['semantics']:<10} {systems}{turf}")
    return 0


TURF = {"qlever": "QLever", "oxigraph": "Oxigraph", "virtuoso": "Virtuoso", "jena": "Jena", "rdf4j": "RDF4J",
        "nemo": "Nemo", "glog-vlog": "GLog/VLog (no runner: Nemo stands in)", "elk": "ELK", "konclude": "Konclude",
        "hermit": "HermiT", "openllet": "Openllet"}
MARKERS = ("<!-- fast-cases:start (fast.py table --write) -->", "<!-- fast-cases:end -->")


def table(args) -> int:
    """The cases as CATALOG.md's table: semantics, comparators and home turf per case, and
    each case's time and peak in a baseline (`--baseline`)."""
    cases = load_cases()
    times: dict[str, tuple] = {}
    if args.baseline:
        report = json.loads(Path(args.baseline).read_text(encoding="utf-8"))
        for r in report["records"]:
            times.setdefault(r["case"], (r.get("case_s"), r.get("peak_mib"), r.get("status")))
    lines = ["| Case | Area | NRESE runs | Comparators (system: semantics) | Home turf of | Measures |"
             + (" Case s, peak MiB |" if times else ""),
             "|---|---|---|---|---|---|" + ("---|" if times else "")]
    for c in cases:
        hangs = c.get("hangs") or {}
        systems = ", ".join(f"{s.split(':')[0]}: {s.split(':')[1]}" + (" (hangs)" if s in hangs else "")
                            for s in c.get("systems", [])) or "none: NRESE's own column"
        turf = TURF.get(c.get("home_turf", ""), c.get("home_turf", ""))
        row = f"| `{c['name']}` | {c['area']} | {c['semantics']} | {systems} | {turf} | {c['what']} |"
        if times:
            s_, peak, status = times.get(c["name"], (None, None, None))
            note = "" if status in (None, "ok", c.get("outcome")) else f" ({status})"
            row += f" {s_ if s_ is not None else '-'}, {peak or '-'}{note} |"
        lines.append(row)
    text = "\n".join(lines)
    if not args.write:
        print(text)
        return 0
    path = ROOT / "benches" / "CATALOG.md"
    catalog = path.read_text(encoding="utf-8")
    start, end = catalog.index(MARKERS[0]) + len(MARKERS[0]), catalog.index(MARKERS[1])
    hosts.evidence_path(path, bool(args.baseline and hosts.private_run(report.get("machine") or {}))).write_text(
        catalog[:start] + "\n" + text + "\n" + catalog[end:], encoding="utf-8")
    print(f"wrote {len(cases)} cases into {path.relative_to(ROOT)}")
    return 0


def clean(args) -> int:
    """This checkout's scratch and its containers; with `--build` its build volume too (a job's
    cleanup: what carries its namespace and checkout, nothing else, ns.clean); the fast data
    volume only with `--data`, by hand, and never while a container uses it: it is shared by
    every job on the host and holds copies of the verified inputs besides the generated data."""
    if runtime() == "native":
        shutil.rmtree(SCRATCH, ignore_errors=True)
        files(f"rm -rf '{VOLUME_SCRATCH}'")
        print(f"removed {SCRATCH} and {VOLUME_SCRATCH}")
        if args.data:
            shutil.rmtree(FAST_DATA, ignore_errors=True)
            print(f"removed the generated data {FAST_DATA}")
        return 0
    files(f"rm -rf '{VOLUME_SCRATCH}'")
    removed = [] if not args.build else ns.clean(ROOT, OWNER, run=docker)
    shutil.rmtree(SCRATCH, ignore_errors=True)
    print(f"removed {SCRATCH} and {VOLUME_SCRATCH}" + (f"; this checkout's {', '.join(removed)}" if removed else ""))
    if not args.data:
        print(f"kept the volume {data_volume()} (shared; `clean --data` removes it)")
        return 0
    users = docker(["ps", "-a", "--filter", f"volume={data_volume()}", "--format", "{{.Names}}"]).stdout.split()
    if users:
        print(f"kept the volume {data_volume()}: in use by {', '.join(users)}")
        return 1
    done = docker(ns.volume("rm", data_volume()))
    print(f"removed the volume {data_volume()}" if done.returncode == 0 else f"volume {data_volume()}: {done.stderr.strip()}")
    return done.returncode


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="command", required=True)
    for name in ("list", "run", "compete", "prepare"):
        s = sub.add_parser(name)
        s.add_argument("--cases")
        s.add_argument("--areas")
        if name == "run":
            s.add_argument("--reps", type=int, default=2)
            s.add_argument("--label")
            s.add_argument("--out")
            s.add_argument("--rows", metavar="CSV",
                           help="also the records as the suite's result rows, appended to CSV (a catalogued "
                                "workload's kit step: suitekit/workloads.py catalogued)")
            s.add_argument("--off-route-ok", action="store_true",
                           help="an A/B's base: a case off its expected route (an operator the base "
                                "hasn't) is a measured run, not a failure; failed, wrong or missing "
                                "runs still are")
            s.add_argument("--prepared", action="store_true",
                           help="a gate's pass: the data `prepare` made, nothing generated, checked before and after")
            s.add_argument("--no-routes", action="store_true",
                           help="a perf lab without --routes (main's): route checks and the values only it "
                                "reports are unchecked (ok null), never failed")
            s.add_argument("--empty-queries", action="store_true",
                           help="a perf lab that requires --queries (main's): an empty directory where a case has none")
            s.add_argument("--measure", metavar="TOML",
                           help="the release gate's measurement per case (benches/fast/measure.toml: runs, "
                                "warm-ups, repetitions), for every side alike")
            s.add_argument("--timing", choices=("watchdog", "spawn"),
                           help="how this perf lab's timed window is kept (its build's CAPABILITIES): "
                                "the gate refuses sides timed differently")
            s.add_argument("--batch", action="store_true",
                           help="with --measure: its batched timing (perf_lab --batch), when every side's "
                                "perf lab has it")
        if name == "compete":
            s.add_argument("--systems")
            s.add_argument("--runs", type=int, default=1)
            s.add_argument("--licensed", action="store_true",
                           help="also the licensed systems (results stay in benches/fast/results)")
            s.add_argument("--counts-only", action="store_true",
                           help="the printer's verdicts for the rewritten comparators only: rows against "
                                "NRESE's, no timings, no slot")
    s = sub.add_parser("block", help="one block of a release gate: every case on every side, as a palindrome")
    s.add_argument("--cases")
    s.add_argument("--areas")
    s.add_argument("--side", action="append", required=True, metavar="NAME:BINDIR:REVISION[:FLAGS]",
                   help="a side, in order (base, main, cand); FLAGS: no-routes, empty-queries, timing=...")
    s.add_argument("--block", type=int, required=True)
    s.add_argument("--layout", type=int, default=1)
    s.add_argument("--measure", metavar="TOML")
    s.add_argument("--batch", action="store_true")
    s.add_argument("--seed", help="the gate's: each square of blocks' orders and the cases' order drawn from it")
    s.add_argument("--fresh-copies", type=Path, metavar="DIR",
                   help="time every side from a copy of its binaries made for this block under DIR")
    s.add_argument("--out", type=Path, required=True, help="the directory the side-runs' reports go to")
    s = sub.add_parser("settings", help="the settings each side's tools run a case with, printed before any data is read")
    s.add_argument("--cases")
    s.add_argument("--areas")
    s.add_argument("--side", action="append", required=True, metavar="NAME:BINDIR:REVISION[:FLAGS]")
    s.add_argument("--out", type=Path, required=True)
    h = sub.add_parser("host-check", help="the host's state against its declaration, for a timed job's record; "
                                            "exit 75 when the host isn't in its declared state")
    h.add_argument("--out", type=Path, help="the file the state goes to (else printed)")
    t = sub.add_parser("table")
    t.add_argument("--baseline", help="a run's report, for each case's time and peak")
    t.add_argument("--write", action="store_true", help="into benches/CATALOG.md between its markers")
    sub.add_parser("build")
    k = sub.add_parser("clean")
    k.add_argument("--data", action="store_true",
                   help="also the shared fast data volume, by hand (refused while a container uses it)")
    k.add_argument("--build", action="store_true",
                   help="also this checkout's containers and build volume (a job's cleanup: never another's)")
    c = sub.add_parser("compare")
    c.add_argument("base")
    c.add_argument("new")
    c.add_argument("--min-ms", type=float, default=2.0,
                   help="absolute latency floor in ms (default 2); explicitly lower for microcase comparisons")
    c.add_argument("--allow-host-change", action="store_true",
                   help="compare runs of different hosts or host configurations anyway, flagged")
    args = p.parse_args()
    if args.command == "compete":
        from compete import compete
        return compete(args)
    return {"list": list_cases, "build": build, "run": run, "compare": compare, "clean": clean,
            "table": table, "prepare": prepare, "block": block, "settings": settings, "host-check": host_check}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
