"""The report of an instruction count (benches/count/README.md): a row for each case, whatever the job brought.

    python benches/count/report.py plan           RUN CASE CALLS, one process a line (job.sh)
    python benches/count/report.py copies         what both counts set in GLIBC_TUNABLES (job.sh, night.py)
    fleet results JOB --json | python benches/count/report.py report JOB

A case's work is the median of its runs at the larger number of calls less the median at the
smaller, each run a process of its own. Its spread is the two sizes' ranges without their highest
and lowest run, over that work: some of the engine's hash tables are seeded per process, and single
runs were seen up to 4.6 % above their equals.
"""
from __future__ import annotations

import json
import re
import statistics
import sys
from pathlib import Path

# Each case's two numbers of calls. A classification is kept by the store, so it is one call or none.
CASES = {"commit": (30, 60), "request": (60, 120), "lookup": (2000, 4000), "lateral": (30, 60), "rebuild": (50, 100),
         "classify-horn": (0, 1), "classify-tableau": (0, 1)}
RUNS = 5
# Above a size that the machine sets, some 2 to 32 KiB, the C library copies and fills with an instruction that callgrind counts
# once a byte, and below it by vectors, at about a tenth. A change that moved a block across that size showed as a gain or a
# loss that no processor sees. With both thresholds above any block, all go by vectors.
COPIES = "glibc.cpu.x86_rep_movsb_threshold=1073741824:glibc.cpu.x86_rep_stosb_threshold=1073741824"
THRESHOLD = 0.0025
# Both classifications search, and equal runs of them differ more: how far, over 15 runs, their rows say.
SEARCH_THRESHOLD = 0.01
SEARCH = {"classify-horn": "15 equal runs differed by up to 0.8 %", "classify-tableau": "15 equal runs differed by up to 1.3 %"}
HEAD = """\
**Instruction counts. This report decides nothing.** It can't see time, memory, input and output, or waiting; a quiet report is
no "no loss". A copy of memory counts about a tenth of an instruction a byte, so a change that mostly copies more shows small.
It counts instructions of seven store cases, each with a thread pool of one, and nothing outside them."""


def plan() -> list[str]:
    return [f"{run} {case} {calls}" for run in range(1, RUNS + 1) for case, sizes in CASES.items() for calls in sizes]


def work(counts: dict, side: str, case: str, cases: dict = CASES, runs_each: int = RUNS) -> tuple[int, float, list[str]] | str:
    """The case's work and spread at SIDE with its answers, or why there is none. Fewer than five runs keep their
    highest and lowest in the spread."""
    cut = 1 if runs_each >= 5 else 0
    medians, ranges, answers = [], [], []
    for calls in cases[case]:
        runs = [counts[side, case, calls, run] for run in range(1, runs_each + 1)]
        for run, (ir, code, answer) in enumerate(runs, 1):
            if code != 0 or ir <= 0 or not answer:
                return f"{side}, {calls} calls, run {run}: exit {code}, {ir} instructions"
        if len({answer for _, _, answer in runs}) != 1:
            return f"{side}, {calls} calls: runs answered differently"
        values = sorted(ir for ir, _, _ in runs)
        medians.append(statistics.median(values))
        ranges.append(values[-1 - cut] - values[cut])
        answers.append(runs[0][2])
    done = medians[1] - medians[0]
    if done <= 0:
        return f"{side} counts no more for more calls"
    return done, sum(ranges) / done, answers


def row(counts: dict, case: str) -> tuple[bool, str]:
    """Whether the case was compared, and what its row says."""
    sides = {side: work(counts, side, case) for side in ("before", "after")}
    missing = [why for why in sides.values() if isinstance(why, str)]
    if missing:
        return False, f"no count: {'; '.join(missing)}"
    (old, old_spread, old_answers), (new, new_spread, new_answers) = sides["before"], sides["after"]
    if old_answers != new_answers:
        return False, f"not comparable: the sides answer differently ({old_answers[1]}; {new_answers[1]})"
    step, spread = (new - old) / old, old_spread + new_spread
    threshold = SEARCH_THRESHOLD if case in SEARCH else THRESHOLD
    label = "within the spread" if abs(step) <= spread else "below the threshold" if abs(step) <= threshold else "**a step**"
    said = f"{label}: {100 * step:+.2f} % (spread {100 * spread:.2f} %, {old / 1e6:,.0f} M to {new / 1e6:,.0f} M)"
    return True, said + (f"; threshold {100 * threshold:g} %: {SEARCH[case]}" if case in SEARCH else "")


def alike(said: str, cases: dict = CASES) -> dict[str, tuple[bool, str]]:
    return dict.fromkeys(cases, (False, said))


def finished(out: Path, cases: dict = CASES, runs: int = RUNS, row=row, itself: bool = False) -> tuple[str, dict[str, tuple], str]:
    """A finished job's pair, rows and tools, from files that are whole: OSError or ValueError for any that isn't.
    With ITSELF, one program on both sides is compared: a plan that was asked for one commit twice."""
    def lines(name: str, form: str = r"(?s).*\n") -> list[str]:
        text = (out / name).read_text(encoding="utf-8")
        if not re.fullmatch(form, text):
            raise ValueError(name)
        return text.splitlines()

    (out / "complete").read_bytes()
    pair = " to ".join(x[:9] for x in lines("pair.txt", r"[0-9a-f]{40} [0-9a-f]{40}\n")[0].split())
    where = "; ".join(lines("host.txt") + [x for x in lines("tools-after.txt") if x.startswith(("release: ", "Linker: "))])
    for name, said in (("broken.txt", "no count: failed on AFTER"), ("refused.txt", "not comparable")):
        if (out / name).exists():
            return pair, alike(f"{said}: {'; '.join(lines(name))}", cases), where
    before, after = lines("sha256.txt", r"[0-9a-f]{64}  before\n[0-9a-f]{64}  after\n")
    if before[:64] == after[:64] and not itself:
        return pair, alike("not compared: both sides are one program", cases), where
    counts, read = {}, lines("counts.tsv")
    for line in read:
        side, case, calls, run, ir, code, answer = line.split("\t")
        counts[side, case, int(calls), int(run)] = int(ir), int(code), answer
    planned = {(side, case, calls, run) for side in ("before", "after") for case, sizes in cases.items()
               for calls in sizes for run in range(1, runs + 1)}
    if counts.keys() != planned or len(read) != len(planned):
        raise ValueError("counts.tsv")
    return pair, {case: row(counts, case) for case in cases}, where


def report(job: str, given: object) -> str:
    """The report of JOB from the fleet's answer: only a job that ended well (`done`) has figures, from that
    attempt's own files, and only where every one of them is whole."""
    pair, where = "", ""
    try:
        state = given["result"]["state"]
    except (KeyError, TypeError):
        state = None
    if state != "done":
        rows = alike(f"no count: the job is {state or 'not known'}")
    else:
        try:
            pair, rows, where = finished(Path(given["run_path"]))
        except (OSError, ValueError, KeyError, TypeError):
            rows = alike("no count: the job's result isn't complete or can't be read")
    text = [HEAD, "", f"{pair}{', ' if pair else ''}job {job}: "
            f"{sum(compared for compared, _ in rows.values())} of {len(CASES)} cases compared.", "",
            "| case | instructions of its calls |", "|---|---|"]
    text += [f"| {case} | {said} |" for case, (_, said) in rows.items()]
    return "\n".join([*text, "", where]).rstrip() + "\n"


def main(argv: list[str]) -> int:
    if argv == ["plan"]:
        print("\n".join(plan()))
    elif argv == ["copies"]:
        print(COPIES)
    elif len(argv) == 2 and argv[0] == "report":
        try:
            given = json.load(sys.stdin)
        except (OSError, ValueError):
            given = None
        sys.stdout.write(report(argv[1], given))
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
