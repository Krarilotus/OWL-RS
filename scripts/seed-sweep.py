#!/usr/bin/env python3
"""A seed sweep of the seeded random and fuzz tests (scripts/lib/fuzz-targets.txt, the one list): every target's
seeded tests once per seed (NRESE_FUZZ_SEED), seed after seed, in the working tree it runs in
(a queue job's checkout). A problem-finder: untimed, resumable, a chunk at a time.

    python scripts/seed-sweep.py [--targets FILE] build
    python scripts/seed-sweep.py run OUT [--seeds 1-100000] [--first 52580,...] [--budget-min 27]
    python scripts/seed-sweep.py verdict OUT [--seeds 1-100000] [--first 52580,...]

`build` compiles every target's tests (release with debug assertions and overflow checks:
release speed, the checks a debug build has). Each test run sits under its target's own memory
cap (a line's `memory_mib=N` in the list, else --memory-mib, 4000) through scripts/capped-chunk.py;
a run that reaches it is CAP-REACHED, the sweep's setting, never counted as a finding. A chunk's
own cap must hold the largest target's (`run` says which). `run` writes OUT/results.tsv (seed, target,
status, seconds, cap, cargo's result lines) as it goes and a failure's whole output to OUT/failures/.
A run that exits 0 having run no test (its filters matched none) is NO-TESTS, never ok: it proves
nothing, and like a failed build it is the sweep's problem, not a finding, and runs again. A test the
budget stopped is INTERRUPTED (capped-chunk's exit 75), never ok. On resume a seed whose
latest row stands is skipped: ok, FAILED, or CAP-REACHED at the target's current cap; an
INTERRUPTED or BUILD-FAILED run, or a cap reached below a raised memory_mib, runs again. No
new seed starts past the budget. A failure is data, never the chunk's end: the chunk exits 0
and says FAILED with the seed, and every chunk's summary counts the sweep's findings so far,
the earlier chunks' included (the queue goes on with the sweep). A sweep's job ends with `verdict`
on each chunk: red for a finding or a seed not passed (18 Nov 2026: six failing seeds ended done).

The list (`--targets`, before the command; the default scripts/lib/fuzz-targets.txt) is a target list,
`crate:target:filter[ memory_mib=N]` a line, read by its one parser (scripts/lib/target_list.py), which
refuses a malformed line before anything runs. A TOML manifest (`[[target]]`, the sweep's format before
2 Dec 2026) is no longer read: write its targets as such lines. Before the first seed, each line must select a
test its harness runs (its `--list`, less `--list --ignored`). `run` records what it selects in
OUT/selection.txt, each line with the tests it resolves to, and refuses a directory swept under another
selection (a line, or a test a line now matches, added or gone), or one with results and no record (a row says
a seed passed a target, not which tests it ran); `verdict` is red for both. A sweep runs on a checkout nothing
else edits, with an output directory of its own.

A failure found on a host under diagnosis (hosts.toml [[host.<key>.unstable]], the development machine since
12 Oct 2026) is reproduced on another host before anyone acts on it.
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENV = {"CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS": "true", "CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS": "true"}
sys.path.insert(0, str(ROOT / "scripts" / "lib"))
import target_list  # noqa: E402  (the list's one parser)


def targets(path: Path) -> list[dict]:
    """The list's tests by target, in its order: crate, `lib` or `test`, the filters, and `memory_mib` (the
    largest a line of the target gives) when one does. The grammar and its refusals: scripts/lib/target_list.py
    (a refused list stops the sweep before anything runs)."""
    try:
        run, _ = target_list.read(path)
    except target_list.Refused as refused:
        raise SystemExit(str(refused)) from None
    out: dict[tuple[str, str], dict] = {}
    for line in run:
        t = out.setdefault((line.crate, line.target), {
            "crate": line.crate, "filters": [], **({"lib": True} if line.target == "lib" else {"test": line.target})})
        t["filters"].append(line.filter)
        if line.memory_mib:
            t["memory_mib"] = max(t.get("memory_mib", 0), line.memory_mib)
    return list(out.values())


def name(t: dict) -> str:
    return f"{t['crate']}:{'lib' if t.get('lib') else t['test']}"


def selection(names: dict[str, list[str]]) -> str:
    """What a sweep runs, as its OUT/selection.txt records it: each line and the tests it resolves to in the
    compiled inventory (resolved()), `crate:target:filter = test test`, one a line, sorted. The filter's text
    alone isn't enough: a prefix that matches one more test in a newer checkout is another selection."""
    return "".join(f"{line} = {' '.join(tests)}\n" for line, tests in sorted(names.items()))


def receipt(out: Path, want: str, record: bool) -> str | None:
    """Why OUT's results can't stand for this selection (WANT, selection()), or None. A row says a seed passed a
    target, not which tests it ran: rows made under another selection (a target that gained a line or a test
    since) would credit tests that never ran that seed. RECORD: a new directory records this selection, whole
    (written aside, then linked into place, which fails where a record is there): of two sweeps starting on one
    directory, the first to record decides and the other compares against it; neither sees half a record."""
    path, results = out / "selection.txt", out / "results.tsv"
    if record and not path.exists() and not (results.exists() and results.read_text(encoding="utf-8").strip()):
        aside = out / f".selection.{os.getpid()}"  # this process's own
        try:
            with open(aside, "w", encoding="utf-8", newline="\n") as recorded:
                recorded.write(want)
            try:
                os.link(aside, path)
                return None
            except FileExistsError:
                pass  # another sweep recorded first: its record decides, below
        finally:
            aside.unlink(missing_ok=True)
    if path.exists():
        have = path.read_text(encoding="utf-8")
        if have == want:
            return None
        added = sorted(set(want.splitlines()) - set(have.splitlines()))
        gone = sorted(set(have.splitlines()) - set(want.splitlines()))
        return (f"{out} was swept under another selection (now added: {', '.join(added) or 'none'}; gone: "
                f"{', '.join(gone) or 'none'}): its results stand for that one only; start a new directory")
    if results.exists() and results.read_text(encoding="utf-8").strip():
        return (f"{out} holds results with no record of what they ran (made before the sweep recorded its "
                f"selection): start a new directory")
    return None


def inventory(t: dict) -> tuple[str, str]:
    """A target's harness's own lists: every test it has (`--list`) and the ignored ones (`--list --ignored`)."""
    env = {**os.environ, **ENV}
    lists = []
    for flags in ([], ["--ignored"]):
        done = subprocess.run(cargo(t, ["--", "--list", *flags]), env=env, cwd=Path.cwd(), capture_output=True,
                              text=True, encoding="utf-8", errors="replace")
        if done.returncode:
            raise SystemExit(f"{name(t)}: can't list its tests (exit {done.returncode}):\n{done.stderr[-2000:]}")
        lists.append(done.stdout)
    return lists[0], lists[1]


def resolved(ts: list[dict]) -> tuple[dict[str, list[str]], list[str]]:
    """Each line's tests its harness runs (listed, not ignored, the path holding its filter), by each target's
    compiled inventory, and the lines that select none (none listed, or each ignored or left out of the build:
    scripts/lib/target_list.py runnable)."""
    lines, tests = [], {}
    for t in ts:
        target = "lib" if t.get("lib") else t["test"]
        own = [target_list.Line(t["crate"], target, f, None, 0) for f in t["filters"]]
        lines += own
        listed, ignored = inventory(t)
        tests[own[0].binary] = target_list.libtest_tests(listed) - target_list.libtest_tests(ignored)
    names = {str(line): sorted(test for test in tests[line.binary] if line.filter in test) for line in lines}
    return names, target_list.runnable(lines, tests)


CAP_REACHED = 86  # scripts/capped-chunk.py's exit status at its memory cap
BUDGET_ENDED = 75  # and when its time budget stopped the test (not done, run again)


def capped(t: dict, extra: list[str], default_mib: int, budget_min: float) -> list[str]:
    """A target's test run under its own memory cap (14 Oct 2026: tableau_fuzz's seed 600026
    needs 6 GB; the sweep's 4 GiB ended it, and every answer was right)."""
    return [sys.executable, str(ROOT / "scripts" / "capped-chunk.py"), "--memory-mib",
            str(t.get("memory_mib", default_mib)), "--budget-min", f"{max(budget_min, 1):g}", "--", *cargo(t, extra)]


def status_of(returncode: int, stderr: str) -> str:
    """ok, FAILED(code) (a finding), or the sweep's own problems, never counted as findings:
    BUILD-FAILED (13 Oct 2026: nrese-server's test binary under the memory cap), CAP-REACHED
    and INTERRUPTED (the budget stopped the test: no answer yet)."""
    if returncode == 0:
        return "ok"
    if returncode == BUDGET_ENDED:
        return "INTERRUPTED"
    if "could not compile" in stderr or "process didn't exit successfully" in stderr.split("Running")[0]:
        return "BUILD-FAILED"
    if returncode == CAP_REACHED:
        return "CAP-REACHED"
    return f"FAILED({returncode})"


# cargo's line for each test binary it ran: how many tests passed and failed.
RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed;.*$", re.M)


def tests_ran(stdout: str) -> tuple[int, str]:
    """How many tests a run ran (passed and failed, over cargo's result lines), and those lines."""
    lines = list(RESULT.finditer(stdout))
    return sum(int(m[1]) + int(m[2]) for m in lines), " | ".join(m[0].strip() for m in lines)


def final(status: str, cap_then: str, cap_now: int) -> bool:
    """Whether a recorded run stands: ok and findings do; a cap reached stands at the same cap
    (raising the target's memory_mib runs it again); an interrupted run or a failed build
    doesn't."""
    if status == "ok" or status.startswith("FAILED("):
        return True
    return status == "CAP-REACHED" and cap_then == str(cap_now)


def recorded(results: Path) -> dict[tuple[str, str], list[str]]:
    """(seed, target) -> its latest row of results.tsv."""
    latest = {}
    if results.exists():
        for line in results.read_text(encoding="utf-8").splitlines():
            parts = line.split("\t")
            if len(parts) >= 3:
                latest[(parts[0], parts[1])] = parts
    return latest


def summary(results: Path) -> str:
    """Every finding in the table, from this chunk and the chunks before it."""
    found = sorted(((int(seed), target) for (seed, target), row in recorded(results).items()
                    if row[2].startswith("FAILED(")), key=lambda f: f)
    if not found:
        return "0 failures in the sweep so far"
    shown = ", ".join(f"seed {seed} {target}" for seed, target in found[:20])
    return f"{len(found)} failure{'s' if len(found) > 1 else ''} in the sweep so far: {shown}" + \
        (" ..." if len(found) > 20 else "")


def cargo(t: dict, extra: list[str]) -> list[str]:
    selector = ["--lib"] if t.get("lib") else ["--test", t["test"]]
    return ["cargo", "test", "--release", "--locked", "-p", t["crate"], *selector, *extra]


def seeds(spec: str, first: str) -> list[int]:
    out = [int(s) for s in first.split(",") if s]
    low, _, high = spec.partition("-")
    out += [s for s in range(int(low), int(high or low) + 1) if s not in out]
    return out


def build(args) -> int:
    env = {**os.environ, **ENV}
    failed = 0
    for t in targets(args.targets):
        done = subprocess.run(cargo(t, ["--no-run"]), env=env, cwd=Path.cwd())
        print(f"build {name(t)}: exit {done.returncode}", flush=True)
        failed += done.returncode != 0
    return 1 if failed else 0


def run(args) -> int:
    out = Path(args.out)
    (out / "failures").mkdir(parents=True, exist_ok=True)
    results = out / "results.tsv"
    ts = targets(args.targets)
    names, unrunnable = resolved(ts)
    refused = "; ".join(unrunnable) or receipt(out, selection(names), record=True)
    if refused:
        print(f"no seed runs: {refused}", flush=True)
        return 2
    latest = recorded(results)
    deadline = time.monotonic() + args.budget_min * 60
    found = 0
    largest = max(t.get("memory_mib", args.memory_mib) for t in ts)
    print(f"each test under its target's cap; the largest is {largest} MiB: the chunk's own cap must hold it",
          flush=True)
    for seed in seeds(args.seeds, args.first):
        for t in ts:
            cap = t.get("memory_mib", args.memory_mib)
            row = latest.get((str(seed), name(t)))
            if row and final(row[2], row[4] if len(row) > 4 else "", cap):
                continue
            if time.monotonic() > deadline:
                print(f"budget used: stopped before seed {seed} {name(t)}; {found} failures in this chunk; "
                      f"{summary(results)}; the next chunk resumes", flush=True)
                return 0
            env = {**os.environ, **ENV, "NRESE_FUZZ_SEED": str(seed)}
            started = time.monotonic()
            remaining = (deadline - time.monotonic()) / 60
            r = subprocess.run(capped(t, ["--", *t["filters"]], args.memory_mib, remaining + 5), env=env,
                               cwd=Path.cwd(), capture_output=True, text=True, encoding="utf-8", errors="replace")
            seconds = time.monotonic() - started
            status = status_of(r.returncode, r.stderr)
            ran, lines = tests_ran(r.stdout)
            if status == "ok" and not ran:
                status = "NO-TESTS"
            with open(results, "a", encoding="utf-8", newline="\n") as f:
                f.write(f"{seed}\t{name(t)}\t{status}\t{seconds:.1f}\t{cap}\t{lines}\n")
            if status in ("BUILD-FAILED", "CAP-REACHED", "INTERRUPTED", "NO-TESTS"):
                log = out / "failures" / f"{name(t).replace(':', '-')}-{seed}-{status.lower()}.log"
                log.write_text(r.stdout + "\n" + r.stderr, encoding="utf-8")
                why = {"BUILD-FAILED": "the sweep's build",
                       "NO-TESTS": "no test ran: its filters match none, so this seed proves nothing",
                       "INTERRUPTED": "the budget stopped it; the next chunk runs it again",
                       "CAP-REACHED": f"the target's memory cap ({cap} MiB): raise its memory_mib"}[status]
                print(f"{status}: {name(t)} at seed {seed} ({log.name}): {why}, not a finding", flush=True)
            elif r.returncode != 0:
                found += 1
                log = out / "failures" / f"{name(t).replace(':', '-')}-{seed}.log"
                log.write_text(f"NRESE_FUZZ_SEED={seed} {' '.join(cargo(t, ['--', *t['filters']]))}\n\n"
                               + r.stdout + "\n" + r.stderr, encoding="utf-8")
                print(f"FAILED: seed {seed} {name(t)} ({log.name}): reproduce on another host before acting",
                      flush=True)
    print(f"every seed of the range done; {found} failures in this chunk; {summary(results)}", flush=True)
    return 0


def verdict(args) -> int:
    """Red (1) for a finding, for a seed and target whose latest row doesn't stand as a pass (never run,
    interrupted, unbuilt, no test, a cap below the target's), or for no seed or no target to judge."""
    chosen, ts = seeds(args.seeds, args.first), targets(args.targets)
    latest, red = recorded(Path(args.out) / "results.tsv"), [] if chosen and ts else ["no seed or no target"]
    names, unrunnable = resolved(ts) if ts else ({}, [])
    if problem := "; ".join(unrunnable) or receipt(Path(args.out), selection(names), record=False):
        red.append(problem)
        chosen = []
    for seed in chosen:
        for t in ts:
            row = latest.get((str(seed), name(t)), ["", "", "not run"])
            cap = row[4] if len(row) > 4 else ""
            if row[2].startswith("FAILED(") or not final(row[2], cap, t.get("memory_mib", args.memory_mib)):
                red.append(f"seed {seed} {name(t)}: {row[2]}")
    print("; ".join(red) if red else "every seed and target passed", flush=True)
    return 1 if red else 0


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--targets", type=Path, default=ROOT / "scripts" / "lib" / "fuzz-targets.txt")
    sub = p.add_subparsers(dest="command", required=True)
    sub.add_parser("build")
    r = sub.add_parser("run")
    for q in (r, sub.add_parser("verdict")):
        q.add_argument("out")
        q.add_argument("--seeds", default="1-100000")
        q.add_argument("--first", default="", help="seeds to run before the range, comma-separated")
        q.add_argument("--memory-mib", type=int, default=4000, help="a target's cap unless it sets memory_mib")
    r.add_argument("--budget-min", type=float, default=27)
    args = p.parse_args()
    return {"build": build, "run": run, "verdict": verdict}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
