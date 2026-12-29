#!/usr/bin/env python3
"""The paired comparison's whole rule, by simulation: the evidence that a real loss passes less than one time in
twenty (benches/PROTOCOL.md §5, "The paired comparison"). Evidence for a review, not a gate step.

    paired-rule.py [--trials 80000] [--seed 20261222] [--jobs N] [--json OUT]

Every trial is one comparison from its first look to its end, through the code that decides a fix: synthetic
passes go into suitekit/paired.py read() (which takes release_gate.py's evidence() and state()), its decide(), and
its declare_again() for the second look. Nothing of the rule is written again here; what a rate should be is worked
out from the binomial and the normal distribution, apart from it.

What is measured, each with its exact 95 % interval (Clopper and Pearson):

- **false pass:** a row whose median reading is a 5 % loss, slow on just over half the link orders and 1 % faster on
  the others, called cleared by either look; with the first look on 5, 8 and 11 orders. The interval's upper end
  must lie under 5 %.
- **false pass, a metric missing on slow readings:** the same with a second required metric that a slow order's
  passes lack. With one free repeat this passed 5.57 % of the time; the look is spent instead.
- **false alarm:** no loss at all, called a confirmed loss.
- **power:** a row with no loss cleared by the first look, at three spreads between link orders, against the stated
  chance; and a planted 5 % loss signalled by the first look.
- **the clock:** single comparisons that a coarse print gets wrong, such as 3 us against 4 on a 1 us step.

Exit 0 when every criterion holds, else 1.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import random
import statistics
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "benches" / "suite"), str(ROOT / "benches" / "fast")]
import release_gate as rg  # noqa: E402
from suitekit import gatestats, paired  # noqa: E402

CATALOG = [{"name": name, "tool": "perf_lab", "metric": "reason.p50_ms", "check": {"q.pairs.value": "7"}} for name in ("ctl-a", "ctl-b")]
ROWS = ["time/_", "memory/anon_kernel"]
PLAN = {"reference": "b" * 40, "candidate": "c" * 40, "harness": "c" * 40, "host": "timed-host", "within": 0.03,
        "controls": [{"case": "ctl-a", "rows": ROWS, "skips": "nothing", "changes": []}], "failing": [],
        "measured": {}}
BASE_MS = 12.345678  # a reference reading, no whole microsecond
SETTINGS = "support_sets: 16"
CHECKED = [{"path": "q.pairs.value", "expected": "7", "got": "7", "ok": True}]


def declaration(orders: list[int], controls=("ctl-a",), failing=()) -> dict:
    """A first look's declaration over the link orders given."""
    return {**PLAN, "version": paired.VERSION, "look": 1, "orders": orders, "rank": paired.FIRST[len(orders)], "first": None,
            "controls": [{"case": c, "rows": ROWS, "skips": "nothing", "changes": []} for c in controls],
            "failing": list(failing)}


def passes(declared: dict, time_of, start: int = 1000, unit: float = 1e-6, digits: int | None = 6, base: float = BASE_MS,
           lacks=lambda side, order: False) -> list[dict]:
    """A look's passes as release_gate.load_passes() gives them: per block each tree's two runs, mirrored, the opener
    changing within a link order. `time_of(side, order, block)`: its time over the reference's `base`, printed in
    whole `unit`s of a millisecond; `lacks(side, order)`: its passes have no memory reading."""
    out, t = [], start
    cases = [c["case"] for c in declared["controls"]] + declared["failing"]
    for block, order in enumerate(paired.schedule(declared["orders"]), 1):
        first = ["base", "cand"] if block % 2 else ["cand", "base"]
        reading = {side: round(round(base * time_of(side, order, block) / unit) * unit, 9) for side in first}
        for run, side in enumerate([*first, *first[::-1]]):
            samples = {"_": [reading[side]] * 3}
            seen = {"samples": samples, "estimator": "samples", "settings": SETTINGS, "time_digits": digits,
                    "anon_kernel_peak_bytes": 100_000_001}
            if lacks(side, order):
                del seen["anon_kernel_peak_bytes"]
            records = [{"case": case, "status": "ok", "expected_outcome": "ok", "checks": CHECKED, "routes": [], "notes": [],
                        "samples": dict(samples), "observations": [dict(seen)]} for case in cases]
            built = {"layout": order, "sha256": {path: f"{side}-{order}" for path in paired.BINARIES.values()}}
            n = 4 * (block - 1) + run + 1
            out.append({"n": n, "side": side, "path": f"pass-{n}-{side}.json", "sidecar": None, "report": {
                "block": block, "run": 1 + (run > 1), "layout": order, "binaries": built, "orientation": first,
                "clock_grid_ns": 1, "planned_cases": cases, "records": records,
                "started_ns": t, "finished_ns": t + 10}})
            t += 10
    return out


# --- one comparison --------------------------------------------------------------------------------

def normal(loss: float, spread: float, rng: random.Random):
    """A link order's log ratio: normal about `loss`."""
    return lambda: math.log1p(loss) + rng.gauss(0, spread)


def lopsided(rng: random.Random, slow: float):
    """5 % slower with probability `slow`, else 1 % faster."""
    return lambda: math.log(1.05) if rng.random() < slow else math.log(0.99)


def compare(rng: random.Random, draw, orders: int, missing: bool = False, looks: int = 2) -> list[tuple[int, list[float], str]]:
    """One comparison, look by look: its bound's rank, the reading `draw()` gave each link order, afresh in each
    look, and its word. The plain build reads as the reference: no order's draw."""
    declared = paired.declare(PLAN, orders, below=rng.randrange)
    start, seen = 1000, []
    while True:
        effect = {order: draw() for order in declared["orders"]} | {paired.PLAIN: 0.0}
        noise = {b: rng.gauss(0, 0.0005) for b in range(1, 2 * len(effect) + 1)}
        # The two blocks' noise is mirrored, so that an order's reading is its effect.
        got = passes(declared, lambda side, order, block: 1.0 if side == "base" else
                     math.exp(effect[order] + (noise[block] if block % 2 else -noise[block - 1])), start=start,
                     lacks=(lambda side, order: side == "cand" and effect[order] > 0) if missing else lambda side, order: False)
        found = paired.read(rg, CATALOG, declared, got, [])
        seen.append((declared["rank"], [effect[order] for order in declared["orders"]], paired.decide(declared, found)[0]))
        if seen[-1][2] == "cleared" or declared["look"] == looks:
            return seen
        declared, start = paired.declare_again(declared, found, below=rng.randrange), found["finished_ns"] + 1


# --- what is asked, and what it should be ------------------------------------------------------------

phi = statistics.NormalDist().cdf
SLOW = 0.501


def at_most(n: int, k: int, p: float) -> float:
    return sum(math.comb(n, i) * p ** i * (1 - p) ** (n - i) for i in range(k + 1))


def passing(orders: int, slow: float = SLOW) -> float:
    """By hand: at most rank - 1 slow orders in the first look, else at most one of ten in the second."""
    first = at_most(orders, paired.FIRST[orders] - 1, slow)
    return first + (1 - first) * at_most(10, 1, slow)


def clearing(orders: int, rank: int, spread: float) -> float:
    """By hand: fewer than `rank` readings past 3 % and at least `rank` at or below none, normal about none."""
    past, below = 1 - phi(math.log(1.03) / spread), 0.5
    return sum(math.factorial(orders) / (math.factorial(a) * math.factorial(b) * math.factorial(orders - a - b))
               * past ** a * below ** b * (1 - past - below) ** (orders - a - b)
               for a in range(rank) for b in range(rank, orders - a + 1))


# name: (what a trial counts, what its rate should be by hand, the most its interval may reach, its share of the trials)
ASKED = {
    "false-pass-5": (lambda r: compare(r, lopsided(r, SLOW), 5)[-1][2] == "cleared", passing(5), 0.05, 1.0),
    "false-pass-8": (lambda r: compare(r, lopsided(r, SLOW), 8)[-1][2] == "cleared", passing(8), 0.05, 1.0),
    "false-pass-11": (lambda r: compare(r, lopsided(r, SLOW), 11)[-1][2] == "cleared", passing(11), 0.05, 1.0),
    "missing-on-slow": (lambda r: compare(r, lopsided(r, 0.51), 5, missing=True)[-1][2] == "cleared",
                        0.49 ** 5 + (1 - 0.49 ** 5) * 0.49 ** 10, 0.05, 1.0),
    "false-alarm": (lambda r: compare(r, normal(0, 0.015, r), 5)[-1][2] == "confirmed loss", 0.5 ** 5 * 11 / 1024, 0.05, 1.0),
    "clears-1%": (lambda r: compare(r, normal(0, 0.01, r), 5, looks=1)[0][2] == "cleared", clearing(5, 1, 0.01), None, 0.25),
    "clears-2%": (lambda r: compare(r, normal(0, 0.02, r), 5, looks=1)[0][2] == "cleared", clearing(5, 1, 0.02), None, 0.25),
    "clears-3%": (lambda r: compare(r, normal(0, 0.03, r), 5, looks=1)[0][2] == "cleared", clearing(5, 1, 0.03), None, 0.25),
    "signals-5%-loss": (lambda r: compare(r, normal(0.05, 0.02, r), 5, looks=1)[0][2] == "loss signalled",
                        phi(math.log(1.05) / 0.02) ** 5, None, 0.25),
}


def interval(hits: int, trials: int, level: float = 0.95) -> tuple[float, float]:
    """Clopper and Pearson's exact interval of a rate."""
    def quantile(q: float, a: float, b: float) -> float:
        lo, hi = 0.0, 1.0
        for _ in range(60):
            mid = (lo + hi) / 2
            lo, hi = (mid, hi) if gatestats.betainc(a, b, mid) < q else (lo, mid)
        return (lo + hi) / 2
    tail = (1 - level) / 2
    return (0.0 if hits == 0 else quantile(tail, hits, trials - hits + 1),
            1.0 if hits == trials else quantile(1 - tail, hits + 1, trials - hits))


def count(name: str, trials: int, seed: str) -> int:
    rng = random.Random(seed)
    return sum(ASKED[name][0](rng) for _ in range(trials))


def judged(name: str, hits: int, trials: int) -> dict:
    _, by_hand, ceiling, _ = ASKED[name]
    low, high = interval(hits, trials)
    return {"name": name, "trials": trials, "hits": hits, "rate": hits / trials, "interval": (low, high),
            "by_hand": by_hand, "ceiling": ceiling}


def single(loss: float, unit: float, digits: int | None, base: float) -> dict:
    """The time row of one look whose every link order reads `base` and `base` x (1 + loss), printed in `unit`s."""
    declared = declaration([101, 102, 103, 104, 105])
    found = paired.read(rg, CATALOG, declared, passes(declared, lambda side, order, block: 1 + loss * (side == "cand"),
                                                      unit=unit, digits=digits, base=base), [])
    return {"problems": found["problems"], "signalled": None, "bounded": None, **found["rows"].get(("ctl-a", "time/_"), {})}


def clocks() -> list[tuple[str, bool]]:
    """The single comparisons the print's step decides, each with whether it came out as it must, worked by hand."""
    def says(row: dict, signalled: bool | None, bounded: bool | None) -> bool:
        return (row["signalled"], row["bounded"]) == (signalled, bounded)

    def near(log: float, ratio: float) -> bool:
        return math.isclose(math.exp(log), ratio, abs_tol=1e-6)
    blocks = {o: (2 * i + 1, 2 * i + 2) for i, o in enumerate((101, 102, 103, 104, 105))}
    ref, cand = ({b: [v] for pair in blocks.values() for b in pair} for v in (1.110, 1.120))
    coarse = paired.read_row(ref, cand, blocks, 1, 0.03, dict.fromkeys(("ref", "cand"), paired.Step(0.01, 0.01)))
    loss = single(1.120 / 1.110 - 1, 1e-3, None, 1.110)
    unit = paired.unit_problem
    return [("5,003 -> 5,301 ns in whole nanoseconds is a loss", says(single(5301 / 5003 - 1, 1e-6, 6, 0.005003), True, False)),
            ("3 -> 4 us in whole microseconds is undecided", says(single(1 / 3, 1e-3, None, 0.003), False, False)),
            ("1.001 ms in whole microseconds, against itself, is bounded", says(single(0.0, 1e-3, None, 1.001), False, True)),
            ("1.110 -> 1.120 ms by microseconds is a loss (1.119 / 1.111), however small",
             says(loss, True, True) and near(loss["low"], 1.119 / 1.111)),
            ("1.110 -> 1.120 ms by 0.01 ms is undecided: 1.13 / 1.10 is under 3 %, 1.81 % of it the step's",
             says(coarse, False, False) and near(coarse["high"], 1.13 / 1.10)),
            ("whole microseconds declared as nanoseconds are refused", bool(single(1 / 3, 1e-3, 6, 0.003)["problems"])),
            ("three whole microseconds can happen, and a phase that never ran prints 0",
             unit([0.003, 0.004, 0.003], 1e-6) is None and unit([0.0] * 4, 1e-6) is None),
            ("1.0015 ms is no whole microsecond", unit([1.0015], 1e-3) is not None)]


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--trials", type=int, default=80000)
    p.add_argument("--seed", type=int, default=20261222)
    p.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    p.add_argument("--json", type=Path)
    args = p.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")
    parts = 16  # fixed, so that a seed gives the same trials whatever --jobs is
    trials = {name: max(parts, int(args.trials * asked[3]) // parts * parts) for name, asked in ASKED.items()}
    with concurrent.futures.ProcessPoolExecutor(args.jobs) as pool:
        futures = {(name, k): pool.submit(count, name, trials[name] // parts, f"{args.seed}-{name}-{k}")
                   for name in ASKED for k in range(parts)}
        found = [judged(name, sum(futures[(name, k)].result() for k in range(parts)), trials[name]) for name in ASKED]
    good = True
    print(f"seed {args.seed}; rule: first look {paired.FIRST}, second {paired.SECOND}, precision {PLAN['within']:.0%}\n")
    print(f"{'asked':<18}{'trials':>8}{'rate':>9}{'95 % interval':>20}{'by hand':>9}{'under':>7}  holds")
    for f in found:
        low, high = f["interval"]
        # Under its ceiling, and the rate worked out by hand within the interval, widened to 99.9 % for nine looks at it.
        wide = interval(f["hits"], f["trials"], 0.999)
        f["holds"] = (f["ceiling"] is None or high < f["ceiling"]) and wide[0] <= f["by_hand"] <= wide[1]
        good = good and f["holds"]
        under = f"{f['ceiling']:>7.0%}" if f["ceiling"] else f"{'-':>7}"
        print(f"{f['name']:<18}{f['trials']:>8}{f['rate']:>9.3%}{f'{low:.3%} to {high:.3%}':>20}{f['by_hand']:>9.3%}{under}  "
              f"{'yes' if f['holds'] else 'NO'}")
    print()
    singles = clocks()
    for what, ok in singles:
        good = good and ok
        print(f"{'yes' if ok else 'NO ':<4}{what}")
    print(f"\n{'every criterion holds' if good else 'A CRITERION FAILS'}")
    if args.json:
        args.json.write_text(json.dumps({"seed": args.seed, "rates": found, "clocks": singles, "holds": good}, indent=1),
                             encoding="utf-8")
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main())
