"""The bounded paired comparison: what one correctness fix costs a nearby correct input, bounded. The rule and
its reasons are benches/PROTOCOL.md §5, "The paired comparison". Everything here is pure but spend():
release_gate.py plans the jobs and reads the passes.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
import re
import secrets
import statistics
import time
from pathlib import Path
from typing import Callable, NamedTuple

from . import cases, hosts

FIRST = {5: 1, 8: 2, 11: 3}  # a first look's link orders, and the rank of its bound
SECOND = (10, 2)             # a second look's, always
MAX_ROWS = 100               # a row unchanged is signalled twice in at most 0.038 %: 132 rows at 5 %
PLAIN = 1                    # the compiler's own link order: timed and shown, never in the bound
SEEDS = 2 ** 31 - 1          # the linker's seeds drawn from: 2 to this
STEP_SHARE = 0.1             # of the precision: what the clock's error may add to a bound
VERSION = 1

# Until the runs that validate the mode have passed, every verdict and every page quoting one says so.
VALIDATION = "provisional until the paired mode's validation runs A and C (benches/PROTOCOL.md) have passed"

# What a comparison is held to in both looks; the drawn orders and the look are not among it.
FROZEN = ("version", "reference", "candidate", "harness", "host", "within", "controls", "failing",
          "measured")
# The binary each tool's cases are timed on (manifest.binaries()).
BINARIES = {"perf_lab": "release/examples/perf_lab", "tableau": "release/examples/tableau_consistency",
            "classify-horn": "release/examples/context_classify", "classify-el": "release/examples/classify"}
# The tableau's phases that add up a number of clock readings nobody records: reported, never bounded.
# The file's whole run (`wall`) covers them.
SUMMED = ("saturate", "blocking", "expand", "search", "datatypes")
# A classifier's phases a control may name beside its declared family: what fast.py records of its profile.
PROFILE = ("read", "owl", "normalise", "compile", "prepare", "saturate", "assemble", "write", "wall")


# All a tree's measurement commit may change for a paired comparison: what the perf lab (its directory) and the two DL
# tools print.
DL_PRINTS = ("crates/nrese-dl/examples/tableau_consistency.rs", "crates/nrese-dl/examples/context_classify.rs")
PRINTS = ("crates/nrese-store/examples/perf_lab/", *DL_PRINTS)


class Refused(ValueError):
    """A comparison that can't be planned as asked, and why."""


# --- the link orders ---------------------------------------------------------------------------

def miss(k: int, rank: int) -> float:
    """The chance that the `rank`-th largest of `k` independent readings lies below their median."""
    return sum(math.comb(k, i) for i in range(rank)) / 2 ** k


def draw_orders(count: int, used: list[int] | tuple = (), below: Callable[[int], int] = secrets.randbelow) -> list[int]:
    """`count` different link orders (seeds of the linker's shuffle) drawn uniformly from 2 to SEEDS, none in `used`."""
    out: list[int] = []
    while len(out) < count:
        order = 2 + below(SEEDS - 1)
        if order not in out and order not in used:
            out.append(order)
    return out


def schedule(orders: list[int]) -> list[int]:
    """The link order of each block: every order in two blocks in a row, a whole square of the two trees
    (fast.py palindrome()), so that each tree opens one; the plain build last."""
    return [order for order in (*orders, PLAIN) for _ in range(2)]


# --- what is declared before anything is timed ---------------------------------------------------

def declare(plan: dict, orders: int, below: Callable[[int], int] = secrets.randbelow) -> dict:
    """A first look's declaration: the plan (its trees, host, precision, controls, failing inputs), frozen, and
    its link orders."""
    if orders not in FIRST:
        raise Refused(f"{orders} link orders: a first look takes {', '.join(map(str, FIRST))} (four miss the median "
                      f"in {miss(4, 1):.2%} of runs)")
    if missing := [k for k in FROZEN if k not in plan and k != "version"]:
        raise Refused(f"the plan names no {', '.join(missing)}")
    if not 0 < plan["within"] < 1:
        raise Refused(f"the precision {plan['within']}: a share between 0 and 1")
    return {**{k: plan[k] for k in FROZEN if k != "version"}, "version": VERSION, "look": 1,
            "orders": draw_orders(orders, below=below), "rank": FIRST[orders], "first": None}


def declare_again(declared: dict, found: dict, below: Callable[[int], int] = secrets.randbelow) -> dict:
    """The second look after a first one's reading (read()): the same comparison on ten orders it hasn't used, held
    to come after it. A spent look without a verdict has one too; a cleared one, or a second, has none."""
    if declared["look"] != 1:
        raise Refused("a comparison has two looks: this was the second")
    if wrong := declaration_problems(declared) + [p for p in found["problems"] if p == OTHER_DECLARATION]:
        raise Refused("; ".join(wrong))
    word, _ = decide(declared, found)
    if word in ("cleared", "not cleared"):
        raise Refused(f"the first look bounded every row ({word}): there is no second")
    count, rank = SECOND
    return {**declared, "look": 2, "orders": draw_orders(count, declared["orders"], below), "rank": rank,
            "first": {"frozen": frozen(declared), "orders": declared["orders"], "word": word,
                      "signalled": signalled(found), "passes": found["digests"], "finished_ns": found["finished_ns"]}}


OTHER_DECLARATION = "it isn't the declaration its attempt started with"


def declaration_problems(declared: dict) -> list[str]:
    """Why a saved declaration is none this rule makes: a look, count and rank of its own, link orders not drawn as it
    draws them, or a second look at anything but what the first was held to."""
    look, orders, first, problems = declared["look"], declared["orders"], declared["first"], []
    if declared["version"] != VERSION:
        problems.append(f"it is of version {declared['version']}, this reader's is {VERSION}")
    rule = {1: FIRST, 2: dict([SECOND])}.get(look, {})
    if len(orders) not in rule or declared["rank"] != rule[len(orders)]:
        problems.append(f"look {look} takes no {len(orders)} link orders at rank {declared['rank']}")
    if len(set(orders)) != len(orders) or not all(type(o) is int and 2 <= o <= SEEDS for o in orders):
        problems.append("its link orders aren't different numbers from 2 to 2^31 - 1")
    if (look == 2) != bool(first):
        problems.append("a second look, and no other, follows a first")
    elif first and first["frozen"] != frozen(declared):
        problems.append("its trees, host, precision, cases or rows aren't the first look's")
    return problems


def frozen(declared: dict) -> str:
    return digest({k: declared[k] for k in FROZEN})


def digest(value) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode("utf-8")).hexdigest()


def comparison_id(declared: dict, product: dict) -> str:
    """The question a look answers, by which its spent mark is found: the trees by their product files (`product`, so a
    commit that changes none is no new comparison), the precision, and each control's required rows, as sets. How it is
    asked is no part of it: an order or a repeat of names, the link orders and their count, what a control is said to
    skip, a setting named as the change, a failing input shown beside it."""
    controls = sorted([c["case"], sorted(set(c["rows"]))] for c in declared["controls"])
    return digest([product, declared["within"], controls])[:8]


def beyond_print(declared: dict) -> list[str]:
    """Why a tree timed at a measurement commit isn't that tree plus what its tools print: the paths its commit changes
    (`measured`, release_gate.measured_change()) outside PRINTS."""
    out = []
    for which, change in declared["measured"].items():
        if more := [p for p in change["paths"] if not any(p.startswith(a) if a.endswith("/") else p == a for a in PRINTS)]:
            out.append(f"the {which}'s measurement commit {change['commit'][:12]} changes more than what its tools print: "
                       f"{', '.join(more)}")
    return out


def unbounded(case: dict, row: str) -> str | None:
    """Why a case's row can't be a required one; None where it can."""
    tool, kind = case.get("tool", "perf_lab"), row.partition("/")
    if kind[0] != "time":
        return None
    if tool == "tableau" and kind[2] in SUMMED:
        return "a sum of an unrecorded number of clock readings (time/wall covers it)"
    if kind[2].split(" ")[0] == "ready":
        return "a sum of two timings"
    if case.get("metric") == "cold_ms" and "/" not in kind[2]:
        return "a sum of the open and the first executions (its own rows cover it)"
    if str(case.get("queries", "")).startswith("@cache-log"):
        return "a sum over a replayed log"
    return None


def required(case: dict, family: list[str], named: list[str] | None) -> list[str]:
    """A control's required rows: those named, else its whole declared family less what can't be bounded."""
    if named is None:
        return [r for r in family if unbounded(case, r) is None]
    also = {f"time/{p}" for p in PROFILE} if str(case.get("tool", "")).startswith("classify-") else set()
    for row in named:
        if row not in family and row not in also:
            raise Refused(f"{case['name']} has no row {row} ({', '.join(family)})")
        if why := unbounded(case, row):
            raise Refused(f"{case['name']} {row}: {why}: not a required row")
    return list(dict.fromkeys(named))


# --- the clock -----------------------------------------------------------------------------------

class Step(NamedTuple):
    """A row's reading, in its own unit (ms, bytes, queries a second)."""
    unit: float   # what a raw reading is printed in whole multiples of
    error: float  # how far a reading may lie from what it timed: it widens a ratio's ends, nothing else


# The precision of a tool that says nothing of it (v1.5.0 and later): what its source prints, in ms.
SILENT_MS = {"perf_lab": 1e-3, "tableau": 1e-3, "classify-horn": 0.1, "classify-el": 0.1, "endpoint-classify": 1e-3,
             "endpoint-consistency": 1e-3}


def step_of(case: dict, row: str, digits: int | None, batched: bool, grid_ns: int) -> Step:
    """The unit and error of a case's row on one side: `digits`, the decimals of a millisecond its tool says it
    prints (`time_digits`), None for one that doesn't say; `batched`: a perf-lab series timed in batches, printed
    to the nanosecond by both; `grid_ns`: what the host's clock moves in."""
    kind, _, name = row.partition("/")
    if kind == "memory":
        return Step(1.0, 1.0)
    if kind == "qps":
        return Step(0.1, 0.1)
    tool = case.get("tool", "perf_lab")
    if tool.startswith("classify-") and name == "wall":
        return Step(1e-3, 3e-3)  # the shell's clock, whole microseconds at both ends and in the difference
    metric = case.get("metric", "")
    if metric.endswith("_s") or " " in metric or (metric == "cold_ms" and name.endswith("/open")):
        unit = cases.seconds_step_ms(metric)
        return Step(unit, unit)
    if digits is None and not batched:
        unit = 1e-4 if metric == "commits.p50_ms" else SILENT_MS.get(tool, 0.1)
        return Step(unit, unit)
    unit = 10.0 ** -(digits or 6)
    return Step(unit, unit + grid_ns * 1e-6)


def whole(value: float, unit: float) -> bool:
    return abs(value / unit - round(value / unit)) <= 1e-3


def unit_problem(values: list[float], unit: float) -> str | None:
    """Why raw readings aren't what their unit says, None where they are: one that is no whole multiple of it, or
    at least four that are all whole multiples of a thousand (a tool that prints more coarsely than it says)."""
    if off := [v for v in values if not whole(v, unit)]:
        return f"{off[0]!r} is no whole multiple of {unit:g}"
    moved = [v for v in values if v]
    if len(moved) >= 4 and all(round(v / unit) % 1000 == 0 for v in moved):
        return f"every reading is a whole multiple of {unit * 1000:g}, printed as if to {unit:g}"
    return None


# --- one row -------------------------------------------------------------------------------------

def log_ratio(over: float, under: float) -> float:
    """log(over / under): endless where `under` isn't above zero, its opposite where `over` isn't."""
    if under <= 0:
        return math.inf
    return math.log(over / under) if over > 0 else -math.inf


def ends(ref: float, cand: float, steps: dict[str, Step], higher: bool = False) -> tuple[float, float, float]:
    """A block's log loss (candidate over reference; for a throughput, reference over candidate): its lower end, as
    read, and its upper end."""
    worse, better, up, down = ((ref, cand, steps["ref"].error, steps["cand"].error) if higher else
                               (cand, ref, steps["cand"].error, steps["ref"].error))
    low = log_ratio(worse - up, better + down)
    return low, (log_ratio(worse, better) if worse > 0 or better > 0 else 0.0), log_ratio(worse + up, better - down)


def read_row(ref: dict[int, list[float]], cand: dict[int, list[float]], blocks: dict[int, tuple[int, int]], rank: int,
             within: float, steps: dict[str, Step], higher: bool = False) -> dict:
    """One row over a look's link orders: `ref` and `cand` its raw readings by block, `blocks` each order's two."""
    lows, mids, highs, by_order, apart = [], [], [], {}, 0.0
    for order, pair in blocks.items():
        read = [ends(statistics.median(ref[b]), statistics.median(cand[b]), steps, higher) for b in pair]
        low, mid, high = (statistics.fmean(e[i] for e in read) for i in range(3))
        if order == PLAIN:
            by_order[order] = mid
            continue
        lows.append(low), mids.append(mid), highs.append(high)
        by_order[order] = mid
        if all(math.isfinite(e[1]) for e in read):
            apart = max(apart, abs(read[0][1] - read[1][1]))
    low, high = sorted(lows)[rank - 1], sorted(highs, reverse=True)[rank - 1]
    clock = math.expm1(high - sorted(mids, reverse=True)[rank - 1]) if math.isfinite(high) else math.inf
    return {"low": low, "high": high, "clock": clock, "orders": by_order, "apart": apart, "signalled": low > 0,
            "bounded": high <= math.log1p(within) and clock <= STEP_SHARE * within}


# --- the settings both trees run with --------------------------------------------------------------

# What a settings type holds that is a path or a handle: no setting. The harness gives the envelope alike.
NO_SETTING = frozenset({"data_dir", "ontology_path", "deadline", "workers", "cancel", "memory"})
FIELD = re.compile(r"([A-Za-z_]\w*): (.*)", re.S)


def settings_of(text: str) -> dict[str, str]:
    """A tool's printed settings (Rust's `{:#?}` of its settings types, one `name: value` or bracket a line) as a
    path of names to each value."""
    out: dict[str, str] = {}
    stack: list[list] = []  # [name or None, elements met without a name]
    for line in text.splitlines():
        line = line.strip()
        if line.rstrip(",") in ("}", ")", "]"):
            if stack:
                stack.pop()
            continue
        if not line:
            continue
        found = FIELD.match(line)
        name, value = (found[1], found[2]) if found else (None, line)
        if name is None and stack:
            name = str(stack[-1][1])
            stack[-1][1] += 1
        path = ".".join([s[0] for s in stack if s[0]] + ([name] if name else []))
        opens = value.rstrip().endswith(("{", "(", "["))
        if path:
            out[path] = value.rstrip().removesuffix("," if not opens else "").strip()
        if opens:
            stack.append([name, 0])
    return {path: value for path, value in out.items() if not NO_SETTING & set(path.split("."))}


def settings_problems(case: str, ref: str, cand: str, changes: list[str]) -> list[str]:
    """Why a case's two trees can't be compared by the settings they print, none where they can: a value that differs,
    a setting only one has; but for those `changes` names (a setting's own name). The text holds settings' values:
    it stays with the job's results, never in a page or a commit message."""
    old, new = settings_of(ref), settings_of(cand)
    lines = []
    for path in sorted({*old, *new}):
        if old.get(path) == new.get(path) or set(path.split(".")) & set(changes):
            continue
        said = [f"reference {old[path]}" if path in old else "reference has no such setting",
                f"candidate {new[path]}" if path in new else "candidate has no such setting"]
        lines.append(f"  {path}: {', '.join(said)}")
    if not lines:
        return []
    return [f"{case}: the two trees run with different settings", *lines,
            "Name a setting with --changes if it is the change under test. Otherwise give both trees the same value."]


# --- one look --------------------------------------------------------------------------------------

def schedule_problems(declared: dict, passes: list[dict], tools: set[str]) -> list[str]:
    """What a look's passes aren't of its declared schedule: its blocks, each on its order's own build on both trees,
    the orders' builds all different, each order opened once by each tree."""
    want = schedule(declared["orders"])
    problems, openers, builds = [], {}, {}
    met = {p["report"].get("block") for p in passes}
    if met != set(range(1, len(want) + 1)):
        problems.append(f"blocks {sorted(met, key=str)}, not 1 to {len(want)}")
    for p in passes:
        r = p["report"]
        block, built = r.get("block"), r.get("binaries") or {}
        if block not in range(1, len(want) + 1):
            continue
        order = want[block - 1]
        if (r.get("layout"), built.get("layout", PLAIN)) != (order, order):
            problems.append(f"block {block} ({p['side']}): ran link order {r.get('layout')} on a build of order "
                            f"{built.get('layout', PLAIN)}, declared {order}")
        openers.setdefault(order, {})[block] = (r.get("orientation") or [None])[0]
        for tool in tools:
            builds.setdefault((p["side"], tool), {}).setdefault((built.get("sha256") or {}).get(BINARIES[tool]), set()).add(order)
    for order, by_block in openers.items():
        if sorted(map(str, by_block.values())) != ["base", "cand"]:
            problems.append(f"link order {order}: opened by {', '.join(map(str, by_block.values()))}, not once by each tree")
    for (side, tool), by_hash in builds.items():
        if None in by_hash:
            problems.append(f"{side}: a pass without its {tool}'s hash")
        problems += [f"{side}: link orders {', '.join(map(str, sorted(orders)))} are one {tool}"
                     for sha, orders in by_hash.items() if sha and len(orders) > 1]
    return problems


def raw(rg, e: dict, row: str) -> list[list[float]]:
    """A row's raw readings pass by pass, from one side's evidence of its case (release_gate.evidence())."""
    kind, _, name = row.partition("/")
    return (rg.per_pass(e["samples"], name) if kind == "time" else rg.per_pass(e["qps"], name) if kind == "qps" else
            rg.per_pass(e[name]))


def said(passes: list[dict], case: str) -> tuple[dict[int, set], set]:
    """What each of a case's processes says of itself on one side: the settings it ran with, by sweep entry (an entry
    may set its own), and the decimals of a millisecond it prints. An observation of several fresh processes, their
    times pooled, lists them (fast.py `processes`)."""
    settings, digits = {}, set()
    for p in passes:
        for r in p["report"].get("records", []):
            for o in (r.get("observations") or [{}]) if r.get("case") == case else ():
                for process in o.get("processes") or [o]:
                    settings.setdefault((o.get("identity") or {}).get("sweep", 0), set()).add(process.get("settings"))
                    digits.add(process.get("time_digits"))
    return settings, digits


SILENT = "settings not checked (a process of a tree prints none)"


def judged(case: dict) -> bool:
    """Whether a case's answer will be judged. Two trees that agree may both be wrong, so one without a check clears
    nothing; of a look's results the reader asks what each pass recorded."""
    return bool(case.get("check"))


def read(rg, catalog: list[dict], declared: dict, passes: list[dict], errors: list[str], silent: list[str] = ()) -> dict:
    """One look: `passes` as release_gate.load_passes() gives them, `errors` what its report already refuses, `silent`
    the controls whose settings couldn't be checked before the first block. A look with any problem has no rows: no ratio
    of an incomplete look is shown. `diagnostic`: the controls that can't clear, and why."""
    by_name = {c["name"]: c for c in catalog}
    controls = declared["controls"]
    problems = list(errors) + declaration_problems(declared) + beyond_print(declared) + schedule_problems(declared, passes, {by_name[c["case"]].get("tool", "perf_lab") for c in controls})
    sides = {"ref": [p for p in passes if p["side"] == "base"], "cand": [p for p in passes if p["side"] == "cand"]}
    digests = [digest(p["report"]) for p in passes]
    started = min((p["report"].get("started_ns") or 0 for p in passes), default=0)
    finished = max((p["report"].get("finished_ns") or 0 for p in passes), default=0)
    if first := declared["first"]:
        if set(first["passes"]) & set(digests):
            problems.append("it holds a pass of the first look")
        if started <= first["finished_ns"]:
            problems.append("it started before the first look ended")
        if set(first["orders"]) & set(declared["orders"]):
            problems.append("it runs a link order of the first look")
    blocks: dict[int, tuple] = {}
    for block, order in enumerate(schedule(declared["orders"]), 1):
        blocks[order] = (*blocks.get(order, ()), block)
    grids = {p["report"].get("clock_grid_ns") for p in passes}
    rows, failing, diagnostic = {}, {}, {}
    for control in controls:
        case = by_name[control["case"]]
        name = case["name"]
        e = {side: rg.evidence(ps, name) for side, ps in sides.items()}
        for side, which in (("ref", "reference"), ("cand", "candidate")):
            if (state := rg.state(e[side], off_route_ok=side == "ref")) != "ok" or e[side]["unchecked"]:
                problems.append(f"{name}: the {which} {state}: " + "; ".join(
                    map(str, [*sorted(set(map(str, e[side]["status"]))), *e[side]["failed_checks"][:2], *e[side]["notes"][-1:]])))
        problems += [f"{name}: {text}" for text in rg.differing_rows(e["cand"], e["ref"], "the reference").values()]
        problems += [f"{name}: {q}: one tree's processes counted rows {sorted(counted)}" for side in e.values()
                     for (q, _), counted in sorted(side["counts"].items()) if len(counted) > 1]
        if len(answers := e["ref"]["taxonomies"] | e["cand"]["taxonomies"]) > 1:
            problems.append(f"{name}: its processes gave different answers: {', '.join(sorted(answers))}")
        why = diagnostic.setdefault(name, [] if all(e["ref"]["judged"] + e["cand"]["judged"]) else ["no check judged its answer in every pass"])
        tells = {side: said(ps, name) for side, ps in sides.items()}
        for entry in sorted({*tells["ref"][0], *tells["cand"][0]}):
            ref, cand = (tells[side][0].get(entry, {None}) for side in ("ref", "cand"))
            if (name in silent or None in (*ref, *cand)) and SILENT not in why:
                why.append(SILENT)
            ref, cand = ref - {None}, cand - {None}
            if len(ref) > 1 or len(cand) > 1:
                problems.append(f"{name}: a tree's settings changed between its processes")
            elif ref and cand:
                problems += settings_problems(name, *ref, *cand, control["changes"])
        digits = {side: tell[1] for side, tell in tells.items()}
        if any(len(d) != 1 for d in digits.values()):
            problems.append(f"{name}: a tree's processes print times differently")
            continue
        if None in grids and any(None not in d for d in digits.values()):
            problems.append(f"{name}: a pass without its clock's grid")
            continue
        for row in control["rows"]:
            values, steps, lacking = {}, {}, False
            for side in ("ref", "cand"):
                by_block: dict[int, list[float]] = {}
                for block, vs in zip(e[side]["blocks"], raw(rg, e[side], row)):
                    lacking = lacking or not vs or any(v is None or not math.isfinite(v) for v in vs)
                    by_block.setdefault(block, []).extend(v for v in vs if v is not None)
                lacking = lacking or any(not by_block.get(b) for pair in blocks.values() for b in pair)
                values[side] = by_block
                steps[side] = step_of(case, row, next(iter(digits[side])), row.partition("/")[2] in e[side]["batched"],
                                      max((g for g in grids if g), default=0))
                if row.startswith("time/") and not lacking and (
                        off := unit_problem([v for vs in by_block.values() for v in vs], steps[side].unit)):
                    problems.append(f"{name} {row} ({'reference' if side == 'ref' else 'candidate'}): {off}")
            if lacking:
                problems.append(f"{name} {row}: a pass without its reading")
            elif not problems:
                rows[(name, row)] = read_row(values["ref"], values["cand"], blocks, declared["rank"], declared["within"],
                                             steps, higher=row.startswith("qps/"))
    for name in declared["failing"]:
        costs = {}
        for side, ps in sides.items():
            records = [r for p in ps for r in p["report"].get("records", []) if r.get("case") == name]
            costs[side] = {
                "status": sorted({str(r.get("status")) for r in records}),
                "wall_s": statistics.median(w) if (w := [r["wall_s"] for r in records if r.get("wall_s") is not None]) else None,
                "anon_kernel": max((v for r in records for o in r.get("observations") or []
                                    if (v := o.get("anon_kernel_peak_bytes"))), default=None)}
        failing[name] = costs
    return {"problems": problems, "rows": {} if problems else rows, "failing": failing, "digests": digests,
            "diagnostic": {name: why for name, why in diagnostic.items() if why},
            "started_ns": started, "finished_ns": finished}


# --- the decision ---------------------------------------------------------------------------------

EXIT = {"cleared": 0, "loss signalled": 1, "confirmed loss": 1, "no verdict": 3, "undecided": 6}


def signalled(found: dict) -> list[list[str]]:
    return sorted([list(key) for key, row in found["rows"].items() if row["signalled"]])


def decide(declared: dict, found: dict) -> tuple[str, int]:
    """The comparison's word after this look, and its exit code. A look on a control that can't clear (`diagnostic`) has
    exit 3 whatever its word, and what would clear is `not cleared`."""
    losses = signalled(found)
    if found["problems"] or not found["rows"]:
        word = "no verdict"
    elif declared["look"] == 1 and losses:
        word = "loss signalled"
    elif declared["look"] == 2 and any(loss in declared["first"]["signalled"] for loss in losses):
        word = "confirmed loss"
    elif not losses and all(row["bounded"] for row in found["rows"].values()):
        word = "cleared"
    else:
        word = "undecided"
    if found["diagnostic"]:
        return "not cleared" if word == "cleared" else word, 3
    return word, EXIT[word]


AFTER = {"cleared": "every required row is bounded and none signals a loss",
         "not cleared": "every required row is bounded and none signals a loss, but a diagnostic clears nothing",
         "loss signalled": "it blocks; the second look confirms it or not",
         "confirmed loss": "signalled by both looks: change the fix, or the owner accepts the trade",
         "undecided": "not a pass", "no verdict": "the look is spent and clears nothing"}


def percent(log: float) -> str:
    return f"{math.expm1(log):+.2%}" if math.isfinite(log) else "no bound" if log > 0 else "-"


def render(declared: dict, found: dict) -> str:
    """The look in words: its word (the third line) says that the mode is provisional, as every page quoting it must."""
    word, _ = decide(declared, found)
    lines = [f"# Paired comparison, look {declared['look']}: {declared['candidate'][:12]} against {declared['reference'][:12]}", "",
             f"**{word[0].upper()}{word[1:]}**, {VALIDATION}: {AFTER[word]}."]
    if found["diagnostic"]:
        lines.append("A diagnostic, which clears nothing: "
                     + "; ".join(f"{case}: {', '.join(why)}" for case, why in found["diagnostic"].items()) + ".")
    lines += ["", f"Precision {declared['within']:.1%}, declared before the run; {len(declared['orders'])} link orders drawn "
              f"at random, rank {declared['rank']}, on {declared['host']}. What is bounded: the median reading of this protocol."]
    for which, change in declared["measured"].items():
        lines += ["", f"The {which} is timed at its measurement commit {change['commit'][:12]}: its product tree "
                  f"{change['tree'][:10]} plus this difference, by git:", "", *(f"    {line.strip()}" for line in change["stat"].splitlines())]
    if found["problems"]:
        return "\n".join([*lines, "", *(f"- {p}" for p in found["problems"]), ""])
    for control in declared["controls"]:
        lines += ["", f"## Control {control['case']}", "", f"It skips: {control['skips']}."
                  + (f" Settings under test: {', '.join(control['changes'])}." if control["changes"] else ""), "",
                  "| Row | Word | At most | At least | The clock's part | Link orders, as drawn | An order's blocks apart | Plain build |",
                  "|---|---|---:|---:|---:|---|---:|---:|"]
        for row in control["rows"]:
            r = found["rows"][(control["case"], row)]
            own = "loss signalled" if r["signalled"] else "bounded" if r["bounded"] else "undecided"
            lines.append(f"| {row} | {own} | {percent(r['high'])} | {percent(r['low'])} | "
                         + (f"{r['clock']:.2%}" if math.isfinite(r["clock"]) else "-") + " | "
                         + ", ".join(percent(r["orders"][o]) for o in declared["orders"])
                         + f" | {math.expm1(r['apart']):.2%} | {percent(r['orders'][PLAIN])} |")
    for name, costs in found["failing"].items():
        said = lambda key, unit, scale=1.0: " -> ".join(  # noqa: E731
            f"{costs[s][key] / scale:.4g} {unit}" if costs[s][key] is not None else "none" for s in ("ref", "cand"))
        lines += ["", f"Failing input {name}, answer changed ({'/'.join(costs['ref']['status'])} -> "
                  f"{'/'.join(costs['cand']['status'])}): wall time {said('wall_s', 's')}, peak memory "
                  f"{said('anon_kernel', 'MiB', 2 ** 20)}. Its cost is shown; it clears nothing."]
    return "\n".join([*lines, ""])


# --- the one attempt --------------------------------------------------------------------------------

MARK = "paired-look.json"
PREFLIGHT = "settings-timed.json"  # the settings as they were read when block 1 began: a verdict's, whatever is read later


def block_state(out: Path, block: int) -> str | None:
    """A block's recorded stage (release-gate.sh set_state), None before it has one."""
    path = out / "passes" / f"block-{block}.state"
    if not path.is_file():
        return None
    return dict(line.split("=", 1) for line in path.read_text(encoding="utf-8").splitlines() if "=" in line).get("stage")


def spend(gate: Path, out: Path, block: int) -> str | None:
    """Why this look may not go on to `block` (0: its builds), None where it may. The look's directory on its host
    (`gate`) is marked before block 1's first reading and stays so: whatever comes after, a killed block, a new
    attempt of the job, another draw, meets the mark. Before it nothing was read, so starting again is free."""
    mark = gate / MARK
    if block <= 1:
        if mark.exists():
            return f"this look is spent: its first reading was timed before ({mark.read_text(encoding='utf-8').strip()})"
        if block == 0:
            return None
        text = json.dumps({"out": out.resolve().as_posix(), "at": time.strftime("%F %T")})
        try:
            with open(hosts.evidence_path(mark, True), "x", encoding="utf-8") as f:
                f.write(text)
                f.flush()
                os.fsync(f.fileno())
        except FileExistsError:
            return "this look is spent: another attempt started it"
        if (read := out / "settings.json").is_file():
            hosts.evidence_path(out / PREFLIGHT, True).write_bytes(read.read_bytes())
        return None
    if not mark.exists() or json.loads(mark.read_text(encoding="utf-8"))["out"] != out.resolve().as_posix():
        return f"block {block} is no part of the attempt that spent this look"
    if (before := block_state(out, block - 1)) != "accepted":
        return f"block {block - 1} ended {before or 'without a state'}: the look is spent"
    if block_state(out, block) not in (None, "start"):
        return f"block {block} ran before: a paired look resumes nothing"
    return None
