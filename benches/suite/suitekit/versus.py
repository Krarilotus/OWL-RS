"""NRESE against each comparator of a run, judged as `compare` judges two runs: answers
first, then time over what both answered right, then load and memory by kind. The run
records carry these entries (`versus`), and `suite.py standings` sets them side by side.

The driver journals each cell's attempt before its work and, once its whole protocol ran, writes its receipt and, beside it,
what it was to do (manifest `plans`: queries, timed executions, views, how answers are checked). **A pair with a plan leads
(`lead`) only where every one of these is shown (missed()); anything else gives `no-verdict`, without a time ratio:**

1. one results directory, not a batch;
2. for each side's cell, exactly one attempt in the directory's journal, with its complete receipt and its plan;
3. the same plan, settings and protocol on both sides;
4. both sides seen by the client that acknowledges at once (prompt.csv);
5. answers captured, and that view's own prompt-answers.json has a verdict for every planned query on both sides;
6. the side that leads has a usable time for each planned execution and a right answer to every planned query; the other may
   have failed or timed out on a query in every run, on record in its rows, but not have answered it wrong;
7. no answer of either side that deviates, is unqualified, unchecked or missing.

A pair without any plan whose attempts all ran whole (a record from before them, a rule engine's own times, a benchmark's
own driver) is judged by its rows alone, says "no receipt" and never leads.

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
| `client` | whose times `time` and `verdict` hold: `prompt`, the client that acknowledges at once, for a pair with a plan; else `plain`; `-` where no query is timed |
| `plain_client` | beside a `prompt` time: both sides' times as a plain client saw them, waits of its connection included; no ratio |
| `verdict` | `win` (NRESE faster beyond max(10 %, spread) and 2 ms, the interval below 1), `loss` (the other way round), `tie`, or `no-verdict` (nothing timed both answered right, or `why`) |
| `lead` | whether the win or loss may be claimed: all seven conditions hold. The standings count nothing else; an entry without the field claims nothing |
| `types` | integers one side writes as `xsd:int` or `xsd:long` (`xsd:int for xsd:integer: SYSTEM`): the same integers, timed, and named beside the verdict wherever it is shown |
| `why` | why a system has no verdict whatever it answered: it reasons when it is first asked (Jena's rules), an attempt of either side was stopped, or the first condition the pair misses |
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
from .answers import TIMED, TimingVerdicts, timed as answer_timed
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


def stopped(run: Path) -> set[str]:
    """The cells of which a run's journal holds an attempt without its complete receipt."""
    path = run / "manifest.json"
    invocations = json.loads(path.read_text(encoding="utf-8")).get("invocations", []) if path.exists() else []
    done = {(cell, r.get("attempt")) for i in invocations for cell, r in (i.get("cells") or {}).items() if r.get("complete")}
    return {a["cell"] for a in read_journal(run) if a.get("cell") and (a["cell"], a["attempt"]) not in done}


def planned(run: Path) -> dict[str, dict]:
    """What each cell of a run's directory was to do, by its newest receipt: its plan, settings and protocol, that attempt,
    and every attempt the directory's journal holds of it."""
    path, tried = run / "manifest.json", defaultdict(list)
    for a in read_journal(run):
        tried[a.get("cell")].append(a.get("attempt"))
    invocations = json.loads(path.read_text(encoding="utf-8")).get("invocations", []) if path.exists() else []
    return {cell: {"plan": plan, "settings": r.get("settings"), "protocol": r.get("protocol"),
                   "attempt": r.get("complete") and r.get("attempt"), "tried": tried[cell]}
            for i in invocations for cell, plan in (i.get("plans") or {}).items() for r in [(i.get("cells") or {}).get(cell) or {}]}


def performed(rows: list[dict], plan: dict, runs: int) -> tuple[set[str], set[str], set[str]]:
    """A side's queries: those that succeeded in every run, with exactly one usable time for each planned execution; those
    that did nothing but fail or time out, in every run; and those no plan names, or in a run it doesn't."""
    had, ended, each = Counter(), defaultdict(set), [str(run + 1) for run in range(runs)]
    for r in rows:
        if r["task"] == "query" and not r["item"].startswith("clients-") and (r.get("cache") or "-") in ("off", "-"):
            ended[r["item"], str(r["run"])].add(r["status"])
            if str(r["repeat"]) != "0" and r["status"] == "ok":
                had[r["item"], str(r["run"]), str(r["repeat"])] += 0 <= float(r["ms"] or "nan") < float("inf")
    strange = {q for q, run in ended if q not in plan["queries"] or run not in each}
    whole = {q for q in plan["queries"] if all(ended[q, run] == {"ok"} for run in each) and {k: n for k, n in had.items() if k[0] == q}
             == {(q, run, str(n + 1)): 1 for run in each for n in range(plan["repeats"])}}
    lost = {q for q in plan["queries"] if all(ended[q, run] and ended[q, run] <= {"failed", "timeout"} for run in each)}
    return whole, lost, strange


def missed(runs: list[Path], cells: dict[str, dict | None], rows: dict[str, list[dict]], answered: dict[str, dict[str, set]],
           leader: str | None) -> str:
    """The first of the seven conditions (above) a pair misses, with `leader` ahead (None: neither); "" where all hold. By
    side: its cell (planned()), the rows its verdict is drawn from, and that view's own answer verdicts per planned query."""
    if len(runs) != 1:
        return "a batch: read each folder by itself"
    for who, cell in cells.items():
        if not cell or not cell["attempt"] or cell["tried"] != [cell["attempt"]]:
            return f"not exactly one attempt, whole, with its receipt and plan ({who})"
    for who, cell in cells.items():
        if "prompt" not in cell["plan"]["views"]:
            return f"not seen by the client that acknowledges at once ({who})"
    first, second = ([cell[k] for k in ("plan", "settings", "protocol")] for cell in cells.values())
    if first != second:
        return "the sides' plans, settings or protocols differ"
    plan, runs_asked = first[0], first[2]["runs"]
    if plan["answers"] != "captured":
        return "answers checked by counts only"
    for who, own in rows.items():
        # Both are right on every query, but that the other may have failed on one where its rows say so.
        whole, lost, strange = performed(own, plan, runs_asked)
        if differ := sorted(q for q in plan["queries"] if "wrong" in answered[who][q]):
            return f"answers differ: {', '.join(differ[:6])} ({who})"
        failed = {"incomplete", "unsupported"}
        short = sorted(strange | {q for q in plan["queries"] if not (found := answered[who][q]) or not (
            q in whole and found <= {*TIMED} or who != leader and q in lost and found <= failed)})
        if short:
            return f"no lead without a checked answer and every time: {', '.join(short[:6])} ({who})"
    return ""


def seen(entry: dict) -> str:
    """What stands beside the entry's verdict wherever it is shown: nothing but a lead goes unmarked, and integer types that differ
    are named beside that too."""
    types = f" ({entry['types']})" if entry.get("types") else ""
    if entry.get("lead") is True or entry.get("client") == "prompt" and entry["verdict"] not in ("win", "loss"):
        return types
    return types + {"prompt": " (no lead)", "-": " (no receipt)"}.get(entry.get("client"), " (plain client, no receipt)")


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
    plans = [planned(run) for run in runs]
    cut = set().union(*map(stopped, runs))
    prompt = read_prompt(runs[0]) if len(runs) == 1 else []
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
        cells = {who: next((p[key] for p in plans if (key := cell_key(workload, tier, who)) in p), None) for who in ("nrese", system)}
        by_plan = any(cells.values()) or len(runs) > 1 and any(plans)
        # Like with like: one client's view on both sides, result caches off (a system without one has none to turn off).
        both_views = len(runs) == 1 and all(c and "prompt" in c["plan"]["views"] for c in cells.values())
        plain = side(ours, "off"), side(mine, "off")
        if both_views:
            ours, mine = (prompt_view(own, [r for r in prompt if (r["workload"], r["tier"], r["system"]) == (workload, tier, who)])
                          for who, own in (("nrese", ours), (system, mine)))
        nrese, other = side(ours, "off"), side(mine, "off")
        verdicts = recorded_by["prompt" if both_views else "plain"]  # each view's own answers
        case, _, semantics = tier.partition("~")
        name = case if workload == "fast" else f"{workload} {tier}"
        both = sorted(set(nrese["status"]) & set(other["status"]))
        problems, checked, recorded, bad = [], False, bool(verdicts), set()
        answered = {"nrese": defaultdict(set), system: defaultdict(set)}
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
                answered[who][q], known = found, found - {None}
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
        types = {f"{note}: {who}" for who, own in (("nrese", ours), (system, mine)) for r in own if r["task"] == "query"
                 and r["item"] not in bad and (note := verdicts.types(workload, tier, r["regime"], r["item"], who))}
        why = NO_COMPARABLE_TIME if reasons_when_asked(system, mine[0]["regime"]) else next(
            (f"an attempt did not run its whole protocol ({who})" for who in cells if cell_key(workload, tier, who) in cut), "")
        timed = [q for q in both if q not in bad and not why]
        verdict, time = judge(nrese, other, timed)
        if by_plan and not why:
            why = missed(runs, cells, {"nrese": ours, system: mine}, answered, {"win": "nrese", "loss": system}.get(verdict))
        if why:
            verdict, time = "no-verdict", {}
        entry = {"case": name, "semantics": semantics or "-", "system": system, "run": directory.name,
                 "home_turf": (home_turfs or {}).get(case, ""), "publish": other["publish"],
                 "answers": "ok" if not problems else "; ".join(problems[:6]) + (" ..." if len(problems) > 6 else ""),
                 "checked": ("counts only" if not recorded else ("prompt-" if both_views else "") + "answers.json" if checked
                             else "relation counts" if both == [REASON] else "none: no verdict captured"),
                 "timed": f"{len(timed)}/{len(both)}", "client": "prompt" if by_plan else "plain" if set(both) - {REASON} else "-",
                 "verdict": verdict, "lead": by_plan and verdict in ("win", "loss"), **({"time": time} if time else {}),
                 **({"why": why} if why else {}), **({"types": "; ".join(sorted(types))} if types and timed else {})}
        if by_plan and time:
            entry["plain_client"] = {k: v for k, v in judge(*plain, timed)[1].items() if k in ("nrese_ms", "their_ms")}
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
