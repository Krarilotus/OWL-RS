"""The report of an instruction count (benches/count/README.md): five rows, whatever the job brought.

    python benches/count/report.py plan           RUN CASE CALLS, one process a line (job.sh)
    fleet results JOB --json | python benches/count/report.py report JOB

A case's work is the median of its runs at the larger number of calls less the median at the
smaller, each run a process of its own. Its spread is the two sizes' ranges without their highest
and lowest run, over that work: some of the engine's hash tables are seeded per process, and an
unlucky seed costs a run up to 2 %.
"""
from __future__ import annotations

import json
import statistics
import sys
from pathlib import Path

# Each case's two numbers of calls. A classification is kept by the store, so it is one call or none.
CASES = {"commit": (30, 60), "request": (60, 120), "rebuild": (50, 100), "classify-horn": (0, 1), "classify-tableau": (0, 1)}
RUNS = 5
THRESHOLD = 0.0025
# Both classifications search, and equal runs of them differ more: how far, over 15 runs, their rows say.
SEARCH_THRESHOLD = 0.01
SEARCH = {"classify-horn": "equal runs differ by up to 0.8 %", "classify-tableau": "equal runs differ by up to 1.3 %"}
HEAD = """\
**Instruction counts. This report decides nothing.** It can't see time, memory, input and output, or waiting; a quiet report is
no "no loss". It counts instructions of five store cases, one thread each, and nothing outside them."""


def plan() -> list[str]:
    return [f"{run} {case} {calls}" for run in range(1, RUNS + 1) for case, sizes in CASES.items() for calls in sizes]


def work(counts: list[list[str]], side: str, case: str) -> tuple[int, float, list[str]] | str:
    """The case's work and spread at SIDE with its answers, or why there is none."""
    medians, ranges, answers = [], [], []
    for calls in CASES[case]:
        rows = [r for r in counts if r[:3] == [side, case, str(calls)]]
        if sorted(r[3] for r in rows) != [str(n) for n in range(1, RUNS + 1)]:
            return f"{side} has {len(rows)} runs of {calls} calls, not {RUNS}"
        failed = [r for r in rows if r[5] != "0" or int(r[4]) <= 0 or not r[6]]
        if failed:
            return f"{side}, {calls} calls, run {failed[0][3]}: exit {failed[0][5]}, {failed[0][4]} instructions"
        if len({r[6] for r in rows}) != 1:
            return f"{side}, {calls} calls: runs answered differently"
        values = sorted(int(r[4]) for r in rows)
        medians.append(statistics.median(values))
        ranges.append(values[-2] - values[1])
        answers.append(rows[0][6])
    done = medians[1] - medians[0]
    if done <= 0:
        return f"{side} counts no more for more calls"
    return done, sum(ranges) / done, answers


def row(counts: list[list[str]], case: str) -> tuple[bool, str]:
    """Whether the case was compared, and what its row says."""
    sides = {side: work(counts, side, case) for side in ("before", "after")}
    missing = [why for why in sides.values() if isinstance(why, str)]
    if missing:
        return False, f"no count: {'; '.join(missing)}"
    (old, old_spread, old_answers), (new, new_spread, new_answers) = sides["before"], sides["after"]
    if old_answers != new_answers:
        return False, f"not comparable: the sides answer differently ({old_answers[1]}; {new_answers[1]})"
    step, spread = new / old - 1, old_spread + new_spread
    threshold = SEARCH_THRESHOLD if case in SEARCH else THRESHOLD
    label = "within the spread" if abs(step) <= spread else "below the threshold" if abs(step) <= threshold else "**a step**"
    said = f"{label}: {100 * step:+.2f} % (spread {100 * spread:.2f} %, {old / 1e6:,.0f} M to {new / 1e6:,.0f} M)"
    return True, said + (f"; threshold {100 * threshold:g} %: {SEARCH[case]}" if case in SEARCH else "")


def lines(path: Path) -> list[str]:
    return path.read_text(encoding="utf-8").splitlines() if path.exists() else []


def report(job: str, result: dict) -> str:
    """The report of JOB from its fleet result: only a job that ended well (`done`), by that attempt's own files."""
    state = (result.get("result") or {}).get("state")
    out = Path(result.get("run_path") or "missing")
    pair = [x[:9] for x in " ".join(lines(out / "pair.txt")).split()]
    refused, broken = lines(out / "refused.txt"), lines(out / "broken.txt")
    sums = [x.split()[0] for x in lines(out / "sha256.txt")]
    if state != "done":
        rows = dict.fromkeys(CASES, (False, f"no count: the job is {state or 'not known'}"))
    elif not (out / "complete").exists() or len(pair) != 2:
        rows = dict.fromkeys(CASES, (False, "no count: the job's result isn't complete"))
    elif broken:
        rows = dict.fromkeys(CASES, (False, f"no count: failed on AFTER: {', '.join(broken)}"))
    elif refused:
        rows = dict.fromkeys(CASES, (False, f"not comparable: {'; '.join(refused)}"))
    elif len(sums) != 2:
        rows = dict.fromkeys(CASES, (False, "no count: a side's program has no hash"))
    elif sums[0] == sums[1]:
        rows = dict.fromkeys(CASES, (False, "not compared: both sides are one program"))
    else:
        counts = [x.split("\t") for x in lines(out / "counts.tsv")]
        rows = {case: row(counts, case) for case in CASES}
    text = [HEAD, "", f"{' to '.join(pair) or 'Unknown commits'}, job {job}: "
            f"{sum(compared for compared, _ in rows.values())} of {len(CASES)} cases compared.", "",
            "| case | instructions of its calls |", "|---|---|"]
    text += [f"| {case} | {said} |" for case, (_, said) in rows.items()]
    where = lines(out / "host.txt") + [x for x in lines(out / "tools-after.txt") if x.startswith(("release: ", "Linker: "))]
    return "\n".join(text + ["", "; ".join(where)]).rstrip() + "\n"


def main(argv: list[str]) -> int:
    if argv == ["plan"]:
        print("\n".join(plan()))
    elif len(argv) == 2 and argv[0] == "report":
        given = sys.stdin.read()
        sys.stdout.write(report(argv[1], json.loads(given) if given.strip() else {}))
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
