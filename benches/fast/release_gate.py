#!/usr/bin/env python3
"""The release gate (benches/PROTOCOL.md §5, "The release gate"): does the candidate regress,
beyond noise, on any workload, in time or memory, against each required baseline? And are
the §0 guards green and the W3C suites' counts what they must be?

    release_gate.py plan --max-gb GB [--cases A,B]
        the cases a host giving GB can run at their declared caps; the others, with why
    release_gate.py report --passes DIR --candidate NAME --side NAME=REV ... --require NAME,...
                           --harness-revision REV [--min-passes 4] [--diagnostic]
                           [--not-run CASE=WHY] [--round-one JSON] [--out MD] [--json JSON]
        the timed part: DIR holds the passes, pass-N-SIDE.json, each a full `fast.py run
        --reps 1 --prepared` report of one side's binaries over the same harness and data
    release_gate.py w3c LOGDIR --expected benches/fast/w3c-expected.toml [--run --identity ID] [--json JSON]
        the declared kits (--run: launched here first), each one's outcome and its suites' counts
    release_gate.py guards [--names NAMES] --log LOG [--run --identity ID] [--json JSON]
    release_gate.py verdict --candidate REV [--checkout DIR] --timed JSON [--timed JSON] --w3c JSON
                            --guards JSON [--full-correctness] [--out MD]
        every part, each bound to REV's tree (a check by its receipt), under the policy at REV
        (benches/release-tradeoffs.toml), the known open faults at REV named
        (scripts/lib/known-faults.tsv); --full-correctness: a cut that claims it needs that list, empty

Each subcommand exits 0 only when its part passes; `verdict` only when every part does.
"""
from __future__ import annotations

import argparse
import datetime
import fnmatch
import functools
import hashlib
import json
import math
import os
import platform
import random
import re
import secrets
import shlex
import statistics
import subprocess
import sys
import tomllib
from collections import Counter
from pathlib import Path
from typing import Callable, NamedTuple

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / "benches" / "suite"))
from suitekit import cases as cases_registry  # noqa: E402
from suitekit import driver, gatestats, manifest, paired  # noqa: E402
from suitekit.compare import counter_changes  # noqa: E402
from suitekit import hosts as hosts_registry  # noqa: E402
from suitekit.hosts import run_identity  # noqa: E402
from suitekit.checkout import STORED_OBJECTS, checkout_differs  # noqa: E402,F401

CAMPAIGN_BLOCKS = 2  # blocks a round at least (each: every case on every side, twice, as a palindrome)
LANDING_BLOCKS = 8
# A complete pair exits zero even when it records a release verdict failure (1); the first report says
# whether its pair is due, `pair_due`, which schedules it (2); its words say what the rounds showed,
# "nothing screened" or "screened, not confirmed", never "cleared" (3). Mode C plans only with a harness of
# this one.
PAIRED_REPORT_VERSION = 3
LANDING_CASES = ("load-entities", "load-threads", "q-snowflake", "q-star", "op-group", "commits-plain",
                 "commits-rdfs", "custom-tc", "rl-single-thread", "rl-clique", "ql-lubm10", "dl-pipeline",
                 "shacl-lubm", "deletes-tail", "writes-under-readers")
PASS_FILE = re.compile(r"pass-(\d+)-([A-Za-z0-9_.-]+)\.json$")


# --- plan --------------------------------------------------------------------------------------

def plan(catalog: list[dict], max_gb: float, selection: list[str] | None = None, min_gb: float = 0,
         big_gb: float | None = None, big_host: str = "the big part") -> tuple[list[str], dict, dict]:
    """The cases a host giving `max_gb` runs at their declared caps (those above `min_gb`: the big
    host's share), the cases a big host giving `big_gb` runs instead (`elsewhere`), and the
    others with why. A cap is never lowered to fit (PROTOCOL.md §3)."""
    run, not_run, elsewhere = [], {}, {}
    for case in catalog:
        if selection is not None and case["name"] not in selection:
            continue
        cap = case["cap_gb"]
        if cap <= min_gb:
            continue
        if cap <= max_gb:
            run.append(case["name"])
        elif big_gb is not None and cap <= big_gb:
            elsewhere[case["name"]] = f"its cap is {cap:g} GB: timed in {big_host} (giving {big_gb:g} GB)"
        else:
            not_run[case["name"]] = f"its cap is {cap:g} GB, the gate's host gives {max_gb:g} GB"
    return run, not_run, elsewhere


# --- passes and their schedule -----------------------------------------------------------------

def load_passes(directory: Path) -> list[dict]:
    passes = []
    for path in sorted(directory.glob("pass-*.json")):
        match = PASS_FILE.search(path.name)
        if match:
            report = json.loads(path.read_text(encoding="utf-8"))
            passes.append({"n": int(match.group(1)), "side": match.group(2), "path": path.name,
                           "report": report, "sidecar": sidecar(directory, report)})
    return passes


def sidecar(directory: Path, report: dict) -> dict | None:
    """The quiet-block-<n>.json beside a block's pass: its block's watch (release-gate.sh's watcher,
    version 1, before 8 Dec 2026; fast.py block's since), or None."""
    path = directory / f"quiet-block-{report.get('block')}.json"
    try:
        return json.loads(path.read_text(encoding="utf-8")) if path.is_file() else None
    except (OSError, ValueError):
        return None


def unwatched_why(p: dict) -> str | None:
    """Why a pass doesn't count as watched (None: it does). Its own `watch` (fast.py block, watcher
    version 2 or later), else its block's sidecar (load_passes()), whose version 1 counts."""
    w = p["report"].get("watch")
    if w is None and (w := p.get("sidecar")) is None:
        return "no watch record and no quiet-block sidecar"
    if "watch" in p["report"] and w.get("watcher", 1) < 2:
        return f"watcher version {w.get('watcher', 1)}"
    if w.get("verdict") not in ("quiet", "disturbed"):
        return w.get("why") or f"verdict {w.get('verdict')!r}"
    return None if w.get("samples") else "no samples"


def watched(passes: list[dict]) -> tuple[list[dict], dict]:
    """The passes a verdict may use, and the round's watch reading (benches/PROTOCOL.md, the
    disturbed block): a pass counts only when watched and found quiet. A block with a disturbed
    pass is left out, all its sides together (they shared one watcher), a repeat disturbed again
    too. The reading: "disturbed: rerun" when fewer blocks are left than ran, "unwatched" when a
    pass has no valid watch, else "quiet"; either of the first two blocks the round."""
    unwatched: dict = {}
    disturbed: dict = {}
    for p in passes:
        block = p["report"].get("block")
        w = p["report"].get("watch") or p.get("sidecar")
        if why := unwatched_why(p):
            unwatched.setdefault(block, why)
        elif w["verdict"] == "disturbed":
            disturbed.setdefault(block, (w, (p.get("sidecar") or {}).get("repeat")))
    kept = [p for p in passes if p["report"].get("block") not in disturbed and not unwatched_why(p)]
    ran, left = {p["report"].get("block") for p in passes}, {p["report"].get("block") for p in kept}
    problems = [f"block {b}: {'its repeat ' if repeat else ''}disturbed (work not the job's above a core in "
                f"{w.get('unowned_share', 0):.0%} of {w.get('samples', 0)} samples): left out, all its sides"
                for b, (w, repeat) in sorted(disturbed.items(), key=lambda x: str(x[0]))]
    problems += [f"block {b}: unwatched ({why})" for b, why in sorted(unwatched.items(), key=lambda x: str(x[0]))]
    verdict = "disturbed: rerun" if disturbed else "unwatched" if unwatched else "quiet"
    if verdict != "quiet":
        problems.insert(0, f"{verdict}: {len(left)} of {len(ran)} blocks watched and quiet")
    return kept, {"verdict": verdict, "problems": problems}




def schedule_errors(passes: list[dict], sides: list[str], min_blocks: int,
                    status_only: set[str] | None = None, layouts: int = 1) -> list[str]:
    """What the passes' schedule must be. A pass is one side's run of one block (fast.py block:
    pass-<n>-<side>.json with its block, run and layout). Every block has every side's two runs;
    within a block each case ran on the sides as a palindrome (A B C C B A, or a rotation), its six
    runs back to back (no other case between them: each side's two runs are then centred on the
    same instant whatever the runs' durations, research round 8); blocks didn't overlap. Every case
    is in at least `min_blocks` blocks (a declared outcome's in one, `status_only`) and, with
    `layouts` > 1, its blocks cover every layout, each as often to within one."""
    errors = []
    blocks: dict[int, list[dict]] = {}
    for p in passes:
        r = p["report"]
        if not isinstance(r.get("block"), int) or r.get("run") not in (1, 2):
            errors.append(f"{p['path']}: no block and run (not a pass of fast.py block)")
            continue
        if not r.get("finished") or not isinstance(r.get("finished_ns"), int):
            errors.append(f"{p['path']}: no end time (unfinished pass)")
        blocks.setdefault(r["block"], []).append(p)
    spans = []
    case_blocks: dict[str, list[int]] = {}
    case_layouts: dict[str, Counter] = {}
    for b, members in sorted(blocks.items()):
        runs = Counter((p["side"], p["report"]["run"]) for p in members)
        if set(runs) != {(s, r) for s in sides for r in (1, 2)} or any(n != 1 for n in runs.values()):
            errors.append(f"block {b}: its runs are {sorted(runs)}, not each side's two")
            continue
        layout = {p["report"].get("layout", 1) for p in members}
        if len(layout) != 1:
            errors.append(f"block {b}: its sides ran different layouts {sorted(layout)}")
        records = sorted(((rec.get("started_ns") or 0, rec.get("finished_ns") or 0, rec["case"], p["side"])
                          for p in members for rec in p["report"].get("records", [])), key=lambda x: x[0])
        if not records:
            continue
        spans.append((records[0][0], max(r[1] for r in records), b))
        i = 0
        while i < len(records):
            case = records[i][2]
            run = records[i:i + 2 * len(sides)]
            if [r[2] for r in run] != [case] * (2 * len(sides)):
                errors.append(f"block {b}: {case}'s runs aren't back to back")
                break
            seq = [r[3] for r in run]
            if seq != seq[::-1] or sorted(seq[:len(sides)]) != sorted(sides):
                errors.append(f"block {b}: {case} ran {'-'.join(r[3] for r in run)}, not a palindrome")
            case_blocks.setdefault(case, []).append(b)
            case_layouts.setdefault(case, Counter())[next(iter(layout))] += 1
            i += 2 * len(sides)
    spans.sort()
    for (s1, e1, a), (s2, e2, b) in zip(spans, spans[1:]):
        if s2 < e1:
            errors.append(f"blocks {a} and {b} overlap")
    for case, seen in sorted(case_blocks.items()):
        least = 1 if case in (status_only or set()) else min_blocks
        if len(seen) < least:
            errors.append(f"{case}: {len(seen)} blocks, at least {least}")
        counts = case_layouts[case]
        if layouts > 1 and case not in (status_only or set()):
            want = set(range(1, layouts + 1))
            if len(seen) >= layouts and set(counts) != want:
                errors.append(f"{case}: its blocks ran layouts {sorted(counts)}, not all of 1..{layouts}")
            if counts and max(counts.values()) - min(counts.get(k, 0) for k in want) > 1:
                errors.append(f"{case}: layouts unevenly covered {dict(sorted(counts.items()))}")
    return errors


def fleet_host_errors(passes: list[dict], host: str) -> list[str]:
    """Why the passes can't be judged as `host`'s, the fleet host the round names (an A-B-B-A's
    manifest, a timed part's report context), whose floor its verdict reads: a pass from another
    fleet host, or one that doesn't say (manifest.machine() `fleet_host`). The
    fleet may move a timed job between steps when a host's timing window closes, and passes timed
    elsewhere were judged by the first host's floor, "no loss shown". No host named: nothing to
    hold them to (a run outside a fleet job)."""
    if not host:
        return []
    found = [(p["report"].get("machine") or {}).get("fleet_host") for p in passes]
    out = []
    if unsaid := sum(1 for h in found if not h):
        out.append(f"{unsaid} passes don't say which fleet host ran them (machine.fleet_host): not judged as {host}'s")
    if elsewhere := sorted({h for h in found if h and h != host}):
        out.append(f"passes ran on {', '.join(elsewhere)}, not on {host}, the host the round names and whose floor "
                   "it reads: a job moved between hosts has no verdict")
    return out


def provenance_errors(passes: list[dict], sides: dict[str, str], harness: str, planned: list[str],
                      *, host_errors: list[str] | None = None, verified_binaries: dict | None = None) -> list[str]:
    """What each pass must say about itself: complete, one repetition of exactly the planned
    cases, the clean harness revision at start and end, its side's verified binaries (the same
    in every pass of the side), the same prepared data unchanged, one host and configuration."""
    errors, binaries, prepared, identities, options, layouts = [], {}, set(), set(), {}, {}
    all_verified = True
    registry = hosts_registry.public_registry() if passes else {}
    for p in passes:
        r, name = p["report"], p["path"]
        if r.get("reps") != 1:
            errors.append(f"{name}: {r.get('reps')} repetitions; a pass is one")
        own = r.get("planned_cases") or []
        if not own or not set(own) <= set(planned):
            errors.append(f"{name}: its cases are not of the gate's plan")
        seen = Counter(x.get("case") for x in r.get("records", []))
        if seen != Counter(own):
            errors.append(f"{name}: records {dict(seen - Counter(own)) or ''} beyond, "
                          f"{sorted(set(own) - set(seen))} missing")
        for key in ("git", "git_finished"):
            git = r.get(key) or {}
            if git.get("commit") != harness or git.get("dirty") != 0:
                errors.append(f"{name}: {key}: harness {git.get('commit')} dirty {git.get('dirty')}, "
                              f"expected {harness} clean")
        rev = sides.get(p["side"])
        for key in ("binaries", "binaries_finished"):
            b = r.get(key) or {}
            if not b.get("verified") or b.get("revision") != rev:
                all_verified = False
                errors.append(f"{name}: {key}: revision {b.get('revision')} verified {b.get('verified')}, "
                              f"expected {rev} verified")
        built = r.get("binaries") or {}
        hashes = built.get("sha256")
        if hashes != (r.get("binaries_finished") or {}).get("sha256"):
            all_verified = False
            errors.append(f"{name}: binaries changed during the pass")
        if not isinstance(hashes, dict) or not hashes:
            all_verified = False
        if not (r.get("instance") or {}).get("built"):
            # Blocks timing one cached instance of a build share its offset (lks-aa-20): no
            # independent units (fast.py block --fresh-copies).
            errors.append(f"{name}: timed its side's build in place, not a copy made for its block")
        layout = built.get("layout", 1)
        binaries.setdefault((p["side"], layout), set()).add(json.dumps(hashes, sort_keys=True))
        layouts.setdefault(p["side"], Counter())[layout] += 1
        info = r.get("prepared") or {}
        if not info:
            errors.append(f"{name}: not a prepared pass (fast.py run --prepared)")
        elif info.get("changed"):
            errors.append(f"{name}: prepared data changed during the pass: {info['changed'][:3]}")
        prepared.add(info.get("manifest_sha256"))
        options.setdefault(p["side"], set()).add(json.dumps(r.get("options"), sort_keys=True))
        identities.add(json.dumps({**run_identity(r.get("machine") or {}, r.get("started", ""), registry),
                                   "runtime": r.get("runtime")}, sort_keys=True))
    errors += [f"{side}: different binaries in its passes" + (f" of layout {layout}" if layout > 1 else "")
               for (side, layout), shas in binaries.items() if len(shas) > 1]
    if verified_binaries is not None and all_verified and all(len(shas) == 1 for shas in binaries.values()):
        for (side, layout), shas in binaries.items():
            verified_binaries.setdefault(side, {})[str(layout)] = json.loads(next(iter(shas)))
    # Builds of several layouts (release-gate.sh GATE_LAYOUTS): every side the same layouts as
    # often, so that a layout's luck falls on all alike.
    if len({json.dumps(sorted(c.items())) for c in layouts.values()}) > 1:
        errors.append("the sides ran different layouts: " +
                      "; ".join(f"{s} {dict(sorted(c.items()))}" for s, c in sorted(layouts.items())))
    errors += [f"{side}: different options in its passes" for side, opts in options.items() if len(opts) > 1]
    # The measurement (runs, warm-ups, repetitions: --measure's file) is the same for every side.
    measures = {(p["report"].get("options") or {}).get("measure") for p in passes}
    if len(measures) > 1:
        errors.append("the passes measured with different calibrations (fast.py --measure)")
    # Every side's perf lab keeps its timed window alike (a thread started in it on one side
    # only is a bias of microseconds: PROTOCOL.md §5, measurement-sides.toml).
    timings = {(p["report"].get("options") or {}).get("timing") for p in passes}
    if len(timings) > 1:
        errors.append("the sides' perf labs time differently: " + ", ".join(sorted(map(str, timings))))
    if len(prepared) > 1:
        errors.append("the passes read different prepared data")
    if len(identities) > 1:
        error = "not one host and configuration: " + " | ".join(sorted(identities))
        errors.append(error)
        if host_errors is not None:
            host_errors.append(error)
    return errors


# --- one case on one side ----------------------------------------------------------------------

def p50(values: list[float]) -> float:
    """The perf lab's own p50: the sorted samples' element at len / 2 (main and v2 alike)."""
    return sorted(values)[len(values) // 2]


def evidence(passes: list[dict], case: str) -> dict:
    """One side's evidence of a case, pass by pass, each pass's block and layout beside it."""
    out ={"status": [], "expected": [], "declared": [], "failed_checks": [], "failed_routes": [], "unchecked": 0, "notes": [],
           "refused": [],
           "samples": [], "blocks": [], "layouts": [],
           "process": [], "estimator": set(), "lifetime": [], "anon_kernel": [], "live": [], "kinds": set(),
           "phases": [], "cgroup": [], "qps": [],
           "client_peaks": [], "cache_peaks": [], "counters": {}, "batched": {},
           "digits": set(), "taxonomies": set(), "counts": {}, "judged": []}
    for p in passes:
        if case not in (p["report"].get("planned_cases") or [case]):
            continue  # a later block's pass, without this case (its noise needs no more)
        record = next((r for r in p["report"]["records"] if r.get("case") == case), None)
        out["blocks"].append(p["report"].get("block", p["n"]))
        out["layouts"].append(p["report"].get("layout", 1))
        if record is None:
            out["status"].append("missing")
            out["expected"].append("ok")
            out["declared"].append(False)
            for key in ("samples", "process", "lifetime", "anon_kernel", "live", "phases", "cgroup", "qps",
                        "client_peaks", "cache_peaks"):
                out[key].append({} if key in ("samples", "process", "phases", "qps", "client_peaks", "cache_peaks") else None)
            continue
        observations = record.get("observations") or []
        out["status"].append(record.get("status"))
        out["expected"].append(record.get("expected_outcome", "ok"))
        out["declared"].append(cases_registry.as_declared(record))
        # A query refused at its memory limit (fast.py QUERY_REFUSAL, an invocation's `refused`) has
        # no answer: its checks and routes are unanswered, not failed; the refusal is named instead,
        # and fails the case whatever it declares (state()). The record's own checks are its last
        # invocation's.
        gone = [o.get("refused") or {} for o in observations]
        last = gone[-1] if gone else {}
        checks = [c for c in record.get("checks", []) if not unanswered(c, last)] + \
            [c for o, g in zip(observations, gone) for c in o.get("checks", []) if not unanswered(c, g)]
        routes = [c for c in record.get("routes", []) if not unanswered(c, last)] + \
            [c for o, g in zip(observations, gone) for c in o.get("routes", []) if not unanswered(c, g)]
        out["refused"] += [f"{q} refused at its memory limit ({e[:160]})" for g in gone for q, e in sorted(g.items())
                           if f"{q} refused at its memory limit ({e[:160]})" not in out["refused"]]
        for key, items in (("failed_checks", checks), ("failed_routes", routes)):
            out[key] += [f"{c.get('path')}: expected {c.get('expected')}, got {c.get('got')}"
                         for c in items if c.get("ok") is False and
                         f"{c.get('path')}: expected {c.get('expected')}, got {c.get('got')}" not in out[key]]
        out["unchecked"] += sum(c.get("ok") is None for c in checks + routes)
        out["judged"].append(any(c.get("ok") is True for c in checks))
        out["notes"] += [n for n in record.get("notes", []) if n not in out["notes"]]
        out["estimator"] |= {o.get("estimator", "samples") for o in observations} or {"samples"}
        # A sample the perf lab didn't report is null (fast.py asks each run for the series the case
        # declares: an older perf lab writes no first_ms): such a list is no reading of its series
        # on this pass, which compare_case() then treats as any series a side doesn't report.
        out["samples"].append({s: v for s, v in (record.get("samples") or {}).items() if None not in (v or [])})
        process: dict[str, list[float]] = {}
        unreported = set()  # a null in any observation: the series isn't read on this pass at all
        for o in observations:
            for series, values in (o.get("samples") or {}).items():
                if values and None in values:
                    unreported.add(series)
                elif values:
                    process.setdefault(series, []).append(p50(values))
        out["process"].append({s: v for s, v in process.items() if s not in unreported})
        peaks = [o.get("peak_mib") for o in observations if o.get("peak_mib")] or \
            ([record["peak_mib"]] if record.get("peak_mib") else [])
        out["lifetime"].append(max(peaks) if peaks else None)
        out["kinds"] |= {o.get("peak_kind") for o in observations if o.get("peak_kind")}
        for key, field in (("anon_kernel", "anon_kernel_peak_bytes"), ("live", "peak_live_requested_bytes")):
            values = [o.get(field) for o in observations if isinstance(o.get(field), (int, float))]
            out[key].append(max(values) if values else None)
        phases: dict[str, float] = {}
        for o in observations or [record]:
            for phase, peak in (o.get("phase_peaks") or {}).items():
                if peak:
                    phases[phase] = max(phases.get(phase, 0), peak)
        out["phases"].append(phases)
        cgroups = [o.get("cgroup_peak_mib") for o in observations if o.get("cgroup_peak_mib")]
        out["cgroup"].append(max(cgroups) if cgroups else record.get("cgroup_peak_mib"))
        widths: dict[str, list[float]] = {}
        clients: dict[str, list[float]] = {}
        for o in observations or [record]:
            for level in o.get("throughput") or []:
                if level.get("qps") is not None:
                    widths.setdefault(str(level.get("clients")), []).append(level["qps"])
                if level.get("peak_mib") is not None:
                    clients.setdefault(str(level.get("clients")), []).append(level["peak_mib"])
        out["qps"].append(widths)
        out["client_peaks"].append(clients)
        out["cache_peaks"].append({mode: [v for v in values if v] for mode, values in
                                   (record.get("cache_peaks") or {}).items()})
        for o in observations:
            out["digits"] |= {process.get("time_digits") for process in o.get("processes") or [o]}
            out["taxonomies"] |= set(o.get("taxonomies") or [])
            # Every process's count of a query's rows, by sweep entry (an entry may change the answer).
            for q, n in (o.get("rows") or {}).items():
                if n is not None:
                    out["counts"].setdefault((q, (o.get("identity") or {}).get("sweep", 0)), set()).add(n)
            # A series batched in every observation: its smallest batch (perf_lab --batch).
            for q, k in (o.get("batched") or {}).items():
                out["batched"][q] = min(out["batched"].get(q, k), k)
        for q in [q for q in out["batched"] if not all(q in (o.get("batched") or {}) for o in observations)]:
            del out["batched"][q]
        for path, value in (record.get("counters") or {}).items():
            out["counters"].setdefault(path, []).append(value)
    return out


def unanswered(check: dict, refused: dict) -> bool:
    """A check (or route) of a query its invocation refused at its memory limit: no answer to judge."""
    path = str(check.get("path", ""))
    return path.startswith("q.") and path.split(".")[1] in refused


def state(e: dict, off_route_ok: bool = False) -> str:
    """ok (every pass ok), known (every pass ended as its case declares, not ok: cases.as_declared),
    or failed. A
    baseline off the route the harness asserts (an operator it hasn't) with every answer
    right is a valid time: ok with `off_route_ok`. A refused query fails it, whatever the
    case declares: no case declares a refusal (fast.py QUERY_MEMORY_LIMIT)."""
    if e.get("refused"):
        return "failed"
    fine = {"ok", "off-route"} if off_route_ok else {"ok"}
    if (e["status"] and all(s in fine for s in e["status"]) and not e["failed_checks"]
            and (off_route_ok or not e["failed_routes"])):
        return "ok"
    if e["status"] and all(d and x != "ok" for d, x in zip(e["declared"], e["expected"])):
        return "known"
    return "failed"


CAPABILITY = re.compile(r"unknown argument (\S+)|unknown ruleset (\S+)|No such file or dir|"
                        r"--queries DIR is required|examples/\S+: not found|not found")


def why_not(e: dict, side: str) -> str:
    """A baseline's case that isn't ok, in words: what it lacks, or how it ended."""
    statuses = ", ".join(f"{s} {n}" for s, n in Counter(e["status"]).items())
    if e["status"] and set(e["status"]) == {"absent"}:
        return f"{side} not run: {e['notes'][-1] if e['notes'] else 'declared absent'}"
    for note in e["notes"]:
        if match := CAPABILITY.search(note.replace("\\n", "\n")):
            return f"{side} can't run it ({match.group(0).strip()}; {statuses})"
    if e.get("refused"):
        return f"{side} refused a query ({e['refused'][0]}; {statuses})"
    if e["failed_checks"]:
        return f"{side}'s answer is wrong ({e['failed_checks'][0]}; {statuses})"
    return f"{side}: {statuses}" + (f" ({e['notes'][-1][:120]})" if e["notes"] else "")


def per_pass(values: list, key: str | None = None) -> list[list[float]]:
    """A dimension's values per pass, each a list."""
    out = []
    for v in values:
        v = v.get(key) if key is not None else v
        out.append(v if isinstance(v, list) else ([] if v is None else [v]))
    return out


def quantum(sides: list[list[list[float]]]) -> float:
    """The coarsest step every value of a series is a whole multiple of (1, 0.1, 0.01 ms; else
    0): a tool that reports milliseconds to one decimal (the EL classifier's phases), or a time
    derived from seconds to three (an older perf lab's open_s), moves in such steps. A reading of 0 is a
    whole multiple of every step, so it shows none, and fewer than four others may be whole by chance."""
    values = [v for side in sides for vs in side for v in vs if v]
    for q in (1.0, 0.1, 0.01):
        if len(values) >= 4 and all(abs(v / q - round(v / q)) < 1e-6 for v in values):
            return q
    return 0.0


def printed_step(entry: dict, key: str, series: str, e: dict) -> float:
    """What one side's times of a series move in, in ms: what its tool says it prints, or is known to (paired.step_of(),
    by the case's catalogue entry). A perf lab that says nothing may be an older, coarser one: then what its readings
    show too (quantum())."""
    digits = next(iter(e["digits"])) if len(e["digits"]) == 1 else None
    unit = paired.step_of(entry, f"time/{series}", digits, series in e["batched"], 0).unit
    known = digits is not None or entry.get("tool", "perf_lab") != "perf_lab"
    return unit if known else max(unit, quantum([per_pass(e[key], series)]))


def differing_rows(cand: dict, base: dict, side: str) -> dict[str, str]:
    """The queries two sides answered with different numbers of rows in any process, and what each counted: times of
    different work."""
    out = {}
    for q, entry in sorted(set(cand["counts"]) & set(base["counts"])):
        here, there = (sorted(e["counts"][(q, entry)]) for e in (cand, base))
        if here != there:
            out[q] = f"{q}: rows {here} here, {there} on {side}"
    return out


NO_READING = "reports none (unsupported by this baseline)"


def compare_case(cand: dict, base: dict, side: str, checked_queries: set[str], floor: dict | None = None,
                 entry: dict | None = None, names: frozenset[str] = frozenset()) -> dict:
    """The candidate's case against one baseline's (NAMES: cases.entry_names()), dimension by dimension, by blocks; `floor`:
    the case's A-A' noise floor on this host, per dimension (read_floor()); `entry`: its catalogue
    entry, which says what its tool prints (printed_step()). `not_compared`: each
    dimension deliberately not tested, with its reason (one this baseline doesn't support, or one
    whose loss of evidence blocks); gate() holds every other untested hypothesis an error."""
    import fast
    floor = floor or {}
    row = {"comparable": True, "dimensions": {}, "notes": [], "blocks": [], "reported": {}, "not_compared": {}}
    base_state = state(base, off_route_ok=True)
    if state(base) == "known" and state(cand) == "known":
        return {**row, "comparable": False, "reason": "a known issue on both sides (no timing verdict)"}
    if state(cand) == "known":
        # A wrong answer is the owner's policy's to accept or block (verdict(), BAR_OUTCOMES), wherever
        # the baselines stand; a declared limit where a baseline completed blocks here.
        if base_state == "ok" and not set(cand["status"]) & BAR_OUTCOMES:
            row["blocks"].append(f"stops at its declared outcome ({', '.join(sorted(set(cand['status'])))}) "
                                 f"where {side} completed")
        return {**row, "comparable": False, "reason": "the candidate's known issue"}
    if base_state != "ok":
        return {**row, "comparable": False, "reason": why_not(base, side)}
    if base["failed_routes"]:
        row["notes"].append(f"{side} is off the route the harness asserts ({base['failed_routes'][0]}); "
                            "its answers are right, its time compared")
    excluded = differing_rows(cand, base, side)
    for q, text in excluded.items():
        if q in checked_queries:
            row["notes"].append(f"{text}: the candidate's match its pinned answer; {side}'s time not compared")
            row["not_compared"][f"time/{q}"] = f"answers differ from {side}'s; the candidate's match the pinned ones"
        else:
            row["blocks"].append(f"{text}: answers differ and no check pins them")
            row["not_compared"][f"time/{q}"] = "answers differ (blocks)"
    layouts = {b: l for e in (cand, base) for b, l in zip(e["blocks"], e["layouts"])}
    bb, cb = base["blocks"], cand["blocks"]

    def judge_key(name, key, unit, higher=False, sub=None, step=None):
        bv, cv = per_pass(base[key], sub), per_pass(cand[key], sub)
        row["dimensions"][name] = dimension(bv, bb, cv, cb, layouts, unit, higher, step, floor.get(name, 0.0))

    adapted = "process-p50" in cand["estimator"] | base["estimator"]
    if adapted:
        row["notes"].append(f"times as one p50 per process on both sides ({side}'s perf lab reports no samples)")
    key = "process" if adapted else "samples"
    series = sorted({s for rep in cand[key] + base[key] for s in rep})
    for s in series:
        if s in excluded:
            continue
        if why := fast.ready_not_compared(f"time/{s}", side, names):
            row["notes"].append(f"time/{s}: {why}")
            row["not_compared"][f"time/{s}"] = why
            continue
        on_cand = all(s in rep for rep in cand[key])
        on_base = all(s in rep for rep in base[key])
        if not on_cand and on_base:
            row["blocks"].append(f"time/{s}: lost (on {side}, not on every pass of the candidate)")
            row["not_compared"][f"time/{s}"] = "lost on the candidate (blocks)"
            continue
        if not on_base:
            row["notes"].append(f"time/{s}: not on every pass of {side}, not compared")
            row["not_compared"][f"time/{s}"] = f"not on every pass of {side} (unsupported by this baseline)"
            continue
        k = min(cand["batched"].get(s, 1), base["batched"].get(s, 1))
        # The coarser side's step: a finer print on one side leaves the other's readings as coarse as they were.
        step = max(COUNTER_STEP["ms"] / k, *(printed_step(entry or {}, key, s, e) for e in (base, cand)))
        judge_key(f"time/{s}", key, "ms", sub=s, step=step)
    if not series:
        row["blocks"].append("no timing evidence")
    # Memory (research round 8): judged where both sides report them, the scope's anonymous and
    # kernel memory (Linux: its cgroup's anon + kernel, sampled; the file cache left out) and the
    # perf lab's peak live requested bytes; the process's own peak (VmHWM on Linux, peak private
    # commit on Windows: its kind is named) and the phases' are reported, as is the cgroup's.
    # A baseline that reports none doesn't support it (an older perf lab, another system): stated.
    # The candidate must then report it on every pass: a reading lost on the candidate blocks
    # (it left the hypothesis untested and the gate passed a confirmed loss).
    for name, field in (("memory/anon_kernel", "anon_kernel"), ("memory/live", "live")):
        on_base = [v is not None for v in base[field]]
        on_cand = [v is not None for v in cand[field]]
        if not any(on_base):
            row["not_compared"][name] = f"{side} {NO_READING}"
            if any(on_cand):
                row["notes"].append(f"{name}: {side} reports none, not compared")
        elif not all(on_cand):
            where = "on no pass" if not any(on_cand) else f"on {sum(on_cand)} of {len(on_cand)} passes"
            row["blocks"].append(f"{name}: the candidate reports it {where}, {side} does (its evidence lost)")
            row["not_compared"][name] = "missing on the candidate (blocks)"
        else:
            judge_key(name, field, "bytes")
    kinds = sorted(cand["kinds"] | base["kinds"]) or ["vmhwm"]
    for name, key_, unit, higher in (("qps", "qps", "qps", True),):
        for k in sorted({k for rep in cand[key_] + base[key_] for k in rep}):
            on_cand, on_base = (all(k in rep for rep in e[key_]) for e in (cand, base))
            if on_base and not on_cand:
                row["blocks"].append(f"{name}/{k}: lost (on {side}, not on every pass of the candidate)")
                row["not_compared"][f"{name}/{k}"] = "lost on the candidate (blocks)"
            elif on_base:
                judge_key(f"{name}/{k}", key_, unit, higher, sub=k)
            else:
                row["not_compared"][f"{name}/{k}"] = f"not on every pass of {side} (unsupported by this baseline)"
    reported = {}
    if any(base["lifetime"]) and any(cand["lifetime"]):
        reported[f"memory/{'+'.join(kinds)}"] = dimension(per_pass(base["lifetime"]), bb, per_pass(cand["lifetime"]),
                                                          cb, layouts, "MiB")
    for k in sorted({k for rep in cand["phases"] + base["phases"] for k in rep}):
        if all(k in rep for rep in base["phases"]) and all(k in rep for rep in cand["phases"]):
            reported[f"memory/phase/{k}"] = dimension(per_pass(base["phases"], k), bb, per_pass(cand["phases"], k),
                                                      cb, layouts, "MiB")
    row["reported"]["memory"] = {k: {f: v.get(f) for f in ("ratio", "ci", "p", "status")} for k, v in reported.items()}
    cgroups = [[v for v in e["cgroup"] if v] for e in (base, cand)]
    row["reported"]["cgroup_peak_mib"] = [statistics.median(v) if v else None for v in cgroups]
    common = {k: v for k, v in base["counters"].items() if k in cand["counters"]}
    grew, changes = counter_changes(common, {k: cand["counters"][k] for k in common})
    if changes:
        row["reported"]["work_counters"] = changes
    return row


def describe(r: dict) -> str:
    missing = (r.get("shapes") or {}).get("missing")
    lacking = f"; {missing} blocks without readings on one side" if missing else ""
    if r.get("ratio") is None:
        return f"{r.get('blocks', 0)} blocks with values on both sides{lacking}"
    ci = f" [{r['ci'][0]:.4f}, {r['ci'][1]:.4f}]" if r.get("ci") else ""
    flip = f", sign-flip p {r['p_sign_flip']:.3g}" if r.get("p_sign_flip") is not None else ""
    return (f"{fmt(r['base'])} -> {fmt(r['new'])} {r['unit']}, ratio {r['ratio']:.4f}{ci}, one-sided p {r['p']:.3g}"
            f"{flip}, {r['units']} units of {r['blocks']} blocks{lacking}")


def worse_end(r: dict) -> float | None:
    """The worse end of a dimension's interval, as a ratio: above 1 is worse."""
    if not r.get("ci"):
        return None
    return 1 / r["ci"][0] if r.get("higher_is_better") else r["ci"][1]


def block_contrasts(base: list[list[float]], base_blocks: list, new: list[list[float]], new_blocks: list,
                    layouts: dict, step: float = 0.0) -> tuple[list[float], list, float, float, Counter]:
    """Per block present on both sides: log(median of the candidate's values in it / median of the
    baseline's); the blocks' layouts; the medians of all the baseline's and candidate's values; and
    how many blocks had a median below the counter's step (`step`), on which side.

    A median below one step is a reading below the counter's resolution, never a missing one (the
    below-resolution design, 14 Nov 2026: dropping such blocks dropped exactly those where a cost
    appeared on one side). It stands for the middle of [0, step), step / 2, so a block where the
    baseline reads 0.0 and the candidate 5.0 counts as a loss and one where both read 0.0 as none.
    A median of 0 where the counter has no step (qps) is no reading: `zero`. A block of either side
    without a finite reading on both is `missing`, and its series incomplete: a missing reading
    never passes (below-resolution review: an empty list kept as the series' key left the other
    blocks to decide it, by its readings or by the test)."""
    def by_block(values, blocks):
        out: dict = {}
        for vs, b in zip(values, blocks):
            out.setdefault(b, []).extend(v for v in vs if isinstance(v, (int, float)) and math.isfinite(v))
        return out
    b_, n_ = by_block(base, base_blocks), by_block(new, new_blocks)
    contrasts, lays, shapes = [], [], Counter()
    shapes["missing"] = sum(1 for block in set(b_) | set(n_) if not (b_.get(block) and n_.get(block)))
    for block in sorted(set(b_) & set(n_), key=str):
        if b_[block] and n_[block]:
            mb, mn = statistics.median(b_[block]), statistics.median(n_[block])
            below_b, below_n = mb < step, mn < step
            if (mb <= 0 or mn <= 0) and step <= 0:
                shapes["zero"] += 1
                continue
            shapes[{(True, True): "both below", (True, False): "base below",
                    (False, True): "new below", (False, False): "measured"}[(below_b, below_n)]] += 1
            contrasts.append(math.log((step / 2 if below_n else mn) / (step / 2 if below_b else mb)))
            lays.append(layouts.get(block, 1))
    every_b = [v for vs in b_.values() for v in vs]
    every_n = [v for vs in n_.values() for v in vs]
    return contrasts, lays, (statistics.median(every_b) if every_b else None), \
        (statistics.median(every_n) if every_n else None), shapes


# The counters' own resolution (research round 8: not a tolerance; a difference within it the test
# doesn't reject is `unresolved`, never neutral): times to the printed step (printed_step(), batches
# dividing it), peaks in bytes where reported, else whole MiB.
COUNTER_STEP = {"ms": 0.001, "MiB": 1.0, "bytes": 1.0, "qps": 0.0}
# `verdict`'s exit when nothing else blocks and a timed row is neither confirmed nor bounded (verdict()): no pass.
UNDECIDED_EXIT = 6
# Verdicts below the counter's resolution, decided by the readings themselves and kept out of the
# Holm family (an untestable hypothesis there would only lower every other's alpha / m), each
# reported (the below-resolution design, 14 Nov 2026): every block below one step on both sides,
# covered by the case's whole run (COVER) or blocking; every block below it on the candidate alone,
# a gain; every block below it on the baseline alone, `emerged`: a cost appearing where there was
# none to time, which blocks unless the owner's [[emerged]] entry accepts it (no round can confirm
# it statistically in time: 2^-blocks over a family of about 1,200 needs 15 blocks).
OUTSIDE_FAMILY = ("below resolution", "vanished", "emerged")
# The timed series holding every other time series of its case: a classifier process's whole run.
COVER = f"time/{cases_registry.WHOLE_RUN}"


def uncovered(side: str, case: str, d: str, row: dict, declared) -> bool:
    """A series below resolution (both sides below the step in every block) that no measured,
    declared whole run of its case covers: it blocks (gate(); the A/A probe counts it too)."""
    cover = row["dimensions"].get(COVER)
    return row["dimensions"][d]["status"] == "below resolution" and not (
        d.startswith("time/") and d != COVER and hypothesis(side, case, COVER) in declared
        and cover is not None and cover["status"] not in OUTSIDE_FAMILY + ("incomplete",))


def dimension(base: list[list[float]], base_blocks: list, new: list[list[float]], new_blocks: list,
              layouts: dict, unit: str, higher_is_better: bool = False, step: float | None = None,
              floor: float = 0.0) -> dict:
    """One dimension: its block contrasts and the one-sided test of a loss (gatestats.loss_test),
    its spread at least the host's A-A' floor; or, every block below the counter's step on both
    sides or on the candidate alone, its verdict below resolution (OUTSIDE_FAMILY)."""
    step = COUNTER_STEP[unit] if step is None else step
    contrasts, lays, b, n, shapes = block_contrasts(base, base_blocks, new, new_blocks, layouts, step)
    r = gatestats.loss_test(contrasts, lays, higher_is_better, resolution=step, scale=b or 0, floor=floor)
    out = {"unit": unit, "higher_is_better": higher_is_better, "base": b, "new": n, "step": step, **r,
           "contrasts": [round(c, 6) for c in contrasts], "shapes": dict(shapes),
           "ratio": math.exp(r["mean_log"]) if r["mean_log"] is not None else None}
    if r["ci"]:
        # The interval of new/base (gatestats tests the worse direction: undo its sign).
        lo, hi = r["ci"]
        out["ci"] = [math.exp(-hi), math.exp(-lo)] if higher_is_better else [math.exp(lo), math.exp(hi)]
        if higher_is_better:
            out["ratio"] = math.exp(-r["mean_log"])
    below = shapes["both below"] + shapes["base below"] + shapes["new below"]
    if shapes["zero"] or shapes["missing"]:
        out["status"] = "incomplete"         # a zero where the counter has no step, or a block without readings
    elif contrasts and shapes["both below"] == len(contrasts):
        out["status"] = "below resolution"   # OUTSIDE_FAMILY: covered, or it blocks
    elif contrasts and shapes["new below"] == len(contrasts):
        out["status"] = "vanished"           # OUTSIDE_FAMILY: a gain
    elif contrasts and shapes["base below"] == len(contrasts):
        out["status"] = "emerged"            # OUTSIDE_FAMILY: blocks unless the owner accepts it
    elif r["verdict"] == "incomplete":
        out["status"] = "incomplete"
    elif r["p"] <= gatestats.ALPHA * gatestats.PAIR_WEIGHTS[0]:
        out["status"] = "loss shown"         # this round: a confirmation is due (rounds_needed)
    elif r.get("below_resolution") or below:
        out["status"] = "unresolved"         # within the counter's step: undecided below it
    else:
        out["status"] = "undecided"          # not screened, and this gate bounds no loss: never "no loss"
    return out


def better_shown(r: dict) -> bool:
    """A win: the whole interval on the better side."""
    end = worse_end(r)
    return end is not None and end < 1


def hypothesis(side: str, case: str, dimension_: str) -> str:
    return f"{side}|{case}|{dimension_}"


# The phases each classifier tool times (fast.py's samples(): the profile's fields it reports);
# a case's `phases` declares fewer where the tool can't resolve the others (benches/cases/README.md).
DL_TOOL_PHASES = cases_registry.TOOL_PHASES


def family_of(catalog: list[dict], cases: list[str], baselines: dict[str, str] | None = None,
              releases: dict[str, str] | None = None) -> list[str]:
    """The comparison family, declared before any result (research round 8): every planned
    case's series and gated metrics, against each baseline (name: revision; default BASE and MAIN; RELEASES: the
    release each is, where it is one). A case with a declared outcome is
    checked, not timed: it adds none; nor does a baseline the case declares `absent` (its product
    lacks the capability: named in the verdict, never compared)."""
    import fast
    names = names_of({"base": BASE, "main": MAIN} if baselines is None else baselines, releases or {})
    manifest_ = fast.case_manifest(catalog)
    by = {c["name"]: c for c in catalog}
    out = []
    for name in cases:
        case = by[name]
        if case.get("outcome", "ok") != "ok":
            continue
        tool = case.get("tool", "perf_lab")
        # A DL tool's phases and its whole run, their cover (COVER): the tableau's each file's, a
        # classifier's its process's.
        phases = fast.DL_PHASES if tool == "tableau" else DL_TOOL_PHASES.get(tool)
        series = manifest_["series"].get(name) or (
            list(case.get("phases") or ([*phases, cases_registry.WHOLE_RUN] if phases else ["_"])))
        dims = [f"time/{s}" for s in series]
        dims += [f"qps/{n}" for n in manifest_["clients"].get(name, [])]
        dims.append("memory/anon_kernel")
        # The perf lab's peak live bytes exist only where the case counts them (--count-live);
        # --count-allocations alone counts calls and bytes, as the baselines' perf labs do.
        if "--count-live" in case.get("args", []):
            dims.append("memory/live")
        out += [hypothesis(side, name, d) for side in names if lacks(case, names[side]) is None for d in dims
                if not fast.ready_not_compared(d, side, names[side])]
    return out


def names_of(baselines: dict[str, str], releases: dict[str, str]) -> dict[str, frozenset[str]]:
    """Each baseline (name: revision; RELEASES: its release) by the names entries call it (cases.entry_names())."""
    return {s: cases_registry.entry_names(rev, releases.get(s)) for s, rev in baselines.items()}


def lacks(case: dict, names: frozenset[str]) -> str | None:
    """The capability the catalogue says the baseline of these NAMES lacks for the case, if it does."""
    return next((what for name, what in (case.get("absent") or {}).items() if name in names), None)


def stated_releases(env: dict = os.environ) -> dict[str, str]:
    """The release each baseline is (GATE_RELEASES, `base=v1.5.1,main=v1.5.0`), as the job's planner found it by its tree
    (release_names()); the verdict checks it again. None in a paired look: its two trees must count alike."""
    found = pairs([x for x in env.get("GATE_RELEASES", "").split(",") if x and not env.get("GATE_PAIRED")], "GATE_RELEASES")
    if bad := [f"{s}={r}" for s, r in found.items() if s == "cand" or r not in cases_registry.RELEASES]:
        raise SystemExit(f"GATE_RELEASES: {', '.join(bad)}: a baseline and one of {', '.join(cases_registry.RELEASES)}")
    return found


def release_names(tree_of: Callable[[str], str | None], sides: dict[str, str]) -> dict[str, str]:
    """The release each side is, by its revision's tree; a side whose commit isn't here, or no release's, has none."""
    by_tree = {tree: name for name, tree in cases_registry.RELEASES.items()}
    return {s: by_tree[tree] for s, rev in sides.items() if (tree := tree_of(rev)) in by_tree}


def telling(reports: list[dict]) -> set[str]:
    """The baselines that only tell in every one of REPORTS that timed them: a confirmation times none of them
    (confirm_job()), and a report from before the roles names none, so both decide."""
    decides = {s for r in reports for s in r.get("baselines") or {} if s not in (r.get("tells") or [])}
    return {s for r in reports for s in r.get("tells") or []} - decides


def deciding(report: dict) -> dict:
    """REPORT's baselines, releases and roles as a confirmation has them: without the baselines that only tell."""
    tells = report.get("tells") or []
    return {**report, "tells": [], **{key: {s: v for s, v in (report.get(key) or {}).items() if s not in tells}
                                      for key in ("baselines", "releases")}}


def role_errors(reports: list[dict]) -> list[str]:
    """Why the roles REPORTS were read with don't hold: two of them disagree, or RELEASES gives others now."""
    def said(r: dict) -> list:
        return [r.get("baselines") or {}, r.get("releases") or {}, r.get("tells") or []]
    # A confirmation leaves out what only told in its part's round 1, its name with its build, and nothing else.
    seen = {json.dumps([{s: baselines.get(s) for s in releases}, releases, tells], sort_keys=True)
            for rounds in rounds_of(reports) for r in rounds
            for baselines, releases, tells in [said(rounds[0] if said(r) == said(deciding(rounds[0])) else r)]}
    return ([f"the reports name different releases, or roles: {' | '.join(sorted(seen))}"] if len(seen) > 1 else []) + [
        f"{', '.join(r['tells'])} only told in a report, but decides by its release" for r in reports
        if r.get("tells") and not set(r["tells"]) <= set(cases_registry.only_tell(r.get("releases") or {}))]


def declared_absent(catalog: list[dict], policy: "Policy", baselines: dict[str, str],
                    releases: dict[str, str] | None = None) -> dict[tuple[str, str], str]:
    """Each (case, baseline) a timed block doesn't run, and why: the case's catalogue entry says the
    baseline's product lacks the capability, or the owner's [[absence]] entry names it (names_of())."""
    out = {}
    for case in catalog:
        for side, names in names_of(baselines, releases or {}).items():
            if what := lacks(case, names):
                out[(case["name"], side)] = f"{side} has no {what}"
            elif e := absence_of(policy, names, case["name"]):
                out[(case["name"], side)] = f"absent by the owner's decision: {e['reason']}"
    return out


def block_layout(block: int, layouts: int) -> int:
    """The layout block `block` (from 1) runs: they rotate, so any K blocks in a row cover all K
    (research round 8: the old rotation never ran a third of the layouts when 3 divided K)."""
    return (block - 1) % layouts + 1 if layouts > 1 else 1


def block_step(gate_: list[str], n: int, harness: str, layout: int, plan_: str | None, revs: dict) -> list[str]:
    return [*gate_, "block", str(n), harness, str(layout), plan_ or "-",
            *(f"{side}={revs[side]}" for side in ("base", "main", "cand") if side in revs)]


def decide(parts: list[list[dict]]) -> dict:
    """Every declared hypothesis of every timed part through its rounds: its p-value per round, the
    combined p (gatestats.combine_rounds), and Holm over the whole family. `losses`: rejected
    (blocks unless an approved trade-off covers it); `pending`: a round that could still reject it
    hasn't run (round 2 for a round-1 p within 0.9 alpha; round 3 for one measured in round 2 that
    round 3 could still get rejected, whether or not round 1 flagged it: a loss first seen while
    confirming another is confirmed too, not dropped); `undecided`: every other row compared and not
    rejected. This gate bounds no loss, so none of them is shown to be no loss: a timed part with
    one is undecided, never passed (the owner's bar: no word says "no loss" without a bound). A baseline that only
    tells (telling()) has no hypothesis here."""
    family, rounds_p, where, untested, resolution = [], {}, {}, {}, {}
    tells = telling([r for rounds in parts for r in rounds])
    for rounds in parts:
        declared = [h for h in rounds[0].get("family") or list(rounds[0].get("pvalues", {})) if h.split("|", 1)[0] not in tells]
        family += [h for h in declared if h not in where]
        for h in declared:
            where[h] = rounds
        for k, report in enumerate(rounds[:3]):
            for h, p in (report.get("pvalues") or {}).items():
                rounds_p.setdefault(h, [None, None, None])[k] = p
        for report in rounds:
            for h, status in (report.get("resolution") or {}).items():
                resolution.setdefault(h, set()).add(status)
        # A declared hypothesis any round given didn't test, for the reason the gate gave
        # (compare_case), the statistical slots or not: not part of a pass however the rest comes
        # out (a fourth round's too).
        for report in rounds:
            for h, why in (report.get("not_compared") or {}).items():
                if h in declared:
                    untested.setdefault(h, why)
    # Decided below the counter's resolution in every round that ran it, tested in none and
    # compared in all (OUTSIDE_FAMILY): out of Holm, where its p of 1 would only lower every
    # other's alpha / m. One that a round tested, or didn't compare, stays in.
    outside = {h: sorted(resolution[h]) for h in family
               if h in resolution and h not in untested and all(p is None for p in rounds_p.get(h, [None]))}
    family = [h for h in family if h not in outside]
    combined = {h: gatestats.combine_rounds(rounds_p.get(h, [None, None, None])) for h in family}
    rejected = gatestats.holm(combined)
    # Round 3 where it could still decide: Holm rejects it if every hypothesis measured in round 2
    # came out of round 3 at p = 0 (Holm only rejects more as p-values fall, so nothing outside
    # that set ever can). With a large family that takes a round-2 p near alpha / m, not 0.1 alpha.
    third = {h for h in family
             if h not in rejected and len(where[h]) == 2 and rounds_p.get(h, [None] * 3)[1] is not None}
    best = gatestats.holm({h: gatestats.combine_rounds([*rounds_p[h][:2], 0.0]) if h in third else p
                           for h, p in combined.items()})
    pending = []
    for h in family:
        if h in rejected:
            continue
        ps = rounds_p.get(h, [None, None, None])
        if ps[0] is not None and ps[0] <= gatestats.ALPHA * gatestats.PAIR_WEIGHTS[0] and len(where[h]) < 2:
            pending.append(h)
        elif h in third and h in best:
            pending.append(h)
    undecided = [h for h in family if h not in rejected and h not in pending and h not in untested]
    return {"family": family, "m": len(family), "combined": combined, "rounds": rounds_p,
            "losses": sorted(rejected, key=lambda h: combined[h]), "pending": pending, "undecided": undecided,
            "not_compared": {h: untested[h] for h in family if h in untested}, "outside": outside}


# --- the owner's policy: trade-offs and exceptions (benches/release-tradeoffs.toml) -------------

# The one file that accepts what the bar forbids, read at the candidate's commit by `verdict`
# (release_verdict()), never from a report: a report holds what its harness tree held.
POLICY_FILE = "benches/release-tradeoffs.toml"
# Bar exceptions and trade-offs are the approver's alone, whom the candidate's policy file names
# (`approver`), as it names the entries; the gate's code, the launching commit's, names nobody, so a
# newer gate judges an older candidate by that candidate's file. An entry carries the approver's
# words and where they were said.
AUTHORITY_KEYS = {"approved", "by", "reason", "quote", "source"}
TRADEOFF_KEYS = {"case", "dimension", "max_ratio", "pays_with"} | AUTHORITY_KEYS
EXCEPTION_KEYS = {"case", "outcome"} | AUTHORITY_KEYS
ABSENCE_KEYS = {"side", "port"} | AUTHORITY_KEYS  # and its scope: `cases` or `pattern`, one of them
EMERGED_KEYS = {"case", "dimension", "max"} | AUTHORITY_KEYS
# Rows the approver accepted for a release with nothing that pays for them: the reading accepted,
# printed beside the row's flag. The verdict derives nothing from it; the flag stands.
ACCEPTED_KEYS = {"release", "against", "baseline_commit", "tree", "rows"} | AUTHORITY_KEYS
ACCEPTED_ROW_KEYS = {"row", "case", "dimension", "ratio", "interval"}
# The outcomes the bar forbids, which only an owner exception accepts: a wrong answer. A declared
# limit (memory-limit, gave-up, timeout, unsupported) blocks where a baseline completes (compare_case)
# and is named where none does; it is neither a wrong answer nor a loss.
BAR_OUTCOMES = {"wrong"}


class Policy(NamedTuple):
    """The owner's approved trade-offs, exceptions and absences, and what's wrong with the file (no
    entry counts while anything is)."""
    tradeoffs: list[dict]
    exceptions: list[dict]
    errors: list[str]
    absences: tuple[dict, ...] = ()
    emerged: tuple[dict, ...] = ()
    approver: str = ""
    accepted: tuple[dict, ...] = ()   # one per row, its entry's release, baseline, tree and approval in it


NO_POLICY = Policy([], [], [])


def authority_error(what: str, e: dict, approver: str) -> str | None:
    """An entry by another name than the file's approver (its keys' types read before, shape_errors)."""
    if e["by"] != approver:
        return f"{what}: by {e['by']!r}: only the file's approver, {approver!r}, approves what the bar forbids"
    return None


def is_name(v) -> bool:
    return isinstance(v, str) and bool(v.strip())


def is_baseline(v) -> bool:
    return isinstance(v, str) and v in cases_registry.BASELINES


# The type each key of an entry must have, whatever its kind, read once before any use (a membership,
# a comparison, a format, a key), so that a malformed entry is an error, one message per fault, and
# never a raise: this loader also decides fast.py's absences.
KEY_SHAPES = {
    "by": (is_name, "a name"), "reason": (is_name, "a text"), "quote": (is_name, "a text"), "source": (is_name, "a text"),
    "approved": (lambda v: isinstance(v, (str, datetime.date)) and not isinstance(v, datetime.datetime)
                 and bool(re.fullmatch(r"\d{4}-\d{2}-\d{2}", str(v))), "a date (YYYY-MM-DD)"),
    "case": (is_name, "a name"), "dimension": (is_name, "a name"), "outcome": (is_name, "a name"),
    "port": (is_name, "a text"), "pattern": (is_name, "a pattern"),
    "against": (is_baseline, "a baseline (base, main) or a release"), "side": (is_baseline, "a baseline (base, main) or a release"),
    "cases": (lambda v: isinstance(v, list) and bool(v) and all(map(is_name, v)), "a list of case names"),
    "max_ratio": (lambda v: number(v) and v > 1, "a finite number above 1"),
    "max": (lambda v: number(v) and v > 0, "a finite number above 0"),
    "pays_with": (lambda v: isinstance(v, dict) and set(v) == {"case", "dimension"} and all(map(is_name, v.values())),
                  "the case and dimension of the win"),
    "release": (lambda v: isinstance(v, str) and bool(re.fullmatch(r"[\w.+-]+", v)), "one word"),
    "baseline_commit": (lambda v: isinstance(v, str) and bool(re.fullmatch(r"[0-9a-f]{7,40}", v)), "a commit"),
    "tree": (lambda v: isinstance(v, str) and bool(re.fullmatch(r"[0-9a-f]{7,40}", v)), "a tree"),
}


def shown(v) -> str:
    """V for a message, never a raise: an integer past Python's digit limit can't be printed."""
    if type(v) is int and abs(v) >= 10 ** 40:
        return f"an integer of {v.bit_length()} bits"
    text = repr(v)
    return text if len(text) <= 80 else f"a {type(v).__name__} of {len(text)} characters"


def shape_errors(what: str, e: dict, keys: set) -> list[str]:
    """One message per fault of E: each of KEYS missing, each key whose value hasn't its type (KEY_SHAPES)."""
    missing = [f"{what}: missing {', '.join(sorted(keys - set(e)))}"] if keys - set(e) else []
    return missing + [f"{what}: {k}: {why}, not {shown(e[k])}" for k, (ok, why) in KEY_SHAPES.items()
                      if k in e and not ok(e[k])]


def load_policy(text: str) -> Policy:
    """The policy file's entries, each checked. A trade-off names a case, a dimension, optionally
    the baseline (`against`), the largest ratio its loss may reach (the worse end of its interval),
    and the win that pays for it (`pays_with`: case and dimension, which must show as better in
    the same report). An exception names a case and the outcome it accepts there. An absence names
    the cases (`cases`, or a `pattern` of their names) a baseline (`side`) isn't compared on, why,
    and the `port` planned to compare them. An emerged entry names a case, a dimension, optionally
    the baseline (`against`), and the largest candidate median (`max`, in the dimension's unit) a
    cost appearing from below the counter's step may reach. An accepted entry names the rows the
    approver accepted for a `release` against a baseline (`against`, at `baseline_commit`): each row's
    number in the table accepted, its case, dimension, and the ratio and interval read on the entry's
    `tree`. Each carries the approval of the file's
    `approver`: `approved` (date), `by`, `reason`, `quote` (the approver's words) and `source`. A file
    from before `approver` is read as approved by its entries' one name; two names are an error."""
    try:
        data = tomllib.loads(text)
    except (tomllib.TOMLDecodeError, ValueError) as error:   # ValueError: an integer past Python's digit limit
        return Policy([], [], [f"not TOML: {str(error)[:200]}"])
    tables = {"tradeoff", "exception", "absence", "emerged", "accepted"}
    errors = [f"unknown table {k!r} (tradeoff, exception, absence, emerged, accepted)"
              for k in sorted(set(data) - tables - {"approver"})]
    tradeoffs, exceptions = data.get("tradeoff", []), data.get("exception", [])
    absences, emerged, known = data.get("absence", []), data.get("emerged", []), data.get("accepted", [])
    for key, entries in (("tradeoff", tradeoffs), ("exception", exceptions), ("absence", absences),
                         ("emerged", emerged), ("accepted", known)):
        if not (isinstance(entries, list) and all(isinstance(e, dict) for e in entries)):
            errors.append(f"{key}: an array of tables ([[{key}]]), not {type(entries).__name__}")
    if errors:
        return Policy([], [], errors)
    names = {e["by"] for e in tradeoffs + exceptions + absences + emerged + known if isinstance(e.get("by"), str)}
    approver = data.get("approver", next(iter(names)) if len(names) == 1 else None)
    if (names or "approver" in data) and not (isinstance(approver, str) and approver.strip()):
        return Policy([], [], ["the file's approver: an `approver` name, or in a file from before it its entries' "
                               f"one name, not {data.get('approver')!r} and {sorted(names)}"])
    for i, e in enumerate(tradeoffs, start=1):
        if bad := shape_errors(f"trade-off {i}", e, TRADEOFF_KEYS):
            errors += bad
        elif error := authority_error(f"trade-off {i}", e, approver):
            errors.append(error)
    for i, e in enumerate(exceptions, start=1):
        if bad := shape_errors(f"exception {i}", e, EXCEPTION_KEYS):
            errors += bad
        elif error := authority_error(f"exception {i}", e, approver):
            errors.append(error)
        elif e["outcome"] not in BAR_OUTCOMES:
            errors.append(f"exception {i}: outcome {e['outcome']!r}: an exception accepts "
                          f"{', '.join(sorted(BAR_OUTCOMES))} (a declared limit needs none)")
    for i, e in enumerate(absences, start=1):
        scope = [k for k in ("cases", "pattern") if k in e]
        if bad := shape_errors(f"absence {i}", e, ABSENCE_KEYS):
            errors += bad
        elif error := authority_error(f"absence {i}", e, approver):
            errors.append(error)
        elif scope not in (["cases"], ["pattern"]):
            errors.append(f"absence {i}: its cases: a list (`cases`) or a pattern of their names (`pattern`), one")
    for i, e in enumerate(emerged, start=1):
        if bad := shape_errors(f"emerged {i}", e, EMERGED_KEYS):   # TOML true is no limit: `max` a number, not a bool
            errors += bad
        elif error := authority_error(f"emerged {i}", e, approver):
            errors.append(error)
    rows = []
    for i, e in enumerate(known, start=1):
        extra = [f"accepted {i}: unknown {', '.join(sorted(set(e) - ACCEPTED_KEYS))}"] if set(e) - ACCEPTED_KEYS else []
        if bad := shape_errors(f"accepted {i}", e, ACCEPTED_KEYS) + extra:   # extra: a mistyped key, or a tolerance
            errors += bad
        elif error := authority_error(f"accepted {i}", e, approver):
            errors.append(error)
        elif not (isinstance(e["rows"], list) and e["rows"] and all(map(accepted_row, e["rows"]))):
            errors.append(f"accepted {i}: rows: each its number, case, dimension, and ratio within its interval")
        else:
            rows += [{**r, **{k: e[k] for k in ACCEPTED_KEYS - {"rows"}}} for r in e["rows"]]
    if len({(r["against"], r["case"], r["dimension"]) for r in rows}) < len(rows):
        errors.append("accepted: a case and dimension listed twice against one baseline")
    return Policy([], [], errors) if errors else Policy(tradeoffs, exceptions, [], tuple(absences), tuple(emerged),
                                                        approver or "", tuple(rows))


def number(x) -> bool:
    """A finite number, not a bool; an integer too large for a float is none (math.isfinite raises)."""
    return (type(x) is int and abs(x) < 2 ** 53) or (type(x) is float and math.isfinite(x))


def accepted_row(r) -> bool:
    """A row of an accepted entry: its number in the table, case, dimension, and the ratio
    read with its interval [low, high] around it."""
    return (isinstance(r, dict) and set(r) == ACCEPTED_ROW_KEYS and type(r["row"]) is int and r["row"] > 0
            and is_name(r["case"]) and is_name(r["dimension"])
            and number(r["ratio"]) and isinstance(r["interval"], list) and len(r["interval"]) == 2
            and all(map(number, r["interval"])) and r["interval"][0] <= r["ratio"] <= r["interval"][1])


def reading(r) -> str:
    """A row's reading in this run's report (R, its dimension record): ratio and interval; below the
    counter's step, its medians, unit and step (its ratio there is the step's midpoint on both sides)."""
    if not isinstance(r, dict):
        return "no reading in the report"
    if r.get("status") in OUTSIDE_FAMILY and all(number(r.get(k)) or r.get(k) is None for k in ("base", "new")):
        unit = r["unit"] if isinstance(r.get("unit"), str) else "(no unit)"
        step = f"step {r['step']:g}" if number(r.get("step")) else "no step in the report"
        return f"{r['status']}: {fmt(r.get('base'))} -> {fmt(r.get('new'))} {unit}, {step}"
    ci = r.get("ci")
    if number(r.get("ratio")) and isinstance(ci, list) and len(ci) == 2 and all(map(number, ci)):
        return f"{r['ratio']:.3f} [{ci[0]:.3f}, {ci[1]:.3f}]"
    return "no reading in the report"


def speaks_of(e: dict, names: frozenset[str]) -> bool:
    """Whether an entry's `against` is the baseline of these NAMES; without one it speaks of both old builds, no release."""
    return bool({e["against"]} & names if "against" in e else names & set(cases_registry.ENTRY_BUILDS))


def known_note(policy: Policy, names: frozenset[str], case: str, dimension_: str, r: dict | None) -> str:
    """Beside a flag: this run's reading (R, reading()) and the one the approver accepted for the row;
    '' for a row no accepted entry names."""
    k = next((k for k in policy.accepted if speaks_of(k, names) and (k["case"], k["dimension"]) == (case, dimension_)), None)
    if k is None:
        return ""
    now = f"; now {reading(r)}"
    return (f"{now}; known, accepted for {k['release']}, row {k['row']}: {k['ratio']} [{k['interval'][0]}, "
            f"{k['interval'][1]}] on tree {k['tree']} against {k['against']} at {k['baseline_commit'][:12]} "
            f"(approved {k['approved']})")


def emerged_accepted(policy: Policy, names: frozenset[str], e: dict) -> dict | None:
    """The owner's emerged entry covering this cost (its case, dimension and baseline, the
    candidate's median at most its `max`), if one does."""
    return next((t for t in policy.emerged if (t["case"], t["dimension"]) == (e["case"], e["dimension"])
                 and speaks_of(t, names) and e["new"] is not None and e["new"] <= t["max"]),
                None)


def absence_of(policy: Policy, names: frozenset[str], case: str) -> dict | None:
    """The owner's absence entry naming this case (or a pattern matching it) on the baseline of these NAMES."""
    return next((e for e in policy.absences if e["side"] in names and
                 (case in e.get("cases", []) or "pattern" in e and fnmatch.fnmatchcase(case, e["pattern"]))), None)


def accepted(tradeoffs: list[dict], names: frozenset[str], side: str, case: str, dimension_: str, r: dict,
             comparisons: dict) -> dict | None:
    """The approved trade-off covering this loss, if one does: its case, dimension and baseline,
    the loss's interval within its max_ratio, and its paying win there."""
    for t in tradeoffs:
        if (t["case"], t["dimension"]) != (case, dimension_) or not speaks_of(t, names):
            continue
        end = worse_end(r)
        if end is None or end > t["max_ratio"]:
            continue
        win = comparisons.get(side, {}).get(t["pays_with"]["case"], {}).get("dimensions", {}).get(
            t["pays_with"]["dimension"])
        if win and better_shown(win):
            return t
    return None


def noise_floor(summary: dict) -> dict:
    """The host's noise floor from an A-A' gate (every side the same revision; fast.py block's copies
    make them different instances): per case and dimension, the sd of one block's log contrast,
    pooled over the baselines. lks-aa-20 (20 Oct 2026): the instances' offsets reached 0.045 on
    creaders' read p50 against 0.0075 between the blocks of one instance."""
    revisions = {summary["candidate"]["revision"], *summary["baselines"].values()}
    if len(revisions) != 1:
        raise ValueError(f"not an A-A' run: the sides are {len(revisions)} revisions")
    if summary["errors"]:
        raise ValueError("its passes don't qualify: " + "; ".join(summary["errors"][:3]))
    pooled: dict = {}
    for rows in summary["comparisons"].values():
        for case, row in rows.items():
            for d, r in row["dimensions"].items():
                c = r.get("contrasts") or []
                if len(c) >= 2:
                    pooled.setdefault(case, {}).setdefault(d, []).append((statistics.variance(c), len(c) - 1))
    cases = {case: {d: math.sqrt(sum(v * df for v, df in vs) / sum(df for _, df in vs)) for d, vs in dims.items()}
             for case, dims in pooled.items()}
    blocks = len({p["block"] for p in summary["passes"]})
    return {"host": ", ".join(map(str, summary["host"])), "blocks": blocks, "cases": cases}


def write_floor(floor: dict, source: str) -> str:
    lines = [f"# The A-A' noise floor of {floor['host']} (release_gate.py floor; benches/PROTOCOL.md §5):",
             "# per case and dimension, the sd of one block's log contrast between copies of one build.",
             f"# From {source}, {floor['blocks']} blocks. Written by the tool, not by hand.",
             f'source = "{source}, {floor["blocks"]} blocks"', ""]
    for case, dims in sorted(floor["cases"].items()):
        lines.append(f'[cases."{case}"]')
        lines += [f'"{d}" = {sd:.6f}' for d, sd in sorted(dims.items())] + [""]
    return "\n".join(lines)


def read_floor(path: Path) -> dict | None:
    """A host's floor (noise-floor/<host>.toml), or None where none was measured."""
    if not path.is_file():
        return None
    return as_floor(path.name, tomllib.loads(path.read_text(encoding="utf-8")))


def host_floor(host: str) -> dict | None:
    """Host `host`'s floor where this process finds it: in a fleet job, the floors the job carries;
    else the private overlay's noise-floor/ where one is set, else here (suitekit/hosts.py floor())."""
    found = hosts_registry.floor(host)
    return as_floor(*found) if found else None


def as_floor(name: str, data: dict) -> dict:
    return {"source": f"{name}: {data.get('source', '?')}", "cases": data.get("cases", {})}


def round_inputs(host: str, environ: dict | None = None) -> dict:
    """Snapshot the timing inputs before the round is measured."""
    overlay = hosts_registry.resolve_overlay(environ)
    found = (overlay.floor(host) if overlay else hosts_registry.public_floor(host)) if host else None
    return {"overlay": overlay.identity if overlay else None, "floor": as_floor(*found) if found else None}


def valid_round_inputs(inputs: object) -> bool:
    if not isinstance(inputs, dict) or set(inputs) != {"overlay", "floor"}:
        return False
    floor = inputs["floor"]
    return hosts_registry.valid_identity(inputs["overlay"]) and (floor is None or (
        isinstance(floor, dict) and isinstance(floor.get("source"), str) and isinstance(floor.get("cases"), dict)
        and all(isinstance(dims, dict) and all(type(value) in (float, int) and math.isfinite(value) and value >= 0
                                             for value in dims.values()) for dims in floor["cases"].values())))


def pass_inputs(passes: list[dict], expected: dict | None = None) -> tuple[dict | None, list[str]]:
    if not passes:
        return None, ["no passes with recorded timing inputs"]
    inputs = passes[0]["report"].get("timing_inputs")
    if not valid_round_inputs(inputs):
        return None, ["the passes do not record a recoverable timing floor and overlay"]
    if (expected is not None and inputs != expected) or any(
            p["report"].get("timing_inputs") != inputs or
            (p["report"].get("machine") or {}).get("overlay") != inputs["overlay"] for p in passes):
        return None, ["the round's timing floor or overlay differs between its evidence"]
    return inputs, []


def private_report(report: dict) -> bool:
    return (hosts_registry.private_run(report.get("machine") or {})
            or (report.get("timing_inputs") or {}).get("overlay") is not None
            or bool((report.get("context") or {}).get("host")))


def round_input_errors(parts: list[list[dict]]) -> list[str]:
    readings = [[report.get("timing_inputs") for report in rounds] for rounds in parts]
    if any(not valid_round_inputs(inputs) for rounds in readings for inputs in rounds):
        return ["a round has no recoverable timing floor and overlay"]
    if len({inputs["overlay"] for rounds in readings for inputs in rounds}) > 1:
        return ["the rounds used different private overlays"]
    if any(any(inputs["floor"] != rounds[0]["floor"] for inputs in rounds[1:]) for rounds in readings):
        return ["the rounds of a timed part used different floors"]
    return []


def quiet_verdicts(directory: Path) -> tuple[dict, list[str]]:
    """Each block's quiet-watcher verdict (release-gate.sh block: quiet-block-<n>.json), and a
    note for each block work that isn't the job's own disturbed (scripts/lib/quiet-watch.py
    suspends only the job's own: other work is left running and its load recorded), or whose
    suspensions weren't all resumed. A disturbed block was left out and run once more
    (quiet-block-<n>-disturbed-<t>.json, its reports disturbed-*); a repeat disturbed again
    ("repeat") is left out too, since 8 Dec 2026 (watched())."""
    verdicts, notes = {}, []
    for n in sorted({int(m.group(1)) for p in directory.glob("quiet-block-*-disturbed-*.json")
                     if (m := re.search(r"quiet-block-(\d+)-disturbed-\d+\.json$", p.name))}):
        notes.append(f"block {n}: disturbed: left out of the statistics (both sides, kept as disturbed-*) "
                     "and run once more")
    found = [(int(m.group(1)), p) for p in directory.glob("quiet-block-*.json")
             if (m := re.search(r"quiet-block-(\d+)\.json$", p.name))]
    for n, path in sorted(found):
        try:
            v = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            notes.append(f"block {n}: its quiet verdict can't be read ({path.name})")
            continue
        verdicts[n] = v
        if v.get("verdict") == "disturbed":
            notes.append(f"block {n}: {'its repeat ' if v.get('repeat') else ''}disturbed"
                         f"{', left out' if v.get('repeat') else ''}: work that isn't this job's used more than a core in "
                         f"{v.get('unowned_share', 0):.0%} of {v.get('samples', 0)} samples (left running, never suspended)")
        if v.get("not_resumed"):
            notes.append(f"block {n}: suspensions not resumed: {v['not_resumed']}")
    return verdicts, notes


def fmt(x) -> str:
    return "-" if x is None else f"{x:.4g}"


# --- the timed part ----------------------------------------------------------------------------

def orders_of(verified_binaries: dict | None) -> set[str]:
    """The link orders whose builds a round's passes verified, on any side ("1": the plain build)."""
    return {order for by_order in (verified_binaries or {}).values() for order in by_order}


def confirmation_layout_errors(context: dict, verified_binaries: dict) -> list[str]:
    """Why a confirmation round of a one-layout gate (context round 1 or later, layouts 1) is not
    shown to have run every side's build in one link order, another than the plain build's, decided by
    the builds the passes verified (their recorded layout and hashes), not by when they ran. Round 1
    (round 0) and a gate of several layouts, which rotates them, need nothing here."""
    try:
        round_, layouts = int(context.get("round", 0) or 0), int(context.get("layouts", 1) or 1)
    except (TypeError, ValueError):
        return [f"the round's context names no round and layout count ({context.get('round')!r}, "
                f"{context.get('layouts')!r})"]
    if round_ < 1 or layouts > 1:
        return []
    if not (orders := orders_of(verified_binaries)):
        return [f"confirmation round {round_}: no verified builds, so none shown to be in a link order of its own"]
    if "1" in orders:
        return [f"confirmation round {round_}: {side} ran its plain build, not one in the round's link order"
                for side, by_order in sorted(verified_binaries.items()) if "1" in by_order]
    return [] if len(orders) == 1 else [f"confirmation round {round_}: its sides ran link orders {', '.join(sorted(orders))}, not one"]


# The timed binaries a layout shuffles (release-gate.sh build, layouts 2..K), as release paths.
PLACED_TOOLS = tuple(f"release/examples/{t}" for t in ("perf_lab", "tableau_consistency", "context_classify",
                                                       "classify")) + ("release/nrese-server",)


def confirmation_round_errors(parts: list[list[dict]]) -> list[str]:
    """For every confirmation report of a release gate, before any round is combined, decided from the
    builds the reports recorded, whatever harness or build script wrote them: confirmation_layout_errors();
    the same candidate and baselines as round 1 (those that only told there may be left out), whose timed sides (the
    candidate, and each baseline that isn't an earlier one's build) must all be present; a link order no earlier round ran; and each side's timed binaries (PLACED_TOOLS) other files than any earlier round's. A report its own check refused, one
    from a harness that records no builds, one that folded a side round 1 timed, or a build holding one of an
    earlier round's binaries (a build script that copied it) confirms nothing. Landing rounds keep the plain
    build."""
    def sides_of(report: dict) -> tuple:
        return (report.get("candidate") or {}).get("revision"), report.get("baselines") or {}

    def layouts_of(report: dict):
        try:
            return int((report.get("context") or {}).get("layouts", 1) or 1)
        except (TypeError, ValueError):
            return None

    errors = []
    for rounds in parts:
        numbers = [(r.get("context") or {}).get("round") or 0 for r in rounds]
        # One given twice would confirm itself, or push a later one out. A landing's one report is of its pair.
        if len(set(numbers)) < len(numbers) or not rounds[0].get("landing") and numbers != list(range(len(numbers))):
            errors.append(f"{(rounds[0].get('context') or {}).get('prefix') or 'a timed part'}: its reports are of rounds "
                          f"{', '.join(map(str, numbers))}, not each one from 0 on once")
            continue
        for nth, report in enumerate(rounds):
            if report.get("landing"):
                continue
            ctx = report.get("context") or {}
            built = report.get("verified_binary_hashes") or {}
            found = confirmation_layout_errors(ctx, built)
            errors += found
            if found or int(ctx.get("round", 0) or 0) < 1:
                continue
            # The gate's mode is round 1's: a confirmation that declares another layout count is no confirmation.
            mode = layouts_of(rounds[0])
            if mode is None or mode < 1:
                errors.append(f"confirmation round {ctx['round']}: round 1 names no layout count of 1 or more")
                continue
            if layouts_of(report) != mode:
                errors.append(f"confirmation round {ctx['round']}: its layout count is not round 1's")
                continue
            if sides_of(report) not in (sides_of(rounds[0]), sides_of(deciding(rounds[0]))):
                errors.append(f"confirmation round {ctx['round']}: its candidate and baselines are not round 1's")
                continue
            if mode > 1:  # several layouts rotate; nothing more is asked of a confirmation here
                continue
            timed, seen = ["cand"], set()
            for side, rev in (report.get("baselines") or {}).items():
                if rev not in seen:
                    timed.append(side)
                    seen.add(rev)
            (order,), earlier = orders_of(built), [r.get("verified_binary_hashes") or {} for r in rounds[:nth]]
            if any(order in orders_of(hashes) for hashes in earlier):
                errors.append(f"confirmation round {ctx['round']}: link order {order} is an earlier round's")
                continue
            for side in timed:
                now, plain = (built.get(side) or {}).get(order), (earlier[0].get(side) or {}).get("1") if earlier else None
                if not now or not plain:
                    errors.append(f"confirmation round {ctx['round']}: {side} has no recorded "
                                  f"{'build in its link order' if not now else 'round-1 build'} to compare")
                    continue
                before = [tools for hashes in earlier for tools in (hashes.get(side) or {}).values()]
                errors += [f"confirmation round {ctx['round']}: {side}'s {tool} is an earlier round's build, not one placed elsewhere"
                           for tool in PLACED_TOOLS if tool in plain and now.get(tool) in (None, *(b.get(tool) for b in before))]
    return errors


def sweep_orders(passes: list[dict], candidate: str, baselines: list[str]) -> list[dict]:
    """The gate's named cases beside their rows (fast.py block, GATE_REVERSED): per case, series and baseline, the
    candidate against the baseline in the block's order and with the case's sweep reversed, each the median over
    the blocks where both sides read (a run that failed on one side leaves its block out on both) of the block's
    ratio, each side's block value the median of its passes' medians there; `blocks`, how many the reversed ratio
    rests on; `unread`, the two sides' reversed runs that read nothing, by status. Every named series keeps its rows
    against every timed baseline, read or not: a reading that failed shows as failed, never vanishes. Medians, no
    test: no hypothesis, never in the family or the floor. A ratio that holds reversed is the case's; one that
    follows its place is the sequence's."""
    named = {r.get("case") for p in passes for r in p["report"].get("beside", []) if r.get("order") == "reversed"}
    unread: dict = {}
    for p in passes:
        for r in p["report"].get("beside", []):
            if r.get("case") in named and r.get("status") != "ok":
                counts = unread.setdefault(r["case"], {}).setdefault(p["side"], {})
                counts[r.get("status") or "?"] = counts.get(r.get("status") or "?", 0) + 1

    def by_block(key: str) -> dict:
        found: dict = {}
        for p in passes:
            for r in p["report"].get(key, []):
                if r.get("case") in named and r.get("status") == "ok":
                    for series, values in (r.get("samples") or {}).items():
                        if values := [v for v in values if v is not None]:
                            found.setdefault((r["case"], series), {}).setdefault(p["side"], {}).setdefault(
                                p["report"].get("block"), []).append(statistics.median(values))
        return {k: {side: {b: statistics.median(v) for b, v in blocks.items()} for side, blocks in sides.items()}
                for k, sides in found.items()}

    def ratios(values: dict, baseline: str) -> list[float]:
        a, b = values.get(candidate, {}), values.get(baseline, {})
        return [a[k] / b[k] for k in sorted(set(a) & set(b), key=str) if b[k]]
    in_sequence, reversed_ = by_block("records"), by_block("beside")
    # Every series a named case's runs carry, read or not: one null throughout, in both orders, has no block value.
    carried = {(r.get("case"), s) for p in passes for key in ("records", "beside") for r in p["report"].get(key, [])
               if r.get("case") in named for s in (r.get("samples") or {})}
    rows = []
    for case in sorted(named, key=str):
        series = sorted({s for c, s in carried if c == case}) or ["-"]
        for s in series:
            for b in baselines:
                seq, rev = ratios(in_sequence.get((case, s), {}), b), ratios(reversed_.get((case, s), {}), b)
                rows.append({"case": case, "series": s, "baseline": b,
                             "in_sequence": statistics.median(seq) if seq else None,
                             "reversed": statistics.median(rev) if rev else None, "blocks": len(rev),
                             "unread": {side: v for side, v in unread.get(case, {}).items() if side in (candidate, b)}})
    return rows


def gate(passes: list[dict], sides: dict[str, str], candidate: str, required: list[str], harness: str,
         min_blocks: int = CAMPAIGN_BLOCKS, diagnostic: bool = False, not_run: dict | None = None,
         catalog: list[dict] | None = None, elsewhere: dict | None = None,
         context: dict | None = None, family: list[str] | None = None, floor: dict | None = None,
         baseline_candidate: bool = False, timing_errors: list[str] | None = None,
         *, require_valid_passes: bool = False, confirm_layout: bool = False,
         releases: dict[str, str] | None = None, chosen_rows: bool = False) -> dict:
    """One round of one timed part: the schedule and provenance checked, every comparison's
    blocks tested; each declared hypothesis's p-value (untested: 1). The decision over the family
    and the rounds is verdict()'s, which alone applies the owner's policy (load_policy()), read
    at the candidate's commit. `floor`: the host's A-A' noise floor (read_floor()).
    `baseline_candidate`: an A-A' control's candidate is a baseline, with its own optimizer route.
    `confirm_layout`: a release gate's round (release-gate.sh report), whose confirmation rounds must
    have run builds in a link order of their own (confirmation_layout_errors()); a landing timing's (mode C) and an
    A-B-B-A's rounds run the plain build in every round, and don't ask it. `releases`: the release each baseline is
    (stated_releases()); one that only tells (cases.only_tell()) is timed, tested and shown as the others, and blocks nothing.
    `chosen_rows`: the family leaves out rows of its cases by choice (an A-B-B-A's `dimensions`)."""
    not_run, elsewhere = dict(not_run or {}), dict(elsewhere or {})
    if candidate not in sides:
        raise ValueError(f"the candidate {candidate} is no declared side")
    baselines = [s for s in sides if s != candidate]
    # A baseline of an earlier baseline's revision (a confirmation job's main that is its base):
    # one build, timed once as that one (release-gate.sh block); it is that side here, and its
    # hypotheses are that side's, not declared twice.
    aliases = {}
    for k, s in enumerate(baselines):
        same = next((t for t in baselines[:k] if sides[t] == sides[s] and t not in aliases), None)
        if same is not None:
            aliases[s] = same
    releases = dict(releases or {})
    untimed = sorted(set(releases) - set(baselines))
    tells = cases_registry.only_tell({s: r for s, r in releases.items() if s in baselines})
    names = names_of({s: sides[s] for s in baselines}, releases)
    context = dict(context or {})
    ordered_passes = sorted(passes, key=lambda p: p["n"])
    summary = {"candidate": {"name": candidate, "revision": sides[candidate]},
               "baselines": {s: sides[s] for s in baselines}, "releases": releases, "tells": tells, "harness": harness,
               "policy": {"alpha": gatestats.ALPHA, "pair_weights": gatestats.PAIR_WEIGHTS,
                          "test": "one-sided t on log block contrasts, layouts the outer unit, the spread at "
                                  "least the host's A-A' floor; Holm over the family",
                          "floor": (floor or {}).get("source")},
               "passes": [{"n": p["n"], "side": p["side"], "file": p["path"], "block": p["report"].get("block"),
                           "run": p["report"].get("run"), "layout": p["report"].get("layout")}
                          for p in ordered_passes],
               "diagnostic": diagnostic or min_blocks < CAMPAIGN_BLOCKS, "required": required,
               "catalogue": {c["name"]: c.get("what", "") for c in catalog or []},
               "context": context, "flagged": [], "other_blocking": [], "pvalues": {}, "resolution": {}, "emerged": [],
               "not_run": not_run, "elsewhere": elsewhere, "errors": list(timing_errors or ()),
               "candidate_failures": {}, "known_issues": {}, "fixed": {}, "comparisons": {}, "blocking": []}
    if missing := [s for s in required if s not in baselines]:
        summary["errors"].append(f"required baselines missing: {', '.join(missing)}")
    if len(baselines) < 1:
        summary["errors"].append("no baseline")
    if untimed:
        summary["errors"].append(f"GATE_RELEASES names {', '.join(untimed)}: no baseline of this round")
    summary["errors"] += [f"{p['path']}: {r['case']} was held to {r['held_to']}'s own count, and {p['side']} isn't that release"
                          for p in passes for r in p["report"].get("records", [])
                          if r.get("held_to") not in (None, releases.get(p["side"]))]
    status_only = {c["name"] for c in (catalog or []) if c.get("outcome", "ok") != "ok"}
    summary["aliases"] = aliases
    summary["sweep_orders"] = sweep_orders(ordered_passes, candidate, [b for b in baselines if b not in aliases])
    summary["errors"] += schedule_errors(passes, [s for s in sides if s not in aliases], min_blocks, status_only,
                                         int(context.get("layouts", 1) or 1))
    planned = sorted({c for p in passes for c in p["report"].get("planned_cases", [])})
    summary["planned"] = planned
    # Fail closed: a part that timed nothing (no pass, or none that planned a case) passes nothing.
    if not planned:
        summary["errors"].append(f"nothing timed: {len(passes)} passes, none planned a case")
    host_provenance: list[str] = []
    verified_binaries: dict = {}
    summary["errors"] += provenance_errors(passes, sides, harness, planned, host_errors=host_provenance,
                                           verified_binaries=verified_binaries)
    # Kept in every report: verdict() and the next confirmation decide a confirmation's layout from it again.
    summary["verified_binary_hashes"] = verified_binaries
    if confirm_layout:
        summary["errors"] += confirmation_layout_errors(context or {}, verified_binaries)
    # Sides that ran one build compare nothing (D16-593): a round of a build against itself reads "no
    # loss". Sides of one revision are declared identical (an A-A' control; a confirmation's main that
    # is its base); any other two must differ, layout by layout. Per build, not per case: a case one
    # side doesn't run changes no side's binaries.
    for layout in sorted({(p["report"].get("binaries") or {}).get("layout", 1) for p in passes}):
        hashes: dict[str, dict | None] = {}
        for p in passes:
            built = p["report"].get("binaries") or {}
            if built.get("layout", 1) == layout:
                hashes.setdefault(p["side"], built.get("sha256"))
        identical = {frozenset((s, t)) for s in hashes for t in hashes if s != t and sides.get(s) == sides.get(t)}
        summary["errors"] += [f"layout {layout}: {e}" if layout > 1 else e for e in manifest.one_binary(hashes, identical)]
    fleet_errors = fleet_host_errors(passes, str(context.get("host") or ""))
    summary["errors"] += fleet_errors
    host_provenance += fleet_errors
    host_errors, summary["host_notes"] = host_states(passes)
    summary["errors"] += host_errors
    host_provenance += host_errors
    summary["host"] = sorted({(p["report"].get("machine") or {}).get("host") for p in passes}, key=str)
    by_side = {s: sorted([p for p in passes if p["side"] == s], key=lambda p: p["n"]) for s in sides}
    checks = {c["name"]: {path.split(".")[1] for path in c.get("check", {}) if path.startswith("q.")}
              for c in (catalog or [])}
    entries = {c["name"]: c for c in (catalog or [])}
    for case in planned:
        cand = evidence(by_side[candidate], case)
        cand_state = state(cand, off_route_ok=baseline_candidate)
        if cand_state == "failed":
            why = cand["refused"][:2] + cand["failed_checks"][:3] + cand["failed_routes"][:2] + cand["notes"][-1:]
            summary["candidate_failures"][case] = f"statuses {', '.join(map(str, cand['status']))}; " + "; ".join(why)
        elif cand_state == "known":
            summary["known_issues"][case] = ", ".join(sorted(set(cand["status"])))
        elif any(x != "ok" for x in cand["expected"]):
            summary["fixed"][case] = ", ".join(sorted(set(cand["expected"]) - {"ok"}))
        if cand["unchecked"] and cand_state != "failed":
            summary["candidate_failures"][case] = f"{cand['unchecked']} checks unchecked on the candidate"
        for side in baselines:
            if what := lacks(entries.get(case, {}), names[side]):
                # The baseline's product lacks it (the catalogue): no hypothesis, named (verdict()).
                summary.setdefault("absent", {}).setdefault(side, {})[case] = what
                continue
            if cand_state == "failed" or side in aliases or timing_errors:
                continue
            row = compare_case(cand, evidence(by_side[side], case), side, checks.get(case, set()),
                               ((floor or {}).get("cases") or {}).get(case), entries.get(case), names[side])
            if case in entries and not cases_registry.judged(entries[case]):
                row["notes"].append(cases_registry.timed_only(entries[case]))
            if own := (entries.get(case, {}).get("older") or {}).get(releases.get(side)):
                row["own_count"] = ", ".join(f"{p} {n} there, {entries[case]['check'][p]} here" for p, n in own["check"].items()) \
                    + f" ({own['why']})"
            if silent := cases_registry.unreported(entries.get(case, {}), releases.get(side)):
                row["not_checked"] = ", ".join(f"{p} ({why})" for p, why in silent.items())
            summary["comparisons"].setdefault(side, {})[case] = row
    summary["case_seconds"] = {}
    for p in passes:
        for r in p["report"].get("records", []):
            summary["case_seconds"].setdefault(r["case"], {}).setdefault(p["side"], []).append(r.get("case_s") or 0)
    summary["case_seconds"] = {c: {s: statistics.mean(v) for s, v in sides_.items()}
                               for c, sides_ in summary["case_seconds"].items()}
    for case, why in summary["candidate_failures"].items():
        summary["blocking"].append(f"{case}: the candidate fails ({why})")
    for case, why in not_run.items():
        summary["blocking"].append(f"{case}: not run ({why})")
    declared = [h for h in family if h.split("|", 1)[0] not in aliases] if family is not None else [
        hypothesis(side, case, d) for side, rows in summary["comparisons"].items()
        for case, row in rows.items() for d in row["dimensions"]]
    summary["family"] = declared
    # A plan made for other baselines, or another build under a name, lacks rows of a side that decides, and no round would
    # test them: the rows the catalogue gives a case (family_of()) that this round read. Not every row read: a classifier
    # prints phases its case leaves to the whole run. Nor every row given: a query set may be out of the report's reach.
    known = [c for c in catalog or [] if c["name"] in planned and "metric" in c and not chosen_rows]
    given = set(family_of(known, [c["name"] for c in known], {s: sides[s] for s in baselines}, releases)) if family is not None else set()
    for side, case, row in ((s, c, r) for s, rows in summary["comparisons"].items() for c, r in rows.items()
                            if family is not None and c not in status_only):
        planned_here = any(h.startswith(hypothesis(side, case, "")) for h in declared)
        # A series one pass lacks is "not compared", planned or not; a memory metric the side reports nowhere is no reading.
        read = [*row["dimensions"], *(d for d, why in row["not_compared"].items() if why != f"{side} {NO_READING}")]
        row["unplanned"] = [d for d in read if hypothesis(side, case, d) in given - set(declared)] if planned_here else [""]
        summary["errors"] += [f"{case} against {side}: {d or 'every row'}: not in the plan, though it was timed and {side} decides"
                              for d in row["unplanned"] if side not in tells]
    for side, rows in summary["comparisons"].items():
        # What would block against a baseline that only tells is dropped here: the verdict's list reads the rows.
        blocking = [] if side in tells else summary["blocking"]
        for case, row in rows.items():
            blocking += [f"{case} against {side}: {b}" for b in row["blocks"]]
            for d, r in row["dimensions"].items():
                h = hypothesis(side, case, d)
                if h not in declared:
                    row["notes"].append(f"{d}: not in the declared family, reported only")
                    continue
                if r["status"] in OUTSIDE_FAMILY:
                    summary["resolution"][h] = r["status"]
                    if uncovered(side, case, d, row, declared):
                        blocking.append(f"{case} against {side}: {d}: below the counter's step on both "
                                        f"sides in every block, and no measured {COVER} covers it")
                    if r["status"] == "emerged" and side not in tells:
                        summary["emerged"].append({"side": side, "case": case, "dimension": d, "base": r["base"],
                                                   "new": r["new"], "unit": r["unit"], "step": r["step"]})
                    continue
                summary["pvalues"][h] = r["p"]
                if r["status"] == "incomplete":
                    blocking.append(f"{case} against {side}: {d}: incomplete ({describe(r)})")
                elif r["status"] == "loss shown" and side not in tells:
                    summary["flagged"].append({"side": side, "case": case, "dimension": d,
                                               **{k: r.get(k) for k in ("p", "ratio", "ci", "units", "blocks", "unit")}})
    summary["untested"] = sorted(set(declared) - set(summary["pvalues"]) - set(summary["resolution"]))
    # Fail closed: a declared hypothesis of a case this round ran that has no test and no stated
    # reason (the candidate failing the case, a baseline that can't run it or doesn't support the
    # metric, evidence lost on the candidate, which blocks) has lost its candidate evidence.
    summary["not_compared"] = {}
    for h in summary["untested"]:
        side, case, d = h.split("|", 2)
        row = summary["comparisons"].get(side, {}).get(case)
        if case not in planned or case in summary["candidate_failures"] or side not in sides:
            continue
        if row is not None and not row["comparable"]:
            summary["not_compared"][h] = row.get("reason", "not comparable")
        elif row is not None and d in row["not_compared"]:
            summary["not_compared"][h] = row["not_compared"][d]
        elif side in tells:
            summary["not_compared"][h] = "no evidence from the candidate, and no reason"
        else:
            summary["errors"].append(f"{h}: declared, but no evidence from the candidate and no reason")
    if require_valid_passes and summary["errors"]:
        raise ValueError("round 2 evidence doesn't qualify: " + "; ".join(summary["errors"]))
    summary["other_blocking"] = list(summary["blocking"])
    summary["counts"] = {side: dict(Counter(r["status"] for row in rows.values() for r in row["dimensions"].values()))
                         for side, rows in summary["comparisons"].items()}
    # One round decides nothing alone: a loss needs two (verdict()). This round passes on its
    # own only when nothing is flagged, failed or missing.
    # A wrong answer the case declares passes no round alone: only the verdict's policy accepts one.
    summary["passed"] = (not summary["diagnostic"] and not summary["errors"] and not summary["blocking"]
                         and not summary["flagged"] and not summary["emerged"]
                         and not any(set(v.split(", ")) & BAR_OUTCOMES for v in summary["known_issues"].values()))
    landing_family = family
    if landing_family is None and planned:
        selected = [c for c in catalog or [] if c["name"] in planned and "metric" in c]
        if {c["name"] for c in selected} == set(planned):
            landing_family = family_of(selected, planned, {s: sides[s] for s in baselines}, releases)
    if landing_family is not None:
        landing_family = [h for h in landing_family if h.split("|", 1)[0] not in tells]
        summary["lines"] = {h: landing_dimension(summary, h, len(landing_family)) for h in landing_family}
        summary.update(gatestats.landing_words(landing_family, landing_pvalues(summary)))
        summary["host_provenance_errors"] = host_provenance
        for entry, p in zip(summary["passes"], ordered_passes):
            # The same pass keeps its identity if copied, renamed, or re-encoded as JSON.
            entry["sha256"] = paired.digest(p["report"])
    return summary


def landing_dimension(summary: dict, h: str, m: int) -> dict:
    reading = dimension_in(summary, *h.split("|", 2))
    if reading is None or reading["status"] == "incomplete":
        return gatestats.landing_lines(None, m, None)
    return gatestats.landing_lines(reading, m, summary["pvalues"].get(h),
                                   below_step=reading["status"] in OUTSIDE_FAMILY)


def landing_pvalues(summary: dict) -> dict[str, float]:
    return {h: entry["p"] for h, entry in summary["lines"].items()}


def landing_pass_hashes(summary: dict, round_number: int) -> set[str]:
    hashes = [p.get("sha256") for p in summary.get("passes") or []]
    if not hashes or any(not isinstance(h, str) or not re.fullmatch(r"[0-9a-f]{64}", h) for h in hashes):
        raise ValueError(f"round {round_number} has no complete pass identities")
    return set(hashes)


def landing_pair(first: dict, second: dict) -> dict:
    """Combine the landing-timing words only, using the first report's frozen family."""
    first_context, second_context = first.get("context") or {}, second["context"]
    if first_context.get("round", 0) not in (0, "0") or second_context.get("round") != 1:
        raise ValueError("round 1 report must be paired with round 2")
    for key in ("candidate", "baselines", "host"):
        if first.get(key) != second[key]:
            raise ValueError(f"round 1 report: {key} does not match round 2")
    first_host, second_host = first_context.get("host") or "", second_context.get("host") or ""
    if first_host != second_host or (not second_host and not any(second["host"])):
        raise ValueError("round 1 report: host does not match round 2 or is unknown")
    try:
        first_p = landing_pvalues(first)
        second_p = landing_pvalues(second)
    except (AttributeError, KeyError, TypeError) as error:
        raise ValueError("the two reports need landing timing readings from a planned family") from error
    if first_p.keys() != second_p.keys():
        raise ValueError("round 1 report: planned family does not match round 2")
    if any(not number(p) or not 0 <= p <= 1 for p in first_p.values()):
        raise ValueError("round 1 report has invalid landing timing p-values")
    for k, report in enumerate((first, second), 1):
        if report.get("host_provenance_errors") != []:
            raise ValueError(f"round {k} has a host provenance error or no host provenance record")
    if landing_pass_hashes(first, 1) & landing_pass_hashes(second, 2):
        raise ValueError("the rounds share a pass")
    hashes = first.get("verified_binary_hashes")
    if not hashes or hashes != second.get("verified_binary_hashes"):
        raise ValueError("the rounds' verified binary hashes are missing or differ")
    return gatestats.landing_words(list(second_p), first_p, second_p)


def landing_opening(summary: dict, first: dict | None) -> list[str]:
    lines = [summary["word"], ""]
    for h in summary["confirmed"] or summary["screened"]:
        estimates = []
        for k, report in enumerate([first, summary] if first is not None else [summary], 1):
            reading = dimension_in(report, *h.split("|", 2)) or {}
            ci = reading.get("ci")
            interval = f"{fmt(ci[0])}–{fmt(ci[1])}" if ci else "unavailable"
            label = f"round {k}" if first is not None else "this round"
            estimates.append(f"{label} ratio {fmt(reading.get('ratio'))}, interval {interval}")
        lines.append(f"- **{h}** — " + " / ".join(estimates))
    if summary["screened"]:
        lines.append("")
    lines += ["## Per-dimension resolution", ""]
    for h, reading in summary["lines"].items():
        lines += [f"- **{h}**", f"  - {reading['clearance']}",
                  f"  - Sensitivity: {reading['sensitivity'] or 'unavailable'}"]
    return [*lines, ""]


def round_timing(summary: dict) -> str:
    """A round's timing word, its Markdown's and its JSON's (`timing`) alike. `passed` says only that nothing
    blocks the round, so its report stands for the verdict and a confirmation; this gate bounds no loss, so
    such a round is undecided, never passed (the verdict combines the rounds)."""
    if summary.get("paired"):
        return "evidence"
    return "undecided" if summary["passed"] else "diagnostic" if summary["diagnostic"] else "not passed"


def render(summary: dict, first: dict | None = None) -> str:
    c = summary["candidate"]
    verdict_ = {"undecided": "UNDECIDED: nothing blocks, and no row is bounded (verdict combines the rounds)",
                "diagnostic": "DIAGNOSTIC ONLY, not a release verdict",
                "evidence": "EVIDENCE of a paired look: no word of its own, the look's is in paired.md",
                "not passed": "NOT PASSED on its own (verdict combines the rounds)"}[round_timing(summary)]
    blocks = sorted({p["block"] for p in summary["passes"] if p.get("block") is not None}, key=str)
    landing = "word" in summary and not summary.get("paired")
    lines = landing_opening(summary, first) if landing else []
    lines += [f"# Release gate round {summary['context'].get('round', 0)}: {c['name']} {c['revision']}", "",
             f"Against {', '.join(f'{s} {r}' for s, r in summary['baselines'].items())}; harness {summary['harness']}; "
             f"host {', '.join(map(str, summary['host']))}; {len(blocks)} blocks, {len(summary['passes'])} side-runs."
             + "".join(f" {s} is {t}'s build (one revision): timed once, as {t}; its hypotheses are {t}'s."
                       for s, t in summary.get("aliases", {}).items())
             + "".join(f" {s} ({summary['releases'][s]}) only tells: it blocks nothing, and no confirmation times it."
                       for s in summary.get("tells") or []), "",
             f"**{verdict_}.** Each declared hypothesis (case x series or metric x baseline: {len(summary['family'])}) "
             "gets a one-sided p-value of a loss from its block contrasts (layouts the outer unit); a loss counts "
             f"when two consecutive rounds show it and Holm over the family rejects at {gatestats.ALPHA} "
             "(benches/PROTOCOL.md §5)." + ("" if landing else " Flagged here: due for confirmation."), ""]
    if summary["errors"]:
        lines += ["## The passes don't qualify", ""] + [f"- {e}" for e in summary["errors"]] + [""]
    floor = summary["policy"].get("floor")
    lines += [f"Noise floor: {floor}." if floor else
              "Noise floor: none measured for this host (release_gate.py floor): each test against its "
              "blocks' own spread alone.", ""]
    if summary.get("inputs") or summary.get("prepared_manifest"):
        prepared = ", ".join(summary.get("prepared_manifest", []))
        lines += ["## Inputs", "", f"Prepared data: PREPARED.json sha256 {prepared}, the same in every pass.", ""]
        lines += [f"- {line}" for line in summary.get("inputs", [])] + [""]
    lines += ["## Blocking (not statistical)", ""] + ([f"- {b}" for b in summary["blocking"]] or ["- nothing"]) + [""]
    if summary["flagged"]:
        heading = "nominal p below 0.05: not findings" if landing else "Flagged: a loss shown this round, a confirmation due"
        lines += [f"## {heading}", "",
                  "| baseline | case / dimension | ratio | interval | p | units |", "|---|---|---|---|---|---|"]
        for f in sorted(summary["flagged"], key=lambda f: f["p"]):
            ci = f"{f['ci'][0]:.4f}-{f['ci'][1]:.4f}" if f.get("ci") else "-"
            lines.append(f"| {f['side']} | {f['case']} / {f['dimension']} | {fmt(f['ratio'])} | {ci} | {f['p']:.3g} | "
                         f"{f['units']} |")
        lines.append("")
    if summary.get("sweep_orders"):
        lines += ["## Beside: the named cases with their sweep reversed (medians, no test, not in the family)", "",
                  "Each row is read in the block's order; the case ran once more per side at the block's end with "
                  "its sweep entries reversed. A ratio that holds reversed is the case's; one that follows the place "
                  "is the sequence's. Each ratio is the median over the blocks where both sides read.", "",
                  "| case | series | against | in sequence | reversed | blocks reversed | runs that read nothing |",
                  "|---|---|---|---|---|---|---|"]
        lines += [f"| {r['case']} | {r['series']} | {r['baseline']} | {fmt(r['in_sequence'])} | {fmt(r['reversed'])} | "
                  f"{r['blocks']} | " + ("; ".join(f"{side}: " + ", ".join(f"{k} {n}" for k, n in sorted(v.items()))
                                                   for side, v in sorted(r["unread"].items())) or "-") + " |"
                  for r in summary["sweep_orders"]] + [""]
    if summary.get("host_notes"):
        lines += ["## The host as the passes met it (scripts/hosts/hygiene.py)", ""] + \
                 [f"- {n}" for n in summary["host_notes"]] + [""]
    if summary.get("untested"):
        lines += [f"Declared but untested here ({len(summary['untested'])}, p = 1): " +
                  ", ".join(summary["untested"][:40]) + (" ..." if len(summary["untested"]) > 40 else ""), ""]
    if summary["known_issues"]:
        lines += ["Known issues as declared (no timing verdict): " +
                  ", ".join(f"{k} ({v})" for k, v in summary["known_issues"].items()), ""]
    if summary["fixed"]:
        lines += ["Declared issues the candidate now passes (update their declaration): " +
                  ", ".join(f"{k} ({v})" for k, v in summary["fixed"].items()), ""]
    for side, absent in sorted(summary.get("absent", {}).items()):
        lines += [f"Absent by product against {side} ({len(absent)}, not compared): " +
                  ", ".join(f"{k} ({side} has no {v})" for k, v in sorted(absent.items())), ""]
    for side, rows in summary["comparisons"].items():
        counts = summary["counts"].get(side, {})
        lines += [f"## Against {side} {summary['baselines'][side]}", "",
                  f"{len(rows)} cases; dimensions: " + ", ".join(f"{n} {v}" for v, n in sorted(counts.items())), ""]
        unresolved = [f"{case} {d}" for case, row in rows.items() for d, r in row["dimensions"].items()
                      if r["status"] == "unresolved"]
        if unresolved:
            lines += [f"Unresolved (within the counter's step, undecided): {', '.join(unresolved)}", ""]
        for status, what in (("below resolution", f"below the counter's step on both sides; {COVER} covers each, or it blocks"),
                             ("vanished", "below the counter's step on the candidate alone, a gain"),
                             ("emerged", "below the counter's step on the baseline alone: blocks unless the owner "
                                         "accepts it")):
            named = [f"{case} {d}" for case, row in rows.items() for d, r in row["dimensions"].items()
                     if r["status"] == status]
            if named:
                lines += [f"{status.capitalize()} ({what}; outside the Holm family): {', '.join(named)}", ""]
        not_compared = {k: v["reason"] for k, v in rows.items() if not v["comparable"]}
        if not_compared:
            lines += [f"Not compared against {side} ({len(not_compared)}):", ""] + \
                     [f"- {k}: {v}" for k, v in not_compared.items()] + [""]
        notes = [(k, n) for k, v in rows.items() for n in v["notes"]]
        if notes:
            lines += ["Notes:", ""] + [f"- {k}: {n}" for k, n in notes] + [""]
    return "\n".join(lines) + "\n"


# --- W3C and guards ----------------------------------------------------------------------------

class Kit(NamedTuple):
    """A W3C kit the release gate runs (w3c-expected.toml's [kit."CRATE:TEST"]): the suites whose
    counts its own log reports, and the table it writes, if any (NRESE_W3C_OUT, in the logs'
    directory), which reports some of them."""
    name: str
    suites: tuple[str, ...]
    table: str | None

    @property
    def crate(self) -> str:
        return self.name.split(":", 1)[0]

    @property
    def test(self) -> str:
        return self.name.split(":", 1)[1]


def load_w3c_expected(text: str) -> tuple[dict, list[Kit], list[str]]:
    """The suites' expectations, the kits in launch order, and what's wrong with the file: every
    expected suite is one kit's, and every kit's suite has an expectation."""
    data = tomllib.loads(text)
    suites, kits, errors, owners = data.get("suite", {}), [], [], {}
    for name, entry in data.get("kit", {}).items():
        names = entry.get("suites")
        if name.count(":") != 1 or not isinstance(names, list) or not names:
            # A kit without a suite would pass on its exit code alone: every kit's log has a count.
            errors.append(f'kit {name!r}: [kit."CRATE:TEST"] with suites = [...], at least one')
            continue
        for suite in names:
            if suite in owners:
                errors.append(f"{suite}: claimed by {owners[suite]} and {name}")
            owners[suite] = name
        kits.append(Kit(name, tuple(names), entry.get("table")))
    errors += [f"{suite}: no kit reports it" for suite in suites if suite not in owners]
    errors += [f"{suite}: {owners[suite]}'s, with no expectation" for suite in owners if suite not in suites]
    # A floor of 0 would pass a run that read nothing (`0 of 0 passed`).
    errors += [f"{suite}: no passed or checked count above 0" for suite, want in suites.items()
               if not (isinstance(want.get("passed", want.get("checked")), int)
                       and want.get("passed", want.get("checked")) > 0)]
    if not kits:
        errors.append("no kit declared")
    return suites, kits, errors


def kit_counts(logs: Path, kits: list[Kit]) -> dict[str, dict]:
    """Each suite's counts, from its own kit's log (`-- --nocapture`) and table only: a suite another
    kit's log prints doesn't stand for its kit; every kit's libtest summaries summed ("test results")."""
    out: dict[str, dict] = {}
    for kit in kits:
        log = logs / f"{kit.test}.log"
        counts = log_counts(log.read_text(encoding="utf-8", errors="replace") if log.is_file() else "")
        if kit.table and (logs / kit.table).is_file():
            counts.update(table_counts((logs / kit.table).read_text(encoding="utf-8")))
        for suite, got in counts.items():
            if suite == "test results":
                total = out.setdefault(suite, {"passed": 0, "failed": 0})
                total["passed"], total["failed"] = total["passed"] + got["passed"], total["failed"] + got["failed"]
            elif suite in kit.suites:
                out[suite] = got
    return out


def log_counts(text: str) -> dict[str, dict]:
    """The suites' counts one kit's log reports, and its libtest summaries' sums ("test results").
    `known` is a runner's listed failures (its expected-failures list), counted apart from `failed`;
    a runner that reports per manifest is summed under its suite, with how many manifests (`groups`).
    Each pattern takes a whole line. A suite whose summary contradicts itself (a part larger than its
    whole, parts that don't add up) or names one manifest twice is `unreadable`, which w3c_check
    fails; a manifest line missing leaves `groups` short of its stated number."""
    out: dict[str, dict] = {}
    title, section, seen = None, None, set()

    def put(suite: str, group: str, **got: int) -> None:
        """One summary line's counts, summed under `suite`; `group` is the line's own name in it."""
        if "unreadable" in out.get(suite, {}):
            return
        if (suite, group) in seen or min(got.values()) < 0:
            why = f"{group} reported twice" if (suite, group) in seen else f"{group}: a part larger than its whole"
            out[suite] = {"unreadable": why}
            return
        seen.add((suite, group))
        if group not in ("summary", "total"):
            got = {**got, "groups": 1}
        for key, n in got.items():
            out.setdefault(suite, {})[key] = out.get(suite, {}).get(key, 0) + n

    for raw in text.splitlines():
        # A test run serially (RUST_TEST_THREADS=1) prints `test NAME ... ` before its first output line.
        line = re.sub(r"^test \S+ \.\.\. ", "", raw)
        if m := re.match(r"W3C (.+) on engine v2: passed / failed / skipped(?: \(.*\))?$", line):
            title = m.group(1)
        elif (m := re.match(r"\s+total: (\d+) / (\d+) / (\d+) \(\d+\)$", line)) and title:
            put(title, "total", passed=int(m[1]), failed=int(m[2]), skipped=int(m[3]))
            title = None
        elif m := re.match(r"(W3C SHACL[^:]*): (\d+) of (\d+) pass$", line):
            put(m[1].removeprefix("W3C "), "summary", passed=int(m[2]), failed=int(m[3]) - int(m[2]), skipped=0)
        elif m := re.match(r"W3C (OWL 2 (?:RL|QL))[^:,]*(?:, assessment (Off|On))?: (\d+) passed, (\d+) failed \((\d+) expected\), (\d+) skipped"
                           r"(?:; \d+ conclusions asked as queries, \d+ through anonymous individuals)?$", line):
            suite = f"{m[1]} ({m[2]})" if m[2] else m[1]
            put(suite, "summary", passed=int(m[3]), failed=int(m[4]) - int(m[5]), known=int(m[5]), skipped=int(m[6]))
        elif m := re.match(r"W3C RDFC-1\.0: (\d+) of (\d+) passed$", line):
            put("RDFC-1.0", "summary", passed=int(m[1]), failed=int(m[2]) - int(m[1]))
        elif m := re.match(r"N3 reasoner tests: (\d+) in scope, (\d+) passed; (\d+) out of scope:$", line):
            put("N3 reasoner", "summary", passed=int(m[2]), failed=int(m[1]) - int(m[2]), skipped=int(m[3]))
        # The runner fails on any failure its list doesn't name, so what it counts as failed is listed.
        elif m := re.match(r"(sparql1\d (?:Positive|Negative)(?:Query|Update)): (\d+)/(\d+)$", line):
            put("SPARQL syntax", m[1], passed=int(m[2]), known=int(m[3]) - int(m[2]))
        elif m := re.match(r"(\d+) ontologies of species DL checked$", line):
            put("OWL 2 RDF/XML round trip", "summary", checked=int(m[1]))
        elif m := re.match(r"(\d+) test cases compared$", line):
            put("OWL 2 profiles", "summary", checked=int(m[1]))
        elif m := re.match(r"(\d+) ontologies in both syntaxes compared, \d+ axioms$", line):
            put("OWL 2 functional syntax", "summary", checked=int(m[1]))
        elif re.match(r"W3C RDF syntax suites: passed / failed$", line):
            section = "rdf"
        elif re.match(r"W3C JSON-LD 1\.1 suites: passed / failed / not run$", line):
            section = "jsonld"
        elif re.match(r"W3C N3 parser suites: passed / failed \(expected failures\)$", line):
            section = "n3"
        elif section == "rdf" and (m := re.match(r"  (rdf1([12])/\S+): (\d+) / (\d+)$", line)):
            # As above: the runner fails on an unlisted failure.
            put(f"RDF 1.{m[2]} syntax", m[1], passed=int(m[3]), known=int(m[4]))
        elif section == "jsonld" and (m := re.match(r"  (\S+\.jsonld): (\d+) / (\d+) / (\d+)$", line)):
            put("JSON-LD 1.1", m[1], passed=int(m[2]), failed=int(m[3]), skipped=int(m[4]))
        elif section == "n3" and (m := re.match(r"  (\S+\.ttl): (\d+) / (\d+) \((\d+)\)$", line)):
            put("N3 parser", m[1], passed=int(m[2]), failed=int(m[3]) - int(m[4]), known=int(m[4]))
        elif m := re.match(r"GeoSPARQL compliance benchmark: (\d+) of (\d+) queries match the reference, "
                           r"(\d+) don't \((\d+) disputed\)$", line):
            if int(m[1]) + int(m[3]) != int(m[2]):  # those that match and those that don't are every query
                out["GeoSPARQL"] = {"unreadable": "summary: the parts don't add up to the whole"}
            else:
                put("GeoSPARQL", "summary", passed=int(m[1]), failed=int(m[3]) - int(m[4]), disputed=int(m[4]))
        elif m := re.match(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; \d+ ignored; \d+ measured; "
                           r"\d+ filtered out; finished in \d+(?:\.\d+)?s$", line):
            out.setdefault("test results", {"passed": 0, "failed": 0})
            out["test results"]["passed"] += int(m[2])
            out["test results"]["failed"] += int(m[3])
    return out


def table_counts(text: str) -> dict[str, dict]:
    """The OWL 2 DL counts of tableau_w3c's table (case, kind, profile, verdict, ...)."""
    verdicts = Counter(line.split("\t")[3] for line in text.splitlines() if line.count("\t") >= 3)
    # open: undecided (gave up, unsupported); every other verdict but a pass or a
    # recorded dispute is a failure (a wrong answer).
    return {"OWL 2 DL": {"passed": verdicts.pop("pass", 0), "disputed": verdicts.pop("disputed", 0),
                         "open": verdicts.pop("open", 0), "failed": sum(verdicts.values()), "other": dict(verdicts)}}


def w3c_check(counts: dict, expected: dict) -> list[str]:
    """Every expected suite present (its data was there: a suite without it fails, never
    skips), no failure, at least its passes (or, for a runner that counts only what it checked,
    its checks), at most its known skips and disputes, and exactly its listed failures (`known`):
    a list that grows or shrinks changes the count here in the same commit."""
    errors = []
    for suite, want in expected.items():
        got = counts.get(suite)
        if got is None:
            errors.append(f"{suite}: no counts (its kit didn't run, or its data was missing)")
            continue
        if "unreadable" in got:
            errors.append(f"{suite}: its summary can't be read ({got['unreadable']})")
            continue
        if got.get("failed", 0) > want.get("failed", 0):
            errors.append(f"{suite}: {got['failed']} failed")
        for key in ("passed", "checked"):
            if key in want and got.get(key, 0) < want[key]:
                errors.append(f"{suite}: {got.get(key, 0)} {key}, at least {want[key]} required")
        for key in ("skipped", "disputed", "open"):
            if got.get(key, 0) > want.get(key, 0):
                errors.append(f"{suite}: {got[key]} {key}, at most {want.get(key, 0)} known")
        if "groups" in want and got.get("groups", 0) != want["groups"]:
            errors.append(f"{suite}: {got.get('groups', 0)} manifests reported, {want['groups']} stated")
        if got.get("known", 0) != want.get("known", 0):
            errors.append(f"{suite}: {got.get('known', 0)} listed failures, {want.get('known', 0)} stated "
                          "(w3c-expected.toml changes with the list)")
    if counts.get("test results", {}).get("failed"):
        errors.append(f"{counts['test results']['failed']} W3C test functions failed")
    return errors


GUARD = re.compile(r"`([a-z][a-z0-9]*(?:_[a-z0-9]+){2,})`")


def guard_names(performance_md: str) -> list[str]:
    """The guards §0 of docs/design/performance.md names: test functions in its Guard column."""
    section = performance_md.split("## 0.", 1)[1].split("\n## 1.", 1)[0]
    names = []
    for line in section.splitlines():
        cells = line.split("|")
        if len(cells) > 4 and not set(cells[3].strip()) <= {"-"}:
            names += [n for n in GUARD.findall(cells[3]) if n not in names]
    return names


def guards_check(names: list[str], log: str) -> tuple[list[str], dict]:
    """Each guard ran (as a whole test name or its last segment) and passed; ignored is not run."""
    results: dict[str, list[str]] = {}
    for m in re.finditer(r"^test (\S+) \.\.\. (ok|FAILED|ignored)", log, re.M):
        results.setdefault(m.group(1).rsplit("::", 1)[-1], []).append(m.group(2))
    errors = []
    for name in names:
        got = results.get(name)
        if not got:
            errors.append(f"{name}: no test of that name ran (named in performance.md §0)")
        elif any(s != "ok" for s in got):
            errors.append(f"{name}: {', '.join(got)}")
    return errors, {n: results.get(n, []) for n in names}


# --- what a check launched, and the receipt that binds it to a tree ----------------------------

class Outcome(NamedTuple):
    """One launched unit of a check (a W3C kit, the guards' test run): its exit code, its log's
    SHA-256, and whether the log holds libtest summaries, every one ok."""
    unit: str
    exit: int
    log_sha256: str
    summary: bool


class CheckReceipt(NamedTuple):
    """What a check ran: the checkout's commit and tree (its tracked files unchanged: `dirty`), the
    build identity (scripts/lib/gate-key.sh gate_identity: toolchain, flags, tools), the host and
    fleet job, its step's attempt (attempt_record()), and every unit it launched. `verdict` joins a
    check only through it (release_verdict()); its inputs' pins are the tree's (fetch-w3c-tests.sh,
    release-gate.sh's all.rdf), which the fetch verifies."""
    kind: str
    commit: str
    tree: str
    dirty: bool
    identity: str
    host: str
    job: str
    attempt: str
    outcomes: tuple[Outcome, ...]

    def as_json(self) -> dict:
        return {**self._asdict(), "outcomes": [o._asdict() for o in self.outcomes]}

    @classmethod
    def of(cls, data) -> "CheckReceipt | None":
        """A receipt read back (a result's `receipt`); None when there is none or it isn't one, every
        field of its own type (a "0" is no exit code, a "false" no flag)."""
        try:
            r = cls(**{**data, "outcomes": tuple(Outcome(**o) for o in data["outcomes"])})
        except (TypeError, KeyError):
            return None
        typed = (all(isinstance(getattr(r, k), str) for k in ("kind", "commit", "tree", "identity", "host", "job", "attempt"))
                 and type(r.dirty) is bool
                 and all(type(o.exit) is int and type(o.summary) is bool and isinstance(o.unit, str)
                         and isinstance(o.log_sha256, str) for o in r.outcomes))
        return r if typed else None


SUMMARY = re.compile(r"^test result: (ok|FAILED)\.", re.M)


def run_unit(unit: str, argv: list[str], log: Path, env: dict | None = None) -> Outcome:
    """UNIT run here, its output (stdout and stderr) into LOG, which it replaces; a `bash` in the
    repository's bash (driver.bash(): a bare one on Windows is WSL's launcher)."""
    if argv[0] == "bash":
        argv = [driver.bash(), *argv[1:]]
    log.parent.mkdir(parents=True, exist_ok=True)
    with open(hosts_registry.evidence_path(log), "wb") as out:
        code = hosts_registry.launch(subprocess.run, argv, stdout=out, stderr=subprocess.STDOUT, environ=env).returncode
    data = log.read_bytes()
    summaries = SUMMARY.findall(data.decode("utf-8", errors="replace"))
    return Outcome(unit, code, hashlib.sha256(data).hexdigest(), bool(summaries) and set(summaries) == {"ok"})


def outcome_errors(outcomes: tuple[Outcome, ...], units: list[str]) -> list[str]:
    """Every declared unit launched once and run whole: exit 0 and passing libtest summaries; one
    launched but not declared counts for nothing and is named."""
    by_unit = {o.unit: o for o in outcomes}
    launched = Counter(o.unit for o in outcomes)
    errors = [f"{unit}: launched, but not declared" for unit in by_unit if unit not in units]
    errors += [f"{unit}: launched {n} times" for unit, n in launched.items() if n > 1]
    for unit in units:
        o = by_unit.get(unit)
        if o is None:
            errors.append(f"{unit}: no launch recorded (the gate's step runs it: --run)")
        elif o.exit == 75:
            errors.append(f"{unit}: exited 75: the host's guard held or stopped its build, no verdict")
        elif o.exit != 0:
            errors.append(f"{unit}: exited {o.exit}")
        elif not o.summary:
            errors.append(f"{unit}: exited 0 without passing libtest summaries (killed, truncated or failed)")
        elif not re.fullmatch(r"[0-9a-f]{64}", o.log_sha256):
            errors.append(f"{unit}: no SHA-256 of its log")
    return errors


def checkout_receipt(kind: str, identity: str, attempt: str, outcomes: list[Outcome]) -> CheckReceipt:
    """The receipt of what ran in this directory's checkout (release-gate.sh's checked code checkout)
    as ATTEMPT."""
    def git(*args: str) -> str:
        done = subprocess.run(["git", *args], capture_output=True, text=True, timeout=60)
        return done.stdout.strip() if done.returncode == 0 else ""
    return CheckReceipt(kind, git("rev-parse", "HEAD"), git("rev-parse", "HEAD^{tree}"),
                        bool(git("status", "--porcelain", "--untracked-files=no")), identity,
                        os.environ.get("FLEET_HOST") or platform.node(), os.environ.get("FLEET_JOB", ""), attempt,
                        tuple(outcomes))


# A check's step writes its attempt record first (release-gate.sh w3c, guards; `release_gate.py
# attempt`), before it touches an earlier result: KIND.attempt.SEQUENCE.json beside the result, the
# sequence its name, created exclusively (O_EXCL: two attempts never hold one sequence, however they
# overlap; a taken name sends an attempt to the next), never replaced or removed: no reader holding an
# older record or result can stop it. The record holds a fresh random id, which the result and its
# receipt carry; `verdict` takes a result only of the newest record's id, and nothing at all from a
# history it can't order (a sequence held twice, a name of another form, at any position).
# The run directory is per job: old records stay.
# A timed part's run is an attempt too ("timed", its first step: release-gate.sh begin): its report
# carries it, and `verdict` takes a part's report only of its newest attempt, whatever an earlier run
# left beside it (a job submitted again under its id keeps its directory; a fetch copies over an
# earlier fetch) (D16-490). Its blocks resume from earlier attempts' passes by design; the report is
# made anew by every attempt, so a report is its newest attempt's or stale.
ATTEMPT_SEQUENCE = re.compile(r"(\d+)")
# Sequences an attempt tries past the highest it found before it refuses: as many steps of one kind
# overlapping in one job's directory as this is no gate's (one step a kind runs at a time).
ATTEMPT_TRIES = 64


class AttemptHistory(NamedTuple):
    """KIND's attempt records in a directory: (sequence, path) of each record's name, oldest first;
    every sequence a name there holds, of any form (an attempt allocates above them all); and what
    makes the history unordered (a name of another form, a sequence held twice)."""
    records: list[tuple[int, Path]]
    sequences: list[int]
    ambiguous: list[str]


def attempt_records(where: Path, kind: str) -> AttemptHistory:
    """KIND's attempt history in WHERE (AttemptHistory)."""
    records, sequences, ambiguous = [], [], []
    for path in sorted(where.glob(f"{kind}.attempt.*")):
        rest = path.name[len(f"{kind}.attempt."):]
        number = ATTEMPT_SEQUENCE.match(rest)
        if number:
            sequences.append(int(number[1]))
        if number and rest == f"{int(number[1]):09d}.json":
            records.append((int(number[1]), path))
        else:
            ambiguous.append(f"{path.name}: not an attempt record's name ({kind}.attempt.SEQUENCE.json)")
    ambiguous += [f"sequence {s} held by {n} names" for s, n in sorted(Counter(sequences).items()) if n > 1]
    return AttemptHistory(sorted(records), sequences, ambiguous)


def attempt_record(kind: str, where: Path) -> str:
    """A new attempt of KIND's step in this directory's checkout, recorded in WHERE as the next
    sequence no name there holds (created exclusively: a name taken meanwhile sends it to the next,
    ATTEMPT_TRIES at most); its id. A paired look's holds its declaration's digest too, before anything is timed: a look
    that never came to its report is still read against it."""
    declared = os.environ.get("GATE_PAIRED")
    held = {"paired": paired.digest(json.loads(declared))} if declared else {}
    tree = git_line(".", "rev-parse", "HEAD^{tree}")
    if not tree:
        raise SystemExit(f"attempt: no checkout here to name the tree of: no attempt of {kind}")
    attempt = secrets.token_hex(16)
    first = 1 + max(attempt_records(where, kind).sequences, default=0)
    for sequence in range(first, first + ATTEMPT_TRIES):
        try:
            fd = os.open(hosts_registry.evidence_path(where / f"{kind}.attempt.{sequence:09d}.json"),
                         os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
        except FileExistsError:
            continue  # another attempt holds it: the next
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            out.write(json.dumps({"kind": kind, "attempt": attempt, "tree": tree, "sequence": sequence, **held}))
            out.flush()
            os.fsync(out.fileno())
        return attempt
    raise SystemExit(f"attempt: sequences {first} to {first + ATTEMPT_TRIES - 1} of {kind} in {where} are all "
                     "taken: no attempt recorded")


def newest_attempt(where: Path, kind: str) -> tuple[dict | None, str | None]:
    """KIND's newest attempt record in WHERE, by sequence, and what's wrong with it: (None, None) when
    there is none; an unordered history (attempt_records()), or a newest record that isn't one (its
    content not its name's sequence and kind, no random id or tree), is no record."""
    history = attempt_records(where, kind)
    if history.ambiguous:
        return None, f"its attempt history is ambiguous ({'; '.join(history.ambiguous)})"
    if not history.records:
        return None, None
    sequence, path = history.records[-1]
    try:
        record = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        return None, f"its newest attempt record {path.name} can't be read ({error})"
    if not (isinstance(record, dict) and record.get("kind") == kind and record.get("sequence") == sequence
            and isinstance(record.get("attempt"), str) and re.fullmatch(r"[0-9a-f]{32}", record["attempt"])
            and isinstance(record.get("tree"), str) and record["tree"]):
        return None, f"its newest attempt record {path.name} isn't one"
    return record, None


# The checks' exits: 0 passed and 1 not passed, each with its own published result (the steps keep
# those for the verdict); CANT_INVALIDATE when an earlier result can't be removed, so no run happened.
CANT_INVALIDATE = 3


def publish(path: Path, data: dict) -> None:
    """DATA as PATH's JSON, whole or not at all: written beside it, then renamed over it."""
    part = path.with_name(path.name + ".partial")
    private = hosts_registry.private_session()
    path = hosts_registry.evidence_path(path, private)
    hosts_registry.evidence_path(part, private).write_text(json.dumps(data, indent=1), encoding="utf-8")
    os.replace(hosts_registry.evidence_path(part, private), hosts_registry.evidence_path(path, private))


def run_w3c(logs: Path, kits: list[Kit], identity: str, attempt: str) -> CheckReceipt:
    """launch_kits(), with the receipt that binds the outcomes to this checkout's tree and build."""
    return checkout_receipt("w3c", identity, attempt, launch_kits(logs, kits))


# The file a local W3C check (`w3c --local`) leaves in its directory, which the gate refuses.
LOCAL_MARK = "local-check.txt"


def launch_kits(logs: Path, kits: list[Kit]) -> list[Outcome]:
    """Every kit of `kits`, in order, through this checkout's scripts/cargo-guarded.sh; each kit's log
    and table its own, an earlier attempt's removed first."""
    outcomes = []
    for kit in kits:
        table = logs / kit.table if kit.table else None
        if table is not None:
            table.unlink(missing_ok=True)
        env = {**os.environ, **({"NRESE_W3C_OUT": str(table)} if table is not None else {})}
        o = run_unit(kit.name, ["bash", "scripts/cargo-guarded.sh", "test", "--release", "--locked", "-p", kit.crate,
                                "--test", kit.test, "--", "--nocapture"], logs / f"{kit.test}.log", env)
        print(f"w3c {kit.name}: exit {o.exit}{'' if o.summary else ', no passing summary'}", file=sys.stderr)
        outcomes.append(o)
    return outcomes


# --- the host each pass met --------------------------------------------------------------------

POLICY_KEYS = ("driver", "governor", "epp", "boost", "amd_pstate")


def host_states(passes: list[dict]) -> tuple[list[str], list[str]]:
    """What the passes' host states (fast.py `host_state`, scripts/hosts/hygiene.py) say: errors
    (the CPU frequency policy changed between passes: the passes aren't one configuration; a pass
    met the host out of its declared state, hosts.toml `config`, at its start or end, or its state
    wasn't checked against that declaration) and notes (each problem a pass met at its start or end,
    with the passes that met it). A host that is wrong throughout passes the between-passes check:
    only its declaration catches it. A native pass is checked at both ends: a reading that failed or
    is absent fails closed, never as a host in its declared state."""
    policies, problems, undeclared, unchecked = {}, {}, {}, set()
    for p in sorted(passes, key=lambda p: p["n"]):
        native = p["report"].get("runtime") == "native"
        for key in ("host_state", "host_state_finished"):
            state = p["report"].get(key)
            if native and "undeclared" not in (state or {}):
                unchecked.add(p["n"])
            if not state:
                continue
            if state.get("frequency"):
                policies.setdefault(json.dumps({k: state["frequency"].get(k) for k in POLICY_KEYS},
                                               sort_keys=True), []).append(p["n"])
                if "undeclared" not in state:
                    unchecked.add(p["n"])
            for why in state.get("undeclared", []):
                undeclared.setdefault(why, set()).add(p["n"])
            for problem in state.get("problems", []):
                # Load figures vary by the second; the problem's kind is what's reported.
                problems.setdefault(re.sub(r" [\d.]+(?=,|$)", "", problem), set()).add(p["n"])
    errors = ([] if len(policies) <= 1 else
              ["the CPU frequency policy changed between passes: " +
               " | ".join(f"{k} (passes {sorted(set(v))})" for k, v in policies.items())])
    errors += [f"the host was not in its declared state: {why} (passes {', '.join(map(str, sorted(ns)))})"
               for why, ns in sorted(undeclared.items())]
    if unchecked:
        errors.append("the host's state was not checked against its declaration (passes "
                      f"{', '.join(map(str, sorted(unchecked)))}): a harness before the check")
    notes = [f"{problem} (passes {', '.join(map(str, sorted(ns)))})" for problem, ns in sorted(problems.items())]
    return errors, notes + stall_notes(passes)


STALL_SHARE = 0.02  # a process that waited this share of its case's time met what others didn't


def stall_notes(passes: list[dict]) -> list[str]:
    """The cases whose processes waited, for a CPU, I/O or memory (their scope's pressure
    stalls, fast.py `stall_ms`), more than STALL_SHARE of the case's time: where a pass that
    stands apart met another process, a missing page cache or reclaim."""
    out = []
    for p in sorted(passes, key=lambda p: p["n"]):
        for r in p["report"].get("records", []):
            wall_ms = (r.get("wall_s") or r.get("case_s") or 0) * 1000
            stalls: dict[str, float] = {}
            for o in r.get("observations") or []:
                for kind, ms in (o.get("stall_ms") or {}).items():
                    stalls[kind] = stalls.get(kind, 0) + ms
            high = {k: v for k, v in stalls.items() if wall_ms and v > STALL_SHARE * wall_ms}
            if high:
                out.append(f"{r['case']} in pass {p['n']} ({p['side']}) waited " +
                           ", ".join(f"{k} {v:.0f} ms" for k, v in sorted(high.items())) +
                           f" of {wall_ms / 1000:.1f} s")
    return out


# --- the measurement calibration (benches/fast/measure.toml) -----------------------------------
#
# The gate's power against a small loss is bounded by each series' noise between passes
# (benches/NOISY.md). `calibrate` sets, per case and from the gate's own passes, what the
# measurement does about it, the same for every side: more executions a process where they are
# cheap (the perf lab's --runs, the DL tools' files a process, a batch of executions a sample
# where every side's perf lab has --batch), and more blocks for the cases whose noise needs
# them to catch a TARGET_LOSS with TARGET_POWER a round (the one-sided t at alpha / m, analytic:
# gatestats.power_at, benches/probes/gate-power.py), within the timed part's budget.

TARGET_LOSS, TARGET_POWER = 0.02, 0.90 ** 0.5  # a round's power: two rounds give 90 % together
QUERY_MS = 2000.0      # a perf-lab process's measured query time, at most (the runs it buys)
DL_MS = 3000.0         # a DL tool's process: its files' time, at most
MAX_RUNS, MAX_REPEAT = 2000, 30
PROCESS_S = 15.0       # a case's fresh processes a pass, at most this long together ...
MAX_PROCESSES = 5      # ... and at most this many (a process that started differently, outvoted)
PROCESS_BLOCKS = 15    # only where this many blocks alone don't reach the target
PROCESS_TOOLS = ("perf_lab", "tableau", "classify-el", "classify-horn", "endpoint-classify", "endpoint-consistency")
KEPT = ("runs", "warmup", "batch", "batch_queries", "repeat", "processes")
BATCH_SAMPLE_MS = 0.05  # a batched sample lasts at least this (50 µs: the timer's steps far below)
BATCH_BELOW_MS = 0.25   # queries batched: those whose 2 % loss is below the 5 µs resolution
PASS_OVERHEAD_S = 40   # a pass's own time beyond its cases' (start, records, the host's state)


def case_runs(case: dict) -> tuple[int, int]:
    """The perf lab's runs and warm-ups a process as the case's arguments set them."""
    args, runs, warmup = case.get("args", []), 5, 1
    for i, a in enumerate(args[:-1]):
        if a == "--runs":
            runs = int(args[i + 1])
        elif a == "--warmup":
            warmup = int(args[i + 1])
    return runs, warmup


def runs_adjustable(case: dict) -> bool:
    """A perf-lab case timed by its queries' repeated executions (not a first execution, a
    reopened store, a replayed log or a sweep, whose runs are what they measure)."""
    args = case.get("args", [])
    return (case.get("tool", "perf_lab") == "perf_lab" and case.get("metric") == "sum_p50_ms"
            and bool(case.get("queries")) and not case["queries"].startswith("@cache-log")
            and "setup" not in case and "sweep" not in case and "--store" not in args
            and case_runs(case)[1] > 0 and "--clients" not in args and "--commits" not in args)


def judged_noise(rows: list[dict], resolution_ms: float = 0.001) -> float:
    """A case's noise for its blocks: the largest of its series whose TARGET_LOSS is above the
    timing resolution and the series' reporting step (a smaller series can't show that loss at
    any number of passes)."""
    judged = [r["sd"] for r in rows if r["median_ms"] * TARGET_LOSS >= max(resolution_ms, r.get("quantum", 0.0))]
    return max(judged, default=0.0)


def calibrate(catalog: list[dict], passes: list[dict], budget_min: float, max_blocks: int = 30,
              min_blocks: int = CAMPAIGN_BLOCKS, sides: int = 3, m: int | None = None,
              batch: bool = True, keep: dict | None = None, side_weights: dict | None = None) -> dict:
    """Each case's measurement from passes of the gate's host (an A/A run, or a gate's): runs,
    warm-ups, batch and repetitions from its times, blocks from its noise. Every case gets
    `min_blocks`; the blocks beyond go where they buy the most power against TARGET_LOSS a second
    of the timed part (weighted by the case's judged series, at most `max_blocks`, power at the
    family's size `m`), until `budget_min`. The passes' binaries are the sides (an A/A run's one
    binary counts `sides` times). `keep`: the calibration the passes were measured with: a case's
    settings there stay (the passes' times include them), only its noise and blocks are new.
    `side_weights`: per case, a gate pass of every side in units of the candidate's (from a real
    gate's passes, `side_weights()`; an older baseline runs fewer cases, or faster): an A/A run's
    times are the candidate's alone."""
    cases = {c["name"]: c for c in catalog}
    by_case: dict[str, dict] = {}
    revs = set()
    if m is None:
        present = sorted({r["case"] for p in passes for r in p["report"].get("records", []) if r["case"] in cases})
        m = max(1, len(family_of(catalog, present)))
    for p in passes:
        rev = (p["report"].get("binaries") or {}).get("revision") or p["side"]
        revs.add(rev)
        for r in p["report"].get("records", []):
            entry = by_case.setdefault(r["case"], {"seconds": {}, "series": {}, "status": set(), "measured": {},
                                                   "quanta": {}})
            # A case stopped at its limit and run once more past it (frontier) took that rerun's
            # time too, which a gate's pass doesn't spend: its own measurement's then.
            entry["seconds"].setdefault(rev, []).append((r.get("wall_s") if r.get("frontier") else r.get("case_s")) or 0)
            entry["status"].add(r.get("status"))
            entry["measured"] = r.get("measurement") or entry["measured"]
            if r.get("status") == "ok":
                for s, values in (r.get("samples") or {}).items():
                    if values and None not in values:  # a null sample: not reported (evidence())
                        entry["series"].setdefault((rev, s), []).append(statistics.median(values))
                        entry["quanta"].setdefault((rev, s), []).append(values)
    per_side = sides if len(revs) == 1 else 1
    out, rounds, weights, processes = {}, {}, {}, {}
    for name, e in sorted(by_case.items()):
        case = cases.get(name)
        if case is None:
            continue
        rows = [{"rev": rev, "series": s, "median_ms": statistics.median(m),
                 "sd": statistics.stdev(math.log(v) for v in m), "quantum": quantum([e["quanta"].get((rev, s), [])])}
                for (rev, s), m in e["series"].items() if len(m) >= 2 and min(m) > 0]
        seconds = {rev: statistics.mean(v) for rev, v in e["seconds"].items()}
        # One execution of every query (a DL tool's file: its phases), on the slowest side that
        # ran the case (a baseline that can't run it has no times). A classifier process's whole
        # run (its phases and every --repeat run) is no part of one execution.
        once = [r for r in rows if r["series"] != cases_registry.WHOLE_RUN]
        per_run = max((sum(r["median_ms"] for r in once if r["rev"] == rev) for rev in revs), default=0.0)
        added = 0.0  # a process's added measured time, on every side
        entry = {}
        measured_runs = e["measured"].get("runs")
        kept = {k: v for k, v in (keep or {}).get(name, {}).items() if k in KEPT}
        if kept:
            entry.update(kept)
        elif runs_adjustable(case) and "ok" in e["status"] and rows:
            runs, warmup = case_runs(case)
            # The short queries batched, each sample well above the timer's steps (applied
            # where every side's perf lab batches; otherwise the runs alone).
            short = sorted({r["series"] for r in rows if r["median_ms"] < BATCH_BELOW_MS})
            k = 1
            if batch and short:
                fastest = min(r["median_ms"] for r in rows if r["series"] in short)
                k = min(1000, math.ceil(BATCH_SAMPLE_MS / max(fastest, 1e-4)))
            # The runs as if unbatched (a gate whose baselines can't batch runs them so); a
            # batching gate's processes take `batch` times as long.
            new_runs = min(MAX_RUNS, max(runs, math.ceil(QUERY_MS / max(per_run, 1e-3))))
            entry.update(runs=new_runs, warmup=max(warmup, 3 if new_runs >= 20 else warmup))
            if k > 1:
                entry["batch"] = k
                if len(short) < len({r["series"] for r in rows}):
                    entry["batch_queries"] = short
            added = (new_runs - (measured_runs or runs)) * per_run / 1000
        elif case.get("tool") in ("tableau", "classify-horn") and "ok" in e["status"] and once:
            # Files a process (the tableau's), or classifications whose median it reports
            # (the context classifier's).
            whole = per_run if case["tool"] == "tableau" else max(r["median_ms"] for r in once)
            repeat = int(case.get("repeat", 1))
            limit = 0.4 * float(case.get("timeout_s", 300)) * 1000 / max(whole, 1e-3)
            new = int(min(MAX_REPEAT, limit, max(repeat, math.ceil(DL_MS / max(whole, 1e-3)))))
            if new > repeat:
                entry["repeat"] = new
                added = (new - (e["measured"].get("repeat") or repeat)) * whole / 1000
        process_s = 0.0
        if (not kept and "ok" in e["status"] and rows and case.get("tool", "perf_lab") in PROCESS_TOOLS
                and gatestats.power_at(PROCESS_BLOCKS, judged_noise(rows), m) < TARGET_POWER):
            # Fresh processes a pass where passes alone won't do: a pass's value the median
            # over several processes, one that started differently (another memory layout)
            # outvoted. The perf lab's are `repeat`; a DL tool's `processes` (its `repeat`
            # repeats inside one process).
            key = "repeat" if case.get("tool", "perf_lab") == "perf_lab" else "processes"
            have = int(case.get(key, 1))
            process_s = (statistics.mean(seconds.values()) + added) / max(e["measured"].get(key) or have, 1)
            new = int(min(MAX_PROCESSES, max(have, PROCESS_S // max(process_s, 0.1))))
            if new > have:
                entry[key] = new
                added += (new - have) * process_s
        sigma = judged_noise(rows)
        status = case.get("outcome", "ok") != "ok"
        entry.update(noise=round(sigma, 4), blocks=1 if status else min_blocks,
                     seconds=round(statistics.mean(seconds.values()) + added, 1))
        rounds[name] = per_side * sum(s + added for s in seconds.values())  # a pass of every side
        if side_weights and len(revs) == 1 and name in side_weights:
            rounds[name] = rounds[name] / sides * side_weights[name]
        key = "repeat" if case.get("tool", "perf_lab") == "perf_lab" else "processes"
        processes[name] = (key, int(case.get(key, 1)), process_s * per_side * len(seconds))
        weights[name] = max(1, len({r["series"] for r in rows if r["median_ms"] * TARGET_LOSS >= 0.001}))
        out[name] = entry

    def minutes(plan: dict) -> float:
        count = max((e["blocks"] for e in plan.values()), default=0)
        total = 0.0
        for k in range(1, count + 1):
            in_block = [rounds[c] for c, e in plan.items() if e["blocks"] >= k]
            total += 2 * sum(in_block) + PASS_OVERHEAD_S  # each side twice, then the block's own time
        return total / 60

    # Over the budget at the least passes: the added processes go first, the costliest first.
    while minutes(out) > budget_min:
        grown = [c for c, e in out.items() if processes[c][2] and e.get(processes[c][0], 0) > processes[c][1]]
        if not grown:
            break
        c = max(grown, key=lambda c: (out[c][processes[c][0]] - processes[c][1]) * processes[c][2])
        key, have, cost = processes[c]
        out[c][key] -= 1
        rounds[c] -= cost
        out[c]["seconds"] = round(out[c]["seconds"] - cost / per_side / max(len(revs), 1), 1)
        if out[c][key] == have:
            del out[c][key]
    power = lambda c, n: gatestats.power_at(n, out[c]["noise"], m)  # noqa: E731
    spent = minutes(out)
    while True:
        top = max(e["blocks"] for e in out.values())
        best = None
        for c, e in out.items():
            if e["blocks"] < min_blocks:
                continue  # a status-only case (a declared outcome) isn't timed
            for n in range(e["blocks"] + 1, max_blocks + 1):
                gain = weights[c] * (power(c, n) - power(c, e["blocks"]))
                cost = (n - e["blocks"]) * 2 * rounds[c] / 60 + max(0, n - top) * PASS_OVERHEAD_S / 60
                if gain > 1e-3 and spent + cost <= budget_min and (best is None or gain / cost > best[0]):
                    best = (gain / cost, c, n, cost)
                if power(c, n) >= TARGET_POWER:
                    break
        if best is None:
            break
        out[best[1]]["blocks"] = best[2]
        spent = minutes(out)
    for e in out.values():
        if e["blocks"] >= min_blocks:
            e["power"] = round(power(next(c for c in out if out[c] is e), e["blocks"]), 3)
    return {"cases": out, "minutes": round(minutes(out), 1), "cap": max(e["blocks"] for e in out.values()),
            "budget_min": budget_min, "m": m}


def side_weights(passes: list[dict], candidate: str = "cand") -> dict[str, float]:
    """Per case, the mean time of a pass of every side over the candidate's (a real gate's
    passes: base, main and cand)."""
    times: dict[str, dict[str, list[float]]] = {}
    for p in passes:
        for r in p["report"].get("records", []):
            times.setdefault(r["case"], {}).setdefault(p["side"], []).append(r.get("case_s") or 0)
    out = {}
    for case, by_side in times.items():
        cand = statistics.mean(by_side.get(candidate) or [0])
        if cand > 0:
            out[case] = sum(statistics.mean(v) for v in by_side.values()) / cand
    return out


def write_measure(result: dict, source: str) -> str:
    lines = ["# The release gate's measurement per case (fast.py --measure; benches/PROTOCOL.md §5, \"Noise\").",
             "# Written by `release_gate.py calibrate`, not by hand: " + source + ".",
             "# runs, warmup, batch: the perf lab's a process; repeat, processes: the DL tool's; blocks: a round's,",
             f"# for {TARGET_POWER:.1%} power a round against a {TARGET_LOSS:.0%} loss (one-sided at alpha / m, m = "
             f"{result.get('m')}) at the case's noise (the largest",
             "# sd of log pass medians of its series where that loss exceeds the resolution); power: at those passes;",
             f"# seconds: a side's run. Timed part {result['minutes']} min (budget {result['budget_min']}, blocks at most "
             f"{result['cap']}).", ""]
    for name, e in result["cases"].items():
        lines.append(f"[case.{name}]")
        lines += [f"{k} = {json.dumps(v) if isinstance(v, list) else v}" for k, v in e.items()]
        lines.append("")
    return "\n".join(lines)


def whole_squares(n: int, square: int) -> int:
    """n blocks rounded up to whole Latin squares of `square` blocks (fast.py palindrome(): one per
    timed side). Only whole squares give every side the first place alike; a case in 2 blocks of
    three sides leaves one side never opening (tf2-gate-1, 20 Oct 2026: a first run cost 15.8 %)."""
    return -(-n // square) * square if square > 1 else n


def blocks(plan_: list[str], measure: dict, min_blocks: int = CAMPAIGN_BLOCKS, *, square: int,
           checked: set | frozenset = frozenset()) -> list[list[str]]:
    """The cases of each block: block k (from 1) runs those whose blocks (measure.toml, at least the
    round's `min_blocks`) reach k, each case's count in whole squares of `square` blocks
    (whole_squares(): the timed sides); a declared outcome's case (`checked`) only the first, where
    it is checked, not timed. `square` has no default (a call without it
    planned 2 and 8 blocks for three sides). The plan files are the job's block steps
    (jobs() counts with the same minimum), and a declared outcome isn't rounded up to a square."""
    need = {c: 1 if c in checked else whole_squares(max(int(measure.get(c, {}).get("blocks", min_blocks)), min_blocks),
                                                    square) for c in plan_}
    count = max([whole_squares(min_blocks, square), *need.values()])
    return [[c for c in plan_ if need[c] >= k or k == 1] for k in range(1, count + 1)]


def read_measure(text: str | None) -> dict:
    return tomllib.loads(text).get("case", {}) if text else {}


# --- the fleet jobs ----------------------------------------------------------------------------

BASE = "21f41249892e0b15635b522e52f284157685b4c7"  # v1.5, the last recorded run's base
MAIN = "e7a479a33f0bc7879b7b647e1d3373edfd61c0a9"  # main

# The sides measured at a reviewed commit on top of them (benches/PROTOCOL.md §5, "No thread
# started in a timed window"): a side's revision → that commit.
MEASUREMENT_SIDES = HERE / "measurement-sides.toml"
# All a measurement commit may change: the perf lab's sources, and the two DL tools, whose times and settings an
# older tree doesn't print as a paired comparison reads them.
PERF_LAB = "crates/nrese-store/examples/"


def stored_git(repo: str, *args: str) -> str:
    """git's output from the objects as stored (STORED_OBJECTS), as the gate's checkout reads them; a failure stops.
    Bytes git doesn't promise as UTF-8 (a commit message in another encoding, a path) stay readable (PR #54)."""
    done = hosts_registry.launch(subprocess.run, ["git", "-C", repo, *args], environ={**os.environ, **STORED_OBJECTS},
                                 capture_output=True, text=True, encoding="utf-8", errors="backslashreplace", timeout=60)
    if done.returncode != 0:
        raise SystemExit(f"git {' '.join(args)}: {done.stderr.strip()}")
    return done.stdout


def measurement_table(path: Path = MEASUREMENT_SIDES) -> dict[str, dict]:
    """The sides table, by side. Sides and commits are full revisions: an abbreviated side would
    miss the lookup by full revision, and its side would be built as itself."""
    table = tomllib.loads(path.read_text(encoding="utf-8"))["side"]
    full = re.compile(r"[0-9a-f]{40}")
    bad = [rev for rev, side in table.items() if not full.fullmatch(rev) or not full.fullmatch(str(side.get("commit")))]
    if bad:
        raise SystemExit(f"{path.name}: a side and its commit are full revisions, not: {', '.join(bad)}")
    return table


def measurement_sides(path: Path = MEASUREMENT_SIDES) -> dict[str, str]:
    return {rev: side["commit"] for rev, side in measurement_table(path).items()}


def measured_at(repo: str, rev: str, sides: dict[str, str] | None = None) -> str:
    """The commit a side is built and timed from: its revision, or its measurement commit. That
    commit's only parent is the revision, and it changes nothing outside the measuring tools' sources:
    the engine, its lockfile and its toolchain are the side's. Anything else is refused. It reads
    the objects as stored (STORED_OBJECTS), as the gate's checkout does."""
    git = functools.partial(stored_git, repo)
    rev = git("rev-parse", "--verify", f"{rev}^{{commit}}").strip()
    sides = measurement_sides() if sides is None else sides
    # A measurement commit is built only as its side's, under one name (its build is the side's).
    of = [side for side, commit in sides.items() if commit == rev]
    if of:
        raise SystemExit(f"{rev[:12]} is the measurement commit of {of[0][:12]}: build {of[0][:12]}")
    commit = sides.get(rev)
    if commit is None:
        return rev
    try:
        # The parents its object names: a graft or a shallow boundary changes what a walk reports
        # (PR #54).
        header = git("cat-file", "commit", f"{commit}^{{commit}}").split("\n\n", 1)[0]
        parents = [line.split()[1] for line in header.splitlines() if line.startswith("parent ")]
    except SystemExit as e:
        raise SystemExit(f"the measurement commit {commit[:12]} of {rev[:12]} isn't in this checkout ({e}): "
                         "a job that builds it takes it as an input (measurement_inputs)") from None
    if parents != [rev]:
        raise SystemExit(f"the measurement commit {commit[:12]} isn't a commit on {rev[:12]} alone: its parents "
                         f"are {', '.join(p[:12] for p in parents) or 'none'}")
    # Every path the two trees differ in, by plumbing: no diff configuration of the user's may
    # hide one (PR #54: diff.ignoreSubmodules=all dropped an added gitlink).
    changed = git("diff-tree", "-r", "-z", "--no-renames", "--ignore-submodules=none", "--name-only", rev, commit)
    outside = [p for p in changed.split("\0") if p and not p.startswith(PERF_LAB) and p not in paired.DL_PRINTS]
    if outside:
        raise SystemExit(f"the measurement commit {commit[:12]} of {rev[:12]} changes more than its perf lab "
                         f"and its two DL tools ({', '.join((PERF_LAB, *paired.DL_PRINTS))}): {', '.join(outside)}")
    return commit


def measured_change(repo: str, rev: str, commit: str) -> dict:
    """What a side's measurement commit changes in it, for the record beside a paired result: the side's own tree, the
    commit, git's `diff --stat` between them and every path in it, read from the objects as stored."""
    git = functools.partial(stored_git, repo)
    tree = git("rev-parse", "--verify", f"{rev}^{{tree}}").strip()
    whole = ("--no-renames", "--ignore-submodules=none")
    paths = git("diff-tree", "-r", "-z", *whole, "--name-only", tree, f"{commit}^{{tree}}").split("\0")
    return {"tree": tree, "commit": commit, "paths": [p for p in paths if p],
            "stat": git("diff", *whole, "--no-ext-diff", "--no-color", "--stat=200", tree, commit)}


def stop_tree(process) -> str | None:
    """Stops `process` and everything it started, at once (the pre-fleet measurement queue's stop, without its
    grace): on Windows taskkill /T, elsewhere its process group, which it must lead; then the
    process itself, whatever the tree's stop did. What may still run, or None."""
    left = None
    if os.name == "nt":
        if process.poll() is not None:  # ended at the deadline: taskkill /T can't find its tree
            left = f"git (pid {process.pid}) ended at the deadline; a process it started may still run"
        else:
            try:
                done = subprocess.run(["taskkill", "/T", "/F", "/PID", str(process.pid)], capture_output=True,
                                      timeout=60)
                if done.returncode != 0:
                    why = done.stderr.decode("utf-8", "replace").strip() or f"exit {done.returncode}"
                    left = f"pid {process.pid}'s process tree may still run (taskkill: {why})"
            except subprocess.TimeoutExpired:
                left = f"pid {process.pid}'s process tree may still run (taskkill didn't finish in 60 s)"
    else:
        import signal
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    process.kill()
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        return "; ".join(filter(None, [f"git (pid {process.pid}) still runs after its stop", left]))
    return left


def published(repo: str, rev: str, remote: str | None, deadline_s: float = 60) -> str | None:
    """The branch of `remote` whose head has `rev` in its history: the heads the remote names now
    (git ls-remote), read through this checkout's objects as stored. None if no head has it. Only
    the remote's word counts: a refs/remotes/* ref is anyone's to write here (PR #54).
    No remote, a failure or no answer within the deadline (its process tree stopped) is a
    SystemExit; a head this checkout hasn't fetched proves nothing."""
    import tempfile
    if not remote:
        raise SystemExit("no remote to ask whether the side is published (.githooks/pre-push names it)")
    # Its output into files, not pipes: a transport helper's process left behind (an ssh master,
    # say) may hold them open after git has answered, and only git's own exit is waited
    # for.
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        asking = subprocess.Popen(["git", "-C", repo, "ls-remote", "--heads", remote], stdout=out, stderr=err,
                                  env={**os.environ, "GIT_TERMINAL_PROMPT": "0"}, start_new_session=os.name != "nt")
        try:
            asking.wait(timeout=deadline_s)
        except subprocess.TimeoutExpired:
            left = stop_tree(asking)
            raise SystemExit("; ".join(filter(None, [
                f"{remote} didn't say within {deadline_s:.0f} s which branches it has", left]))) from None
        out.seek(0)
        err.seek(0)
        heads, error = (f.read().decode("utf-8", "replace") for f in (out, err))
    if asking.returncode != 0:
        raise SystemExit(f"{remote} couldn't be asked which branches it has: {error.strip()}")
    stored = {**os.environ, **STORED_OBJECTS}
    for line in heads.splitlines():
        head, _, branch = line.partition("\t")
        here = subprocess.run(["git", "-C", repo, "cat-file", "-e", f"{head}^{{commit}}"], capture_output=True,
                              timeout=60, env=stored)
        if here.returncode == 0 and subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", rev, head],
                                                   capture_output=True, timeout=60, env=stored).returncode == 0:
            return branch
    return None


def measurement_ref(repo: str, ref: str, commit: str, remote: str | None,
                    path: Path = MEASUREMENT_SIDES) -> str:
    """A pushed refs/measure/* ref (.githooks/pre-push, check.sh push): the ref a side of the table
    declares, named for that side, whose side is already on a branch of the remote it goes to, at
    that side's declared commit, which measured_at admits for it. The side; anything else is
    refused."""
    table = measurement_table(path)
    declaring = [rev for rev, side in table.items() if side.get("ref") == ref]
    if not declaring:
        raise SystemExit(f"{ref}: no side of {path.name} declares this measurement ref")
    rev = declaring[0]
    if not ref.endswith(f"-{rev[:8]}"):
        raise SystemExit(f"{ref}: its name doesn't name its side {rev[:8]} (refs/measure/<name>-{rev[:8]})")
    # The ref's push sends its side's history along, so only a side that is already out may go (T0,
    # 28 Oct 2026: a side whose commit was on no remote would have been published with the ref).
    if published(repo, rev, remote) is None:
        raise SystemExit(f"{ref}: its side {rev[:12]} is on no branch of {remote} (as fetched here): "
                         "the side must be published")
    stored = {**os.environ, **STORED_OBJECTS}
    done = subprocess.run(["git", "-C", repo, "rev-parse", "--verify", f"{commit}^{{commit}}"],
                          capture_output=True, text=True, timeout=60, env=stored)
    if done.returncode != 0 or done.stdout.strip() != table[rev]["commit"]:
        raise SystemExit(f"{ref}: pushes {commit[:12]}, but {path.name} declares {table[rev]['commit'][:12]}")
    if measured_at(repo, rev, {rev: table[rev]["commit"]}) != table[rev]["commit"]:
        raise SystemExit(f"{ref}: {table[rev]['commit'][:12]} isn't admitted as the measurement commit of {rev[:12]}")
    return rev


def measurement_inputs(checkout: str, rev: str, revs: list[str], sides: dict[str, str] | None = None) -> list[dict]:
    """The measurement commits of these sides that a job's checkout of `rev` doesn't reach, as its
    git inputs: the checkout holds only `rev`'s history, and release-gate.sh build needs them in it.
    One that `rev` reaches is staged with it already (and the fleet takes one git input, F150)."""
    sides = measurement_sides() if sides is None else sides
    inputs = []
    for side in dict.fromkeys(revs):
        full = subprocess.run(["git", "-C", checkout, "rev-parse", "--verify", f"{side}^{{commit}}"],
                              capture_output=True, text=True, timeout=60).stdout.strip()
        if full not in sides:
            continue
        # As stored: a replace ref or graft here would reach it only in this repository.
        reached = subprocess.run(["git", "-C", checkout, "merge-base", "--is-ancestor", sides[full], rev],
                                 capture_output=True, text=True, timeout=60, env={**os.environ, **STORED_OBJECTS})
        if reached.returncode != 0:  # not reached, or not known here: kept, for the build to find or report
            inputs.append({"name": f"measure-{full[:8]}", "source": {"git": checkout, "rev": sides[full]}})
    return inputs


def spec(job: dict) -> dict:
    """The job as the fleet takes it: without the planner's own keys (`_plan`)."""
    return {k: v for k, v in job.items() if not k.startswith("_")}


def toml_value(v) -> str:
    """A value as TOML writes it inline (strings JSON-escaped, which TOML's basic strings read)."""
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (int, float)):
        return repr(v)
    if isinstance(v, list):
        return "[" + ", ".join(toml_value(x) for x in v) + "]"
    if isinstance(v, dict):
        return "{ " + ", ".join(f"{k} = {toml_value(x)}" for k, x in v.items()) + " }"
    return json.dumps(v)


def side_inputs(checkout: str, rev: str, revs: list[str]) -> list[dict]:
    """The git inputs a job building `revs` from a checkout of `rev` needs: the sides' measurement
    commits (measurement_inputs()), and each side that `rev`'s history doesn't hold, so that its
    build finds it (a base off the change's history was built unstaged)."""
    inputs = measurement_inputs(checkout, rev, revs)
    for side in dict.fromkeys(revs):
        held = subprocess.run(["git", "-C", checkout, "merge-base", "--is-ancestor", side, rev],
                              capture_output=True, text=True, timeout=60)
        if held.returncode == 1:  # not an ancestor; another code (no such commit) is the build's to report
            inputs.append({"name": f"side-{side[:8]}", "source": {"git": checkout, "rev": side}})
    return inputs


def toml_job(job: dict) -> str:
    job = spec(job)
    lines = [f"{k} = {toml_value(v)}" for k, v in job.items() if k not in ("requires", "inputs", "outputs")]
    lines += ["", "[requires]"] + [f"{k} = {toml_value(v)}" for k, v in job["requires"].items()]
    for table in ("inputs", "outputs"):
        for item in job.get(table, []):
            lines += ["", f"[[{table}]]"] + [f"{k} = {toml_value(v)}" for k, v in item.items()]
    return "\n".join(lines) + "\n"


def toml_set(head: dict, members: list[dict]) -> str:
    """One fleet set (fleet-jobs skill, "A set": one wait, one cancel, one result): `head` its
    [set] table, each member a [[job]] with its requires, inputs and outputs."""
    lines = ["[set]"] + [f"{k} = {toml_value(v)}" for k, v in head.items()]
    for job in map(spec, members):
        lines += ["", "[[job]]"] + [f"{k} = {toml_value(v)}" for k, v in job.items()
                                     if k not in ("requires", "inputs", "outputs")]
        lines += ["[job.requires]"] + [f"{k} = {toml_value(v)}" for k, v in job["requires"].items()]
        for table in ("inputs", "outputs"):
            for item in job.get(table, []):
                lines += [f"[[job.{table}]]"] + [f"{k} = {toml_value(v)}" for k, v in item.items()]
    return "\n".join(lines) + "\n"



def checkout_rev(checkout: str, candidate: str, harness: str) -> str:
    """The revision a gate job's checkout takes, so that release-gate.sh can name every revision
    it builds: the harness when it contains the candidate (a gate of a head the harness is on), the
    candidate when it contains the harness (a branch rebased on it: keepers, 20 Oct 2026, whose
    candidate builds failed at the harness's checkout); neither containing the other is no job."""
    if candidate == harness:
        return harness

    def contains(rev: str, other: str) -> bool:
        done = subprocess.run(["git", "-C", checkout, "merge-base", "--is-ancestor", other, rev],
                              capture_output=True, text=True)
        if done.returncode not in (0, 1):
            raise SystemExit(f"{checkout}: can't compare {other[:8]} and {rev[:8]}: {done.stderr.strip()}")
        return done.returncode == 0
    if contains(harness, candidate):
        return harness
    if contains(candidate, harness):
        return candidate
    raise SystemExit(f"neither the candidate {candidate[:8]} nor the harness {harness[:8]} contains the other: "
                     "a job's checkout must hold both (rebase the candidate onto the harness, or gate with "
                     "--harness the candidate)")


# What a timed part asks, never a host: a
# timing host that also builds, since each part builds its sides where it times them (its first step,
# the host held from there) and so needs no binaries staged from elsewhere.
TIMING_ROLES = ["measure", "build"]
BUILD_MIN = 25  # a revision's build, at most; one of the same identity on that host is reused
ASSETS = "owlrs-bench-assets"
# The SPARQL data step's maker: the catalogue's [makers] entry with `sparql` (SPARQL_PREPARE, below,
# its one source for planning and preparation alike); this where a catalogue names none.
SPARQL_DEFAULT = "benches/sparql/prepare.sh"


def volume_files(case: dict) -> list[str]:
    """The frozen files a case reads (`volume:` specs, a concatenation's parts included)."""
    specs = [case.get("data", ""), *case.get("extra", [])]
    specs += [p for s in specs if s.startswith("concat:") for p in s[len("concat:"):].split("+")]
    return [s[len("volume:"):] for s in specs if s.startswith("volume:")]


def frozen(files: set[str], datasets: Path) -> dict[str, dict]:
    """benches/datasets.toml's entries, read only when there are frozen files to look up: a
    checkout without the file (a test's own repository) plans its generated-data cases (read for every plan, it failed where no case reads
    one)."""
    if not files:
        return {}
    return {d["file"]: d for d in tomllib.loads(datasets.read_text(encoding="utf-8"))["dataset"]}


def catalogue_makers(makers: dict) -> tuple[dict[str, list[str]], set[str], str, dict[str, tuple]]:
    """A catalogue's [makers] (benches/datasets.toml): (DATASET_MAKERS, FORM_ONLY, SPARQL_PREPARE,
    MAKER_CONTAINERS). Declared data, read as data: their one source, for this tree's data step and
    for a harness's (harness_tables(): tables in code can
    be changed by code, which no reader can follow without running it). ValueError where it isn't
    their shape."""
    def valid(start, maker):
        if not (isinstance(start, str) and start.strip() == start and start and isinstance(maker, dict)):
            return False  # The entry's type before its fields
        container, needs = maker.get("container"), maker.get("needs", [])
        return (set(maker) <= set(MAKER_KEYS) and isinstance(needs, list) and all(isinstance(n, str) for n in needs)
                and isinstance(maker.get("form_only", False), bool) and isinstance(maker.get("sparql", False), bool)
                and (container is None or (isinstance(container, list) and len(container) == 2
                                           and all(type(v) in (int, float) and math.isfinite(v) and v > 0
                                                   for v in container))))
    if not isinstance(makers, dict) or not all(valid(s, m) for s, m in makers.items()):
        raise ValueError("[makers] isn't a table of makers (needs, form_only, sparql, container [finite, positive]"
                         ", note)")
    # A file's maker is the start its made_by begins with (maker_of()); two starts one of which begins the
    # other would make the answer the order they're listed in, which a save re-sorts.
    if overlap := sorted(f"{a} / {b}" for a in makers for b in makers if a != b and b.startswith(a + " ")):
        raise ValueError(f"[makers] has starts one of which begins another ({overlap[0]}): a file's maker is ambiguous")
    sparql = [s for s, m in makers.items() if m.get("sparql")]
    if len(sparql) > 1 or (sparql and not sparql[0].startswith("bash ")):
        raise ValueError("[makers] names more than one SPARQL data step, or one that isn't `bash SCRIPT`")
    return ({s: list(m.get("needs", [])) for s, m in makers.items() if not m.get("sparql")},
            {s for s, m in makers.items() if m.get("form_only")},
            sparql[0][len("bash "):] if sparql else SPARQL_DEFAULT,
            {s: tuple(m["container"]) for s, m in makers.items() if "container" in m})


MAKER_KEYS = ("needs", "form_only", "sparql", "container", "note")
# The makers a job runs where its host lacks a frozen file (2 Nov 2026:
# "a job sets up what it needs where it's missing", never a blanket copy):
# a `made_by` command's start -> what the job asks the fleet for to run it. Each writes into a
# directory aside (NRESE_DATASET_DIR; the Docker makers bind-mount it instead of the shared volume),
# checked against its pins before it enters the cache (data_state()). Every other maker's files
# are the verified bench assets'. FORM_ONLY: makers whose output a copy can meet only by its form
# (riot labels the blank nodes afresh on every make): their files count as makeable only with a form
# pin (`rdfc_sha256`); one without keeps the assets (owl2bench-ql-1.nt). Each in
# benches/datasets.toml [makers], with its reasons.
_CATALOGUE = ROOT / "benches" / "datasets.toml"
DATASET_MAKERS, FORM_ONLY, SPARQL_PREPARE, MAKER_CONTAINERS = catalogue_makers(
    tomllib.loads(_CATALOGUE.read_text(encoding="utf-8")).get("makers", {}) if _CATALOGUE.is_file() else {})
SUPPORT_STRESS = "perf_lab generate support-stress"


def maker_of(entry: dict, tables: "DataTables | None" = None) -> tuple[str, list[str]] | None:
    """The job-run maker of a frozen file (its DATASET_MAKERS start and what it needs), or None: none
    there, or one whose copies can't meet the file's pins. By `tables` (a harness's: harness_tables();
    default this tree's)."""
    makers, form_only = (DATASET_MAKERS, FORM_ONLY) if tables is None else (tables.makers, tables.form_only)
    made = entry.get("made_by", "")
    found = next(((start, needs) for start, needs in makers.items() if made.startswith(start + " ")), None)
    if found and found[0] in form_only and not entry.get("rdfc_sha256"):
        return None
    return found


# MAKER_CONTAINERS (above, from [makers] `container`): the container each maker that starts containers
# runs them in, one at a time (memory GB, CPUs): what a job that may run it declares to the fleet and
# holds the maker's containers to (data_job(); 8 Nov 2026: the fleet refused #129's timing
# jobs, their makers' containers undeclared). Its figures' measured reasons are their [makers] notes;
# benches/sparql/prepare.sh's is its own CAP (test_release_gate holds the two alike).


class DataTables(NamedTuple):
    """A tree's dataset metadata, as its data step uses it (release_gate.py data_state() and
    make_dataset() in that tree): its catalogue (benches/datasets.toml, by file; None: this tree has
    none, a test's own repository; a harness's is always there: harness_tables()) and the tables above,
    from its [makers]. `held`: the maker scripts there whose containers take the job's label and
    limits (they call scripts/lib/ns.sh's ns_maker_args, and ns.sh defines it)."""
    catalogue: dict[str, dict] | None
    makers: dict[str, list[str]]
    form_only: set[str]
    sparql: str
    containers: dict[str, tuple]
    held: frozenset[str] = frozenset()


NS_HELPER = "scripts/lib/ns.sh"


def held_makers(read, starts) -> frozenset[str]:
    """Of the makers `starts` (their `bash SCRIPT` commands), the scripts `read` (path -> text, None:
    not there) shows held to a job's declaration: ns.sh defines ns_maker_args, the script calls it."""
    if "ns_maker_args()" not in (read(NS_HELPER) or ""):
        return frozenset()
    scripts = {start.split()[1] for start in starts if start.startswith("bash ")}
    return frozenset(s for s in scripts if "ns_maker_args" in (read(s) or ""))


def local_tables() -> DataTables:
    """This tree's: for its own data step (data_state()) and for tests of the ask alone."""
    path = ROOT / "benches" / "datasets.toml"
    catalogue = {d["file"]: d for d in tomllib.loads(path.read_text(encoding="utf-8"))["dataset"]} \
        if path.is_file() else None
    read = lambda rel: (ROOT / rel).read_text(encoding="utf-8") if (ROOT / rel).is_file() else None  # noqa: E731
    return DataTables(catalogue, DATASET_MAKERS, FORM_ONLY, SPARQL_PREPARE, MAKER_CONTAINERS,
                      held_makers(read, MAKER_CONTAINERS))


class HarnessRefused(ValueError):
    """A plan whose harness can't make, or wouldn't declare, the data the plan counts on."""


def harness_tables(checkout: str | Path, harness: str) -> DataTables:
    """The dataset metadata of the harness at commit `harness` of `checkout`: what its data step will
    make and how, since a job's data is made there (release-gate.sh prepare, in the harness's
    worktree), not by the tree that plans it (PR
    #139). Its catalogue by tomllib, its makers' tables from the catalogue's [makers]
    (catalogue_makers(): declared data, nothing in its code can change what the job is told),
    and which of its makers' scripts are held to a declaration (held_makers()).

    Refused (HarnessRefused), naming the remedy: no catalogue at that commit (none there, or no such
    commit in `checkout`), one that doesn't read, a malformed [makers], or none. A harness without
    [makers] (before pkg/maker-containers, PR #129's included) is refused whatever its code says, and
    nothing of its release_gate.py is read: a reader of tables kept as code sees what one literal
    says, while the harness's code can change it (an alias
    added Docker to LUBM's needs, planned with no container; "remove the legacy
    reader"). Merging engine-v2, which every timing plan does, gives a harness [makers]."""

    def at(path: str) -> str | None:
        done = subprocess.run(["git", "-C", str(checkout), "show", f"{harness}:{path}"], capture_output=True,
                              text=True, encoding="utf-8", errors="replace", timeout=60)
        return done.stdout if done.returncode == 0 else None

    remedy = "merge refactor/engine-v2 (with [makers]) into the harness, or pass --harness at a commit that has them"

    def refuse(why: str):
        raise HarnessRefused(f"the harness {harness[:12]}'s {why}, so what its data step makes, and in which "
                             f"containers, can't be read from it: {remedy}")

    text = at("benches/datasets.toml")
    if text is None:
        refuse("benches/datasets.toml can't be shown (check --harness names a commit of this checkout), nor its "
               "dataset makers ([makers])")
    try:
        whole = tomllib.loads(text)
        catalogue = {d["file"]: d for d in whole["dataset"]}
    except (tomllib.TOMLDecodeError, KeyError, TypeError) as error:
        refuse(f"benches/datasets.toml doesn't read ({error})")
    if "makers" not in whole:
        refuse("benches/datasets.toml has no [makers], its dataset makers and their containers as data "
               "(engine-v2 has them since pkg/maker-containers)")
    try:
        makers, form_only, sparql, containers = catalogue_makers(whole["makers"])
    except ValueError as error:
        refuse(f"benches/datasets.toml {error}")
    return DataTables(catalogue, makers, form_only, sparql, containers, held_makers(at, containers))


def data_job(cases: list[dict], requires: dict, *, harness: tuple[str, str] | None,
             containers_declared: bool = False) -> tuple[dict, dict, dict]:
    """The one data ask of a timing job of `cases` (abba.py jobs(), jobs() part()), its `requires`
    (cores, ram_gb) given: (requires, the job's own fields, its env), all of it from the dataset
    metadata of `harness` (checkout, commit), whose data step makes the data (harness_tables(); None:
    this tree's, for a test of the ask alone). What the host must have or run (`has`, data_needs())
    and the disk to make it in (data_disk_gb()). Where a maker it may run starts containers (one that
    asks for Docker), the fleet's declared containers (F61, job spec 9: `spec`, `containers`, Linux):
    one container, as large as the largest of its makers' (the harness's MAKER_CONTAINERS), since they
    run one at a time; `ram_gb` grows by its memory, which the fleet takes out of every step's slice,
    so the builds and blocks keep what they asked; and the env its makers' containers take their
    limits from (scripts/lib/ns.sh ns_maker_args). A job that runs no such maker is asked as before,
    nothing declared. With `containers_declared` (spec 9 for containers of its own: a suite cell), every
    maker that can start a container and has a [makers] container is declared, whatever `has` says:
    the SPARQL maker asks the host nothing, yet starts one wherever Docker is (#132). Refused
    (HarnessRefused): a harness without a readable catalogue with [makers] (harness_tables(): PR #139's
    harness without dataset makers among them, whose prepare doesn't make
    what the plan counts on), a case file its catalogue doesn't name, and makers that start containers
    it has no size for or doesn't hold to the declaration."""
    files = {f for c in cases for f in volume_files(c)}
    tables = local_tables() if harness is None or not files else harness_tables(*harness)
    if harness is not None and files:
        named = harness[1][:12]
        if unknown := sorted(files - set(tables.catalogue)):  # a case file the catalogue doesn't name
            raise HarnessRefused(f"the harness {named}'s catalogue has no {unknown[0]}"
                                 + (f" and {len(unknown) - 1} more" if len(unknown) > 1 else "")
                                 + ", so its data step can neither make nor check it: catalogue it in that "
                                 "harness's benches/datasets.toml, or time those cases with a harness that has it")
    has, disk = data_needs(cases, tables), data_disk_gb(cases, tables)
    requires = {**requires, **({"has": has} if has else {}), **({"disk_gb": disk} if disk else {})}
    if "docker" not in has and not containers_declared:
        return requires, {}, {}
    starts = {found[0] for f in files if (found := maker_of(tables.catalogue.get(f, {}), tables)) and found[1]}
    starts |= {f"bash {tables.sparql}" for f in files
               if tables.sparql in tables.catalogue.get(f, {}).get("made_by", "")}
    if not starts:
        return requires, {}, {}
    sizes = {start: tables.containers.get(start) for start in starts}
    named = harness[1][:12] if harness else "here"
    # Every maker of a declared job runs in the one declared container, SPARQL's too.
    if unsized := sorted(s for s, size in sizes.items() if size is None):
        raise HarnessRefused(
            f"the harness {named}'s makers start containers it declares no size for ({', '.join(unsized)}: no "
            "container in its benches/datasets.toml [makers]), so the fleet would stop its data step at them: "
            "merge engine-v2 into it, or give --harness at or after pkg/maker-containers")
    # Their containers take the job's label and limits only where the harness's scripts do.
    if loose := sorted(s.split()[1] for s in starts if s.split()[1] not in tables.held):
        raise HarnessRefused(
            f"the harness {named}'s makers don't hold their containers to the job's declaration ({', '.join(loose)}, "
            f"{NS_HELPER}: no ns_maker_args), so the fleet would stop its data step at them: merge engine-v2 "
            "into it, or give --harness at or after pkg/maker-containers")
    memory, cpus = max(m for m, _ in sizes.values()), max(c for _, c in sizes.values())
    requires |= {"os": "linux", "ram_gb": requires["ram_gb"] + memory}
    return (requires, {"spec": 9, "containers": [{"name": "maker", "memory_gb": memory, "cpus": cpus}]},
            {"NRESE_MAKER_MEMORY_GB": f"{memory:g}", "NRESE_MAKER_CPUS": f"{cpus:g}"})


def data_needs(cases: list[dict], tables: DataTables | None = None) -> list[str]:
    """What a host must hold or run for the cases' frozen inputs (fleet `has`). The job makes what
    benches/sparql/prepare.sh and the DATASET_MAKERS can ("Data is the job's
    responsibility, not the fleet's"), asking what its makers need (Docker) and its disk
    (data_disk_gb()); the verified bench assets (hosts.toml `inputs`) only for a file no maker
    here makes, an ORE ontology or a reference taxonomy. So a plan the fleet takes places the job
    where each case's data is there or can be made (REAS, 7 Nov 2026, failed at its data step
    after its plan passed). By `tables` (the harness's: data_job(); default this tree's)."""
    tables = tables or local_tables()
    entries = tables.catalogue or {}
    out = set()
    for c in cases:
        for f in volume_files(c):
            entry = entries.get(f, {})
            if tables.sparql in entry.get("made_by", ""):
                continue
            maker = maker_of(entry, tables)
            out.update(maker[1] if maker else [ASSETS])
        if any(s.startswith("ore:") for s in [c.get("data", ""), *c.get("extra", [])]) or c.get("reference"):
            out.add(ASSETS)
    return sorted(out)


def pin_problem(path: Path, entry: dict, rdfc) -> str | None:
    """Why the file at `path` isn't its freeze (None: it is): its bytes' SHA-256 is its `sha256`, or,
    for a file pinned by form, its RDFC-1.0 canonical N-Quads' SHA-256 (`rdfc(path)`) is its
    `rdfc_sha256`. The datasets' one check, for the data view and for a made file alike. riot labels
    univ-bench.nt's blank nodes afresh on every make (stage-data-probe-1, 7 Nov 2026); a form pin
    with no `rdfc` to compute the form fails closed."""
    with open(path, "rb") as f:
        sha = hashlib.file_digest(f, "sha256").hexdigest()
    if sha == entry.get("sha256"):
        return None
    said = f"sha256 {sha[:12]}, pinned {str(entry.get('sha256', 'none'))[:12]}"
    form = entry.get("rdfc_sha256")
    if not form:
        return said
    if rdfc is None:
        return f"{said}; pinned by form (rdfc_sha256) too, but nothing here computes it (NRESE_RDFC)"
    got = rdfc(path)
    return None if got == form else f"{said}; RDFC-1.0 sha256 {got[:12]}, pinned {form[:12]}"


def dataset_source(name: str, entry: dict, dirs: list[Path], rdfc) -> tuple[Path | None, str | None]:
    """The first copy of `name` in `dirs` (the host's assets, then its dataset cache) that is its
    pin (pin_problem()), and None; or, none being, the first copy there and why it isn't (None, None:
    no copy). A copy at another size than its pin's is an older release (lubm-10, lubm-100 became
    their sorted distinct lines, 7 Nov 2026), skipped without hashing it."""
    copies = [d / name for d in dirs if d and (d / name).is_file()]
    for path in copies:
        if entry.get("bytes") and path.stat().st_size != entry["bytes"]:
            continue
        if pin_problem(path, entry, rdfc) is None:
            return path, None
    if not copies:
        return None, None
    first = copies[0]
    if entry.get("bytes") and first.stat().st_size != entry["bytes"]:
        return first, f"{first.stat().st_size} bytes, pinned {entry['bytes']}"
    return first, pin_problem(first, entry, rdfc)


def rdfc_hash(binary: str | None):
    """The SHA-256 of a file's RDFC-1.0 canonical N-Quads, by the harness's `nrese-rdf-io` example
    `rdfc` at `binary` (None: none here). A failed run gives a value no pin has."""
    if not binary:
        return None

    def run(path: Path) -> str:
        done = hosts_registry.launch(subprocess.run, [binary, str(path)], capture_output=True, timeout=3600)
        if done.returncode != 0:
            return f"rdfc failed (exit {done.returncode}): {done.stderr.decode(errors='replace').strip()[-120:]}"
        return hashlib.sha256(done.stdout).hexdigest()
    return run


def sparql_data() -> Path:
    """The SPARQL workloads' data cache on this host (benches/hosts.toml [caches.sparql-data])."""
    return Path(os.environ.get("SPARQL_DATA") or Path.home() / "owlrs" / "sparql-data")


def data_disk_gb(cases: list[dict], tables: DataTables | None = None) -> float:
    """The disk a job may fill making its cases' data where the host lacks it: each frozen file
    benches/sparql/prepare.sh or a DATASET_MAKERS maker makes, twice (its source and the file), in GB.
    By `tables` (the harness's: data_job(); default this tree's)."""
    files = {f for c in cases for f in volume_files(c)}
    if not files:
        return 0
    tables = tables or local_tables()
    entries = tables.catalogue or {}
    made = [entries[f] for f in files if f in entries
            and (tables.sparql in entries[f].get("made_by", "") or maker_of(entries[f], tables))]
    return math.ceil(2 * sum(d.get("bytes", 0) for d in made) / 1e9)


def query_set_problems(directory: Path, pinned: dict[str, str]) -> list[str]:
    """Why the query set in `directory` isn't its pins (empty: it is): every pinned file, by exact
    name, with its SHA-256, and no other .rq file (a count of files passed a set of
    wrong contents, or of other names)."""
    if not directory.is_dir():
        return [f"no {directory}"]
    have = {p.name: p for p in directory.glob("*.rq")}
    out = []
    if missing := sorted(set(pinned) - set(have)):
        out.append(f"{len(missing)} pinned files missing (e.g. {missing[0]})")
    if extra := sorted(set(have) - set(pinned)):
        out.append(f"{len(extra)} files not pinned (e.g. {extra[0]})")
    wrong = sorted(n for n in set(pinned) & set(have)
                   if hashlib.sha256(have[n].read_bytes()).hexdigest() != pinned[n])
    if wrong:
        out.append(f"{len(wrong)} files differ from their SHA-256 pins (e.g. {wrong[0]})")
    return out


def data_state(cases: list[dict], make: bool = False, root: Path | None = None,
               inputs_repo: Path | None = None) -> tuple[list[str], bool]:
    """What this host holds of the cases' frozen inputs, and whether all of it is as pinned: the
    one validator of query sets, which release-gate.sh prepare runs with `make` and stops on.
    - Datasets: each file in the bench assets (hosts.toml inputs.general) or the SPARQL data cache;
      with `make`, one benches/sparql/prepare.sh makes is made into the cache first, its failure
      failing the data. Their one gate is prepare's freeze check (their SHA-256), which links and
      converts them: here the probe reports a size other than the frozen one, and with `make` leaves
      the verdict to that check (one validator each, not two).
    - Query sets (@watdiv...): exact pinned names and SHA-256 (benches/sparql/queries.sha256), in the
      cache and as delivered. WatDiv's generator seeds from the clock, so a set that isn't its pins
      comes from the private bench-inputs repository's commit, a git input of the job
      (BENCH_INPUTS_REV): extracted aside, checked, and only then put in place; a delivery that
      isn't the pins fails and leaves the cache as it was.
    Lines, and whether everything is there and as pinned."""
    root = root or ROOT
    general, cache = hosts_registry.input_path("general"), sparql_data()
    files = sorted({f for c in cases for f in volume_files(c)})  # a concatenation's parts too
    entries = frozen(set(files), root / "benches" / "datasets.toml")
    lines, ok = [], True
    asides: dict[str, Path] = {}
    try:
        for name in files:
            entry = entries.get(name, {})
            found = next((d / name for d in (general, cache) if d and (d / name).is_file()), None)
            if make and maker_of(entry) and entry.get("bytes"):
                # A copy at another size than the pin is an older release: one this job can make is
                # made rather than stopped on (the view takes the copy that is its pin).
                found = next((d / name for d in (general, cache) if d and (d / name).is_file()
                              and (d / name).stat().st_size == entry["bytes"]), None)
            if found is None and make and maker_of(entry):
                found = make_dataset(name, entry, root, cache, asides, lines)
                if found is None:
                    ok = False
                    continue
            ok = probe_dataset(name, entry, found, make, cache, root, lines) and ok
    finally:
        import shutil
        for aside in asides.values():
            shutil.rmtree(aside, ignore_errors=True)
    return query_sets_state(cases, make, root, cache, inputs_repo, lines, ok)


def make_dataset(name: str, entry: dict, root: Path, cache: Path, asides: dict[str, Path],
                 lines: list[str]) -> Path | None:
    """`name` made by its DATASET_MAKERS maker into a directory aside (one run per maker command;
    support-stress's maker makes the whole workload at once), checked against its pin
    (pin_problem()), and only then renamed into the cache: its path there, or None (why, in
    `lines`). A file that isn't its pin stays out, and the cache is as it was."""
    import tempfile
    import time
    command = entry["made_by"]
    key = SUPPORT_STRESS if command.startswith(SUPPORT_STRESS + " ") else command
    if key not in asides:
        cache.mkdir(parents=True, exist_ok=True)
        aside = asides[key] = Path(tempfile.mkdtemp(prefix=".make-", dir=cache))
        if key == SUPPORT_STRESS:
            perf_lab = os.environ.get("NRESE_PERF_LAB", "")
            argv = [sys.executable, (root / "benches/fast/prepare-support-stress.py").as_posix(), perf_lab,
                    aside.as_posix(), (aside / "answers.json").as_posix()] if perf_lab else []
        else:
            import shutil
            words = command.split()  # bash SCRIPT ARGS; the bash on PATH (Windows' own is WSL's launcher)
            argv = [shutil.which("bash") or "bash", (root / words[1]).as_posix(), *words[2:]]
        if not argv:
            lines.append(f"FAILED making `{key}`: no perf_lab here (NRESE_PERF_LAB)")
        else:
            start = time.monotonic()
            done = hosts_registry.launch(subprocess.run, argv, cwd=root, environ={**os.environ, "NRESE_DATASET_DIR": aside.as_posix()})
            lines.append(f"ran `{key}` aside: exit {done.returncode}, {time.monotonic() - start:.0f} s")
    made = asides[key] / name
    if not made.is_file():
        lines.append(f"FAILED {name}: `{command}` made no {name}")
        return None
    if problem := pin_problem(made, entry, rdfc_hash(os.environ.get("NRESE_RDFC"))):
        lines.append(f"FAILED {name}: made by `{command}`, not as pinned: {problem}")
        return None
    target = cache / name
    target.parent.mkdir(parents=True, exist_ok=True)
    made.replace(target)
    lines.append(f"made {name} by `{command}`, as pinned: {target}, {target.stat().st_size} bytes")
    return target


def probe_dataset(name: str, entry: dict, found: Path | None, make: bool, cache: Path, root: Path,
                  lines: list[str]) -> bool:
    """One frozen file as the host holds it (a line in `lines`); with `make`, a missing one
    benches/sparql/prepare.sh makes is made into the cache first. Whether it may stand."""
    ok = True
    if found is None and make and SPARQL_PREPARE in entry.get("made_by", ""):
        dataset = entry["made_by"].split(SPARQL_PREPARE, 1)[1].split()
        done = hosts_registry.launch(subprocess.run, ["bash", str(root / SPARQL_PREPARE), *dataset, "--out", str(cache)], cwd=root)
        lines.append(f"made {name} ({' '.join(dataset)}): exit {done.returncode}")
        if done.returncode != 0:
            ok = False
        found = cache / name if (cache / name).is_file() else None
    if found is None:
        how = (f"made by `{entry['made_by']}`" if entry.get("made_by") else "no recorded maker")
        lines.append(f"MISSING {name}: {how}")
        return False
    if entry.get("bytes") and found.stat().st_size != entry["bytes"]:
        # The probe's diagnosis; in prepare (`make`), the freeze check that follows refuses it by
        # its SHA-256, the datasets' one gate, so this step doesn't second-guess it.
        lines.append(f"DIFFERS {name}: {found} is {found.stat().st_size} bytes, frozen {entry['bytes']}"
                     + (" (prepare's freeze check decides)" if make else ""))
        return ok and make
    lines.append(f"present {name}: {found}, its frozen size (prepare checks its SHA-256)")
    return ok


def query_sets_state(cases: list[dict], make: bool, root: Path, cache: Path, inputs_repo: Path | None,
                     lines: list[str], ok: bool) -> tuple[list[str], bool]:
    """data_state()'s query sets (@watdiv...): exact pinned names and SHA-256, taken from the bench
    inputs where they aren't (its docstring)."""
    pin_file = root / "benches/sparql/queries.sha256"
    pins = [line.split("  ", 1) for line in (pin_file.read_text(encoding="utf-8").splitlines()
                                             if pin_file.is_file() else []) if "  " in line]
    rev = os.environ.get("BENCH_INPUTS_REV", "")
    for qset in sorted({c["queries"][1:] for c in cases if str(c.get("queries", "")).startswith("@watdiv")}):
        pinned = {name.split("/", 1)[1]: sha for sha, name in pins if name.startswith(f"{qset}/")}
        target = cache / "queries" / qset
        if not pinned:
            ok = False
            lines.append(f"MISSING pins for query set {qset} in {pin_file}")
            continue
        problems = query_set_problems(target, pinned)
        if problems and make and rev:
            problems = extract_query_set(qset, rev, inputs_repo or root, cache, pinned, lines)
        if problems:
            ok = False
            lines.append(f"MISSING query set {qset}: {'; '.join(problems)}. Generated with a clock seed, it can't be "
                         f"made again: it comes from the bench inputs repository (benches/hosts.toml [sources]), a "
                         f"git input of the job ({'BENCH_INPUTS_REV ' + rev[:12] if rev else 'none given'})")
        else:
            lines.append(f"held query set {qset}: {len(pinned)} files, each as pinned")
    return lines, ok


def extract_query_set(qset: str, rev: str, repo: Path, cache: Path, pinned: dict[str, str],
                      lines: list[str]) -> list[str]:
    """The query set `qset` out of the bench-inputs commit `rev` (in `repo`, where the fleet pushed
    it) by `git archive`, into a directory aside, checked against its pins, and only then in place
    of the cache's. Its problems (empty: in place); a delivery that isn't the pins leaves the cache
    as it was."""
    import io
    import shutil
    import tarfile
    import tempfile
    done = subprocess.run(["git", "-C", str(repo), "archive", "--format=tar", rev, f"queries/{qset}"],
                          capture_output=True, timeout=300)
    if done.returncode != 0:
        why = done.stderr.decode(errors="replace").strip()[-200:]
        lines.append(f"FAILED taking query set {qset} from the bench inputs ({rev[:12]}): {why}")
        return [f"not in the bench inputs at {rev[:12]}"]
    (cache / "queries").mkdir(parents=True, exist_ok=True)
    aside = Path(tempfile.mkdtemp(prefix=f".{qset}-", dir=cache / "queries"))
    try:
        with tarfile.open(fileobj=io.BytesIO(done.stdout)) as archive:
            archive.extractall(aside, filter="data")
        delivered = aside / "queries" / qset
        if problems := query_set_problems(delivered, pinned):
            lines.append(f"FAILED: the bench inputs at {rev[:12]} deliver a query set {qset} that isn't its pins: "
                         + "; ".join(problems))
            return [f"the bench inputs at {rev[:12]} aren't its pins"]
        target = cache / "queries" / qset
        shutil.rmtree(target, ignore_errors=True)
        delivered.rename(target)
        lines.append(f"copied query set {qset} from the bench inputs ({rev[:12]}): {len(pinned)} files, each as pinned")
        return []
    finally:
        shutil.rmtree(aside, ignore_errors=True)


BENCH_INPUTS_INPUT = "BENCH_INPUTS"


def bench_inputs(cases: list[dict]) -> list[dict]:
    """The private input repository as a git input (benches/hosts.toml [sources] bench-inputs, its
    variable overriding), where the cases read a pinned query set that can't be made again (WatDiv's):
    the job fetches it, nothing a host must hold (decided on 2 Nov 2026). None
    where no case needs it, or the repository isn't there: the data probe then says what's missing."""
    if not any(str(c.get("queries", "")).startswith("@watdiv") for c in cases):
        return []
    source = hosts_registry.load().get("sources", {}).get("bench-inputs", {})
    repo = os.environ.get(source.get("env") or "BENCH_INPUTS_GIT") or source.get("git")
    repo = repo and os.path.expanduser(repo)  # hosts.toml gives it from the home directory
    if not repo or not Path(repo).is_dir():
        return []
    rev = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True, timeout=60)
    if rev.returncode != 0:
        return []
    return [{"name": BENCH_INPUTS_INPUT, "source": {"git": Path(repo).as_posix(), "rev": rev.stdout.strip()}}]


def overlay_job(job: dict, overlay: dict | None = None) -> dict:
    """A timed job reading the private overlay on its host: its hosts.toml and commit in the job's
    environment (`overlay`, else hosts.overlay_env(); hosts.overlay_job()). Stops the writer where
    the overlay isn't here."""
    return hosts_registry.overlay_job(job, overlay or hosts_registry.overlay_env())


def case_seconds(measure: dict | None, case: str) -> float | None:
    """A case's seconds a pass by the calibration, None where it has none."""
    value = (measure or {}).get(case, {}).get("seconds")
    return float(value) if value else None


def product_file(path: str) -> bool:
    """Whether a path of the repository is built into a timed binary: a crate's sources or examples, a manifest, the
    lockfile."""
    parts = path.split("/")
    sources = ("src", "examples")
    return parts[-1] == "Cargo.toml" or path == "Cargo.lock" or parts[0] == "crates" and (
        len(parts) > 3 and parts[2] in sources or len(parts) > 4 and parts[1] == "rdf" and parts[3] in sources)


def product_changed(checkout: str, base: str, candidate: str) -> bool:
    argv = ["git", "-C", checkout, "diff", "--name-only", "-z", "--no-renames", base, candidate, "--"]
    diff = hosts_registry.launch(subprocess.run, argv, capture_output=True, timeout=60)
    if diff.returncode:
        raise SystemExit(f"landing timing could not diff {base} against {candidate}")
    return any(map(product_file, os.fsdecode(diff.stdout).split("\0")))


def product_files(checkout: str, rev: str) -> str:
    """A revision's product files as git names them (mode, object, path), as one digest."""
    listed = stored_git(checkout, "ls-tree", "-r", "-z", "--full-tree", rev).split("\0")
    return paired.digest([line for line in listed if product_file(line.partition("\t")[2])])


def jobs(candidate: str, harness: str, checkout: str, prefix: str, blocks_per_round: int, cases: str | None,
         base: str = BASE, main: str | None = None, max_gb: float = 24, checks: bool = True,
         big_gb: float | None = 28, measure: dict | None = None, batch: bool = False,
         layouts: int = 1, catalog: list[dict] | None = None, *, mode: str | None = None,
         reversed_cases: str | None = None, orders: list[int] | None = None) -> dict[str, dict]:
    """The gate's fleet jobs, one set: its timed part (the cases up to `max_gb`) and its big part
    (those up to `big_gb`), each one owlrs.timed job on a timing host the fleet picks by capability
    (TIMING_ROLES, Linux: ELF binaries, never native Windows; the memory; the data its cases read):
    each builds every side and prepares the data there first, then times round 1's
    blocks alone and reports; and the W3C suites and the guards on any test host. With `measure` the
    k-th block runs the cases needing k blocks; blocks rotate through `layouts` builds, or run
    the link orders `orders` gives them, one each (a paired look's). Each job's `est_min` is its planned minutes (plan_minutes())."""
    if blocks_per_round < 1:
        raise SystemExit("the number of blocks must be positive")
    if mode not in (None, "C"):
        raise SystemExit("the landing timing mode is C")
    landing = mode == "C"
    main = main or (base if landing else MAIN)
    if landing:
        if cases or main != base or layouts != 1:
            raise SystemExit("mode C uses the landing cases, one baseline and layout 1")
        cases = ",".join(LANDING_CASES)
        blocks_per_round = LANDING_BLOCKS
    if layouts < 1:
        raise SystemExit("the number of layouts must be positive")
    catalog = cases_registry.load() if catalog is None else catalog
    selection = cases.split(",") if cases else None
    run, _, elsewhere = plan(catalog, max_gb, selection, 0, big_gb)
    if landing and (missing := set(LANDING_CASES) - set(run)):
        raise SystemExit(f"landing cases must fit one timed part: {', '.join(sorted(missing))} unavailable "
                         f"or above --max-gb {max_gb:g}")
    by_name = {c["name"]: c for c in catalog}
    # The cases each block runs once more per side with their sweep reversed (fast.py block): a name the
    # catalogue lacks is a mistake, never a case of another block.
    if unknown := [c for c in (reversed_cases or "").split(",") if c and c not in by_name]:
        raise SystemExit(f"--reversed names no case of the catalogue: {', '.join(unknown)}")
    if single := [c for c in (reversed_cases or "").split(",") if c and len(by_name[c].get("sweep", [[]])) < 2]:
        raise SystemExit(f"--reversed: {', '.join(single)}: one sweep entry, nothing to reverse")
    # Each part's mutable gate state (release-gate.sh GATE: its plan, data view, passes) is the
    # request's and the part's own: placed by capability, two requests at one candidate, or a part and
    # the checks, may meet on one host. The shared binaries and data caches stay
    # shared (GATE_BIN, SPARQL_DATA).
    request = json.dumps([candidate, harness, base, main, cases, blocks_per_round, max_gb, big_gb, layouts, batch,
                          prefix] + ([mode] if landing else []) + ([reversed_cases] if reversed_cases else []))
    gate_name = f"gate-v2-{candidate[:8]}-{hashlib.sha256(request.encode()).hexdigest()[:8]}"
    env = {"GATE_NAME": gate_name, "GATE_MAX_GB": str(max_gb), "NRESE_QUIET_SLOT": "0",
           "GATE_MIN_BLOCKS": str(blocks_per_round), **({"GATE_CASES": cases} if cases else {}),
           **({"GATE_BIG_GB": str(big_gb)} if big_gb else {}),
           **({"GATE_BATCH": "1"} if batch else {}), **({"GATE_LAYOUTS": str(layouts)} if layouts > 1 else {}),
           **({"GATE_REVERSED": reversed_cases} if reversed_cases else {})}
    env["GATE_BASELINES"] = f"base={base}" if landing else f"base={base},main={main}"
    if stated := release_names(lambda rev: tree_at(checkout, rev), {"base": base, **({} if landing else {"main": main})}):
        env["GATE_RELEASES"] = ",".join(f"{s}={r}" for s, r in stated.items())
    source =[{"name": "checkout", "source": {"git": checkout, "rev": checkout_rev(checkout, candidate, harness)}}]
    gate_ = ["bash", "scripts/release-gate.sh"]
    revs = {"base": base, "main": main, "cand": candidate}
    timed_revisions = list(dict.fromkeys([base, main, candidate]))
    revisions = list(dict.fromkeys([*timed_revisions, harness]))
    inputs = source + side_inputs(checkout, source[0]["source"]["rev"], revisions)
    # Every build and the data's preparation in one first step, exclusive like every step: the fleet
    # keeps an exclusive job's host only before an exclusive step and while the host takes exclusive
    # work, so the part starts only where it can time and every step runs where these binaries are
    # (an untimed first step built on a host outside its timing window).
    harness_build = 'GATE_LAYOUTS=1 GATE_ORDERS= bash scripts/release-gate.sh build "$harness"; ' if harness not in timed_revisions else ""
    builds = [["bash", "-c", 'set -e; harness=$1; shift; bash scripts/release-gate.sh begin; '
               'for rev in "$@"; do bash scripts/release-gate.sh build "$rev"; '
               'done; ' + harness_build + 'bash scripts/release-gate.sh prepare "$harness"',
               "prepare", harness, *timed_revisions]]
    # the sides timed (a main that is the base isn't timed again)
    sides = 2 + (main != base)
    # Whole Latin squares (whole_squares()): every timed side opens a case's blocks alike.
    env["GATE_SQUARE"] = str(sides)
    blocks_per_round = whole_squares(blocks_per_round, sides)
    env["GATE_MIN_BLOCKS"] = str(blocks_per_round)
    calibrated = measure if not landing else None
    need = {c: whole_squares(int(e.get("blocks", blocks_per_round)), sides) for c, e in (calibrated or {}).items()}
    count = max([blocks_per_round, *need.values()])
    layout_plan = None
    if layouts > 1:
        checked = {c for c in run if by_name[c].get("outcome", "ok") != "ok"}
        layout_plan = (blocks(run, calibrated, blocks_per_round, square=sides, checked=checked)
                       if calibrated else [run] * blocks_per_round)
        count = len(layout_plan)
        visits = Counter(c for row in layout_plan for c in row if c not in checked)
        if (not visits or count % layouts or any(n % layouts for n in visits.values())
                or (elsewhere and blocks_per_round % layouts)):
            raise SystemExit("planned timed blocks must be a multiple of the layouts after rounding for side order")
    finish = ["python3", "benches/fast/release_gate.py", "landing-round-two"] if landing else [*gate_, "clean"]
    report = [[*gate_, "report", harness, f"cand={candidate}", f"base={base}", f"main={main}"], finish]
    overlay = hosts_registry.overlay_env()  # one overlay commit for every part

    def part(job_id: str, part_env: dict, planned: list[str], timed_steps: list[list[str]], ram_gb: float,
             block_cases: list[list[str]]) -> dict:
        steps = builds + timed_steps + report
        mine = [by_name[c] for c in planned if c in by_name]
        # Its data's ask, its makers' containers declared, by the harness whose prepare makes the data:
        # data_job(), as abba.py's jobs.
        try:
            requires, data_fields, data_env = data_job(
                mine, {"roles": TIMING_ROLES, "os": "linux", "cores": 16, "ram_gb": ram_gb},
                harness=(checkout, harness))
        except HarnessRefused as refused:
            raise SystemExit(str(refused)) from None
        part_env = {**part_env, **data_env}
        fetched = bench_inputs(mine)
        if fetched:
            part_env = {**part_env, "BENCH_INPUTS_REV": fetched[0]["source"]["rev"]}
        est = plan_minutes(len(revisions), sides, block_cases, measure,
                           [c for c in (reversed_cases or "").split(",") if c])
        if landing:
            part_env["GATE_LANDING"] = "1"
            est["landing"] = True
        return overlay_job({"id": job_id, "group": "release", "kind": "owlrs.timed", "class": "exclusive", **data_fields,
                "priority_class": "merge-gate", "env": part_env, "stall_after_min": 90,
                "est_min": round(est["total_min"]), "_plan": est,
                "steps": steps,
                # Builds ask the part's whole memory: a host too small for its blocks would end the hold
                # after them.
                "step_deadline_min": BUILD_MIN * len(revisions) + 120,
                "requires": requires, "inputs": inputs + fetched}, overlay)

    timed_steps = [[*gate_, "plan-blocks", harness]] if calibrated else []
    for k in range(1, count + 1):
        timed_steps.append(block_step(gate_, k, harness, orders[k - 1] if orders else block_layout(k, layouts),
                                      f"plan-block-{k}.json" if calibrated else None, revs))
    block_cases = layout_plan if layout_plan is not None else [
        [c for c in run if not calibrated or k == 1 or need.get(c, blocks_per_round) >= k] for k in range(1, count + 1)]
    out = {f"{prefix}-timed": part(f"{prefix}-timed", {**env, "GATE_NAME": f"{gate_name}-timed", "GATE_PREFIX": prefix,
                                                           "GATE_RAM_GB": str(max_gb)},
                                   run, timed_steps, max_gb, block_cases)}
    if big_gb and elsewhere:
        # Its own gate directory (GATE_NAME): placed by capability it may share a host with the timed
        # part, whose plan and passes would be overwritten; a confirmation keeps it.
        big_env = {**env, "GATE_MIN_GB": str(max_gb), "GATE_MAX_GB": str(big_gb), "GATE_NAME": f"{gate_name}-big",
                   "GATE_PREFIX": f"{prefix}-big", "GATE_RAM_GB": str(big_gb + 4)}
        big_env.pop("GATE_BIG_GB")
        big = sorted(elsewhere)
        out[f"{prefix}-big"] = part(
            f"{prefix}-big", big_env, big,
            [block_step(gate_, k, harness, block_layout(k, layouts), None, revs) for k in range(1, blocks_per_round + 1)],
            big_gb + 4, [big] * blocks_per_round)
    if checks:
        out[f"{prefix}-checks"] = {
            "id": f"{prefix}-checks", "group": "release", "kind": "owlrs.any", "priority_class": "merge-gate",
            "est_min": 100, "env": {**env, "GATE_NAME": f"{gate_name}-checks", "CARGO_BUILD_JOBS": "16"},
            "steps": [[*gate_, "w3c"], [*gate_, "guards"], [*gate_, "clean"]],
            "requires": {"roles": ["test"], "os": "linux", "cores": 16, "ram_gb": 12},
            "inputs": [{"name": "checkout", "source": {"git": checkout, "rev": candidate}}]}
    return out


# --- the paired comparison: one fix against its reference, bounded (suitekit/paired.py) ------------

LAYOUT_MIN = 10  # one shuffled link order's build on both trees (9.7 min recorded, 21 Dec 2026)


def no_look(name: str, by_name: dict[str, dict], policy: "Policy", reference: str, control: bool = True) -> str | None:
    """Why a paired look can't time a case against REFERENCE; None where it can."""
    case = by_name.get(name)
    if case is None:
        return f"no case {name} in the harness's benches/cases/: it goes there first, reviewed"
    if case.get("tool", "").startswith("endpoint-"):
        return f"{name} times the server, which prints no settings and no precision"
    if str(case.get("queries", "")).startswith("@watdiv"):
        return f"{name} reads WatDiv's query sets, a second git input, and the fleet takes one: another control"
    if control and case.get("outcome", "ok") != "ok":
        return f"{name} declares the outcome {case['outcome']}: checked, not timed"
    why = declared_absent([case], policy, {"base": reference}).get((name, "base"))
    return f"{name}: {why}" if why else None


def paired_plan(declared: dict, catalog: list[dict]) -> dict:
    """The declaration with each control's required rows filled in, or paired.Refused with why it can't be timed."""
    by_name = {c["name"]: c for c in catalog}
    names = [c["case"] for c in declared["controls"]]
    if not names:
        raise paired.Refused("no control: a failing input's time has no baseline, so only a correct control can clear a fix")
    if twice := [n for n, k in Counter([*names, *declared["failing"]]).items() if k > 1]:
        raise paired.Refused(f"named twice: {', '.join(twice)}")
    policy = load_policy((ROOT / POLICY_FILE).read_text(encoding="utf-8"))
    for name in [*names, *declared["failing"]]:
        if why := no_look(name, by_name, policy, declared["reference"], control=name in names):
            raise paired.Refused(why)
    controls = []
    for control in declared["controls"]:
        case = by_name[control["case"]]
        if not control["skips"].strip():
            raise paired.Refused(f"{case['name']}: say what work of the failing input it skips (--skips {case['name']}=TEXT)")
        family = [h.split("|", 2)[2] for h in family_of(catalog, [case["name"]], {"base": declared["reference"]})]
        controls.append({**control, "rows": paired.required(case, family, control["rows"])})
    if (count := sum(len(c["rows"]) for c in controls)) > paired.MAX_ROWS:
        raise paired.Refused(f"{count} required rows: at most {paired.MAX_ROWS}")
    return {**declared, "controls": controls}


def paired_job(declared: dict, checkout: str, measure: dict, catalog: list[dict], est_min: int | None = None,
               seconds: dict | None = None, batch: bool = False, product: dict | None = None) -> dict:
    """One look's fleet job: the gate's own timed part (jobs()) over the declared cases on two trees, its blocks on
    the drawn link orders, on the declared host; it checks both trees' settings before its first block and ends with
    the look's word. `est_min`: its estimate, else planned from the cases' calibration and the allowances `seconds`."""
    declared = paired_plan(declared, catalog)
    if more := paired.beyond_print(declared):
        raise paired.Refused("; ".join(more))
    names = [c["case"] for c in declared["controls"]] + declared["failing"]
    known = {**measure, **{c: {"seconds": s} for c, s in (seconds or {}).items()}}
    if est_min is None and (guessed := [n for n in names if case_seconds(known, n) is None]):
        raise paired.Refused(f"not calibrated (benches/fast/measure.toml): {', '.join(guessed)}: give each its seconds a pass "
                             "(--seconds CASE=S), or the job its estimate (--est-min)")
    ref, cand, harness = (declared[k] for k in ("reference", "candidate", "harness"))
    layouts = paired.schedule(declared["orders"])
    name = f"paired-{paired.comparison_id(declared, product or {'reference': ref, 'candidate': cand})}-look{declared['look']}"
    # At least 8 GB: a step's limit is the job's, and the first ones build.
    cap = max(8, *(c["cap_gb"] for c in catalog if c["name"] in names))
    (job,) = jobs(cand, harness, checkout, name, len(layouts), ",".join(names), ref, ref, max_gb=cap, checks=False,
                  big_gb=None, batch=batch, catalog=catalog, orders=layouts).values()
    if (count := hosts_registry.git_inputs(job)) > 1:
        raise paired.Refused(f"{count} git inputs, and the fleet takes one, its checkout: give --harness a commit whose history "
                             "holds both trees (a merge of a side's measurement commit, its files the harness's), or take "
                             "another reference")
    gate_, sides = ["bash", "scripts/release-gate.sh"], [f"base={ref}", f"cand={cand}"]
    steps = list(job["steps"])
    steps.insert(1, [*gate_, "paired-ready", harness, *sides])
    # Its exit is its word's (paired.EXIT), kept beside it: the job has done its work whatever it says, if this run said it.
    steps.insert(-1, ["bash", "-c", 'rm -f "$FLEET_OUT/paired-verdict.json"; '
                      'python3 -B benches/fast/release_gate.py bounded "$FLEET_OUT"; code=$?; '
                      'echo "$code" > "$FLEET_OUT/paired-exit"; grep -qx " \\"exit\\": $code," "$FLEET_OUT/paired-verdict.json"',
                      "bounded"])
    built = LAYOUT_MIN * len(declared["orders"])
    if est_min is None:
        est_min = round(plan_minutes(len({ref, cand, harness}), 2, [names] * len(layouts), known)["total_min"] + built)
    job["env"].update(GATE_NAME=name, GATE_HOST=declared["host"], GATE_ORDERS=" ".join(map(str, declared["orders"])),
                      GATE_PAIRED=json.dumps(declared, sort_keys=True))
    job["requires"]["hosts"] = [declared["host"]]
    del job["priority_class"]
    # Unlike the gate's own part (jobs()), it names its host, so it can build there beside other work: the builds and the
    # reading of the settings leave the host open, and the first block takes it alone. They ask 8 GB, what the first step's
    # makers of data may use (its builds: at most 4.2 GB in three looks of 26 December 2026), and a maker's container beside it.
    boxes = job.get("containers", [])
    needs = [{"cores": max([4, *(b["cpus"] for b in boxes)]), "ram_gb": 8 + sum(b["memory_gb"] for b in boxes)}] * 2
    job["env"]["CARGO_BUILD_JOBS"] = "4"
    return {**job, "id": name, "group": "paired", "purpose": "timing", "steps": steps, "est_min": est_min,
            "untimed_steps": [0, 1], "step_needs": needs,
            "step_deadline_min": job["step_deadline_min"] + built,
            "pin_reason": "both looks of a paired comparison run on the host it declares, which keeps the mark of a spent look"}


def built_errors(out: Path, declared: dict) -> list[str]:
    """Why the builds a look timed aren't of the commits it declares, by each tree's own build record: the tree itself,
    or its measurement commit."""
    errors = []
    for which in ("reference", "candidate"):
        rev = declared[which]
        want = declared["measured"].get(which, {}).get("commit", rev)
        records = [p.read_text(encoding="utf-8") for p in out.glob(f"build-{rev[:8]}*.txt")]
        said = {(re.search(r"^measurement commit ([0-9a-f]{40})\b", text, re.M) or [None, rev])[1] for text in records
                if f"revision {rev}" in text.splitlines()}
        if said != {want}:
            errors.append(f"the {which} was built at {', '.join(s[:12] for s in sorted(said)) or 'no recorded commit'}, "
                          f"declared {want[:12]}")
    return errors


def paired_read(out: Path, catalog: list[dict]) -> tuple[dict, dict]:
    """A look's declaration and its reading (paired.read()) from its job's results."""
    declared = json.loads((out / "paired.json").read_text(encoding="utf-8"))
    passes = load_passes(out / "passes") if (out / "passes").is_dir() else []
    path = out / "release-gate.json"
    attempt, wrong = newest_attempt(out, "timed")
    errors = [] if attempt and attempt.get("paired") == paired.digest(declared) else [paired.OTHER_DECLARATION]
    if not path.is_file():
        return declared, paired.read(sys.modules[__name__], catalog, declared, passes, [*errors, "its passes have no report"])
    report = json.loads(path.read_text(encoding="utf-8"))
    errors += report.get("errors") or []
    held = {"candidate": report["candidate"]["revision"], "reference": report["baselines"].get("base"),
            "harness": report["harness"], "host": report["context"].get("host")}
    errors += [f"its report's {k} is {v}, declared {declared[k]}" for k, v in held.items() if v != declared[k]]
    errors += built_errors(out, declared)
    if {p["file"]: p.get("sha256") for p in report["passes"]} != {p["path"]: paired.digest(p["report"]) for p in passes}:
        errors.append("its report isn't of these passes")
    if wrong or not attempt or report.get("attempt") != attempt["attempt"]:
        errors.append(f"its report isn't of its latest attempt{f' ({wrong})' if wrong else ''}")
    differ, silent = paired_ready(out, paired.PREFLIGHT)
    return declared, paired.read(sys.modules[__name__], catalog, declared, passes, errors + differ, silent)


def paired_ready(out: Path, name: str = "settings.json") -> tuple[list[str], list[str]]:
    """Why a look can't start by the settings its trees print (settings.json, fast.py settings), before any timing;
    and the controls whose settings can't be checked, a tree of theirs printing none: they run, and clear nothing. Its
    verdict asks the same of the settings kept when block 1 began (`name`: paired.PREFLIGHT)."""
    declared = json.loads((out / "paired.json").read_text(encoding="utf-8"))
    saved = out / name
    said = json.loads(saved.read_text(encoding="utf-8")) if saved.is_file() else {}
    attempt, _ = newest_attempt(out, "timed")
    problems, silent = [], []
    if said and (not attempt or said.get("attempt") != attempt["attempt"]):
        problems.append("the settings read before its first block aren't of its latest attempt")
    for control in declared["controls"]:
        ref, cand = (said.get(side, {}).get(control["case"]) or [None] for side in ("base", "cand"))
        if None in (*ref, *cand):
            silent.append(control["case"])
            continue
        if len(ref) != len(cand):
            problems.append(f"{control['case']}: {len(ref)} and {len(cand)} processes printed settings")
        for old, new in zip(ref, cand):
            problems += paired.settings_problems(control["case"], old, new, control["changes"])
    return problems, silent


def paired_command(args) -> int:
    """`paired` (a first look's job) and `paired-again` (the second's, from the first's results): the job file written,
    never submitted: a timing host's nights have their own queue."""
    def shown(rev: str, path: str) -> str:
        return git_line(args.checkout, "show", f"{rev}:{path}") or ""

    def full(rev: str) -> str:
        found = git_line(args.checkout, "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}")
        if not found:
            raise paired.Refused(f"{rev} is no commit of {args.checkout}")
        return found.strip()

    if args.command == "paired":
        candidate = full(args.candidate)
        harness = full(args.harness or candidate)
        of = {what: pairs(getattr(args, what), f"--{what}") for what in ("skips", "changes")}
        named: dict[str, list[str]] = {}
        for value in args.row:
            case, _, row = value.partition("=")
            named.setdefault(case, []).append(row)
        if stray := {*named, *of["skips"], *of["changes"]} - set(args.control):
            raise paired.Refused(f"no control of this comparison: {', '.join(sorted(stray))}")
        # The harness's own table names the commit each tree is built at (release-gate.sh build, measured_at()).
        table = tomllib.loads(shown(harness, "benches/fast/measurement-sides.toml")).get("side", {})
        trees = {"reference": full(args.base), "candidate": candidate}
        measured = {which: measured_change(args.checkout, rev, table[rev]["commit"]) for which, rev in trees.items() if rev in table}
        plan = {**trees, "harness": harness, "host": args.host, "measured": measured,
                "within": args.within / 100, "failing": args.failing,
                "controls": [{"case": c, "rows": named.get(c), "skips": of["skips"].get(c, ""),
                              "changes": [n for n in of["changes"].get(c, "").split(",") if n]} for c in args.control]}
        declared = paired.declare(plan, args.orders)
    else:
        first = json.loads((args.results / "paired.json").read_text(encoding="utf-8"))
        harness = first["harness"]
        declared = paired.declare_again(*paired_read(args.results, cases_registry.load_at(args.checkout, harness)))
    if f"VERSION = {paired.VERSION}\n" not in shown(harness, "benches/suite/suitekit/paired.py") + "\n":
        raise paired.Refused(f"the harness {harness[:12]} has no paired mode of version {paired.VERSION}")
    trees = {k: declared[k] for k in ("reference", "candidate")}
    product = {k: product_files(args.checkout, rev) for k, rev in trees.items()}
    batch = all('"--batch"' in shown(rev, f"{PERF_LAB}perf_lab/main.rs") for rev in trees.values())
    catalog = cases_registry.load_at(args.checkout, harness)
    job = paired_job(declared, args.checkout, read_measure(shown(harness, "benches/fast/measure.toml")), catalog, args.est_min,
                     {c: float(s) for c, s in pairs(args.seconds, "--seconds").items()}, batch, product)
    path = hosts_registry.write_job((args.out or hosts_registry.jobs_dir()) / f"{job['id']}.toml", toml_job(job), args.checkout, [job])
    rows = sum(len(c["rows"]) for c in json.loads(job["env"]["GATE_PAIRED"])["controls"])
    print(f"{job['id']}: {trees['candidate'][:12]} against {trees['reference'][:12]}, look {declared['look']}, {rows} required rows, "
          f"precision {declared['within']:.1%}, link orders {', '.join(map(str, declared['orders']))}, "
          f"{sum(s[2:3] == ['block'] for s in job['steps'])} blocks on {declared['host']}, est {job['est_min']} min\n"
          f"  {path}: not submitted")
    controls = {c["case"] for c in declared["controls"]}
    if unjudged := [c["name"] for c in catalog if c["name"] in controls and not cases_registry.judged(c)]:
        print(f"  a diagnostic, which clears nothing: no check judges the answer of {', '.join(unjudged)}")
    return 0


def plan_minutes(revisions: int, sides: int, block_cases: list[list[str]], measure: dict | None,
                 reversed_cases: list[str] = ()) -> dict:
    """A timed part's minutes: its builds and data (at most BUILD_MIN a revision, shareable), and
    its blocks alone on its host, each every timed side twice over the block's cases (their
    calibrated seconds a pass, else a minute) plus a pass's own overhead, and once more over its
    named cases (`reversed_cases`, fast.py block's reversed runs). `guessed`: the cases without a
    calibration."""
    guessed = sorted({c for cases in block_cases for c in cases if case_seconds(measure, c) is None})
    timed = sum((2 * sides * (sum(case_seconds(measure, c) or 60.0 for c in cases) + PASS_OVERHEAD_S)
                 + sides * sum(case_seconds(measure, c) or 60.0 for c in cases if c in reversed_cases)) / 60
                for cases in block_cases)
    built = BUILD_MIN * revisions + 10
    return {"build_min": built, "timed_min": round(timed, 1), "total_min": built + timed + 3, "guessed": guessed}


FLEET_DEADLINE_S = 120  # a fleet call (check, submit): stopped past this, its reading then missing


def fleet_call(*args: str) -> tuple[int, str]:
    """The fleet CLI (`fleet` on PATH, else FLEET_BIN) under a deadline that stops it:
    its exit and output; (-1, why) when it gave no answer, which
    a caller treats as "not checked", never as taken."""
    import shutil
    binary = os.environ.get("FLEET_BIN") or shutil.which("fleet")
    if not binary:
        return -1, "fleet: not on PATH (set FLEET_BIN)"
    try:
        done = hosts_registry.launch(subprocess.run, [binary, *args], capture_output=True, text=True, encoding="utf-8",
                              errors="replace", timeout=FLEET_DEADLINE_S)
    except subprocess.TimeoutExpired:
        return -1, f"fleet {args[0]}: no answer in {FLEET_DEADLINE_S} s (stopped)"
    return done.returncode, (done.stdout + done.stderr).strip()


def set_plan(found: dict[str, dict], prefix: str, candidate: str, harness: str, base: str, main: str,
              measure: dict | None) -> str:
    """The gate's plan before anything is queued: each part's cases, blocks, minutes and asks, and
    the whole in host-hours (intent.bench-by-purpose: "estimated time value ... how much it would
    block")."""
    lines = [f"set:{prefix}: cand {candidate[:12]} against base {base[:12]} and main {main[:12]}, harness {harness[:12]}"]
    total = exclusive = 0.0
    for job in found.values():
        asks = job["requires"]
        blocks_ = sum(1 for s in job["steps"] if len(s) > 2 and s[2] == "block")
        timed = job["kind"] == "owlrs.timed"
        lines.append(f"  {job['id']}: {job['est_min']} min" + (f", {blocks_} blocks" if timed else "")
                     + f"; asks {job['kind']}" + (f", roles {'+'.join(asks['roles'])}" if asks.get("roles") else "")
                     + f", {asks.get('os', 'any OS')}, {asks['cores']} cores, {asks['ram_gb']} GB"
                     + (f", has {'+'.join(asks['has'])}" if asks.get("has") else ""))
        est = job.get("_plan", {})
        if est.get("landing"):
            seconds = sum(case_seconds(measure, c) or 60 for c in LANDING_CASES)
            lines.append(f"    mode C, {seconds:g} s a pass: {', '.join(LANDING_CASES)}")
            lines.append(f"    a second round adds up to {est['timed_min']:g} timed min, only if a dimension screens")
        total += job["est_min"]
        exclusive += job["est_min"] if timed else 0  # a timed part holds its host from its first step
    if main != base:
        plans = [job["_plan"] for job in found.values() if job.get("_plan")]
        releases = stated_releases(next(iter(found.values()))["env"])
        minutes = sum(p["timed_min"] for p in plans)
        lines.append(f"  the second base costs about {minutes / 3:.0f} of the {minutes:.0f} timed min, and its build ({BUILD_MIN} min at "
                     f"most in each of {len(plans)} parts); " + ("".join(f"{s} ({releases[s]}) only tells" for s in
                                                                         cases_registry.only_tell(releases)) or "both bases decide"))
    guessed = sorted({c for job in found.values() for c in (job.get("_plan") or {}).get("guessed", [])})
    if guessed:
        lines.append(f"  not calibrated (benches/fast/measure.toml at the harness), a minute a pass assumed: {len(guessed)} "
                     f"cases: {', '.join(guessed)}")
    lines.append(f"  estimate: {total / 60:.1f} host-hours in all, {exclusive / 60:.1f} of them timing hosts held "
                 "alone (builds included: a build of the same identity is reused); queue time and confirmation "
                 "rounds come on top")
    return "\n".join(lines)


# --- rounds and the verdict (research round 8: prespecified rounds, Holm over the family) ------




def rounds_of(reports: list[dict]) -> list[list[dict]]:
    """The reports of each timed part, first round first (`context.round`). A part is its job's
    prefix (GATE_PREFIX: the timed part's, the big part's; a confirmation keeps its part's), else its
    host: placed by capability, two parts may run on one host, and they aren't rounds of each other."""
    by_part: dict[str, list[dict]] = {}
    for r in reports:
        ctx = r.get("context") or {}
        part = ctx.get("prefix") or ctx.get("host") or ",".join(map(str, r.get("host", [])))
        by_part.setdefault(part, []).append(r)
    return [sorted(rs, key=lambda r: (r.get("context") or {}).get("round", 0)) for rs in by_part.values()]


def dimension_in(report: dict, side: str, case: str, dimension: str) -> dict | None:
    """The row's record in REPORT, None where the report has none or holds another shape there."""
    x = report.get("comparisons") if isinstance(report, dict) else None
    for key in (side, case, "dimensions", dimension):
        x = x.get(key) if isinstance(x, dict) else None
    return x if isinstance(x, dict) else None


def build_said(report: dict) -> str:
    """The build a round timed, in words."""
    orders = sorted(orders_of(report.get("verified_binary_hashes")), key=int)
    return {"": "a build not recorded", "1": "the plain build"}.get(said := ", ".join(orders), f"link order {said}")


def by_build(parts: list, side: str, case: str, dimension: str) -> list[tuple[str, dict]]:
    """The row in each round that gave it an interval, with the build the round timed."""
    return [(build_said(report), r) for rounds in parts for report in rounds
            if (r := dimension_in(report, side, case, dimension)) is not None and r.get("ci")]


def ratios_said(readings: list[tuple[str, dict]]) -> str:
    return "; ".join(f"{build} x{r['ratio']:.3f} [{r['ci'][0]:.3f}, {r['ci'][1]:.3f}]" for build, r in readings)


def moves(readings: list[tuple[str, dict]]) -> float | None:
    """Of a row whose intervals lie wholly on both sides of 1, in rounds on different builds: the mean log ratio of its
    rounds, above 0 where they lean to a loss together. None: it doesn't move with the build."""
    if len({build for build, _ in readings}) < 2:
        return None
    ends = [(1 / r["ci"][1], 1 / r["ci"][0]) if r["higher_is_better"] else r["ci"] for _, r in readings]
    if not (any(low > 1 for low, _ in ends) and any(high < 1 for _, high in ends)):
        return None
    return statistics.fmean(math.log(r["ratio"]) * (-1 if r["higher_is_better"] else 1) for _, r in readings)


LOOK = {"--orders": "11", "--within": "3"}  # a look at listed rows: declared here, before anybody has seen one of its times


def look_lines(parts: list, listed: list[str], policy: Policy) -> list[str]:
    """One command a host and baseline for the paired look (`paired`) at the LISTED rows: more link orders than the
    gate's rounds have, and a bound. A row no look can time is named with why, and the others go without it."""
    if not listed:
        return []
    lines, by_name = [], {c["name"]: c for c in cases_registry.load()}
    family = functools.cache(lambda case: [h.split("|", 2)[2] for h in family_of(list(by_name.values()), [case], {"base": ""})])
    for rounds in parts:
        first, mine = rounds[0], [h for h in listed if h in (rounds[0].get("family") or [])]
        for side in dict.fromkeys(h.split("|", 1)[0] for h in mine):
            rows, out = [], []
            for case, d in (h.split("|", 2)[1:] for h in mine if h.split("|", 1)[0] == side):
                if not (why := no_look(case, by_name, policy, first["baselines"][side])):
                    try:
                        paired.required(by_name[case], family(case), [d])
                    except paired.Refused as refused:
                        why = str(refused)
                if why or len(rows) == paired.MAX_ROWS:
                    out.append(f"{case}: {d} ({why or f'a look takes {paired.MAX_ROWS} rows'})")
                else:
                    rows.append((case, d))
            lines += [f"- no such look at: {row}" for row in out]
            if not rows:
                continue
            args = ["python", "benches/fast/release_gate.py", "paired", first["candidate"]["revision"], "--base", first["baselines"][side],
                    "--harness", first["harness"], "--host", (first.get("context") or {}).get("host", "")]
            for case in dict.fromkeys(case for case, _ in rows):
                took = max((first.get("case_seconds") or {}).get(case, {}).values(), default=60)  # as this gate's passes of it
                args += ["--control", case, "--skips", f"{case}=nothing: a row the gate listed, no failing input",
                         "--seconds", f"{case}={max(took, 0.1):.1f}"]
            args += [a for case, d in rows for a in ("--row", f"{case}={d}")] + [a for option in LOOK.items() for a in option]
            lines.append(f"- the listed rows against {side} in more link orders, with a bound: `{shlex.join(args)}`")
    return lines


def latest(parts: list, side: str, case: str, dimension: str) -> dict | None:
    """The row's record in the last round that has it."""
    found = [r for rounds in parts for report in rounds if (r := dimension_in(report, side, case, dimension)) is not None]
    return found[-1] if found else None


CONFIRM_BLOCKS = (2, 30)  # blocks of a confirmation round: its cases' calibrated blocks, within these
# A gate of one layout (GATE_LAYOUTS = 1) times round 1 on the plain build, and each confirmation round on every
# side's build in one link order drawn for that round (release-gate.sh layout_flags): a row is flagged twice only
# when its loss shows on both, never on one build's code placement alone (benches/PROTOCOL.md §5).


def fresh_order(rounds: list[dict]) -> int:
    """The link order of the round after ROUNDS, drawn from those no round of theirs ran. Their p-values are the
    draw's seed: nobody knows it before they are in, and a job written once more for the same rounds has the same."""
    seed = random.Random(json.dumps([r.get("pvalues") for r in rounds], sort_keys=True))
    return paired.draw_orders(1, [int(o) for r in rounds for o in orders_of(r.get("verified_binary_hashes"))], seed.randrange)[0]


def landing_screen_cases(report: dict) -> list[str]:
    return sorted({h.split("|", 2)[1] for h in report["screened"]})


def landing_round_two(out: Path) -> None:
    """Continue the current attempt on its host using the original gate and binary cache."""
    output = hosts_registry.evidence_path(out / "release-gate.json")
    first = json.loads(output.read_text(encoding="utf-8"))
    attempt, error = newest_attempt(out, "timed")
    if not attempt or first.get("attempt") != attempt["attempt"] or not first.get("landing"):
        raise SystemExit(f"landing round 2 needs the current attempt's landing report: {error or output}")
    # Its field schedules the pair, never its word (a word may change; gatestats.landing_words).
    if not isinstance(first.get("pair_due"), bool):
        raise SystemExit(f"landing round 2 needs a report that says whether its pair is due (pair_due): {output}")
    if not first["pair_due"]:
        return
    cases = landing_screen_cases(first)
    if not cases or not set(cases) <= set(first["planned"]):
        raise SystemExit("landing round 2 needs screened cases from round 1")

    # The block runner stores its seed, passes and resume state beside its output.
    # Use a fresh directory per original attempt and leave the first-round input there.
    second = hosts_registry.evidence_path(out / "round-two" / attempt["attempt"])
    second.mkdir(parents=True, exist_ok=True)
    publish(second / "round-one.json", first)
    env = {**os.environ, "FLEET_OUT": str(second), "GATE_ROUND": "1", "GATE_PLAN": "plan-landing-round-two.json"}
    gate_ = ["bash", "scripts/release-gate.sh"]
    revs = {"cand": first["candidate"]["revision"], **first["baselines"]}
    harness = first["harness"]
    hosts_registry.launch(subprocess.run, [*gate_, "plan-cases", ",".join(cases)], environ=env, check=True)
    for n in range(1, LANDING_BLOCKS + 1):
        hosts_registry.launch(subprocess.run, block_step(gate_, n, harness, 1, None, revs), environ=env, check=True)

    hosts_registry.launch(subprocess.run, [*gate_, "report", harness, "--round-one", str(output),
                                         *(f"{side}={rev}" for side, rev in revs.items())], environ=env, check=True)
    paired = json.loads((second / "release-gate.json").read_text(encoding="utf-8"))
    # A compatible harness can predate the completed-evidence check in its reporter.
    if paired["errors"]:
        raise ValueError("round 2 evidence doesn't qualify: " + "; ".join(paired["errors"]))
    paired["attempt"] = attempt["attempt"]
    (second / "release-gate.md").replace(hosts_registry.evidence_path(out / "release-gate.md"))
    publish(output, paired)


def confirm_job(rounds: list[dict], checkout: str, measure: dict | None = None) -> dict | None:
    """The next round's fleet job for one timed part: the cases of its pending hypotheses, each
    for its calibrated blocks (measure.toml), layouts rotating, against the baselines that decide; None when
    nothing is pending."""
    if errors := round_input_errors([rounds]) + confirmation_round_errors([rounds]) + role_errors(rounds):
        raise SystemExit("confirmation refused: " + ", ".join(errors))
    pending = decide([rounds])["pending"]
    if not pending:
        return None
    first = rounds[0]
    ctx = first.get("context") or {}
    if not ctx.get("host"):
        raise SystemExit(f"{ctx.get('prefix') or 'a timed part'}: its report names no host (GATE_HOST, else FLEET_HOST): "
                         "a confirmation runs where round 1 ran (its binaries, its floor), so none is written")
    overlay = hosts_registry.overlay_env()
    if round_inputs(ctx["host"], overlay) != first["timing_inputs"]:
        raise SystemExit("confirmation refused: its overlay or floor differs from round 1")
    cases = sorted({h.split("|")[1] for h in pending})
    low, high = CONFIRM_BLOCKS
    decides, layouts = deciding(first), int(ctx.get("layouts", 1) or 1)
    baselines, releases = decides["baselines"], decides["releases"]
    revs = {"cand": first["candidate"]["revision"], **baselines}
    # Every layout, in whole Latin squares of the timed sides: the candidate always, and each baseline that isn't
    # an earlier one's build (gate()'s aliases; release-gate.sh skips only such a main).
    # Counting revisions dropped a candidate that shares base's, so three timed sides got 2.
    timed = 1 + len(set(baselines.values()))
    n = whole_squares(max(layouts, min(high, max([low, *(int((measure or {}).get(c, {}).get("blocks", low)) for c in cases)]))), timed)
    harness = first["harness"]
    k = len(rounds)
    prefix = ctx.get("prefix") or f"rg-{revs['cand'][:8]}"
    name = f"{prefix}-confirm" if k == 1 else f"{prefix}-confirm{k}"
    named = [c for c in (ctx.get("reversed") or "").split(",") if c]
    # Each block: every side twice over the cases, and once more over the named ones on each timed side (fast.py
    # block's reversed runs; a main that is an earlier side's build runs nothing).
    timed_sides = ["cand", *{r: s for s, r in reversed(list(baselines.items()))}.values()]
    seconds = (sum(first.get("case_seconds", {}).get(c, {}).get(side, 60) for c in cases for side in revs) * 2
               + sum(first.get("case_seconds", {}).get(c, {}).get(side, 60) for c in cases if c in named
                     for side in timed_sides))
    gate_ = ["bash", "scripts/release-gate.sh"]
    # One layout in round 1: this round draws a link order, builds each timed revision in it there (the plain build is
    # there from round 1) and times every block on it. Several layouts: they keep rotating.
    timed_revs = list(dict.fromkeys(revs.values()))
    rev = checkout_rev(checkout, revs["cand"], harness)
    if layouts == 1 and "\nCONFIRM_LAYOUT = " in (git_line(checkout, "show", f"{harness}:benches/fast/release_gate.py") or ""):
        raise SystemExit(f"{prefix}: its harness {harness[:12]} takes a confirmation in link order 2 alone: write the job with "
                         "that harness's own release_gate.py")
    order = fresh_order(rounds) if layouts == 1 else None
    builds = ([["bash", "-c", f'GATE_ORDERS={order} bash scripts/release-gate.sh build "$1"',
                f"build-order-{order}", rev] for rev in timed_revs] if order else [])
    layout_of = (lambda b: order) if order else (lambda b: block_layout(b, layouts))
    env = {"GATE_NAME": ctx.get("gate_name") or f"gate-v2-{revs['cand'][:8]}", "GATE_HOST": ctx.get("host", ""),
           "GATE_ROUND": str(k), "GATE_PREFIX": prefix, "GATE_MIN_BLOCKS": str(n), "NRESE_QUIET_SLOT": "0",
           "GATE_PLAN": f"plan-confirm{k}.json", "GATE_MAX_GB": str(ctx.get("max_gb", 24)), "CARGO_BUILD_JOBS": "4",
           **({"GATE_LAYOUTS": str(layouts)} if layouts > 1 else {}),
           # Round 1's named cases (release-gate.sh report --context): reversed beside their rows in every round.
           **({"GATE_REVERSED": ctx["reversed"]} if ctx.get("reversed") else {}),
           **({"GATE_RELEASES": ",".join(f"{s}={r}" for s, r in releases.items())} if releases else {})}
    beside = [[*gate_, "plan-cases", ",".join(cases)], *builds]
    return overlay_job({"id": name, "group": "release", "kind": "owlrs.timed", "class": "exclusive",
            "priority_class": "merge-gate", "env": env,
            "est_min": round(n * (seconds / 60 + 2) + 5 + BUILD_MIN * len(builds)), "stall_after_min": 60,
            # It names its host, so its builds leave that open to other work, as a paired look's do (paired_job()).
            "untimed_steps": list(range(len(beside))), "step_needs": [{"cores": 4, "ram_gb": 8}] * len(beside),
            "steps": beside
            + [block_step(gate_, b, harness, layout_of(b), None, revs) for b in range(1, n + 1)]
            + [[*gate_, "report", harness, f"cand={revs['cand']}", *(f"{s}={r}" for s, r in baselines.items())],
               [*gate_, "clean"]],
            "requires": {"hosts": [ctx["host"]], "roles": TIMING_ROLES, "os": "linux", "cores": 16,
                         "ram_gb": ctx.get("ram_gb", 24)},
            "pin_reason": "a confirmation round runs on its first round's host: its builds there, its floor, its rounds combined",
            # Its builds need every timed revision and measurement commit, as round 1's did (side_inputs()).
            "inputs": [{"name": "checkout", "source": {"git": checkout, "rev": rev}}]
            + (side_inputs(checkout, rev, timed_revs) if builds else [])}, overlay)


def known_lines(timed: list[dict], policy: Policy) -> tuple[list[str], list[str]]:
    """The candidate's known issues under the owner's policy: the verdict's lines, and what blocks.
    A wrong answer passes only through an exception naming its case and outcome; a declared limit
    is named; an exception nothing used is named too."""
    known: dict[str, set[str]] = {}
    for report in timed:
        for case, statuses in report.get("known_issues", {}).items():
            known.setdefault(case, set()).update(s.strip() for s in statuses.split(","))
    lines, blocking, used = [], [], set()
    for case in sorted(known):
        for status in sorted(known[case]):
            if status not in BAR_OUTCOMES:
                lines.append(f"- known issue: {case}: {status} (declared; it blocks where a baseline completes)")
                continue
            e = next((e for e in policy.exceptions if (e["case"], e["outcome"]) == (case, status)), None)
            if e is None:
                blocking.append(f"{case}: {status}, no owner exception ({POLICY_FILE} at the candidate)")
            else:
                used.add((case, status))
                lines.append(f"- owner exception: {case} {status}, approved {e['approved']} by {e['by']} "
                             f"({e['source']}): \"{e['quote']}\"")
    lines += [f"- owner exception not used: {e['case']} {e['outcome']} (the candidate doesn't show it)"
              for e in policy.exceptions if (e["case"], e["outcome"]) not in used]
    return lines, blocking


def in_words(d: str) -> str:
    """A dimension in plain words."""
    kind, _, name = d.partition("/")
    return {"memory/anon_kernel": "peak memory", "memory/live": "peak live bytes", "time/_": "time"}.get(
        d, f"time of {name}" if kind == "time" else f"throughput with {name} clients" if kind == "qps" else d)


def second_base(timed: list[dict], policy: Policy) -> list[dict]:
    """"Slower than RELEASE", for each baseline that only tells: its rows whose interval lies on the worse side in any round
    (or a cost that emerged there), each with every round that read it and the owner's trade-off if one naming this release
    covers it in every round that showed it (else open); and what wasn't compared, with why. Open rows first, those more
    rounds showed before the others, then the larger ratio."""
    out = []
    for side in sorted(telling(timed)):
        release, revision = next((r["releases"][side], r["baselines"][side]) for r in timed if side in (r.get("tells") or []))
        names, rows, lost, readings = cases_registry.entry_names(revision, release), {}, {}, 0
        what = {c: w for r in timed for c, w in (r.get("catalogue") or {}).items()}
        for k, report, family in ((k, r, set(rounds[0]["family"])) for rounds in rounds_of(timed)
                                  for k, r in enumerate(rounds, 1) if side in r["baselines"]):
            for h, why in report["not_compared"].items():
                if h.split("|", 1)[0] == side:
                    lost.setdefault(tuple(h.split("|", 2)[1:]), why)
            lost |= {(c, ""): f"{side} has no {w}" for c, w in (report.get("absent") or {}).get(side, {}).items()}
            lost |= {(c, ""): f"the candidate fails it ({why})" for c, why in report["candidate_failures"].items()}
            for case, row in (report["comparisons"] or {}).get(side, {}).items():
                if not row["comparable"]:
                    lost[(case, "")] = "; ".join(row["blocks"]) or row["reason"]
                lost |= {(case, d): "not planned" for d in row.get("unplanned", [])}
                for d, why in row["not_compared"].items():
                    if why.endswith(" (blocks)"):  # the candidate's loss, planned or not
                        lost[(case, d)] = why.removesuffix(" (blocks)")
                for d, r in row["dimensions"].items():
                    if hypothesis(side, case, d) not in family or r["status"] == "vanished":
                        continue
                    if r["status"] in ("incomplete", "below resolution"):
                        if r["status"] == "incomplete" or uncovered(side, case, d, row, family):
                            lost[(case, d)] = f"{r['status']}: {describe(r)}"
                        continue
                    readings += 1
                    emerged, ci = r["status"] == "emerged", r.get("ci")
                    slower = emerged or bool(ci) and (ci[1] < 1 if r["higher_is_better"] else ci[0] > 1)
                    cover = slower and (emerged_accepted(policy, names, {"case": case, "dimension": d, "new": r["new"]}) if emerged
                                        else accepted(policy.tradeoffs, names, side, case, d, r, report["comparisons"]))
                    seen = rows.setdefault((case, d), {"case": case, "what": what.get(case, ""), "dimension": d, "series": in_words(d),
                                                       "unit": r["unit"], "rounds": [], "covers": []})
                    seen["rounds"].append({"round": k, "build": build_said(report), "slower": slower, "base": r["base"], "new": r["new"],
                                           "ratio": None if emerged else r["ratio"], "interval": None if emerged else ci})
                    seen["covers"] += [cover] if slower else []
        listed = [r for r in rows.values() if r["covers"]]
        for r in listed:
            covers = r.pop("covers")
            r["shown"] = len(covers)
            r["allowed"] = {key: str(covers[0][key]) for key in ("approved", "by", "source")} if all(covers) else None
            r["worst"] = max(math.inf if x["ratio"] is None else max(x["ratio"], 1 / x["ratio"]) for x in r["rounds"] if x["slower"])
        listed.sort(key=lambda r: (r["allowed"] is not None, -r["shown"], -r.pop("worst")))
        whole = {case for case, d in lost if not d}
        out.append({"side": side, "release": release, "revision": revision, "open": sum(r["allowed"] is None for r in listed),
                    "allowed": sum(r["allowed"] is not None for r in listed), "readings": readings,
                    "by_chance": round(readings * 0.025, 1), "rows": listed,
                    "not_compared": [{"case": c, "what": what.get(c, ""), "series": in_words(d) if d else "every series", "why": why}
                                     for (c, d), why in sorted(lost.items()) if not d or c not in whole]})
    return out


def slower_lines(found: dict) -> list[str]:
    """A second base's list (second_base()) as the verdict prints it."""
    def ratio(x: dict) -> str:
        return (f"{x['build']}: {fmt(x['base'])} -> {fmt(x['new'])}" + (f", x{x['ratio']:.3f} [{x['interval'][0]:.3f}, {x['interval'][1]:.3f}]"
                if x["ratio"] is not None else ", from below the counter's step") + ("" if x["slower"] else " (not shown)"))
    lines = [f"## Slower than {found['release']}", ""]
    for r in found["rows"]:
        lines.append(f"- {'**open**' if r['allowed'] is None else 'allowed'}: {r['case']}" + (f" ({r['what']})" if r["what"] else "")
                     + f": {r['series']} ({r['unit']}), shown in {r['shown']} of {len(r['rounds'])} rounds: "
                     + "; ".join(map(ratio, r["rounds"]))
                     + (f"; approved {r['allowed']['approved']} by {r['allowed']['by']}, {r['allowed']['source']}" if r["allowed"] else ""))
    lines += [f"- not compared: {n['case']}: {n['series']}: {n['why']}" for n in found["not_compared"]]
    return [*(lines if len(lines) > 2 else [*lines, "- nothing"]), ""]


def verdict_record(timed: list[dict], policy: Policy) -> dict:
    """What a verdict says beside its word: who decided and who only told, each second base's list, and the catalogue's
    cases no part planned (None: a report from before it named the catalogue)."""
    tells = telling(timed)
    sides = {s: {"revision": rev, "release": (r.get("releases") or {}).get(s)} for r in timed for s, rev in (r.get("baselines") or {}).items()}
    whole = {c for r in timed for c in r.get("catalogue") or {}}
    return {"decided": {s: v for s, v in sides.items() if s not in tells}, "told": {s: v for s, v in sides.items() if s in tells},
            "slower": second_base(timed, policy), "catalogue": len(whole),
            "not_planned": sorted(whole - {c for r in timed for c in r.get("planned", [])}) if all(r.get("catalogue") for r in timed) else None}


def role_lines(record: dict) -> list[str]:
    """The verdict's first lines, from its record: which baselines decided and which only told, each second base's
    count, and how much of the catalogue no part planned."""
    said = {k: "; ".join(f"{s} {v['revision'][:12]} ({v['release'] or 'no release named'})" for s, v in sorted(record[k].items()))
            for k in ("decided", "told")}
    left = record["not_planned"]
    return [f"- Decided against: {said['decided'] or 'no baseline'}. Only told: {said['told'] or 'none'}."] + [
        f"- Slower than {f['release']}: {f['open']} open, {f['allowed']} allowed by name, {len(f['not_compared'])} not compared (listed "
        f"below; {f['readings']} readings, so about {f['by_chance']:g} would show by chance alone)." for f in record["slower"]] + [
        "- Not planned: " + ("not known (a report names no catalogue)." if left is None else
                           f"{len(left)} of {record['catalogue']} cases" + (" (named at the end)." if left else "."))]


KNOWN_FAULTS = "scripts/lib/known-faults.tsv"


def known_faults(text: str | None) -> list[tuple[str, str]] | None:
    """The known open faults a tree lists (KNOWN_FAULTS, its TEXT; None: the tree has no list): each
    test's id and what is wrong."""
    if text is None:
        return None
    return [tuple(line.split("\t", 1)) for line in text.splitlines() if line.strip() and not line.startswith("#")]


def verdict(timed: list[dict], w3c: dict, guards: dict, policy: Policy = NO_POLICY,
            evidence: list[str] | None = None, open_faults: list[tuple[str, str]] | None = (),
            full_correctness: bool = False) -> tuple[bool | None, str]:
    """Every part together: the family over every timed part decided (decide()), the other blocks
    of every round, the cases one part left to another, the W3C counts and the guards, under the
    owner's POLICY (none: nothing the bar forbids is accepted). EVIDENCE: what binding the parts to
    the candidate found (release_verdict(), the command's only way here). OPEN_FAULTS: the candidate's
    known open faults (known_faults(); None: it lists none, not even an empty list), named for the cut's
    notes; a cut that claims FULL_CORRECTNESS needs a list, and an empty one. Its word: True PASSED;
    None UNDECIDED, nothing else blocks and a timed row is neither confirmed nor bounded (decide()'s
    `undecided`; this gate bounds none); False NOT PASSED."""
    parts = rounds_of(timed)
    if errors := round_input_errors(parts) + confirmation_round_errors(parts):
        # What binding found is named too: a round that differs from round 1 may be another candidate's.
        lines = [f"- {e}" for e in errors] + [f"- **not the candidate's**: {e}" for e in evidence or []]
        return False, "# Release verdict\n\n" + "\n".join(lines) + "\n\n**NOT PASSED**\n"
    d = decide(parts)
    tells = telling(timed)
    names = {s: frozenset.intersection(*(names_of(r.get("baselines") or {}, r.get("releases") or {}).get(s, frozenset())
                                         for r in timed)) for s in {s for r in timed for s in r.get("baselines") or {}}}
    record = verdict_record(timed, policy)
    lines = ["# Release verdict", "", *role_lines(record), "",
             f"Family: {d['m']} hypotheses declared (case x series or metric x baseline, every timed part); "
             f"Holm at {gatestats.ALPHA} over p = min(max(p1, p2) / 0.9, max(p2, p3) / 0.1)"
             + (f"; {len(d['outside'])} more decided below the counter's resolution, outside it" if d["outside"] else "")
             + ".", ""]
    lines += [f"- decided below the counter's step: {h.split('|')[1]} against {h.split('|')[0]}: {h.split('|', 2)[2]}: "
              f"{', '.join(s)}{known_note(policy, names.get(h.split('|')[0], frozenset()), *h.split('|', 2)[1:], latest(parts, *h.split('|', 2)) if policy.accepted else None)}"
              for h, s in d["outside"].items()]
    lines += sorted({f"- {what}: {case} against {side} ({r['releases'][side]}): {row[key]}" for r in timed
                     for side, rows in (r.get("comparisons") or {}).items() for case, row in rows.items()
                     for key, what in (("own_count", "held to its own count"), ("not_checked", "not checked")) if key in row})
    evidence = list(evidence or [])
    lines += [f"- **not the candidate's**: {e}" for e in evidence]
    lines += [f"- **policy**: {POLICY_FILE}: {e}" for e in policy.errors] or [
        f"- policy: {POLICY_FILE}: approver {policy.approver or 'none named'!r}; {len(policy.tradeoffs)} trade-offs, "
        f"{len(policy.exceptions)} exceptions, {len(policy.absences)} absences, {len(policy.emerged)} emerged, {len(policy.accepted)} accepted rows"]
    known, wrong = known_lines(timed, policy)
    lines += [f"- **wrong answer**: {w}" for w in wrong] + known
    errors = [e for rounds in parts for r in rounds for e in r["errors"]] + role_errors(timed)
    other = [b for rounds in parts for r in rounds for b in r.get("other_blocking", [])]
    diagnostic = any(r["diagnostic"] for rounds in parts for r in rounds)
    blocking_losses, listed = [], []
    for h in d["losses"]:
        side, case, dim = h.split("|")
        ps = d["rounds"].get(h, [])
        # The approval must cover the loss in every round that showed it, confirmations beyond the
        # third included (the round's own status: its worse end within the bound, its win shown
        # there): one round within the bound never waives another beyond it. A round that showed no
        # loss neither needs nor gives cover: its interval, too broad to show the loss, says nothing
        # of its size (a 3-block round's is t(2) = 4.30 errors wide). A confirmed loss always has two
        # rounds that showed it (combine_rounds: two p at most ALPHA * PAIR_WEIGHTS[0]); none, none covers it.
        shown = [(r, report) for rounds in parts for report in rounds
                 if (r := dimension_in(report, side, case, dim)) is not None and r.get("status") == "loss shown"]
        covers = [accepted(policy.tradeoffs, names[side], side, case, dim, r, report.get("comparisons", {})) for r, report in shown]
        accepted_ = covers[0] if covers and all(covers) else None
        text = (f"{case} against {side}: {dim}: p per round {ps}, combined {d['combined'][h]:.3g}: "
                + ratios_said(by_build(parts, side, case, dim)))
        if accepted_:
            lines.append(f"- accepted trade-off: {text} (at most {accepted_['max_ratio']}, approved "
                         f"{accepted_['approved']} by {accepted_['by']}, {accepted_['source']})")
        else:
            blocking_losses.append(text + known_note(policy, names[side], case, dim, shown[-1][0] if shown else None))
            listed.append(h)
    lines += [f"- **confirmed loss**: {t}" for t in blocking_losses]
    # Slower on one build and faster on another: no confirmed loss, and no row shown to be none.
    for h in d["undecided"]:
        readings = by_build(parts, *h.split("|", 2))
        if (lean := moves(readings)) is not None:
            side, case, dim = h.split("|", 2)
            lines.append(f"- {'**undecided**, ' if lean > 0 else ''}moves with the build: {case} against {side}: {dim}: {ratios_said(readings)}")
            listed += [h] if lean > 0 else []
    lines += look_lines(parts, listed, policy)
    # A cost appearing from below the counter's step, in any round: no statistics to wait for.
    blocking_emerged = []
    for e in (e for rounds in parts for r in rounds for e in r.get("emerged", [])):
        text = (f"{e['case']} against {e['side']}: {e['dimension']}: {fmt(e['base'])} -> {fmt(e['new'])} {e['unit']} "
                f"(below its step of {e['step']:g} on {e['side']} in every block)")
        if t := emerged_accepted(policy, names[e["side"]], e):
            lines.append(f"- accepted emerged cost: {text} (at most {t['max']}, approved {t['approved']} by {t['by']}, "
                         f"{t['source']})")
        else:
            blocking_emerged.append(text)
    lines += [f"- **emerged**: {t}" for t in blocking_emerged]
    lines += [f"- **pending** (a round that could reject it hasn't run): {h}" for h in d["pending"]]
    if d["undecided"]:
        lines.append(f"- **undecided**: {len(d['undecided'])} of {d['m']} timed rows neither confirmed nor bounded "
                     "(this gate bounds no loss: none of them is shown to be no loss)")
    # A baseline absent by product (the harness's catalogue, in each report) declared no hypothesis;
    # one the owner's absence entry names (the candidate's policy) is not compared by his decision;
    # any other hypothesis not compared blocks.
    absent = {(side, case): what for rounds in parts for r in rounds
              for side, cases_ in (r.get("absent") or {}).items() if side not in tells for case, what in cases_.items()}
    decided, not_compared = {}, {}
    for h, why in d["not_compared"].items():
        side, case, _ = h.split("|", 2)
        if e := absence_of(policy, names[side], case):
            decided[(side, case)] = e
        else:
            not_compared[h] = why
    lines += [f"- not compared: {case} against {side}: {side} has no {what}"
              for (side, case), what in sorted(absent.items())]
    lines += [f"- not compared by the owner's decision: {case} against {side}: {e['reason']} (port: {e['port']}; "
              f"approved {e['approved']} by {e['by']}, {e['source']})" for (side, case), e in sorted(decided.items())]
    lines += [f"- **not compared**: {h.split('|')[1]} against {h.split('|')[0]}: {h.split('|', 2)[2]}: {why}"
              for h, why in not_compared.items()]
    if absent or decided:
        counts = []
        for side in sorted({h.split("|", 1)[0] for h in d["family"]} | {s for s, _ in absent}):
            declared = {h.split("|")[1] for h in d["family"] if h.split("|", 1)[0] == side}
            blocked = {h.split("|")[1] for h in not_compared if h.split("|", 1)[0] == side}
            by_owner = {c for s, c in decided if s == side}
            # Compared: a round tested one of its hypotheses (a p-value), none left blocking or waived.
            tested = {h.split("|")[1] for h in d["family"] if h.split("|", 1)[0] == side
                      and any(p is not None for p in d["rounds"].get(h, []))}
            compared = tested - blocked - by_owner
            uncompared = declared - compared - by_owner
            counts.append(f"{side}: {len(compared)} compared, "
                          f"{sum(s == side for s, _ in absent)} absent by product, {len(by_owner)} absent by the "
                          f"owner's decision" + (f", {len(uncompared)} not compared" if uncompared else ""))
        lines.append("- cases per baseline: " + "; ".join(counts))
    lines += [f"- {b}" for b in other] + [f"- pass error: {e}" for e in errors]
    covered = {c for t in timed for c in t.get("planned", [])}
    missing = sorted({c for t in timed for c in t.get("elsewhere", {})} - covered)
    if missing:
        lines.append(f"- NOT timed anywhere: {', '.join(missing)} (left to another part, which didn't run them)")
    # A timed report that planned no case (one written before gate() refused it) timed nothing.
    empty = [t for t in timed if not t.get("planned")]
    lines += [f"- **nothing timed**: round {t.get('context', {}).get('round', '?')} planned no case" for t in empty]
    # A check passes only by saying so exactly (True, no errors); a "false" or a missing field is no pass.
    w3c_ok, guards_ok = (part.get("passed") is True and not part.get("errors") for part in (w3c, guards))
    lines.append(f"- W3C: {'passed' if w3c_ok else 'NOT passed'} "
                 f"({'; '.join(map(str, w3c.get('errors') or [])) or 'every suite as required'})")
    lines.append(f"- §0 guards: {'passed' if guards_ok else 'NOT passed'} "
                 f"({'; '.join(map(str, (guards.get('errors') or [])[:5])) or str(guards.get('guards')) + ' guards ran and passed'})")
    unclaimed = full_correctness and (open_faults is None or len(open_faults) > 0)
    mark = "**known open fault**" if unclaimed else "known open fault"
    lines += [f"- {mark}: {test}: {about}" for test, about in open_faults or []]
    lines.append("- known open faults: "
                 + (f"no list ({KNOWN_FAULTS})" if open_faults is None else str(len(open_faults)))
                 + ("; a cut that claims full correctness needs a list, and an empty one" if unclaimed else ""))
    passed = (not unclaimed
              and not blocking_losses and not blocking_emerged and not d["pending"] and not not_compared and not other
              and not errors
              and not diagnostic and not missing and not empty and w3c_ok and guards_ok
              and not evidence and not policy.errors and not wrong)
    word = (None if passed and d["undecided"] else passed)
    lines += ["", *(line for f in record["slower"] for line in slower_lines(f))]
    if record["not_planned"]:
        lines += ["## Not planned", "", ", ".join(record["not_planned"]), ""]
    lines += ["", f"**{ {True: 'PASSED', None: 'UNDECIDED', False: 'NOT PASSED'}[word] }**"]
    return word, "\n".join(lines) + "\n"


class Candidate(NamedTuple):
    """The candidate a verdict is for: its commit and tree, and the tree of any revision as the
    repository it was named in holds it (None: not there)."""
    commit: str
    tree: str
    tree_of: Callable[[str], "str | None"]


CONTRACT_FILES = ("benches/fast/w3c-expected.toml", "docs/design/performance.md")


class Contract(NamedTuple):
    """What the candidate's tree requires of its checks (CONTRACT_FILES, read at the candidate's
    commit): the W3C suites' counts and the kits that report them, and the §0 guards; and what's
    wrong with it (nothing passes while anything is)."""
    suites: dict
    kits: list[Kit]
    guards: list[str]
    errors: list[str]


def load_contract(w3c_expected: str | None, performance_md: str | None) -> Contract:
    """The contract from the two files' texts (None: not in the candidate's tree)."""
    errors, suites, kits, guards = [], {}, [], []
    if w3c_expected is None:
        errors.append(f"{CONTRACT_FILES[0]}: not in the candidate's tree")
    else:
        try:
            suites, kits, bad = load_w3c_expected(w3c_expected)
        except tomllib.TOMLDecodeError as error:
            bad = [f"not TOML: {error}"]
        errors += [f"{CONTRACT_FILES[0]}: {b}" for b in bad]
    if performance_md is None or "## 0." not in performance_md:
        errors.append(f"{CONTRACT_FILES[1]}: no §0 in the candidate's tree")
    elif not (guards := guard_names(performance_md)):
        errors.append(f"{CONTRACT_FILES[1]}: §0 names no guard")
    return Contract(suites, kits, guards, errors)


def claim_errors(kind: str, result: dict) -> list[str]:
    """A result's own claim: passed, exactly true, with no errors; what it says otherwise."""
    if result.get("passed") is True and result.get("errors") == []:
        return []
    return [f"{kind}: its result doesn't say passed with no errors "
            f"(passed {result.get('passed')!r}; {'; '.join(map(str, result.get('errors') or [])) or 'no errors listed'})"]


def w3c_result_errors(result: dict, receipt: CheckReceipt, contract: Contract) -> list[str]:
    """A W3C result against the contract: every declared kit launched once and run whole, every
    suite's counts as required (the producer's own checks, outcome_errors() and w3c_check())."""
    counts = result.get("counts")
    return (outcome_errors(receipt.outcomes, [kit.name for kit in contract.kits])
            + (w3c_check(counts, contract.suites) if isinstance(counts, dict) else ["w3c: its result holds no counts"]))


def guards_result_errors(result: dict, receipt: CheckReceipt, contract: Contract) -> list[str]:
    """A guards result against the contract: the one test run launched and run whole, and every §0
    guard among its results, each ok."""
    results = result.get("results") if isinstance(result.get("results"), dict) else {}
    errors = outcome_errors(receipt.outcomes, ["guards"])
    for name in contract.guards:
        got = results.get(name)
        if not (isinstance(got, list) and got):
            errors.append(f"{name}: no test of that name ran (named in performance.md §0)")
        elif any(s != "ok" for s in got):
            errors.append(f"{name}: {', '.join(map(str, got))}")
    return errors


RESULT_ERRORS = {"w3c": w3c_result_errors, "guards": guards_result_errors}


def attempt_errors(kind: str, result: dict | None, newest: tuple[dict | None, str | None],
                   candidate: Candidate) -> list[str]:
    """A check's result against its step's newest attempt record (newest_attempt()): one there, of the
    candidate's tree, and the result (and its receipt) that attempt's."""
    record, wrong = newest
    if wrong:
        return [f"{kind}: {wrong}"]
    if record is None:
        return [f"{kind}: no attempt record ({kind}.attempt.*.json beside its result): no step stands for it"]
    if result is None:
        return [f"{kind}: no result for its latest attempt {record['attempt']}"]
    errors = []
    carried = {result.get("attempt"), (result.get("receipt") or {}).get("attempt")}
    if carried != {record["attempt"]}:
        errors.append(f"{kind}: stale result from an earlier attempt (it carries "
                      f"{', '.join(sorted(map(str, carried)))}; the latest attempt is {record['attempt']})")
    if record["tree"] != candidate.tree:
        errors.append(f"{kind}: its latest attempt ran tree {record['tree']}, not the candidate's {candidate.tree}")
    return errors


def timed_attempt_errors(report: dict, newest: tuple[dict | None, str | None]) -> list[str]:
    """A timed part's report against its part's newest attempt record (newest_attempt(), "timed"):
    one there, and the report that attempt's."""
    c = report.get("context") or {}
    part = f"timed part {c.get('prefix') or '?'} on {c.get('host') or '?'}, round {c.get('round', '?')}"
    record, wrong = newest
    if wrong:
        return [f"{part}: {wrong}"]
    if record is None:
        return [f"{part}: no attempt record (timed.attempt.*.json beside its report): no run stands for it"]
    if report.get("attempt") != record["attempt"]:
        return [f"{part}: stale report from an earlier attempt (it carries {report.get('attempt')}; "
                f"the latest attempt is {record['attempt']})"]
    return []


GATE_PASSED = "nrese-gate-passed"  # in the git common dir: the fleet gates' passes (scripts/lib/gate-key.sh)
# Where a pass ran, whole, as scripts/check.sh records it after scripts/lib/fleet-gate.sh: the commit
# checked, the fleet job, its host and CPU (empty where the job found none: it binds nothing), and after
# a re-check the run it re-checked.
STACK_WHERE = re.compile(r"[0-9a-f]{40}(?:[0-9a-f]{24})? fleet:[^\s@]+@\S+ cpu=\S*"
                         r"(?: re-checking fleet:[^\s@]+@\S+ \(failed there\))?")


def stack_pass(passed: str | None, tree: str) -> str | None:
    """The stack guard's latest fleet pass of TREE in the gate's pass record (GATE_PASSED's text; None:
    there is none), as scripts/check.sh stack records it: `stack <tree> ... fleet | <where>`, WHERE whole
    (STACK_WHERE). Its WHERE, None when there is none. The tree and `fleet` bind it; the key's toolchain is
    not compared."""
    found = None
    for line in (passed or "").splitlines():
        key, _, where = line.partition(" | ")
        words = key.split()
        if STACK_WHERE.fullmatch(where) and words[:2] == ["stack", tree] and words[-1] == "fleet":
            found = where
    return found


def stack_evidence(checkout: str, commit: str, tree: str) -> tuple[bool, str | None, str | None]:
    """The stack guard's evidence for the candidate COMMIT of TREE, named in CHECKOUT: whether its own
    scripts/check.sh has the tier (an exact `  stack)` line, as check.sh stack tests it); if it has, its
    fleet pass (stack_pass()) from the pass record of CHECKOUT's repository; and what couldn't be read. A
    reading that fails never waives or grants the pass: a check.sh in the tree that can't be read, or a record
    that exists but can't be read, is required and unread."""
    # The path from the tree's root, whatever directory of the repository CHECKOUT names.
    entry = git_line(checkout, "ls-tree", "--full-tree", commit, "--", "scripts/check.sh")
    if entry == "":
        return False, None, None
    text = git_line(checkout, "cat-file", "blob", entry.split()[2]) if entry else None
    if text is None:
        return True, None, f"scripts/check.sh at {commit[:12]} can't be read, so whether it needs a pass is unknown"
    if "  stack)" not in text.splitlines():
        return False, None, None
    # Git names the common dir absolute or relative to the directory it ran in, CHECKOUT.
    record = Path(checkout, git_line(checkout, "rev-parse", "--git-common-dir") or ".git", GATE_PASSED)
    try:
        passed = record.read_text(encoding="utf-8")
    except FileNotFoundError:
        passed = None
    except (OSError, UnicodeError) as error:
        return True, None, f"the gate's pass record can't be read ({error})"
    return True, stack_pass(passed, tree), None


def evidence_errors(timed: list[dict], checks: dict[str, dict | None], candidate: Candidate,
                    contract: Contract, attempts: dict[str, tuple[dict | None, str | None]],
                    timed_attempts: list[tuple[dict | None, str | None]],
                    stack: tuple[bool, str | None, str | None]) -> list[str]:
    """What isn't evidence of the candidate's tree: a timed part that timed another tree, a check
    without a receipt (one from before receipts, or not the gate's), with a receipt of another tree,
    of a checkout with changes, or whose commit isn't of the tree it names; a check that isn't its
    step's latest attempt (ATTEMPTS: each kind's record, attempt_errors()); a timed part's report that
    isn't its part's latest attempt (TIMED_ATTEMPTS, one a part, timed_attempt_errors()); a check that isn't
    the run the candidate's CONTRACT requires (its own `passed` decides nothing); and no fleet pass of the
    stack guard for the tree where the candidate's check.sh has the tier, or what of it couldn't be read
    (STACK, stack_evidence()). A tree, not a commit: the same tree under a merge commit is
    the same candidate."""
    errors = [f"the candidate's contract: {e}" for e in contract.errors]
    if stack[2]:
        errors.append(f"stack guard (Windows): {stack[2]}: no pass is taken")
    elif stack[0] and stack[1] is None:
        errors.append(f"stack guard (Windows): no fleet pass for tree {candidate.tree} in the gate's pass record "
                      f"({GATE_PASSED}); its fleet job makes one: bash scripts/check.sh stack {candidate.commit}")
    for kind, result in checks.items():
        errors += attempt_errors(kind, result, attempts.get(kind, (None, None)), candidate)
    checks = {kind: result for kind, result in checks.items() if result is not None}
    for report, newest in zip(timed, timed_attempts, strict=True):
        errors += timed_attempt_errors(report, newest)
        rev = str((report.get("candidate") or {}).get("revision") or "")
        tree = candidate.tree_of(rev) if rev else None
        if tree != candidate.tree:
            c = report.get("context") or {}
            errors.append(f"timed part {c.get('prefix') or '?'} on {c.get('host') or '?'}, round {c.get('round', '?')}: "
                          f"timed {rev[:12] or 'no candidate'} (tree {tree or 'unknown here'}), "
                          f"not the candidate's tree {candidate.tree}")
        named = release_names(candidate.tree_of, report.get("baselines") or {})
        errors += [f"baseline {s} {str(report['baselines'].get(s))[:12]} is called {r}: its tree is "
                   f"{named.get(s, 'no release known here')}'s" for s, r in (report.get("releases") or {}).items()
                   if named.get(s) != r]
    for kind, result in checks.items():
        r = CheckReceipt.of(result.get("receipt"))
        if r is None:
            errors.append(f"{kind}: no receipt (a result from before receipts, or not the gate's): "
                          "it can't be bound to the candidate")
            continue
        if r.kind != kind:
            errors.append(f"{kind}: the receipt of a {r.kind} check")
        if not (r.identity and r.host and r.outcomes):
            errors.append(f"{kind}: its receipt names no build identity, host or launched unit")
        if r.dirty:
            errors.append(f"{kind}: ran a checkout whose tracked files had changes")
        if r.tree != candidate.tree:
            errors.append(f"{kind}: ran tree {r.tree or 'none'}, not the candidate's {candidate.tree}")
        elif candidate.tree_of(r.commit) != r.tree:
            errors.append(f"{kind}: its commit {r.commit[:12] or 'none'} isn't of tree {r.tree} here")
        errors += claim_errors(kind, result)
        if not contract.errors:
            errors += [f"{kind}: {e}" for e in RESULT_ERRORS[kind](result, r, contract)]
    return errors


def release_verdict(timed: list[dict], w3c: dict | None, guards: dict | None, candidate: Candidate,
                    policy: Policy, contract: Contract,
                    attempts: dict[str, tuple[dict | None, str | None]],
                    timed_attempts: list[tuple[dict | None, str | None]],
                    stack: tuple[bool, str | None, str | None],
                    open_faults: list[tuple[str, str]] | None = (),
                    full_correctness: bool = False) -> tuple[bool | None, str]:
    """`verdict`: the parts bound to the candidate, each check to its step's latest attempt (ATTEMPTS)
    and each timed part's report to its part's (TIMED_ATTEMPTS)
    and to its tree's contract, and the stack guard's fleet pass (STACK) (evidence_errors()), under its
    tree's policy. A check without a result (None) is no pass. OPEN_FAULTS, FULL_CORRECTNESS: as verdict()'s."""
    evidence = evidence_errors(timed, {"w3c": w3c, "guards": guards}, candidate, contract, attempts, timed_attempts,
                               stack)
    passed, text = verdict(timed, w3c or {}, guards or {}, policy, evidence, open_faults, full_correctness)
    head, rest = text.split("\n", 1)
    required, where, _ = stack
    commit, _, run = (where or "").partition(" ")
    stack_line = ("Stack guard (Windows): not required (the candidate's scripts/check.sh has no stack tier)\n"
                  if not required else
                  f"Stack guard (Windows): passed on the fleet, {run}, checked at {commit[:12]} (a commit of the "
                  f"candidate's tree, not necessarily the candidate)\n" if where else "")
    return passed, f"{head}\n\nCandidate: {candidate.commit} (tree {candidate.tree})\n{stack_line}{rest}"


def tree_at(checkout: str, rev: str) -> str | None:
    """REV's tree in CHECKOUT; None where it hasn't the commit."""
    return git_line(checkout, "rev-parse", "--verify", "--quiet", f"{rev}^{{tree}}")


def git_line(checkout: str, *args: str) -> str | None:
    """A git command's output in CHECKOUT, as UTF-8 (the repository's files are; never the host's
    locale codec), stripped; None when it fails."""
    done = subprocess.run(["git", "-C", checkout, *args], capture_output=True, encoding="utf-8", timeout=60)
    return done.stdout.strip() if done.returncode == 0 else None


# --- the command line --------------------------------------------------------------------------

def pairs(values: list[str], what: str) -> dict[str, str]:
    out = {}
    for value in values:
        key, sep, rest = value.partition("=")
        if not key or not sep:
            raise SystemExit(f"{what}: NAME=VALUE expected, not {value}")
        out[key] = rest
    return out


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="command", required=True)
    s = sub.add_parser("plan")
    s.add_argument("--max-gb", type=float, required=True)
    s.add_argument("--min-gb", type=float, default=0, help="only cases above this cap (the big host's share)")
    s.add_argument("--big-gb", type=float, help="cases up to this cap run on the big host instead")
    s.add_argument("--big-host", default="the big part", help="its name in the plan's reasons")
    s.add_argument("--cases")
    s.add_argument("--baselines", default="base,main",
                   help="the family's baselines (declared before any result), NAME or NAME=REV: an entry written for a "
                        "build counts only against that revision")
    s = sub.add_parser("report")
    s.add_argument("--passes", type=Path, required=True)
    s.add_argument("--candidate", required=True)
    s.add_argument("--side", action="append", required=True, metavar="NAME=REV")
    s.add_argument("--require", required=True, help="the baselines the gate needs, comma-separated")
    s.add_argument("--harness-revision", required=True)
    s.add_argument("--min-blocks", type=int, default=CAMPAIGN_BLOCKS)
    s.add_argument("--family", type=Path, help="the declared family (plan.json's), else the tested dimensions")
    s.add_argument("--diagnostic", action="store_true")
    s.add_argument("--not-run", action="append", default=[], metavar="CASE=WHY")
    s.add_argument("--elsewhere", action="append", default=[], metavar="CASE=WHERE",
                   help="cases another timed part of the gate runs (the verdict checks that it did)")
    s.add_argument("--inputs", type=Path, help="the datasets the passes read, as prepare recorded them")
    s.add_argument("--context", action="append", default=[], metavar="KEY=VALUE",
                   help="the job: host (fleet's name), round (0 the first run), prefix, gate_name, max_gb, ram_gb, "
                        "layouts")
    s.add_argument("--floor", type=Path, help="check that this file supplies the floor recorded by the passes")
    s.add_argument("--round-one", type=Path, help="the first round's release-gate.json, for the landing timing word")
    s.add_argument("--out", type=Path)
    s.add_argument("--json", type=Path)
    sub.add_parser("landing-round-two", help="finish screened landing timing cases in this fleet job")
    s = sub.add_parser("floor", help="a host's noise floor (noise-floor/HOST.toml) from an A-A' gate's report")
    s.add_argument("report", type=Path, help="its release-gate.json (every side one revision)")
    s.add_argument("--host", required=True, help="fleet's name of the host")
    s = sub.add_parser("w3c", help="the W3C kits' outcomes and their suites' counts (release-gate.sh w3c)")
    s.add_argument("logs", type=Path, nargs="?", help="the kits' logs and tables, and receipt.json")
    s.add_argument("--expected", type=Path, required=True, help="the kits and the suites' counts (w3c-expected.toml)")
    s.add_argument("--list-kits", action="store_true", help="the declared kits, in launch order")
    s.add_argument("--run", action="store_true", help="launch every declared kit in this checkout first, each "
                                                      "outcome recorded in LOGS/receipt.json")
    s.add_argument("--identity", help="with --run: the build identity (scripts/lib/gate-key.sh gate_identity)")
    s.add_argument("--attempt", help="with --run: its step's attempt (release_gate.py attempt), in result and receipt")
    s.add_argument("--local", action="store_true", help="launch the kits in this checkout and check every count, "
                                                        "writing no receipt or result: no verdict")
    s.add_argument("--kits", help="with --local: only these kits (CRATE:TEST,...) and their suites")
    s.add_argument("--json", type=Path)
    s = sub.add_parser("guards", help="the §0 guards, run (release-gate.sh guards)")
    s.add_argument("--names", type=Path, help="one guard per line; default: performance.md §0's")
    s.add_argument("--list-names", action="store_true")
    s.add_argument("--log", type=Path)
    s.add_argument("--run", action="store_true", help="run the guards' tests in this checkout first, into --log")
    s.add_argument("--identity", help="with --run: the build identity (scripts/lib/gate-key.sh gate_identity)")
    s.add_argument("--attempt", help="with --run: its step's attempt (release_gate.py attempt), in result and receipt")
    s.add_argument("--json", type=Path)
    s = sub.add_parser("attempt", help="a new attempt of a check's step, or of a timed part's run (its first "
                                       "step), recorded beside its result; prints its id")
    s.add_argument("kind", choices=("w3c", "guards", "timed"))
    s.add_argument("where", type=Path, help="the step's results directory (KIND.attempt.SEQUENCE.json)")
    s = sub.add_parser("jobs", help="the fleet jobs of a whole gate, as TOML files")
    s.add_argument("candidate", help="the head to gate (a revision of --checkout)")
    s.add_argument("--harness", help="the revision whose fast suite, generator and gate run (default: the candidate)")
    s.add_argument("--checkout", default=ROOT.as_posix(), help="the repository fleet takes the checkout from")
    s.add_argument("--id", help="the jobs' id prefix (default rg-CAND8)")
    s.add_argument("--blocks", type=int, default=CAMPAIGN_BLOCKS, help="blocks of round 1 at least (fewer than 2: diagnostic)")
    s.add_argument("--cases", help="a selection: a dry run, diagnostic only")
    s.add_argument("--base", default=BASE)
    s.add_argument("--main", help="second baseline for the release gate (default: recorded main)")
    s.add_argument("--mode", choices=("C",), help="after-landing timing of all landing cases after a product change")
    s.add_argument("--max-gb", type=float, default=24)
    s.add_argument("--no-checks", action="store_true", help="without the W3C and guards job")
    s.add_argument("--big-gb", type=float, default=28,
                   help="the cases above --max-gb up to this run in the big part (a timing host with that memory)")
    s.add_argument("--no-big", action="store_true", help="without the big part")
    s.add_argument("--plan", action="store_true", help="the plan and fleet's check of the set only: nothing queued")
    s.add_argument("--submit", action="store_true", help="submit the set (fleet submit) once fleet's check takes it")
    s.add_argument("--layouts", type=int, default=1, help="builds a side in different layouts (GATE_LAYOUTS)")
    s.add_argument("--reversed", metavar="CASES",
                   help="cases each block runs once more per side with their sweep reversed, beside their rows "
                        "(GATE_REVERSED; untested, outside the family)")
    s.add_argument("--out", type=Path, help="private plan directory (default: overlay/jobs)")
    s = sub.add_parser("data", help="what this host holds of the cases' frozen inputs (exit 1: something missing)")
    s.add_argument("--cases", help="comma-separated; default every registry case")
    s.add_argument("--make", action="store_true", help="make what benches/sparql/prepare.sh can into SPARQL_DATA first")
    s = sub.add_parser("calibrate", help="benches/fast/measure.toml from passes of the gate's host (an A/A run)")
    s.add_argument("--passes", type=Path, nargs="+", required=True, help="pass reports, or directories of them")
    s.add_argument("--budget-min", type=float, default=150, help="the timed part's minutes, at most")
    s.add_argument("--max-blocks", type=int, default=30)
    s.add_argument("--family-size", type=int, help="m, the declared family's size (default: the calibrated cases')")
    s.add_argument("--no-batch", action="store_true", help="no batched timing for the microsecond cases")
    s.add_argument("--keep", type=Path, help="the calibration the passes ran with: its runs stay, only blocks are new")
    s.add_argument("--sides", type=Path, help="a real gate's passes: each case's time on every side, for the budget")
    s.add_argument("--out", type=Path, help="destination for the calibration")
    s = sub.add_parser("blocks", help="each block's plan of a gate (release-gate.sh plan-blocks)")
    s.add_argument("--plan", type=Path, required=True)
    s.add_argument("--measure", type=Path, required=True)
    s.add_argument("--square", type=int, required=True, help="the timed sides: each case's blocks in whole Latin squares")
    s.add_argument("--min-blocks", type=int, default=CAMPAIGN_BLOCKS, help="the round's least blocks a timed case (GATE_MIN_BLOCKS)")
    s.add_argument("--out", type=Path, required=True)
    s = sub.add_parser("confirm", help="the confirmation job of each host whose run flagged a loss or an undecided case")
    s.add_argument("--reports", type=Path, nargs="+", required=True, help="every timed report so far (release-gate.json)")
    s.add_argument("--checkout", default=ROOT.as_posix())
    s.add_argument("--out", type=Path, help="private plan directory (default: overlay/jobs)")
    s = sub.add_parser("verdict", help="every part together, for one candidate (release-gate.sh verdict)")
    s.add_argument("--candidate", required=True, help="the candidate: a revision of --checkout; every part must "
                                                      "be its tree's, and its tree's policy applies")
    s.add_argument("--checkout", default=ROOT.as_posix(), help="the repository the candidate is named in")
    s.add_argument("--timed", type=Path, action="append", required=True)
    s.add_argument("--w3c", type=Path, required=True)
    s.add_argument("--guards", type=Path, required=True)
    s.add_argument("--full-correctness", action="store_true",
                   help=f"a cut that claims full correctness: it needs {KNOWN_FAULTS} at the candidate, empty")
    s.add_argument("--out", type=Path)
    s.add_argument("--json", type=Path, help="the word, who decided, each second base's list and what no part planned")
    for command, what in (("paired", "one fix against its reference, its cost on correct controls bounded: the first look's job"),
                          ("paired-again", "a comparison's second and last look, from the first's results")):
        s = sub.add_parser(command, help=what)
        if command == "paired":
            s.add_argument("candidate", help="the fix, a commit")
            s.add_argument("--base", required=True, help="the tree it is compared with")
            s.add_argument("--harness", help="the revision whose fast suite and gate run (default: the candidate)")
            s.add_argument("--control", action="append", default=[], metavar="CASE", help="a nearby correct input: it decides")
            s.add_argument("--row", action="append", default=[], metavar="CASE=ROW", help="a control's required row (default: all it has)")
            s.add_argument("--skips", action="append", default=[], metavar="CASE=TEXT", help="what the control doesn't do of the failing input's work")
            s.add_argument("--changes", action="append", default=[], metavar="CASE=NAME,...", help="settings that are the change under test")
            s.add_argument("--failing", action="append", default=[], metavar="CASE", help="the failing input: its cost is shown, it clears nothing")
            s.add_argument("--within", type=float, default=3.0, help="the precision in percent, declared before the run (default 3)")
            s.add_argument("--orders", type=int, default=5, help="link orders of the first look: 5, 8 or 11")
            s.add_argument("--host", required=True, help="the timing host both looks run on")
        else:
            s.add_argument("results", type=Path, help="the first look's results (its job's FLEET_OUT)")
        s.add_argument("--checkout", default=ROOT.as_posix())
        s.add_argument("--seconds", action="append", default=[], metavar="CASE=S", help="an uncalibrated case's seconds a pass, for the estimate")
        s.add_argument("--est-min", type=int, help="the job's estimate, instead of the planned minutes")
        s.add_argument("--out", type=Path, help="private directory for the job file (default: overlay/jobs)")
    s = sub.add_parser("bounded", help=f"a paired look's word from its results: exit {', '.join(f'{c} {w}' for w, c in paired.EXIT.items())}")
    s.add_argument("results", type=Path)
    s.add_argument("--checkout", default=ROOT.as_posix(), help="a repository that has the look's harness")
    s = sub.add_parser("paired-ready", help="whether a paired look's trees print the settings to be compared (release-gate.sh)")
    s.add_argument("results", type=Path)
    s = sub.add_parser("paired-spend", help="whether a paired look may go on to a block, marking its first (release-gate.sh)")
    s.add_argument("gate", type=Path)
    s.add_argument("results", type=Path)
    s.add_argument("block", type=int, help="0: before the builds")
    s = sub.add_parser("measured-at", help="the commit a side is built and timed from (release-gate.sh build)")
    s.add_argument("rev")
    s = sub.add_parser("measurement-ref", help="a pushed refs/measure/* ref and its commit, checked (check.sh push)")
    s.add_argument("ref")
    s.add_argument("commit")
    s.add_argument("--remote", help="the remote the ref is pushed to, whose branches must have its side")
    args = p.parse_args()

    if args.command == "measured-at":
        print(measured_at(str(ROOT), args.rev))
        return 0
    if args.command == "measurement-ref":
        side = measurement_ref(str(ROOT), args.ref, args.commit, args.remote)
        print(f"{args.ref}: the measurement commit of {side[:12]}, admitted (benches/fast/measurement-sides.toml)")
        return 0
    if args.command in ("paired", "paired-again"):
        try:
            return paired_command(args)
        except paired.Refused as refused:
            p.error(f"{args.command}: {refused}")
    if args.command == "bounded":
        harness = json.loads((args.results / "paired.json").read_text(encoding="utf-8"))["harness"]
        try:  # the cases as they were run, whatever this checkout holds of them by now
            catalog = cases_registry.load_at(args.checkout, harness)
        except subprocess.CalledProcessError as error:
            p.error(f"bounded: the cases of its harness {harness[:12]} aren't in {args.checkout}: {error.stderr.strip()}")
        declared, found = paired_read(args.results, catalog)
        word, code = paired.decide(declared, found)
        text = paired.render(declared, found)
        print(text)
        verdict_ = {"word": word, "exit": code, "look": declared["look"], "problems": found["problems"],
                    "diagnostic": found["diagnostic"], "measured": declared["measured"],
                    "signalled": paired.signalled(found), "rows": {f"{case} {row}": r for (case, row), r in found["rows"].items()}}
        for name, content in (("paired.md", text), ("paired-verdict.json", json.dumps(verdict_, indent=1))):
            hosts_registry.evidence_path(args.results / name, True).write_text(content, encoding="utf-8")
        return code
    if args.command == "paired-ready":
        problems, silent = paired_ready(args.results)
        if problems:
            print("\n".join(["refused before timing: " + problems[0], *problems[1:]]), file=sys.stderr)
            return 1
        print("\n".join(f"{case}: settings not checked: a diagnostic, which clears nothing" for case in silent)
              or "both trees run with the settings declared")
        return 0
    if args.command == "paired-spend":
        if why := paired.spend(args.gate, args.results, args.block):
            print(why, file=sys.stderr)
            return 1
        return 0
    if args.command == "data":
        wanted = set(args.cases.split(",")) if args.cases else None
        lines, ok = data_state([c for c in cases_registry.load() if wanted is None or c["name"] in wanted], args.make)
        print("\n".join(lines) or "no frozen inputs")
        return 0 if ok else 1
    if args.command == "plan":
        catalog = cases_registry.load()
        run, not_run, elsewhere = plan(catalog, args.max_gb, args.cases.split(",") if args.cases else None,
                                       args.min_gb, args.big_gb, args.big_host)
        baselines = {name: rev for name, _, rev in (b.partition("=") for b in args.baselines.split(",") if b)
                     if name == "base" or not os.environ.get("GATE_LANDING")}
        family = family_of(catalog, run, baselines, stated_releases())
        print(json.dumps({"run": run, "not_run": not_run, "elsewhere": elsewhere, "family": family}, indent=1))
        return 0
    if args.command == "landing-round-two":
        if not os.environ.get("FLEET_OUT"):
            p.error("landing-round-two needs FLEET_OUT")
        try:
            landing_round_two(Path(os.environ["FLEET_OUT"]).resolve())
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            p.error(f"landing round 2: {error}")
        finally:
            cleanup = hosts_registry.launch(subprocess.run, ["bash", "scripts/release-gate.sh", "clean"], check=False)
        return cleanup.returncode
    if args.command == "report":
        sides = pairs(args.side, "--side")
        # Only the watched, quiet passes are judged; the reading's problems block the round.
        loaded = load_passes(args.passes)
        passes, watch = watched(loaded)
        family = json.loads(args.family.read_text(encoding="utf-8")).get("family") if args.family else None
        context = {k: v for k, v in pairs(args.context, "--context").items()}
        first = None
        if args.round_one:
            try:
                first = json.loads(args.round_one.read_text(encoding="utf-8"))
            except (OSError, ValueError) as error:
                p.error(f"cannot read round 1 report: {error}")
            if not isinstance(first, dict):
                p.error("round 1 report must be a JSON object")
            context.setdefault("round", "1")
        private = bool(context.get("host")) or any(private_report(p["report"]) for p in loaded)
        private = private or (first is not None and private_report(first))
        output = hosts_registry.evidence_path(args.out, private) if args.out else None
        json_output = hosts_registry.evidence_path(args.json, private) if args.json else None
        timing, errors = pass_inputs(passes)
        errors += watch["problems"]
        floor = timing["floor"] if timing else None
        if args.floor and (not args.floor.is_file() or read_floor(args.floor) != floor):
            errors.append("the requested floor differs from the floor recorded by the passes")
        landing_pairing = first is not None and bool(first.get("landing"))
        landing = bool(os.environ.get("GATE_LANDING")) or landing_pairing
        try:
            summary = gate(passes, sides, args.candidate, [s for s in args.require.split(",") if s], args.harness_revision,
                           args.min_blocks, args.diagnostic, pairs(args.not_run, "--not-run"),
                           cases_registry.load(), pairs(args.elsewhere, "--elsewhere"), context, family, floor,
                           timing_errors=errors, require_valid_passes=landing_pairing, confirm_layout=not landing,
                           releases=stated_releases())
        except ValueError as error:
            p.error(str(error))
        summary["timing_inputs"], summary["watch"] = timing, watch["verdict"]
        if landing:
            summary["landing"] = True
        for key in ("round", "max_gb", "ram_gb", "layouts"):
            if key in summary["context"]:
                summary["context"][key] = float(summary["context"][key]) if "gb" in key else int(summary["context"][key])
        if first is not None:
            try:
                # A saved round one from before the watch could hold a block disturbed twice: only
                # its passes, read again here, say whether it was watched and quiet.
                if (seen := first.get("watch")) != "quiet":
                    raise ValueError("round 1 report: " + (f"its watch reads {seen}" if seen and seen != "unwatched"
                                                           else "unwatched: regenerate it from its passes"))
                if landing_pairing:
                    different = round_input_errors([[first, summary]])
                    screened = landing_screen_cases(first)
                    incomplete = (set(summary["planned"]) != set(screened) or
                                  len({p["block"] for p in summary["passes"]}) != LANDING_BLOCKS)
                    if different or incomplete:
                        raise ValueError(", ".join(different) if different else
                                         "round 2 did not time the screened cases in eight blocks")
                summary.update(landing_pair(first, summary))
            except ValueError as error:
                p.error(str(error))
            if landing_pairing:
                omitted = set(first["planned"]) - set(summary["planned"])
                summary["candidate_failures"].update(
                    (case, why) for case, why in first["candidate_failures"].items() if case in omitted)
                for key in ("blocking", "other_blocking"):
                    summary[key].extend(line for line in first[key]
                                        if line.split(":", 1)[0].split(" against ", 1)[0] in omitted)
                summary["passed"] = summary["passed"] and not summary["blocking"]
        if args.inputs and args.inputs.is_file():
            summary["inputs"] = args.inputs.read_text(encoding="utf-8").splitlines()
        summary["quiet"], notes = quiet_verdicts(args.passes)
        summary["host_notes"] = [*summary.get("host_notes", []), *notes]
        prepared = {(p["report"].get("prepared") or {}).get("manifest_sha256") for p in passes}
        summary["prepared_manifest"] = sorted(map(str, prepared))
        record = None
        if args.json:
            # A paired report is staged away from its results and their attempt records.
            results = args.passes.parent if first is not None else args.json.parent
            record, _ = newest_attempt(results, "timed")
        summary["attempt"] = record["attempt"] if record else None
        if record and record.get("paired"):
            summary["paired"] = record["paired"]
        summary["timing"] = round_timing(summary)
        text = render(summary, first)
        print(text)
        if output:
            hosts_registry.evidence_path(output, private).write_text(text, encoding="utf-8")
        if json_output:
            if landing:
                publish(json_output, summary)
            else:
                hosts_registry.evidence_path(json_output, private).write_text(
                    json.dumps(summary, indent=1, default=str), encoding="utf-8")
        # A completed pair can record a timing loss or an earlier correctness failure.
        return 0 if summary["passed"] or (first is not None and not summary["errors"]) else 1
    if args.command == "floor":
        summary = json.loads(args.report.read_text(encoding="utf-8"))
        floor = noise_floor(summary)
        private = hosts_registry.private_dir()
        floors = (private or ROOT / "benches" / "fast") / "noise-floor"
        out = floors / f"{args.host}.toml"
        private_floor = private_report(summary) or private is not None
        if private_floor:
            if private is None:
                raise SystemExit("a private floor needs a private overlay checkout")
            out = hosts_registry.private_output(out)
        out.parent.mkdir(exist_ok=True)
        source = f"{summary['context'].get('gate_name') or args.report.parent.name} round {summary['context'].get('round', 0)}"
        hosts_registry.evidence_path(out, private_floor).write_text(write_floor(floor, source), encoding="utf-8")
        print(f"{out}: {sum(len(d) for d in floor['cases'].values())} dimensions of {len(floor['cases'])} cases, "
              f"{floor['blocks']} blocks")
        return 0
    if args.command == "w3c" and args.local and (args.run or any(v is not None for v in
                                                                 (args.json, args.identity, args.attempt))):
        # Before anything below removes a gate's earlier result: a local check touches none.
        p.error("w3c --local: LOGDIR for the kits' logs, without --run, --identity, --attempt or --json")
    if args.command == "w3c" and not args.local and args.logs and (args.logs / LOCAL_MARK).exists():
        # A local check's directory is never a gate's: its logs and tables were never receipted.
        p.error(f"w3c: {args.logs} is a local check's directory ({LOCAL_MARK}); the gate uses its own")
    if args.command in ("w3c", "guards") and args.run:
        if hosts_registry.private_session():
            log = args.logs if args.command == "w3c" else args.log
            for output in (log, args.json):
                if output:
                    hosts_registry.private_output(output)
        # A run's earlier result (and the W3C receipt) goes before anything that can fail, its setup
        # included: a run stopped at any point leaves none, never one that speaks for what it didn't run.
        # Its own is published only once it is whole (publish()).
        for earlier in (args.json, args.logs / "receipt.json" if args.command == "w3c" and args.logs else None):
            if earlier is None:
                continue
            try:
                earlier.unlink(missing_ok=True)
            except OSError as error:
                # Not a judged result (0 passed, 1 not passed: the step keeps those): a crash, which no
                # step reads as one (an exit 1 beside the earlier file passed it).
                print(f"{args.command}: the earlier result {earlier} can't be removed ({error}): no run",
                      file=sys.stderr)
                return CANT_INVALIDATE
    if args.command == "attempt":
        args.where.mkdir(parents=True, exist_ok=True)
        print(attempt_record(args.kind, args.where))
        return 0
    if args.command == "w3c":
        expected, kits, bad = load_w3c_expected(args.expected.read_text(encoding="utf-8"))
        if bad:
            raise SystemExit(f"{args.expected}: " + "; ".join(bad))
        if args.list_kits:
            print("\n".join(kit.name for kit in kits))
            return 0
        if args.local:
            # Every count the gate checks, here, after scripts/fetch-w3c-tests.sh: no receipt, no result
            # file, so nothing the gate's verdict could ever read.
            if args.logs is None:
                p.error("w3c --local: LOGDIR for the kits' logs")
            # Never a gate's logs, done or running (a run removes its receipt first): a re-check there would
            # read the tables this run writes. A local check's directory is new, empty, or one it marked.
            if (args.logs / "receipt.json").exists() or (
                    args.logs.is_dir() and any(args.logs.iterdir()) and not (args.logs / LOCAL_MARK).exists()):
                p.error(f"w3c --local: {args.logs} holds files no local check wrote; give a new or empty directory")
            args.logs.mkdir(parents=True, exist_ok=True)
            (args.logs / LOCAL_MARK).write_text("Written by release_gate.py w3c --local: not a verdict; the gate "
                                                "refuses this directory.\n", encoding="utf-8")
            names = args.kits.split(",") if args.kits else [kit.name for kit in kits]
            if unknown := sorted(set(names) - {kit.name for kit in kits}):
                p.error(f"w3c --local --kits: {', '.join(unknown)} not declared in {args.expected}")
            chosen = [kit for kit in kits if kit.name in names]
            os.environ["NRESE_W3C_REQUIRED"] = "1"  # as release-gate.sh w3c: missing data fails
            outcomes = launch_kits(args.logs, chosen)
            counts = kit_counts(args.logs, chosen)
            errors = (outcome_errors(tuple(outcomes), [kit.name for kit in chosen])
                      + w3c_check(counts, {suite: expected[suite] for kit in chosen for suite in kit.suites}))
            print(json.dumps(counts, indent=1))
            print("\n".join(errors) if errors else "every count as w3c-expected.toml states")
            print("w3c --local: a local check, not a verdict: no receipt binds it to a tree or a build, and "
                  "the release gate never reads it")
            return 0 if not errors else 1
        if args.logs is None or (args.run and not (args.identity and args.attempt)):
            p.error("w3c: LOGDIR, and with --run its --identity and --attempt")
        recorded = args.logs / "receipt.json"
        if args.run:
            receipt = run_w3c(args.logs, kits, args.identity, args.attempt)
            publish(recorded, receipt.as_json())
        else:
            receipt = CheckReceipt.of(json.loads(recorded.read_text(encoding="utf-8"))) if recorded.is_file() else None
        counts = kit_counts(args.logs, kits)
        errors = outcome_errors(receipt.outcomes if receipt else (), [kit.name for kit in kits]) + w3c_check(counts, expected)
        # Each recorded launch's log is the one it wrote (a re-check reads logs a later run may have replaced).
        logs_of = {kit.name: args.logs / f"{kit.test}.log" for kit in kits}
        errors += [f"{o.unit}: its log isn't the one its launch recorded" for o in (receipt.outcomes if receipt else ())
                   if o.unit in logs_of and (not logs_of[o.unit].is_file()
                                             or hashlib.sha256(logs_of[o.unit].read_bytes()).hexdigest() != o.log_sha256)]
        out = {"counts": counts, "expected": expected, "errors": errors, "passed": not errors,
               **({"attempt": receipt.attempt, "receipt": receipt.as_json()} if receipt else {})}
        print(json.dumps(out, indent=1))
        if args.json:
            publish(args.json, out)
        return 0 if not errors else 1
    if args.command == "guards":
        names = (args.names.read_text(encoding="utf-8").split() if args.names else
                 guard_names((ROOT / "docs/design/performance.md").read_text(encoding="utf-8")))
        if args.list_names:
            print("\n".join(names))
            return 0
        if args.log is None or (args.run and not (args.identity and args.attempt)):
            p.error("guards: --log, and with --run its --identity and --attempt")
        receipt = None
        if args.run:
            receipt = checkout_receipt("guards", args.identity, args.attempt, [run_unit("guards", [
                "bash", "scripts/cargo-guarded.sh", "test", "--release", "--locked", "--workspace", "--no-fail-fast",
                "--lib", "--bins", "--tests", "--", *names], args.log)])
        errors, results = guards_check(names, args.log.read_text(encoding="utf-8", errors="replace")
                                       if args.log.is_file() else "")
        errors = outcome_errors(receipt.outcomes if receipt else (), ["guards"]) + errors
        out = {"guards": len(names), "results": results, "errors": errors, "passed": not errors,
               **({"attempt": receipt.attempt, "receipt": receipt.as_json()} if receipt else {})}
        print("\n".join(errors) or f"all {len(names)} guards ran and passed")
        if args.json:
            publish(args.json, out)
        return 0 if not errors else 1
    if args.command == "calibrate":
        files = [f for p in args.passes for f in
                 ((sorted(p.glob("**/pass-*.json")) or sorted(p.glob("*.json"))) if p.is_dir() else [p])]
        found, problems = [], []
        for i, f in enumerate(files):
            m = PASS_FILE.search(f.name)
            report = json.loads(f.read_text(encoding="utf-8"))
            found.append({"n": int(m.group(1)) if m else i, "side": m.group(2) if m else "?", "path": f.name,
                          "report": report, "sidecar": sidecar(f.parent, report), "dir": f.parent})
        # A disturbed pass would inflate the noise, and so the blocks: every pass watched and quiet,
        # each directory's blocks read as one round (watched()), or no calibration.
        for d in dict.fromkeys(p["dir"] for p in found):
            problems += [f"{d}: {line}" for line in watched([p for p in found if p["dir"] == d])[1]["problems"]]
        if problems:
            print("calibrate refuses these passes:\n" + "\n".join(problems), file=sys.stderr)
            return 1
        private = any(private_report(p["report"]) for p in found)
        home = hosts_registry.private_home() if private else ROOT / "benches" / "fast"
        out = hosts_registry.evidence_path(args.out or home / "measure.toml", private)
        result = calibrate(cases_registry.load(), found, args.budget_min, args.max_blocks, m=args.family_size,
                           batch=not args.no_batch,
                           keep=read_measure(args.keep.read_text(encoding="utf-8")) if args.keep else None,
                           side_weights=side_weights(load_passes(args.sides) or [
                               {"n": i, "side": f.stem.rsplit("-", 1)[-1], "path": f.name,
                                "report": json.loads(f.read_text(encoding="utf-8"))}
                               for i, f in enumerate(sorted(args.sides.glob("*.json")))]) if args.sides else None)
        hosts_ = sorted({str((p["report"].get("machine") or {}).get("host")) for p in found})
        source = f"{len(found)} passes on {', '.join(hosts_)} ({', '.join(sorted({p['path'] for p in found})[:2])} ...)"
        out.parent.mkdir(parents=True, exist_ok=True)
        hosts_registry.evidence_path(out, private).write_text(write_measure(result, source), encoding="utf-8")
        under = {c: e for c, e in result["cases"].items() if e.get("power", 1) < TARGET_POWER}
        print(f"{len(result['cases'])} cases, family m = {result['m']}; timed part {result['minutes']} min; "
              f"blocks at most {result['cap']}; "
              f"{len(under)} below {TARGET_POWER:.0%} power at a {TARGET_LOSS:.0%} loss: "
              + ", ".join(f"{c} ({e['noise']:.3f}, {e['power']:.2f})" for c, e in sorted(under.items())))
        return 0
    if args.command == "blocks":
        gate_plan = json.loads(args.plan.read_text(encoding="utf-8"))
        found = blocks(gate_plan["run"], read_measure(args.measure.read_text(encoding="utf-8"))
                       if args.measure.is_file() else {}, args.min_blocks, square=args.square,
                       checked={c["name"] for c in cases_registry.load() if c.get("outcome", "ok") != "ok"})
        for k, cases in enumerate(found, start=1):
            hosts_registry.evidence_path(args.out / f"plan-block-{k}.json").write_text(
                json.dumps({"run": cases, "not_run": {}, "elsewhere": {}}, indent=1), encoding="utf-8")
        print("blocks: " + ", ".join(f"{k} {len(c)} cases" for k, c in enumerate(found, start=1)))
        return 0
    if args.command == "confirm":
        reports = [json.loads(path.read_text(encoding="utf-8")) for path in args.reports]
        parts = rounds_of(reports)
        if errors := round_input_errors(parts):
            raise SystemExit("confirmation refused: " + ", ".join(errors))
        shown = (ROOT / "benches" / "fast" / "measure.toml")
        measure = read_measure(shown.read_text(encoding="utf-8")) if shown.is_file() else {}
        for rounds in parts:
            job = confirm_job(rounds, args.checkout, measure)
            d = decide([rounds])
            print(f"{(rounds[0].get('context') or {}).get('host')}: {len(d['losses'])} losses, "
                  f"{len(d['pending'])} pending of {d['m']}" + (": " + ", ".join(d["pending"][:20]) if d["pending"] else ""))
            if job:
                out = args.out or hosts_registry.jobs_dir()
                path = hosts_registry.write_job(out / f"{job['id']}.toml", toml_job(job), args.checkout, [job])
                print(f"  {path}: {sum(s[2] == 'block' for s in job['steps'])} blocks, est {job['est_min']} min")
        return 0
    if args.command == "jobs":
        rev = lambda r: subprocess.run(["git", "-C", args.checkout, "rev-parse", r], capture_output=True,  # noqa: E731
                                       text=True, check=True).stdout.strip()
        candidate = rev(args.candidate)
        base = rev(args.base)
        if args.blocks < 1:
            p.error("the number of blocks must be positive")
        if args.mode == "C" and not product_changed(args.checkout, base, candidate):
            print("no product change: nothing to time")
            return 0
        harness = rev(args.harness or candidate)
        if args.mode == "C" and git_line(args.checkout, "grep", "-qE", "-e",
                                         f"^PAIRED_REPORT_VERSION = {PAIRED_REPORT_VERSION}$",
                                         harness, "--", "benches/fast/release_gate.py") is None:
            p.error(f"mode C requires a harness with paired report version {PAIRED_REPORT_VERSION}: {harness}")
        main_side = rev(args.main or (args.base if args.mode else MAIN))
        # The harness's calibration, and batched timing only where every side's perf lab batches.
        shown = subprocess.run(["git", "-C", args.checkout, "show", f"{harness}:benches/fast/measure.toml"],
                               capture_output=True, text=True)
        measure = read_measure(shown.stdout if shown.returncode == 0 else None)
        batch = all(subprocess.run(["git", "-C", args.checkout, "grep", "-q", "-e", '"--batch"', r, "--",
                                    "crates/nrese-store/examples"], capture_output=True).returncode == 0
                    for r in {candidate, base, main_side})
        prefix = args.id or f"rg-{candidate[:8]}"
        found = jobs(candidate, harness, args.checkout, prefix,
                     args.blocks, args.cases, base, main_side, max_gb=args.max_gb,
                     checks=not args.no_checks, big_gb=None if args.no_big else args.big_gb,
                     measure=measure, batch=batch, layouts=args.layouts,
                     catalog=cases_registry.load_at(args.checkout, harness), mode=args.mode,
                     reversed_cases=args.reversed)
        out = args.out or hosts_registry.jobs_dir()
        path = hosts_registry.write_job(out / f"{prefix}.set.toml",
                                        toml_set({"id": prefix, "fail": "continue"}, list(found.values())),
                                        args.checkout, found.values())
        print(set_plan(found, prefix, candidate, harness, base, main_side, measure))
        print(f"  set file: {path}")
        if not (args.plan or args.submit):
            print(f"  not checked or submitted: --plan asks fleet where it can run, --submit submits it")
            return 0
        code, said = fleet_call("check", str(path))
        print("  fleet check" + (f" (exit {code})" if code else "") + ":\n    " + "\n    ".join(said.splitlines() or ["-"]))
        if not args.submit:
            # A plan the fleet refuses exits as refused (abba.py run --plan's
            # sibling).
            print(f"not submitted (--plan): fleet submit {path}, or this command with --submit"
                  + ("; fleet check refuses it (above)" if code else ""))
            return 1 if code else 0
        if code != 0:
            print("not submitted: fleet check didn't take the set (above)", file=sys.stderr)
            return 1
        code, said = fleet_call("submit", str(path))
        print(said)
        if code == 0:
            print(f"wait: fleet wait set:{prefix}; then fetch each part (fleet results ID --to DIR) and "
                  f"release-gate.sh verdict {candidate} TIMED_DIR... CHECKS_DIR")
        return 0 if code == 0 else 1
    commit = git_line(args.checkout, "rev-parse", "--verify", "--quiet", f"{args.candidate}^{{commit}}")
    if not commit:
        p.error(f"verdict: {args.candidate} is no commit of {args.checkout}")
    # The policy as the candidate's tree holds it; a tree without the file accepts nothing.
    policy = load_policy(git_line(args.checkout, "show", f"{commit}:{POLICY_FILE}") or "")
    candidate = Candidate(commit, git_line(args.checkout, "rev-parse", f"{commit}^{{tree}}") or "",
                          lambda rev: tree_at(args.checkout, rev))
    # What the candidate's tree requires of its checks: its kits, suites and guards.
    contract = load_contract(*(git_line(args.checkout, "show", f"{commit}:{rel}") for rel in CONTRACT_FILES))
    timed = [json.loads(path.read_text(encoding="utf-8")) for path in args.timed]
    # Each check's result (None: there is none, as when its producer never published) and its step's
    # newest attempt record beside it (attempt_errors()).
    checks, attempts = {}, {}
    for kind, path in (("w3c", args.w3c), ("guards", args.guards)):
        checks[kind] = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else None
        attempts[kind] = newest_attempt(path.parent, kind)
    if not all(isinstance(part, dict) for part in [*timed, *(c for c in checks.values() if c is not None)]):
        p.error("verdict: every part is a JSON object (release-gate.json, w3c.json, guards.json)")
    # The known open faults as the candidate's tree lists them (None: it has no list).
    open_faults = known_faults(git_line(args.checkout, "show", f"{commit}:{KNOWN_FAULTS}"))
    # The stack guard's fleet pass, required where the candidate's own check.sh has the tier.
    stack = stack_evidence(args.checkout, commit, candidate.tree)
    passed, text = release_verdict(timed, checks["w3c"], checks["guards"], candidate, policy, contract, attempts,
                                   [newest_attempt(path.parent, "timed") for path in args.timed], stack,
                                   open_faults, args.full_correctness)
    print(text)
    refused = round_input_errors(rounds_of(timed)) or confirmation_round_errors(rounds_of(timed))
    record = {"candidate": commit, "tree": candidate.tree, "word": {True: "PASSED", None: "UNDECIDED", False: "NOT PASSED"}[passed],
              **({} if refused else verdict_record(timed, policy))}
    for path, content in ((args.out, text), (args.json, json.dumps(record, indent=1) + "\n")):
        if path:
            hosts_registry.evidence_path(path, any(private_report(report) for report in timed),
                                         args.checkout).write_text(content, encoding="utf-8")
    # Undecided is its own exit, never a pass's: nothing else blocks, a timed row is neither confirmed nor bounded.
    return 0 if passed else UNDECIDED_EXIT if passed is None else 1


if __name__ == "__main__":
    sys.exit(main())
