"""NRESE against each comparator of a run, judged as `compare` judges two runs: answers
first, then time over what both answered right, then load and memory by kind. The run
records carry these entries (`versus`), and `suite.py standings` sets them side by side.

A verdict needs a receipt. The driver journals each cell's attempt before its work and, once its whole protocol ran, writes
its receipt and, beside it, what it was to do (manifest `plans`: queries, timed executions, views, how answers are
checked). A pair is judged by that plan where both sides' newest attempts have one: the rows must be all of it. A record
from before plans is judged by its rows alone, says "no receipt" and claims no lead.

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
| `client` | whose times `time` and `verdict` hold: `prompt`, the client that acknowledges at once (prompt.csv), wherever both sides' plans have that view; else `plain`, for both, and then the verdict claims no lead; `-` where no query is timed |
| `plain_client` | beside a `prompt` verdict: both sides' times as a plain client saw them, waits of its connection included; no ratio |
| `receipt` | whether both sides' newest attempts have a receipt with its plan |
| `verdict` | `win` (NRESE faster beyond max(10 %, spread) and 2 ms, the interval below 1), `loss` (the other way round), `tie`, or `no-verdict` (nothing timed both answered right, or `why`) |
| `why` | why a system has no verdict whatever it answered: it reasons when it is first asked (Jena's rules); its attempt or its rows aren't whole; the sides' plans or settings differ; or the faster side has no usable time for every planned query, or an answer of either couldn't be judged |
| `load` | NRESE / comparator: the median load time, only where both sides' rows declare that it holds the same (`load time: ...` in their notes, adapters.py); else both times and what each holds, no ratio |
| `memory` | NRESE / comparator: the median serve peak, with its kind, only where both sides' peaks are `anon-kernel` (memory in use, never cache: the owner's kind across systems, 13 Oct 2026); otherwise `refused`, naming the kinds, and no ratio (11 Nov 2026: `docker stats` counts active page cache, charged to whichever container touched a page first, and ranked engines differently on two hosts) |

A ratio below 1 is NRESE ahead. Cache modes are compared like with like: NRESE with its
result cache off against a system's off, or against one without a cache.
"""
from __future__ import annotations

import json
import statistics
from collections import Counter, defaultdict
from pathlib import Path

from .adapters import adapter
from .answers import TimingVerdicts, timed as answer_timed
from .compare import CROSS_SYSTEM_KIND, bootstrap_ratio, thin
from .manifest import read_journal
from .receipts import cell_key
from .schema import prompt_view, read, read_prompt

THRESHOLD, MIN_MS = 0.10, 2.0
# A rule engine's materialisation, timed beside the queries: a key no query's id can be, as no file
# name holds a NUL (a query file named reason.rq is the query `reason`).
REASON = "\0reason"


# Why such a system has no verdict: its load doesn't hold its reasoning, and its queries are timed after it ran.
NO_COMPARABLE_TIME = "it reasons when it is first asked; no comparable time yet"


def reasons_when_asked(system: str, regime: str) -> bool:
    found = adapter(system)
    return found is not None and regime not in ("none", "-", "") and found.lazy(regime)


# --- judged by its rows alone: a pair without a plan. This block and its one call go together, once a comparison with
# receipts has replaced the records from before them.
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


def repetitions_asked(run: Path) -> int:
    """The repetitions a suite run was asked for (its manifest); 0 where it doesn't say."""
    try:
        return int(json.loads((run / "manifest.json").read_text(encoding="utf-8"))["invocations"][-1]["protocol"]["runs"])
    except (OSError, ValueError, KeyError, IndexError, TypeError):
        return 0


def by_rows_alone(runs: list[Path], sides: dict[str, list[dict]], cache: str) -> tuple[list[str], list[str]]:
    """The queries both sides ran, and which side lacks repetitions: every one asked for, whole and on both sides, or no
    ratio, since the missing ones may be the slow ones."""
    begun, short = max(len({r["run"] for r in own}) for own in sides.values()), []
    for who, own in sides.items():
        there = {r["run"].rpartition(":")[0] for r in own}
        n = len(whole_repetitions(own, cache))
        wanted = max(sum(repetitions_asked(run) for run in runs if len(runs) == 1 or run.name in there), begun)
        short += [f"repetitions: {n} of {wanted} ({who})"] if n < wanted else []
    return sorted(set.intersection(*(set(side(own, cache)["status"]) for own in sides.values()))), short


# --- end of that block


def number(text) -> float | None:
    try:
        return float(text)
    except (TypeError, ValueError):
        return None


def answer_verdicts(directory: Path, name: str = "answers.json") -> TimingVerdicts:
    """The answer verdicts of a run or a batch, from answers.json (or prompt-answers.json), as timing reads them
    (answers.TimingVerdicts). A batch's captures are classified together: the references may
    have answered in another run."""
    from .ledger import run_directories
    paths = [d / name for d in run_directories(directory) if (d / name).exists()]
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


def attempts(run: Path) -> dict[str, tuple[dict | None, str]]:
    """Each cell's newest attempt in a run's directory: its plan with its receipt's settings and protocol, or None; and why
    nothing can be judged by it ("": a receipt from before plans)."""
    path = run / "manifest.json"
    invocations = json.loads(path.read_text(encoding="utf-8")).get("invocations", []) if path.exists() else []
    done = {(cell, r.get("attempt")): (i.get("plans") or {}).get(cell, {}) and {
        **i["plans"][cell], "settings": r["settings"], "protocol": {k: v for k, v in r["protocol"].items() if k != "runs"},
        "runs": r["protocol"]["runs"]} for i in invocations for cell, r in (i.get("cells") or {}).items() if r.get("complete")}
    newest = {a["cell"]: a["attempt"] for a in read_journal(run) if a.get("cell")}
    return {cell: (done.get((cell, a)) or None, "" if (cell, a) in done else "the newest attempt did not run its whole protocol")
            for cell, a in newest.items()}


def unwhole(rows: list[dict], plan: dict, runs: set[str], cache: str) -> str:
    """How a side's query rows differ from its plan; "" where, in every run, each planned query failed on record or has each
    of its timed executions exactly once, with a time."""
    had, failed = Counter(), set()
    for r in rows:
        if r["task"] == "query" and not r["item"].startswith("clients-") and (r.get("cache") or "-") in (cache, "-"):
            if r["status"] != "ok":
                failed.add((r["run"], r["item"]))
            elif str(r["repeat"]) != "0":
                had[r["run"], r["item"], str(r["repeat"])] += number(r["ms"]) is not None
    planned = {(run, q, str(n + 1)) for run in runs for q in plan["queries"] for n in range(plan["repeats"])}
    off = [key for key in planned | set(had) if key[:2] not in failed and had[key] != (key in planned)]
    return (next((f"run {run} was not measured" for run, item in sorted(failed) if item == "*"), "")
            or (f"{len(off)} of {len(planned)} planned executions have not exactly one time" if off else ""))


def side(rows: list[dict], cache: str) -> dict:
    """One system's rows of one tier: per run its ok query latencies in the cache mode
    `cache` (or without a cache); the statuses per query; load times; serve peaks and their
    kind."""
    out = {"runs": defaultdict(dict), "status": defaultdict(set), "checks": defaultdict(set), "load": [], "peaks": [],
           "kind": set(), "publish": "free", "rows": defaultdict(set)}
    for r in rows:
        out["publish"] = r.get("publish") or out["publish"]
        if (r["task"] == "query" and not r["item"].startswith("clients-") and r["item"] != "*"
                and (r.get("cache") or "-") in (cache, "-")):
            if "\0" in r["item"]:  # no driver writes one; it would pass for the materialisation's key
                raise ValueError(f"results.csv: a query id holding a NUL: {r['item']!r}")
            out["status"][r["item"]].add(r["status"])
            out["rows"][r["item"]].add(str(r["rows"]) if r["rows"] != "" else "no")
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


def total(side: dict, timed: list[str]) -> float | None:
    """The median over a side's runs of the sum of its timed queries' medians."""
    sums = [sum(statistics.median(run[q]) for q in timed) for run in side["runs"].values() if all(run.get(q) for q in timed)]
    return round(statistics.median(sums), 3) if sums else None


def seen(entry: dict) -> str:
    """What stands beside the entry's verdict wherever it is shown (an entry from before the views: a plain client's)."""
    if entry.get("client", "plain") != "plain":
        return ""
    return " (plain client)" if entry.get("receipt") else " (plain client, no receipt)"


def versus(directory: Path, home_turfs: dict[str, str] | None = None) -> list[dict]:
    """The entries of one suite run: each comparator against NRESE on each tier they share."""
    from .ledger import run_directories
    runs = run_directories(directory) if directory.is_dir() else []
    # Runs of a batch number their repetitions alike: each keeps its own.
    rows, prompt, held_by = [], defaultdict(list), defaultdict(dict)
    for run in runs:
        prefix = f"{run.name}:" if len(runs) > 1 else ""
        own = read(run / "results.csv")
        rows += [r | {"run": f"{prefix}{r['run']}"} for r in own]
        for r in read_prompt(run):
            prompt[(r["workload"], r["tier"], r["system"])].append(r | {"run": f"{prefix}{r['run']}"})
        for cell, attempt in ({cell_key(r["workload"], r["tier"], r["system"]): (None, "") for r in own} | attempts(run)).items():
            held_by[cell][prefix] = attempt
    recorded_by = {"plain": answer_verdicts(directory), "prompt": answer_verdicts(directory, "prompt-answers.json")}
    by: dict[tuple, list[dict]] = defaultdict(list)
    for r in rows:
        if r["status"] != "skipped":
            by[(r["workload"], r["tier"], r["system"])].append(r)
    out = []
    for (workload, tier, system), mine in sorted(by.items()):
        ours = by.get((workload, tier, "nrese"))
        if system == "nrese" or not ours:
            continue
        # Each side's attempts, one a directory, and what they were to do: one plan for all of them, or no pair.
        held_ = {who: held_by[cell_key(workload, tier, who)] for who in ("nrese", system)}
        plans = [plan for of in held_.values() for plan, _ in of.values()]
        why = next((f"{reason} ({who})" for who, of in held_.items() for _, reason in of.values() if reason), "")
        plan = plans[0] if all(plans) and not why else None
        if plan and any({**p, "runs": 0, "views": 0} != {**plan, "runs": 0, "views": 0} for p in plans):
            why = "the sides' plans or settings differ: give each track's folder by itself"
        # Like with like: one client's view on both sides, result caches off (a system without one has none to turn off).
        client, plain = "prompt" if plan and all("prompt" in p["views"] for p in plans) else "plain", (side(ours, "off"), side(mine, "off"))
        if client == "prompt":
            ours, mine = (prompt_view(own, prompt[(workload, tier, who)]) for who, own in (("nrese", ours), (system, mine)))
        nrese, other = side(ours, "off"), side(mine, "off")
        for who, own in (("nrese", ours), (system, mine)) if plan and not why else ():
            expected = {f"{prefix}{n + 1}" for prefix, (p, _) in held_[who].items() for n in range(p["runs"])}
            why = why or (f"{off} ({who})" if (off := unwhole(own, plan, expected, "off")) else "")
        verdicts = recorded_by[client]  # each view's own answers
        case, _, semantics = tier.partition("~")
        name = case if workload == "fast" else f"{workload} {tier}"
        both, problems = (plan["queries"], []) if plan else by_rows_alone(runs, {"nrese": ours, system: mine}, "off")
        checked, recorded, bad = False, plan["answers"] == "captured" if plan else bool(verdicts), set(both) if problems else set()
        unusable, undecided = {"nrese": set(), system: set()}, set()  # with a plan: what keeps a side, or both, from a lead
        # The same plain data holds the same statements: a store that counts others loaded others.
        held = [{r["rows"] for r in own if r["task"] == "count" and not r["item"] and r["status"] == "ok" and r["rows"] != ""}
                for own in (ours, mine)]
        if mine[0]["regime"] == "none" and all(held) and held[0] != held[1]:
            problems.append(f"statements: {'/'.join(sorted(held[1]))} against NRESE's {'/'.join(sorted(held[0]))}")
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
                         for r in own if r["task"] == "query" and r["item"] == q} if recorded else set()
                known = found - {None}
                if s["status"][q] != {"ok"} or "wrong" in known:
                    unusable[who].add(q)
                elif known - {"ok", "reference"} or recorded and (not found or None in found):
                    undecided.add(q)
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
            if plan and not recorded and who == system:  # counts are all there is to check: there, steady and equal
                for q in both:
                    if (nrese["rows"][q] != other["rows"][q] or len(other["rows"][q]) != 1 or "no" in other["rows"][q]) and q not in unusable["nrese"] | unusable[system]:
                        problems.append(f"{q} {'/'.join(sorted(nrese['rows'][q]))} rows (nrese), {'/'.join(sorted(other['rows'][q]))} ({system})")
                        bad.add(q)
                        undecided.add(q)
            # Answers before time: a rule engine whose counts failed their check isn't timed.
            failed = sorted(c for c, statuses in s["checks"].items() if statuses != {"ok"})
            for c in failed:
                problems.append(f"{c} {'/'.join(sorted(s['checks'][c] - {'ok'}))} ({who})")
            if failed and REASON in both:
                problems.append(f"reason unchecked ({who})")
                bad.add(REASON)
        why = NO_COMPARABLE_TIME if reasons_when_asked(system, mine[0]["regime"]) else why
        timed = [q for q in both if q not in bad and not why]
        verdict, time = judge(nrese, other, timed)
        if plan and (kept := undecided | unusable[{"win": "nrese", "loss": system}.get(verdict, system)]) and verdict in ("win", "loss"):
            why = f"no lead without {', '.join(sorted(kept))}"
            verdict, time = "no-verdict", {}
        entry = {"case": name, "semantics": semantics or "-", "system": system, "run": directory.name,
                 "home_turf": (home_turfs or {}).get(case, ""), "publish": other["publish"],
                 "answers": "ok" if not problems else "; ".join(problems[:6]) + (" ..." if len(problems) > 6 else ""),
                 "checked": ("counts only" if not recorded else ("prompt-" if client == "prompt" else "") + "answers.json" if checked
                             else "relation counts" if both == [REASON] else "none: no verdict captured"),
                 "timed": f"{len(timed)}/{len(both)}", "client": client if set(both) - {REASON} else "-", "receipt": bool(plan),
                 "verdict": verdict, **({"time": time} if time else {}),
                 **({"why": why} if why else {})}
        if client == "prompt" and timed:
            entry["plain_client"] = {"nrese_ms": total(plain[0], timed), "their_ms": total(plain[1], timed)}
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
