"""NRESE against each comparator of a run, judged as `compare` judges two runs: answers
first, then time over what both answered right, then load and memory by kind. The run
records carry these entries (`versus`), and `suite.py standings` sets them side by side.

    versus(directory)   the entries of one suite run (results.csv, answers.json beside it), or
                        of a batch: the runs in it pooled (a queue job's chunks, one
                        system or repetition each), each run's repetitions its own

An entry, per case (or workload tier) and comparator:

| Field | Meaning |
|---|---|
| `case`, `semantics`, `system`, `run`, `home_turf` | what ran, under what, against whom, in which run (a track is a run of its own); whose home turf the case is |
| `answers` | the comparator's answers against the references: `ok`, or what is wrong, missing or `unchecked` (no reference answered, or no verdict captured for the query) and whose (NRESE's own answers are judged alike); only queries both answered right are timed |
| `checked` | per case: `answers.json` where its queries have captured verdicts; in a batch that recorded answers, `none: no verdict captured` where the case has none, so nothing of it is timed; `relation counts` for a rule engine's `reason` alone; `counts only` for a run that recorded no answers at all (timed by its counts, as compare and compete do) |
| `timed` | queries both answered right and completely, of those both ran; for a rule engine, `reason` (its materialisation), timed only where its relation counts (`count:REL`) passed their checks |
| `time` | NRESE / comparator: the sum of the timed queries' medians, its 95 % bootstrap interval |
| `time_of` | beside a system that reasons when it is first asked (Jena's rules): what `time` is then, everything from the load to every query's first execution, on both sides (until_answered) |
| `verdict` | `win` (NRESE faster beyond max(10 %, spread) and 2 ms, the interval below 1), `loss` (the other way round), `tie`, or `no-verdict` (nothing timed both answered right) |
| `load` | NRESE / comparator: the median load time, only where both sides' rows declare that it holds the same (`load time: ...` in their notes, adapters.py); else both times and what each holds, no ratio |
| `memory` | NRESE / comparator: the median serve peak, with its kind, only where both sides' peaks are `anon-kernel` (memory in use, never cache: the owner's kind across systems, 13 Oct 2026); otherwise `refused`, naming the kinds, and no ratio (11 Nov 2026: `docker stats` counts active page cache, charged to whichever container touched a page first, and ranked engines differently on two hosts) |

A ratio below 1 is NRESE ahead. Cache modes are compared like with like: NRESE with its
result cache off against a system's off, or against one without a cache.
"""
from __future__ import annotations

import json
import statistics
from collections import defaultdict
from pathlib import Path

from .adapters import adapter
from .answers import TimingVerdicts, timed as answer_timed
from .compare import CROSS_SYSTEM_KIND, bootstrap_ratio, thin
from .schema import read

THRESHOLD, MIN_MS = 0.10, 2.0
# A rule engine's materialisation, timed beside the queries: a key no query's id can be, as no file
# name holds a NUL (a query file named reason.rq is the query `reason`).
REASON = "\0reason"


# The time until every query is answered once, a key as REASON's.
UNTIL = "\0until"


def reasons_when_asked(system: str, regime: str) -> bool:
    found = adapter(system)
    return found is not None and regime not in ("none", "-", "") and found.lazy(regime)


def whole_repetitions(rows: list[dict], cache: str) -> set[str]:
    """The repetitions of a system's rows whose every step ended: its load, its server's start, the count where it ran,
    and each query asked in the cache mode `cache`, whatever its answer (a failed query is judged by itself)."""
    seen, loaded, failed = defaultdict(set), set(), set()
    for r in rows:
        if r["status"] == "skipped" or r["item"].startswith("clients-"):
            continue
        asked = seen[r["run"]]
        if r["task"] == "query" and r["item"] != "*":
            if (r.get("cache") or "-") in (cache, "-"):
                asked.add(r["item"])
        elif r["status"] != "ok" and (r["item"] in ("", "*")):
            failed.add(r["run"])
        elif r["task"] == "load":
            loaded.add(r["run"])
    every = set().union(*seen.values())
    loads = any(r["task"] == "load" for r in rows)  # a rule engine's kit may have none
    return {run for run, asked in seen.items() if run not in failed and asked == every and (run in loaded or not loads)}


def until_answered(rows: list[dict], cache: str) -> dict[str, float]:
    """Per repetition of a system's rows, the ms until each query was answered once: the load, the server's start where
    that is a step of its own, the count of every statement where it ran, each query's first execution. That is where a system that reasons when it is first asked
    has its rules, which neither its load nor its later executions hold. None for a repetition with a part missing."""
    total, seen, failed = defaultdict(float), defaultdict(set), set()
    for r in rows:
        query = r["task"] == "query" and not r["item"].startswith("clients-")
        if (r["status"] == "skipped" or (query and (r.get("cache") or "-") not in (cache, "-"))
                or not (query or (r["task"] in ("load", "restart", "count") and not r["item"]))):
            continue
        if r["status"] != "ok":
            failed.add(r["run"])
        elif not query or str(r["repeat"]) == "0":
            total[r["run"]] += number(r["ms"]) or 0.0
            seen[r["run"]].add(r["item"] if query else r["task"])
    asked = {r["item"] for r in rows if r["task"] == "query" and not r["item"].startswith("clients-")} | {"load"}
    return {run: ms for run, ms in total.items() if run not in failed and len(asked) > 1 and asked <= seen[run]}


def number(text) -> float | None:
    try:
        return float(text)
    except (TypeError, ValueError):
        return None


def answer_verdicts(directory: Path) -> TimingVerdicts:
    """The answer verdicts of a run or a batch, from answers.json, as timing reads them
    (answers.TimingVerdicts). A batch's captures are classified together: the references may
    have answered in another run."""
    from .ledger import run_directories
    paths = [d / "answers.json" for d in run_directories(directory) if (d / "answers.json").exists()]
    if not paths:
        return TimingVerdicts()
    from .answers import Recorder
    from .summary import adjudications
    data = [json.loads(path.read_text(encoding="utf-8")) for path in paths]
    if len(paths) > 1 and all("captures" in d for d in data):
        found = Recorder.load(paths, None, adjudications()).verdicts()
    else:
        # Captures without their classification: classify them (answers.py).
        found = [v for d, path in zip(data, paths)
                 for v in (d["verdicts"] if "verdicts" in d else Recorder.load([path], None, adjudications()).verdicts())]
    return TimingVerdicts(found)


def span(rows: list[dict]) -> str:
    """What the load time of a system's rows holds, as every one of them declares it; "" where none or not all do."""
    found = {(r.get("note") or "").partition("load time: ")[2].partition(";")[0]
             for r in rows if r["task"] == "load" and r["status"] == "ok"}
    return found.pop() if len(found) == 1 else ""


def repetitions_asked(run: Path) -> int:
    """The repetitions a suite run was asked for (its manifest); 0 where it doesn't say."""
    try:
        return int(json.loads((run / "manifest.json").read_text(encoding="utf-8"))["invocations"][-1]["protocol"]["runs"])
    except (OSError, ValueError, KeyError, IndexError, TypeError):
        return 0


def side(rows: list[dict], cache: str) -> dict:
    """One system's rows of one tier: per run its ok query latencies in the cache mode
    `cache` (or without a cache); the statuses per query; load times; serve peaks and their
    kind."""
    out = {"runs": defaultdict(dict), "status": defaultdict(set), "checks": defaultdict(set), "load": [], "peaks": [],
           "kind": set(), "publish": "free"}
    for r in rows:
        out["publish"] = r.get("publish") or out["publish"]
        if (r["task"] == "query" and not r["item"].startswith("clients-") and r["item"] != "*"
                and (r.get("cache") or "-") in (cache, "-")):
            if "\0" in r["item"]:  # no driver writes one; it would pass for the materialisation's key
                raise ValueError(f"results.csv: a query id holding a NUL: {r['item']!r}")
            out["status"][r["item"]].add(r["status"])
            ms = number(r["ms"])
            if r["status"] == "ok" and ms is not None and str(r["repeat"]) not in ("0", ""):
                out["runs"][r["run"]].setdefault(r["item"], []).append(ms)
        elif r["task"] == "reason":
            # A rule engine's materialisation: one timed item per run, as the engine reports it, under a
            # key no query's id can be.
            out["status"][REASON].add(r["status"])
            ms = number(r["ms"])
            if r["status"] == "ok" and ms is not None:
                out["runs"][r["run"]].setdefault(REASON, []).append(ms)
        elif r["task"] == "count" and r["item"]:
            # A derived relation's count against the known one: a check, never timed.
            out["checks"][r["item"]].add(r["status"])
        elif r["task"] == "load" and r["status"] == "ok" and number(r["ms"]) is not None:
            out["load"].append(number(r["ms"]))
        elif (r["task"] == "serve" and number(r["peak_mib"]) is not None
              and (r.get("cache") or "-") in (cache, "-")):  # the server of the mode compared, not of the other
            out["peaks"].append(number(r["peak_mib"]))
            out["kind"].add(r.get("memory_kind") or ("sampled" if r.get("runtime") == "docker" else "lifetime"))
    return out


def ratio(mine: list[float], theirs: list[float]) -> float | None:
    return round(statistics.median(mine) / statistics.median(theirs), 3) if mine and theirs and statistics.median(theirs) else None


def judge(nrese: dict, other: dict, timed: list[str]) -> tuple[str, dict]:
    """The time verdict over `timed`: compare's rule with the comparator as the base."""
    reps = [[{q: thin(sorted(run[q])) for q in timed if run.get(q)} for run in s["runs"].values()] for s in (other, nrese)]
    reps = [[rep for rep in side_reps if set(rep) == set(timed)] for side_reps in reps]
    if not timed or not all(reps):
        return "no-verdict", {}
    point, low, high = bootstrap_ratio(reps[0], reps[1])
    sums = [[sum(statistics.median(rep[q]) for q in timed) for rep in side_reps] for side_reps in reps]
    spread = max((max(s) - min(s)) / statistics.median(s) if len(s) > 1 and statistics.median(s) else 0.0 for s in sums)
    threshold = max(THRESHOLD, spread)
    theirs, ours = statistics.median(sums[0]), statistics.median(sums[1])
    verdict = "tie"
    if high < 1.0 and point <= 1 / (1 + threshold) and theirs - ours >= MIN_MS:
        verdict = "win"
    elif low > 1.0 and point >= 1 + threshold and ours - theirs >= MIN_MS:
        verdict = "loss"
    return verdict, {"ratio": round(point, 3), "ci": [round(low, 3), round(high, 3)],
                     "threshold": round(threshold, 3), "nrese_ms": round(ours, 3), "their_ms": round(theirs, 3)}


def versus(directory: Path, home_turfs: dict[str, str] | None = None) -> list[dict]:
    """The entries of one suite run: each comparator against NRESE on each tier they share."""
    from .ledger import run_directories
    runs = run_directories(directory) if directory.is_dir() else []
    # Runs of a batch number their repetitions alike: each keeps its own.
    rows, asked = [], defaultdict(int)
    for run in runs:
        own = read(run / "results.csv")
        rows += [r | {"run": f"{run.name}:{r['run']}"} if len(runs) > 1 else r for r in own]
        for key in {(r["workload"], r["tier"], r["system"]) for r in own}:
            asked[key] += repetitions_asked(run)
    verdicts = answer_verdicts(directory)
    by: dict[tuple, list[dict]] = defaultdict(list)
    for r in rows:
        if r["status"] != "skipped":
            by[(r["workload"], r["tier"], r["system"])].append(r)
    out = []
    for (workload, tier, system), mine in sorted(by.items()):
        ours = by.get((workload, tier, "nrese"))
        if system == "nrese" or not ours:
            continue
        # Like with like: result caches off (a system without one has none to turn off).
        nrese, other = side(ours, "off"), side(mine, "off")
        case, _, semantics = tier.partition("~")
        name = case if workload == "fast" else f"{workload} {tier}"
        both = sorted(set(nrese["status"]) & set(other["status"]))
        problems, checked, recorded, bad = [], False, bool(verdicts), set()
        # The same plain data holds the same statements: a store that counts others loaded others.
        held = [{r["rows"] for r in own if r["task"] == "count" and not r["item"] and r["status"] == "ok" and r["rows"] != ""}
                for own in (ours, mine)]
        if mine[0]["regime"] == "none" and all(held) and held[0] != held[1]:
            problems.append(f"statements: {'/'.join(sorted(held[1]))} against NRESE's {'/'.join(sorted(held[0]))}")
            bad |= set(both)
        # Every repetition asked for, whole and on both sides, or no ratio: the missing ones may be the slow ones.
        begun = max(len({r["run"] for r in own}) for own in (ours, mine))
        for who, own in (("nrese", ours), (system, mine)):
            n, wanted = len(whole_repetitions(own, "off")), max(asked[(workload, tier, who)], begun)
            if n < wanted:
                problems.append(f"repetitions: {n} of {wanted} ({who})")
                bad |= set(both)
        for who, s, own in (("nrese", nrese, ours), (system, other, mine)):
            for q in both:
                if q == REASON:
                    # A rule engine's materialisation: every run of it ok, and its relation counts below.
                    if s["status"][q] != {"ok"}:
                        problems.append(f"reason {'/'.join(sorted(s['status'][q] - {'ok'}))} ({who})")
                        bad.add(q)
                    continue
                # Its answer in the regime of each row of it (the driver runs a system in one).
                found = {verdicts.of(workload, tier, r["regime"], q, who)
                         for r in own if r["task"] == "query" and r["item"] == q}
                known = found - {None}
                checked = checked or bool(known)
                untimed = sorted(v for v in known if not answer_timed(v))
                if untimed:
                    problems.append(f"{q} {'/'.join(untimed)} ({who})")
                    bad.add(q)
                elif s["status"][q] != {"ok"}:
                    problems.append(f"{q} {'/'.join(sorted(s['status'][q] - {'ok'}))} ({who})")
                    bad.add(q)
                # In a batch that recorded answers, a query in a regime or scope it recorded none for, on
                # either side, is unchecked and never timed: other cases' verdicts don't check it
                # (D16-1635). A run that recorded no answers at all is timed by its counts, as before
                # (PR #56, alike in compare and compete).
                if recorded and (not found or None in found):
                    problems.append(f"{q} unchecked: no verdict captured ({who})")
                    bad.add(q)
            # Answers before time: a rule engine whose counts failed their check isn't timed.
            failed = sorted(c for c, statuses in s["checks"].items() if statuses != {"ok"})
            for c in failed:
                problems.append(f"{c} {'/'.join(sorted(s['checks'][c] - {'ok'}))} ({who})")
            if failed and REASON in both:
                problems.append(f"reason unchecked ({who})")
                bad.add(REASON)
        timed = [q for q in both if q not in bad]
        judged, first = timed, reasons_when_asked(system, mine[0]["regime"])
        if first:
            for s, own in ((nrese, ours), (other, mine)):
                s["runs"] = {run: {UNTIL: [ms]} for run, ms in until_answered(own, "off").items()}
            judged = [UNTIL] if both and not bad else []
        verdict, time = judge(nrese, other, judged)
        entry = {"case": name, "semantics": semantics or "-", "system": system, "run": directory.name,
                 "home_turf": (home_turfs or {}).get(case, ""), "publish": other["publish"],
                 "answers": "ok" if not problems else "; ".join(problems[:6]) + (" ..." if len(problems) > 6 else ""),
                 "checked": ("counts only" if not recorded else "answers.json" if checked
                             else "relation counts" if both == [REASON] else "none: no verdict captured"),
                 "timed": f"{len(timed)}/{len(both)}", "verdict": verdict, **({"time": time} if time else {}),
                 **({"time_of": "the load, the server's start, the count where it ran and every query's first execution: "
                                "it reasons when it is first asked"} if first else {})}
        load = ratio(nrese["load"], other["load"])
        if load is not None:
            held = span(ours), span(mine)
            entry["load"] = load if held[0] and held[0] == held[1] else {
                "nrese_ms": statistics.median(nrese["load"]), "their_ms": statistics.median(other["load"]),
                "nrese_holds": held[0], "their_holds": held[1]}
        peak = ratio(nrese["peaks"], other["peaks"])
        if peak is not None:
            kinds = "/".join(sorted(nrese["kind"] | other["kind"])) or "unknown"
            if nrese["kind"] == other["kind"] == {CROSS_SYSTEM_KIND}:
                entry["memory"] = {"ratio": peak, "kind": kinds}
            else:
                entry["memory"] = {"kind": kinds, "refused": f"no ratio between engines on {kinds}: "
                                   f"{CROSS_SYSTEM_KIND} on both sides only (memory in use, never cache)"}
        out.append(entry)
    return out
