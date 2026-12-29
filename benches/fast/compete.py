"""`fast.py compete`: each case on NRESE and on the comparators it declares, each under
the semantics it names (cases.toml `systems`), so that a case added once runs for NRESE
and for whoever supports it.

Who runs what:
- SPARQL stores and rule reasoners (QLever, Oxigraph, Virtuoso, Jena, RDF4J, Nemo's
  OWL 2 RL encoding, owlrl, and the licensed ones) go through the suite's driver
  (benches/suite, workload `fast`, tier `CASE~SEMANTICS`), beside an NRESE server on the
  same data and semantics: loads, statement counts and the case's queries, a system with
  a result cache with it off, then on after a restart (PROTOCOL.md section 3).
  `closure` loads the closure NRESE exported (perf_lab --export); `plain` the data as it
  is.
- The DL reasoners (HermiT, Openllet, Konclude, ELK) run in the DL kit's image
  (benches/reasoning/dl): consistency for `tableau` cases, classification for the
  `classify-*` ones, taxonomies compared by their canonical hash. Every repetition (`--runs`)
  is a fresh process on each side, as Nemo's below.
- Nemo under `custom` runs the case's Datalog program (rules/*.rls).
- Licensed systems run only with `--licensed` and their licence files; their results stay
  in benches/fast/results/ (git-ignored) and are printed as restricted.

The record says what ran, what it answered and how long each took; it names no winner and, for a
store, gives no ratio: suitekit/versus.py decides those from the same runs. Answer counts must match
NRESE's before a time counts: a differing count is reported as `differs`, never as a time. Every suite run also captures each system's full answers and
classifies them against the reference systems (ANSWER_REFERENCES, in order; the case's own
checks of single answers are the known answers): benches/suite/suitekit/answers.py; a query
whose answer the contract doesn't time (answers.timed: any but ok and the reference's own, so
also unchecked, which no reference answered, missing, which its run recorded no verdict for,
and a name it doesn't know) gives no time either. Beside a DL reasoner or Nemo's program the record
says who checked NRESE's answer (`checked`), and only a checked one has a ratio.
Results:
benches/fast/results/<stamp>/compete.json, and answers.json with one verdict per distinct
query over all the runs.
"""
from __future__ import annotations

import csv
from dataclasses import replace
import datetime
from functools import partial
import hashlib
import json
import os
import re
import statistics
import subprocess
import sys
import time
import tomllib
from pathlib import Path

import fast
from suitekit.answers import UNCHECKED, TimingVerdicts, timed as answer_timed
from suitekit.workloads import FAST_REGIMES, fast_data_name
from suitekit.schema import prompt_view, read_prompt
from suitekit.summary import summarise
from suitekit.versus import NO_COMPARABLE_TIME, answer_verdicts, reasons_when_asked

TOOLBOX = fast.ROOT / ".cache/bench-toolbox"  # tools installed on this machine: their images stay
DL_TIMEOUT_S = 120  # per task of a DL comparison, on both sides, until the answer; a case's own limit where that is longer
BESIDE_S = 300  # and what our own work beside it may take, a reference's (Runner.java, BESIDE_SECONDS) or our tool's writing
# The reference image starts its JVM with -Xmx8g: its container gets that and room around it,
# whatever the case's own cap (below it the kernel kills the JVM before it reports).
DL_MEMORY_GB = 10

SUITE_SYSTEMS = {"qlever", "oxigraph", "virtuoso", "jena", "rdf4j", "nemo", "owlrl", "graphdb", "anzograph"}
DL_SYSTEMS = {"hermit", "openllet", "konclude", "elk"}
NOT_STARTED = "compete can't start it, so it isn't compared"
CONSISTENCY_TOOLS = ("tableau", "endpoint-consistency")  # the DL tools that ask whether an ontology is consistent; the others classify
LICENSED = {name for name, system in tomllib.loads((fast.ROOT / "benches/suite/systems.toml").read_text(encoding="utf-8")).items()
            if system.get("publish") == "permission"}
# A queue job's results directory when it runs as one (the measurement queue before the fleet), else here.
def results_home() -> Path:
    private = fast.hosts.private_session()
    default = fast.hosts.private_home() / "results/fast" if private else fast.HERE / "results"
    return fast.hosts.evidence_path(Path(os.environ.get("QUEUE_RESULTS") or default), private, fast.ROOT)
# The systems whose answers the others are compared with, in order (answers.py): Jena's ARQ
# (the oracle kit's), then the next that answered; never NRESE.
ANSWER_REFERENCES = "jena,oxigraph,virtuoso,qlever"


# How far the stores without reasoning can be given a reasoning case's queries as SPARQL
# (benches/PROTOCOL.md §3): RDFS, OWL 2 QL and property axioms between named individuals
# (sub-properties, inverse, symmetric, transitive, regular chains) as property paths; RL
# and EL only per query (paths are NLogSpace, RL and EL PTime-complete); sameAs and DL not.
REWRITE_BY_SEMANTICS = {"rdfs": "expressible", "rdfs-full": "expressible", "owl2-ql": "expressible",
                        "rdfs-plus": "per-query", "owl-horst": "per-query", "owl2-rl": "per-query",
                        "custom": "per-query", "el": "not-expressible", "dl": "not-expressible"}


def rewrite_class(case: dict) -> str:
    """`expressible`, `per-query` or `not-expressible`: the case's own `rewrite`, else its
    semantics'."""
    return case.get("rewrite") or REWRITE_BY_SEMANTICS.get(case["semantics"], "expressible")


def unsupported_mode(case: dict) -> str | None:
    """What a case measures that the suite's cycle (load, count, queries, clients) doesn't."""
    args = case.get("args", [])
    for flag, what in (("--commits", "a commit series"), ("--shapes", "SHACL validation"),
                       ("--canonicalize", "canonicalisation")):
        if flag in args:
            return what
    return None


def runner(case: dict, system: str, semantics: str, licensed: bool = False) -> tuple[str | None, str]:
    """Which runner a comparator of the case goes to (`suite`, `dl`, `nemo`, `rewritten`), or None and why none does."""
    hang = (case.get("hangs") or {}).get(f"{system}:{semantics}")
    if hang:
        return None, f"hangs: {hang}"  # known to hang: recorded as such, not run again
    if why := (case.get("not_run") or {}).get(f"{system}:{semantics}"):
        return None, why  # the case says why the pair gives no fair measurement yet
    if system not in SUITE_SYSTEMS | DL_SYSTEMS:
        return None, NOT_STARTED
    if system in LICENSED and not licensed:
        return None, "licensed; fast.py compete --licensed"
    if system in DL_SYSTEMS and semantics in ("dl", "el"):
        if case.get("tool") not in (*CONSISTENCY_TOOLS, "classify-el", "classify-horn", "endpoint-classify"):
            return None, "NRESE reports counts there, no answer a reference's could be compared with"
        return "dl", ""
    if semantics == "rewritten":
        return "rewritten", ""
    if system == "nemo" and semantics == "custom":
        return "nemo", ""
    if system in SUITE_SYSTEMS and semantics in FAST_REGIMES:
        mode = unsupported_mode(case)
        return (None, f"{mode} has no suite runner yet") if mode else ("suite", "")
    return None, "no runner for these semantics"


def print_queries(case: dict) -> dict:
    """The case's queries printed by NRESE's OWL 2 QL printer in both forms
    (`ql_print_check`: each printed query run on a store without reasoning and its rows
    compared with NRESE's own under owl2-rl, the counts first). Per query and form: the
    rows, whether they are the same, the status, or why it isn't expressible; the printed
    queries in tmp/fast/printed/CASE."""
    queries = fast.queries_path(case, {})
    files = [fast.data_file(f) for f in [case["data"], *case.get("extra", [])]]
    out = f"/out/printed/{case['name']}"
    code, stdout, err, wall = fast.container(
        "print", max(int(case["cap_gb"]) * 2, 8),
        ["/target/release/examples/ql_print_check", "--queries", queries, "--out", out, *files])
    verdicts: dict[str, dict] = {}
    for line in stdout.splitlines()[1:]:
        fields = line.split()
        if len(fields) < 3:
            continue
        # The name is padded to 10 characters: a longer one runs into the form (`spine-middlepaths`).
        if fields[1] in ("paths", "values"):
            name, form, rest = fields[0], fields[1], fields[2:]
        else:
            form = next((f for f in ("values", "paths") if fields[0].endswith(f)), None)
            if form is None:
                continue
            name, rest = fields[0][:-len(form)], fields[1:]
        entry = verdicts.setdefault(name, {})
        if "not expressible:" in line:
            entry[form] = {"nrese_rows": rest[0], "expressible": False,
                           "why": line.split("not expressible:", 1)[1].strip()[:200]}
        elif len(rest) >= 4:
            entry[form] = {"nrese_rows": rest[0], "printed_rows": rest[1], "same": rest[2] == "yes",
                           "status": rest[3], "expressible": True}
    # It ends with 1 where a printed query answers differently, and then says so; any other end is one before its last query.
    whole = code == 0 or code == 1 and "printed queries answer differently" in err
    return {"verdicts": verdicts, "exit": code, "wall_s": round(wall, 1), "whole": whole,
            "error": "" if whole else (err.strip().splitlines() or ["no word"])[-1][:200]}


def printed_dir(case: dict, form: str, verdicts: dict) -> Path | None:
    """The printed queries of one form whose rows equal NRESE's, as a query directory."""
    source = fast.SCRATCH / "printed" / case["name"]
    target = fast.SCRATCH / "queries" / f"printed-{case['name']}-{form}"
    target.mkdir(parents=True, exist_ok=True)
    for old in target.glob("*.rq"):
        old.unlink()
    kept = 0
    for name, forms in verdicts.items():
        entry = forms.get(form, {})
        printed = source / f"{name}.{form}.rq"
        if entry.get("same") and printed.exists():
            (target / f"{name}.rq").write_text(printed.read_text(encoding="utf-8"), encoding="utf-8")
            kept += 1
    return target if kept else None


def asked(systems: str | None) -> set[str] | None:
    """The comparators `--systems` names, whole or by their system (None: every one); it ends at one compete can't start."""
    names = set(systems.split(",")) if systems else None
    if missing := sorted({name.partition(":")[0] for name in names or ()} - SUITE_SYSTEMS - DL_SYSTEMS):
        sys.exit("\n".join(f"{name}: {NOT_STARTED}" for name in missing))
    return names


def comparators(case: dict, only: set[str] | None) -> list[tuple[str, str]]:
    """The case's pairs of system and semantics; of `only`, those named whole or by their system."""
    out = []
    for entry in case.get("systems", []):
        system, _, semantics = entry.partition(":")
        if only and not {system, entry} & only:
            continue
        out.append((system, semantics))
    return out


def copy_volume_files(case: dict):
    """Files of the dataset volume a case reads, copied into the fast volume (the suite
    mounts one volume)."""
    for spec in [case["data"], *case.get("extra", [])]:
        if spec.startswith("volume:"):
            name = fast_data_name(spec)
            fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.bench_volume()}:/data:ro", "-v", f"{fast.data_volume()}:/fast",
                         "alpine", "sh", "-c", f"test -s /fast/{name} || cp /data/{name} /fast/{name}"])


def export_closure(case: dict) -> str | None:
    """NRESE's closure of the case's data (asserted and inferred), for the stores without
    reasoning; None if it fails."""
    target = f"/fast/{case['name']}.closure.nt"
    found = fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/fast", "alpine", "test", "-s", target])
    if found.returncode == 0:
        return target
    loads = [x for f in [case["data"], *case.get("extra", [])] for x in ("--load", fast.data_file(f))]
    reason = ["--reason", case["semantics"]] if case["semantics"] not in ("none",) else []
    code, _, err, _ = fast.container("export", max(case["cap_gb"], 8),
                                     ["/target/release/examples/perf_lab", *loads, *reason, "--export", target])
    if code != 0:
        print(f"  export of {case['name']}'s closure failed: {err.strip()[-300:]}")
        return None
    return target


def suite_run(case: dict, semantics: str, systems: list[str], runs: int, stamp: str,
              queries: Path | None = None, track: str = "", settings: dict | None = None,
              expect: dict | None = None) -> tuple[list[dict], TimingVerdicts, dict, list[dict], TimingVerdicts]:
    """The suite's driver on tier CASE~SEMANTICS for NRESE and `systems`; its rows (last: the prompt view's, and their answers' verdicts), its
    answer verdicts (answers.json, as answers.TimingVerdicts) and how it ran: its exit code, the
    repetitions asked for and done by each system, and the end of its log where they fall short. A track
    (the case's `tracks`) adds its settings, such as how many queries a store answers at
    once."""
    tier = f"{case['name']}~{semantics}"
    out = results_home() / stamp / (tier.replace("~", "-") + (f"-{track}" if track else ""))
    # In a job that declares its containers every store gets the declared size, whatever is asked for here
    # (adapters.Context.memory): the record and a JVM's heap go by that one.
    declared = fast.ns.declared_memory()
    cap = int(declared.removesuffix("b")) >> 30 if declared else int(fast.capped(max(int(case["cap_gb"]), 8)))
    env = {**fast.ENV, "DOCKER_MEMORY": f"{cap}g",
           "JAVA_HEAP": f"{max(cap - 2, 2)}g", "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "4"),
           "NRESE_MEMORY_CAP_GB": os.environ.get("NRESE_MEMORY_CAP_GB", "8"),
           "CARGO_TARGET_DIR": str(fast.ROOT / "target")}
    if queries:
        env["FAST_QUERIES"] = str(queries)
    if expect:
        # The generator's answers, for the case's checks of single answers (workloads.fast_answers).
        out.parent.mkdir(parents=True, exist_ok=True)
        known = out.with_suffix(".expect.json")
        known.write_text(json.dumps(expect), encoding="utf-8")
        env["FAST_EXPECT"] = str(known)
    env.update(settings or {})
    command = [sys.executable, str(fast.ROOT / "benches/suite/suite.py"), "run",
               "--systems", ",".join(["nrese", *systems]), "--workloads", "fast", "--tier", f"fast={tier}",
               "--runs", str(runs), "--query-runs", "2", "--cache", "off,on", "--skip-build", "--keep",
               "--data", f"volume:{fast.data_volume()}", "--results", str(out), "--query-timeout-s", "120",
               "--timeout-s", "900", "--answers", "full",
               "--answers-reference", ",".join((case.get("expect") or {}).get("answers") or [ANSWER_REFERENCES])]
    print(f"  suite: {tier} on nrese, {', '.join(systems)}", flush=True)
    log = out.with_suffix(".log")
    out.parent.mkdir(parents=True, exist_ok=True)
    with open(fast.hosts.evidence_path(log), "w", encoding="utf-8") as f, fast.quiet_slot(f"compete {tier} {track}".strip()):
        # The slot's token exists only now: the suite's driver labels its containers with it (ns.run_args), and
        # the slot's watcher pauses any of the job's containers without it.
        token = {"NRESE_QUIET_TOKEN": fast.ENV["NRESE_QUIET_TOKEN"]} if fast.ENV.get("NRESE_QUIET_TOKEN") else {}
        code = fast.hosts.launch(subprocess.run, command, stdout=f, stderr=subprocess.STDOUT, environ={**env, **token},
                                 cwd=fast.ROOT).returncode
    path = out / "results.csv"
    rows = list(csv.DictReader(open(path, encoding="utf-8"))) if path.exists() else []
    # A system the suite skipped (its row says why) was never to repeat anything.
    skipped = {r["system"] for r in rows if r["task"] == "load" and r["status"] == "skipped"}
    ran = {"exit": code, "runs_asked": runs, "runs_done": {
        s: len({r["run"] for r in rows if r["system"] == s}) for s in ["nrese", *systems] if s not in skipped}}
    if stopped(ran):
        ran["log_end"] = "\n".join(log.read_text(encoding="utf-8", errors="replace").splitlines()[-20:])
        print(f"  the suite run ended with exit {code}, repetitions done of {runs}: {ran['runs_done']}; see {log}")
    answered, prompt_answered = (answer_verdicts(out, name) if rows else TimingVerdicts() for name in ("answers.json", "prompt-answers.json"))
    # The prompt view is checked by its own answers wherever the plain one has some, or it is left out.
    return rows, answered, ran, read_prompt(out) if bool(answered) == bool(prompt_answered) else [], prompt_answered


def stopped(ran: dict) -> bool:
    """Whether a suite run is not whole: its own failure (a comparator's leaves its exit code 0) or a repetition missing."""
    return ran["exit"] != 0 or any(done != ran["runs_asked"] for done in ran["runs_done"].values())


def remove_kept_images(batch: Path):
    """The images the batch's suite runs built or pulled, kept for one another (--keep: the job runs an image by the ID
    it had at its first use), once the last of them is over. Installed tools stay, as in the suite's own cleanup."""
    if TOOLBOX.exists():
        return
    kept = [image for path in sorted(batch.glob("*/manifest.json"))
            for run in json.loads(path.read_text(encoding="utf-8")).get("invocations", [])
            for image in run.get("cleanup", {}).get("residuals", {}).get("images", [])]
    for image in dict.fromkeys(kept):
        fast.docker(["image", "rm", image])


def summarise_suite(rows: list[dict], answered: TimingVerdicts | None = None) -> dict[str, dict]:
    """Per system: load (with reasoning), statements, per-query median ms, rows, answer verdict
    (ANSWERED, from suite_run), status. With its result cache on, a system is its own entry
    (`qlever (cache on)`)."""
    # Completed client counts measure throughput, not equal query answers.
    pairs = summarise([r for r in rows if not (r["task"] == "query" and r["item"].startswith("clients-"))])
    out, judged = {}, answered or TimingVerdicts()
    for r in rows:
        system = r["system"] + (" (cache on)" if r.get("cache") == "on" else "")
        s = out.setdefault(system, {"queries": {}, "status": "ok", "notes": [], "publish": r["publish"]})
        s["_pair"] = pairs.get((r["workload"], r["tier"], r["system"]))
        # A count of everything the case leaves out (SKIP_COUNT) is no failure of the system's.
        if r["status"] not in ("ok", "") and (r["task"], r["status"]) != ("count", "skipped"):
            s["status"] = r["status"] if s["status"] == "ok" else s["status"]
            if r.get("note"):
                s["notes"].append(f"{r['task']} {r['item']}: {r['note']}")
        if r["task"] == "load" and r["ms"] and r["status"] == "ok":
            s.setdefault("loads", []).append({"run": r["run"], "ms": float(r["ms"]), "note": r.get("note") or ""})
            s["load_ms"] = statistics.median(load["ms"] for load in s["loads"])
            s["load_peak_mib"] = float(r["peak_mib"]) if r["peak_mib"] else None
        if r["task"] == "reason" and r["ms"]:
            s["reason_ms"] = float(r["ms"])
        if r["task"] == "count" and r["rows"]:
            s["statements"] = int(r["rows"])
        if r["task"] == "query" and r["item"].startswith("clients-"):
            if r["ms"]:
                s.setdefault("clients", {})[r["item"]] = {"p99_ms": float(r["ms"]), "completed": r["rows"],
                                                           "note": r.get("note", "")}
            continue
        # Rows count even without a time: a closure-only system's answers (Nemo's, answered
        # by Oxigraph over its closure) are compared, though not timed.
        if r["task"] == "query" and r["repeat"] not in ("0", ""):
            asked = r["workload"], r["tier"], r["regime"], r["item"], r["system"]
            q = s["queries"].setdefault(r["item"], {"ms": [], "rows": r["rows"], "executions": [], "answer": judged.of(*asked),
                                                     "types": judged.types(*asked)})
            q["executions"].append((r["run"], r["repeat"]))
            q["_cache"] = r.get("cache") or "-"
            if r["ms"]:
                q["ms"].append(float(r["ms"]))
    for s in out.values():
        pair = s.pop("_pair")
        # Publication restrictions are independent of answer completeness.
        s["complete"] = (pair is not None and replace(pair, publish="free").outcome()["outcome"] == "ok"
                         and s["status"] == "ok")
        s["regime"] = pair.regime if pair else None
        for name, q in s["queries"].items():
            item = pair.items[q.pop("_cache")][name]
            estimate = item.estimate()
            q["executions"].sort()
            q["complete"] = (item.complete and name not in pair.disputed and len(item.answers) == 1
                             and {f":{run}" for run, _ in q["executions"]} == set(pair.ok_runs()))
            q["median_ms"] = estimate[0] if estimate else None
            q["noise"] = estimate[1] if estimate else None
            q["problems"] = "disputed" if name in pair.disputed else item.problems()
            del q["ms"]
    return out


def with_prompt(found: dict[str, dict], rows: list[dict], prompt: list[dict], answered: TimingVerdicts | None = None,
                ran: dict | None = None) -> dict[str, dict]:
    """`verdicts` (a plain client's times), and beside each the times of the client that acknowledges at once, by its own
    answers' verdicts (`answered`), where both sides have that view."""
    both = {r["system"] for r in prompt}
    summary = summarise_suite(prompt_view([r for r in rows if r["system"] in both], prompt), answered)
    for system, v in verdicts(summary, ran).items():
        found[system] |= {"prompt_their_query_ms": v["their_query_ms"], "prompt_nrese_query_ms": v["nrese_query_ms"],
                          "prompt_answers": v["answers"], "prompt_clients": {
                              who: summary[who].get("clients", {}) for who in (system, "nrese (cache on)" if system.endswith("(cache on)") else "nrese")}}
    return found


def load_holds(side: dict) -> str:
    """What a side's load time holds, as its adapter says it; a repetition whose step after the load failed first."""
    notes = [load["note"].partition("; docker stats")[0] for load in side.get("loads", [])]
    return next((note for note in notes if "FAILED" in note), notes[-1] if notes else "")


def verdicts(summary: dict[str, dict], ran: dict | None = None) -> dict[str, dict]:
    """Per system beside NRESE (in the same cache mode): whether the answers match, what is missing, and the times
    of both. The queries' sums stand only where every answer is there, checked and alike on both sides."""
    out = {}
    for system, s in summary.items():
        nrese = summary.get("nrese (cache on)" if system.endswith("(cache on)") else "nrese")
        if system.startswith("nrese") or nrese is None:
            continue
        shared = [q for q in s["queries"] if q in nrese["queries"]]
        differ = [q for q in shared if str(s["queries"][q]["rows"]) != str(nrese["queries"][q]["rows"])]
        # The same count isn't the same answer: no time from one the contract doesn't time.
        untimed = {q: [f"{side['queries'][q]['answer']} ({who})" for who, side in (("nrese", nrese), (system, s))
                       if not answer_timed(side["queries"][q].get("answer"))] for q in shared if q not in differ}
        untimed = {q: why for q, why in untimed.items() if why}
        same = [q for q in shared if q not in differ and q not in untimed and s["queries"][q].get("complete", False)
                and nrese["queries"][q].get("complete", False)
                and s["queries"][q]["executions"] == nrese["queries"][q]["executions"]]
        eligible = (s.get("complete", False) and nrese.get("complete", False)
                    and s.get("regime") == nrese.get("regime")
                    and set(same) == set(s["queries"]) == set(nrese["queries"]))
        timed = [q for q in same if s["queries"][q]["median_ms"] is not None and nrese["queries"][q]["median_ms"] is not None]
        theirs = sum(s["queries"][q]["median_ms"] for q in timed)
        ours = sum(nrese["queries"][q]["median_ms"] for q in timed)
        answers = "differ: " + ",".join(differ) if differ else ("match" if same else "none compared")
        if untimed:
            answers += "; not timed: " + "; ".join(f"{q} {', '.join(why)}" for q, why in untimed.items())
        if types := sorted({f"{q_['types']} ({who})" for who, side in (("nrese", nrese), (system, s))
                            for q_ in side["queries"].values() if q_.get("types")}):
            answers += "; " + ", ".join(types)
        alone = [q for q, ours_ in nrese["queries"].items() if q not in shared and ours_.get("answer") == UNCHECKED]
        if alone:
            answers += f"; NRESE's {UNCHECKED}, no reference answered: {','.join(alone)}"
        if s.get("regime") == "none" and None not in (counts := (s.get("statements"), nrese.get("statements"))) and counts[0] != counts[1]:
            eligible = False
            answers += f"; statements: {counts[0]} against NRESE's {counts[1]}"
        done = (ran or {}).get("runs_done", {})
        short = {who: done[who] for who in ("nrese", system.removesuffix(" (cache on)"))
                 if who in done and done[who] != ran["runs_asked"]}
        if short:
            eligible = False
            answers += "; repetitions: " + ", ".join(f"{n} of {ran['runs_asked']} ({who})" for who, n in short.items())
        if (ran or {}).get("exit"):  # it may have ended before its answers were written
            eligible = False
            answers += f"; the suite run ended with exit {ran['exit']}"
        if not eligible:
            answers += "; incomplete, disputed or incompatible comparison"
        why = NO_COMPARABLE_TIME if reasons_when_asked(system, s.get("regime") or "") else ""
        summed = eligible and bool(timed) and len(timed) == len(same) and not why
        v = {"status": s["status"], "answers": answers, "queries_compared": len(same),
             "their_query_ms": round(theirs, 2) if summed else None, "nrese_query_ms": round(ours, 2) if summed else None,
             "load_ms": s.get("load_ms"), "load_holds": load_holds(s),
             "nrese_load_ms": nrese.get("load_ms"), "nrese_load_holds": load_holds(nrese),
             "statements": s.get("statements"), "nrese_statements": nrese.get("statements"),
             "publish": s["publish"], "notes": s["notes"][:3], **({"why": why} if why else {})}
        out[system] = v
    return out


# What a time of each route covers, on both sides (the record states it).
DL_SPAN = ("from reading the file to the reasoner's answer; for NRESE's classifiers the sum of their phases between the two; at NRESE's endpoint "
           "the load, which decides a consistency, and for a classification the request after it, its answer in JSON included. Outside every "
           "time: a server's and a JVM's start, and our reading and writing of a reference's result. Outside Konclude's alone: OWL API's reading "
           "of the RDF into axioms and their conversion to its syntax (`beside`), which HermiT, Openllet, ELK and NRESE do inside theirs. Inside "
           "Konclude's alone: the start of its process (`start_ms`: its whole time on an ontology of one class) and the writing of its "
           "hierarchy. The limit holds for the same span, but for NRESE's endpoint, whose limit also holds its server's start")
START = "el classes=1 roles=3"  # that ontology, by the generator
RULES_SPAN = "the rules alone, as each engine reports them: loading and process start left out"


# The checks of a case's one answer: a DL case's consistency, the closure's pairs of the rules case.
ANSWERS = ("answer", "q.paths.value")


def once(case: dict) -> dict:
    """The case measured once per process: a comparison's repetitions are fresh processes on both sides, and repeats
    inside one would warm NRESE alone. A second file (`data_alt`) stays out with its check: a reference reads one. A
    classification's taxonomy is judged against this comparison's own references, so it needs no reference file from an
    earlier one."""
    args = list(case.get("args", []))
    if "--reason-runs" in args:
        args[args.index("--reason-runs") + 1] = "1"
    check = {path: want for path, want in case.get("check", {}).items() if not path.startswith("alt.")}
    case = {**{k: v for k, v in case.items() if k != "data_alt"}, "args": args, "check": check, "repeat": 1, "processes": 1}
    if case.get("reference"):
        del case["reference"]
        case["check"] = {path: want for path, want in case.get("check", {}).items() if path != "taxonomy_equal"}
    return case


def repeated(sides: dict, runs: int) -> dict[str, list[dict]]:
    """Each side's readings over `runs` repetitions, interleaved, each round's order rotated by one (PROTOCOL.md
    section 4). A side is a function of the repetition's number that runs one fresh process."""
    names, out = list(sides), {name: [] for name in sides}
    for run in range(runs):
        turn = run % len(names)
        for name in names[turn:] + names[:turn]:
            out[name].append(sides[name](run + 1))
    return out


def settled(runs: list[dict]) -> dict:
    """A side's readings as one: the median time only where every repetition gave the same answer; all of them in
    `runs`. A reading: `status`, `answer` (None: it gave none), `ms`, `detail`."""
    ends = list(dict.fromkeys((r["status"], r["answer"]) for r in runs))
    status, answer = ends[0] if len(ends) == 1 else (
        "varies: " + ", ".join(status + (f" {answer}" if answer else "") for status, answer in ends), None)
    times = [r["ms"] for r in runs]
    return {"status": status, "answer": answer,
            "ms": statistics.median(times) if answer is not None and None not in times else None,
            "detail": next((r["detail"] for r in runs if r["detail"]), ""), "runs": runs}


def stated(case: dict, nrese: dict, others: dict[str, dict]) -> str:
    """Who checked NRESE's answer: the generator's known answer, the references that gave the same one, or nobody
    (`unchecked`). Each comparator is told how its answer compares (`answers`) and, only where NRESE's is checked and
    its own is alike, NRESE's time over its (`ratio`: the medians of the repetitions in `runs`)."""
    alike = [name for name, other in others.items() if other["answer"] is not None and other["answer"] == nrese["answer"]]
    differ = [name for name, other in others.items() if None not in (other["answer"], nrese["answer"]) and name not in alike]
    # A literal in a case's check may be NRESE's own pinned answer; only the generator's (`expect.`) is known.
    known = nrese["ms"] is not None and any(path in ANSWERS and str(want).startswith("expect.")
                                            for path, want in case.get("check", {}).items())
    if nrese["status"] == "wrong":
        checked = "wrong against the case's check"
    elif nrese["ms"] is None:
        checked = f"NRESE gave no answer ({nrese['status']})"
    elif differ and not known:
        checked = "disputed: differs from " + ", ".join(differ)  # no majority vote: a person settles it
    elif known or alike:
        checked = "by " + ", ".join([*(["the generator's known answer"] if known else []), *alike])
    else:
        checked = UNCHECKED
    for name, other in others.items():
        other["answers"] = ("alike" if name in alike else "differs" if name in differ else
                            f"none ({other['status']})" if other["answer"] is None else "not compared")
        if checked.startswith("by ") and name in alike and other["ms"]:
            other["ratio"] = round(nrese["ms"] / other["ms"], 3)
    return checked


def nrese_reading(case: dict, run: int) -> dict:
    """NRESE's own reading of the case, one fresh process of the fast suite's (perf lab or DL tool). A classifier writes its
    result after its answer and has room for that; every tool's answer is held against the case's limit."""
    limit = case.get("timeout_s")
    room = BESIDE_S if limit and case.get("tool") in ("classify-el", "classify-horn") else 0
    try:
        record = fast.run_case(once({**case, "timeout_s": limit + room} if room else case), "compete", run)
    except fast.OldAnswers as error:  # this case's alone: the comparison goes on
        return {"status": "failed", "answer": None, "ms": None, "detail": str(error)}
    result = record.get("result", {})
    check = next((c for c in record.get("checks", []) if c["path"] in ANSWERS), {})
    answer = next((a for a in (check.get("got"), result.get("answer"), result.get("hash"), result.get("subsumptions")) if a is not None), None)
    right = record["status"] in ("ok", "off-route")  # off its route, an answer is still right and its time its own
    ms = record.get("metric")
    # From the file to the answer, as a reference's: what the case's own time leaves out of that, or counts after it.
    apart, sign = {"endpoint-classify": ("load_ms", 1), "classify-horn": ("read", 1), "classify-el": ("write", -1)}.get(case.get("tool"), ("", 0))
    if sign and ms is not None:
        ms += sign * result[apart]
    if limit and right and ms is not None and ms > limit * 1000:
        return {"status": "timeout", "answer": None, "ms": None, "detail": f"answered after {ms / 1000:.1f} s, past its {limit} s"}
    return {"status": record["status"], "answer": str(answer) if answer is not None and (right or record["status"] == "wrong") else None,
            "ms": ms if right else None, "detail": "; ".join(record.get("notes", []))}


def comparator(what: str, argv: list[str], timeout: float, memory_gb: int, name: str) -> subprocess.CompletedProcess | None:
    """One container of a comparator's in the quiet slot, under the given memory and the run's CPUs; None past
    `timeout`, removed."""
    with fast.quiet_slot(what):
        try:
            return fast.docker([*fast.run_args(name, f"{memory_gb}g", fast.cpus()), "--rm",
                                "-v", f"{fast.host_path(fast.SCRATCH)}:/out", *argv], timeout=timeout)
        except subprocess.TimeoutExpired:
            fast.docker(["rm", "-f", name])
            return None


def dl_reading(case: dict, system: str, task: str, work: str, run: int) -> dict:
    """One reference reasoner on the case's ontology in a JVM of its own (the DL kit's image)."""
    # The ontology as the fast suite's volume holds it, mounted at /work here.
    file = fast.data_file(case["data"]).removeprefix("/fast/")
    fast.SCRATCH.mkdir(parents=True, exist_ok=True)
    manifest, results = (fast.SCRATCH / f"{work}.{part}.tsv" for part in ("manifest", "results"))
    results.unlink(missing_ok=True)
    manifest.write_text(f"{case['name']}\t{system}\t{task}\t/work/{file}\n", encoding="utf-8", newline="\n")
    done = comparator(f"compete {case['name']} {system}",
                      ["-v", f"{fast.data_volume()}:/work", fast.pinned(fast.dl_image()), "batch", f"/out/{manifest.name}",
                       f"/out/{results.name}", f"/work/{work}-tax", str(case["timeout_s"])], case["timeout_s"] + BESIDE_S + 300, DL_MEMORY_GB, work)
    # Its one row: id, reasoner, task, status, ms, detail, what lies beside its clock (Runner.java); none when it was
    # stopped before it answered.
    row = results.read_text(encoding="utf-8").rstrip("\n").split("\t") if results.exists() else []
    if len(row) >= 5:
        status, ms, detail = row[3], float(row[4]), row[5] if len(row) > 5 else ""
    elif done is None:
        status, ms, detail = "failed", None, "the runner wrote no row past both its limits"
    elif done.returncode == 137:
        status, ms, detail = "memory-limit", None, f"killed at {DL_MEMORY_GB} GB"
    else:
        status, ms, detail = "failed", None, f"exit {done.returncode}: {(done.stderr or done.stdout).strip()}"
    # A classification's answer is its taxonomy's hash, the row's detail.
    answer = detail if status == "classified" else status if status in ("consistent", "inconsistent") else None
    return {"status": status, "answer": answer, "ms": ms if answer else None, "detail": detail, "beside": row[6] if len(row) > 6 else ""}


def dl_run(case: dict, systems: list[str], runs: int) -> dict:
    """The DL kit's reference reasoners and NRESE on the case's ontology, all under the same memory, CPUs
    (DOCKER_CPUS) and time limit."""
    case = {**case, "cap_gb": max(int(case["cap_gb"]), DL_MEMORY_GB), "timeout_s": max(case.get("timeout_s") or 0, DL_TIMEOUT_S)}
    task = "consistency" if case.get("tool", "") in CONSISTENCY_TOOLS else "classify"
    # Its files in the shared fast volume: this job's own (another may run the case too).
    work = f"{fast.ns.name('dl', fast.ROOT)}-{case['name']}"
    started = time.monotonic()
    readings = repeated({"nrese": partial(nrese_reading, case),
                         **{s: partial(dl_reading, case, s, task, work) for s in systems}}, runs)
    nrese, results = settled(readings.pop("nrese")), {name: settled(found) for name, found in readings.items()}
    if "konclude" in results:
        fast.ensure_data(START)
        results["konclude"]["start_ms"] = dl_reading({**case, "name": f"{case['name']}-start", "data": START}, "konclude", task, work, 1)["ms"]
    out = {"data": case["data"], "results": results, "wall_s": round(time.monotonic() - started, 1), "span": DL_SPAN,
           "limit_s": case["timeout_s"], "nrese_ms": nrese["ms"], "nrese_status": nrese["status"], "nrese_runs": nrese["runs"],
           "nrese_answer": nrese["answer"] if task == "consistency" else None,
           "nrese_hash": nrese["answer"] if task == "classify" else None}
    if task == "classify":
        for found in results.values():
            found["taxonomy"] = found["answer"]
        out["nrese_taxonomy"] = nrese_taxonomy(case, work, results) if nrese["answer"] else None
        # Comparable only over a reference's signature; where none classified, a reference that called the ontology
        # inconsistent still disagrees with a classification.
        classified = any(found["status"] == "classified" for found in results.values())
        nrese["answer"] = out["nrese_taxonomy"] if classified else nrese["answer"] and "classified"
        # A reference taxonomy for the fast run's check (`reference` in cases.toml): ELK's
        # for EL cases, else the first reasoner's that classified.
        keep = next((r for r in ("elk", "konclude", "hermit", "openllet") if results.get(r, {}).get("status") == "classified"), None)
        if keep and case.get("reference"):
            fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "sh", "-c",
                         f"mkdir -p /work/ref && cp /work/{work}-tax/{case['name']}.{keep}.tax "
                         f"/work/{case['reference'].removeprefix('/fast/')}"])
    out["checked"] = stated(case, nrese, results)
    return out


def nrese_taxonomy(case: dict, work: str, results: dict) -> str | None:
    """NRESE's closure (the fast run's `--out`) as the canonical taxonomy over a reference
    run's signature (benches/reasoning/dl/canonical.py): its SHA-256, which equals a
    reference's when the taxonomies are the same."""
    sys.path.insert(0, str(fast.ROOT / "benches" / "reasoning" / "dl"))
    import canonical
    closure = fast.SCRATCH / f"{case['name']}.tsv"
    reference = next((r for r, v in results.items() if v.get("status") == "classified"), None)
    if reference is None or not closure.exists():
        return None
    tax = fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "cat",
                       f"/work/{work}-tax/{case['name']}.{reference}.tax"])
    if tax.returncode != 0:
        return None
    signature_file = fast.SCRATCH / f"{case['name']}.{reference}.tax"
    signature_file.write_text(tax.stdout, encoding="utf-8")
    pairs = [tuple(line.rstrip("\n").split("\t")[:2]) for line in open(closure, encoding="utf-8") if "\t" in line]
    text = canonical.canonical(canonical.signature(signature_file), pairs)
    return hashlib.sha256(text.encode()).hexdigest()


def nemo_reading(case: dict, run: int) -> dict:
    """Nemo once on the case's Datalog program (rules/<name>.rls, the same rules as the N3)."""
    rules = fast.HERE / "rules" / "tc.rls"
    data = fast.data_file(case["data"])
    script = (f"mkdir -p /tmp/in /tmp/nemo && cp {data} /tmp/in/input.nt && "
              "nmo -I /tmp/in -D /tmp/nemo -o --report short /rules/tc.rls 2>&1 && wc -l < /tmp/nemo/path.csv")
    done = comparator(f"compete {case['name']} nemo",
                      ["-v", f"{fast.data_volume()}:/fast", "-v", f"{rules.parent.as_posix()}:/rules:ro", "--entrypoint", "sh",
                       fast.pinned(fast.hosts.image("nrese-bench/nemo")), "-c", script], 900, case["cap_gb"],
                      f"{fast.ns.name('nemo', fast.ROOT)}-{case['name']}")
    if done is None:
        return {"status": "timeout", "answer": None, "ms": None, "detail": ""}
    if done.returncode != 0:
        return {"status": "failed", "answer": None, "ms": None,
                "detail": f"exit {done.returncode}: {(done.stdout + done.stderr).strip()}"}
    reasoning = re.search(r"Reasoning: +(\d+)ms", done.stdout)
    pairs = done.stdout.strip().splitlines()[-1]
    return {"status": "ok", "answer": pairs if pairs.isdigit() else None,
            "ms": float(reasoning.group(1)) if reasoning else None, "detail": ""}


def nemo_run(case: dict, runs: int) -> dict:
    """Nemo and NRESE on the case's rules, under the case's memory."""
    readings = repeated({"nrese": partial(nrese_reading, case), "nemo": partial(nemo_reading, case)}, runs)
    nrese, nemo = settled(readings["nrese"]), settled(readings["nemo"])
    checked = stated(case, nrese, {"nemo": nemo})
    return {"checked": checked, "answers": nemo["answers"], **({"ratio": nemo["ratio"]} if "ratio" in nemo else {}),
            "status": nemo["status"], "reason_ms": nemo["ms"], "pairs": nemo["answer"], "detail": nemo["detail"],
            "runs": nemo["runs"], "span": RULES_SPAN, "nrese_status": nrese["status"], "nrese_reason_ms": nrese["ms"],
            "nrese_pairs": nrese["answer"], "nrese_runs": nrese["runs"]}


def timed_build() -> dict:
    """The NRESE build being timed: the revision a job names (NRESE_FAST_REVISION, beside its NRESE_TARGET_VOLUME) and
    its tree. Where nobody names one, the record says so: the harness's own revision may be another."""
    commit = os.environ.get("NRESE_FAST_REVISION")
    if not commit:
        return {"commit": "revision not given", "tree": ""}
    tree = fast.hosts.launch(subprocess.run, ["git", "-C", str(fast.ROOT), "rev-parse", "--verify", f"{commit}^{{tree}}"],
                             capture_output=True, text=True)
    return {"commit": commit, "tree": tree.stdout.strip() if tree.returncode == 0 else ""}


@fast.hosts.run_snapshot
def compete(args) -> int:
    cases = fast.select(fast.load_cases(), args)
    only = asked(args.systems)
    stamp = datetime.datetime.now().strftime("%Y-%m-%d-%H%M")
    report = {"started": stamp, "git": fast.manifest.git(fast.ROOT), "nrese": timed_build(), "cores": os.environ.get("NRESE_STEP_CORES", ""), "cases": {}}
    licensed = getattr(args, "licensed", False)
    batch = fast.hosts.evidence_path(results_home() / stamp, fast.hosts.private_session(), fast.ROOT)
    report_path = fast.hosts.evidence_path(batch / "compete.json", fast.hosts.private_session(), fast.ROOT)
    batch.mkdir(parents=True, exist_ok=True)
    fast.SLOT_LOG = fast.hosts.evidence_path(batch / "watch.jsonl", fast.hosts.private_session(), fast.ROOT)

    def save():
        fast.hosts.evidence_path(report_path).write_text(json.dumps(report, indent=1), encoding="utf-8")

    # Every image the comparisons' containers run, pinned before the first one (fast.pin_images);
    # the suite's systems are pinned by the suite's own run.
    wanted, programs = [fast.rust_image()], set(fast.programs(cases))
    for case in cases:
        for system, semantics in comparators(case, only):
            of, _ = runner(case, system, semantics, licensed)
            if of in ("suite", "rewritten") and not args.counts_only:  # NRESE's server beside the stores
                programs.add("release/nrese-server")
            if of == "rewritten":  # the printer of the rewritten queries
                programs.add("release/examples/ql_print_check")
            if system in DL_SYSTEMS and semantics in ("dl", "el") and not args.counts_only:
                wanted.append(fast.dl_image())
            elif system == "nemo" and semantics == "custom" and not args.counts_only:
                wanted.append(fast.hosts.image("nrese-bench/nemo"))
    fast.pin_images(wanted, programs)

    # Suite jobs: one per case and semantics, over all its systems.
    jobs: dict[tuple, tuple[dict, set]] = {}
    expects: dict[str, dict] = {}
    for case in cases:
        entries = comparators(case, only)
        if not entries:
            continue
        print(f"\n{case['name']} ({case['semantics']})", flush=True)
        expects[case["name"]] = fast.ensure_data(case["data"])
        result = report["cases"].setdefault(case["name"], {"semantics": case["semantics"], "comparisons": {},
                                                            "no_runner": []})
        dl: list[str] = []
        rewritten: list[str] = []
        for system, semantics in entries:
            of, why = runner(case, system, semantics, licensed)
            if of is None:
                result["no_runner"].append(f"{system}:{semantics} ({why})")
            elif of == "dl":
                if not args.counts_only:
                    dl.append(system)
            elif of == "rewritten":
                # The case's queries as NRESE's OWL 2 QL rewriter prints them (headline:
                # property paths; secondary: VALUES lists of the hierarchy NRESE computed),
                # never written by hand; NRESE runs the path form with reasoning off too.
                verdict = rewrite_class(case)
                if verdict == "not-expressible":
                    result["comparisons"][f"{system}:rewritten"] = {
                        "status": "not expressible",
                        "why": "needs sameAs, DL or recursive RL/EL rules: reasoning in the store wins here"}
                elif not case.get("queries") or case["queries"].startswith("@"):
                    result["no_runner"].append(f"{system}:rewritten (no query set)")
                else:
                    rewritten.append(system)
            elif of == "nemo":
                if not args.counts_only:
                    result["comparisons"]["nemo:custom"] = nemo_run(case, args.runs)
            elif not args.counts_only:
                jobs.setdefault((case["name"], semantics), (case, set()))[1].add(system)
        if dl:
            result["comparisons"]["dl"] = dl_run(case, dl, args.runs)
        if rewritten:
            # Counts first: the printer's queries answer as NRESE does before any store runs them.
            printed = print_queries(case)
            result["printer"] = printed
            fast_counts = {form: sum(1 for f in printed["verdicts"].values() if f.get(form, {}).get("same"))
                           for form in ("paths", "values")}
            not_expressible = sum(1 for f in printed["verdicts"].values() if not f.get("paths", {}).get("expressible", True))
            print(f"  printer: {len(printed['verdicts'])} queries; same rows as NRESE: paths {fast_counts['paths']}, "
                  f"values {fast_counts['values']}; not expressible: {not_expressible}")
            if not printed["whole"]:
                result["no_runner"].append(f"rewritten: NRESE's printer failed, exit {printed['exit']}: {printed['error']}")
            for form in () if args.counts_only or not printed["whole"] else ("paths", "values"):
                directory = printed_dir(case, form, printed["verdicts"])
                if directory is None:
                    result["no_runner"].append(f"rewritten-{form}: no printed query with NRESE's rows")
                    continue
                copy_volume_files(case)
                rows, answered, ran, prompt, prompt_answered = suite_run(case, "plain", rewritten, args.runs, stamp, directory, f"rewritten-{form}",
                                                expect=expects.get(case["name"]))
                summary = summarise_suite(rows, answered)
                result["comparisons"][f"rewritten-{form}"] = {"run": ran, "summary": summary,
                                                               "verdicts": with_prompt(verdicts(summary, ran), rows, prompt, prompt_answered, ran)}
        print_case(case["name"], result)
        save()
    for (name, semantics), (case, systems) in jobs.items():
        copy_volume_files(case)
        if semantics == "closure" and export_closure(case) is None:
            report["cases"][name]["no_runner"].append("closure: NRESE's export failed")
            continue
        queries = fast.cache_log() if case.get("queries") == "@cache-log" else None
        # A case's tracks (defaults, best configuration) each run with their own settings.
        for track, settings in (case.get("tracks") or {"": {}}).items():
            rows, answered, ran, prompt, prompt_answered = suite_run(
                case, semantics, sorted(systems), args.runs, stamp, queries, track,
                {k: str(v) for k, v in {**case.get("settings", {}), **settings}.items()}, expect=expects.get(name))
            summary = summarise_suite(rows, answered)
            label = f"{semantics}@{track}" if track else semantics
            found = {"run": ran, "summary": summary,
                     "verdicts": with_prompt(verdicts(summary, ran), rows, prompt, prompt_answered, ran)}
            report["cases"][name]["comparisons"][label] = found
            print(f"\n{name} ({label})")
            print_case(name, {"comparisons": {label: found}, "no_runner": []})
        save()
    save()
    remove_kept_images(batch)
    runs = sorted(batch.glob("*/answers.json"))
    if runs:
        # One verdict per distinct query over every run of this batch (restricted systems left out).
        from suitekit import answers
        print()
        answers.main([*map(str, runs), "--write", str(batch / "answers.json")])
    shown = batch.relative_to(fast.ROOT).as_posix() if batch.is_relative_to(fast.ROOT) else batch.as_posix()
    print(f"\nresults: {shown}/compete.json")
    print(f"record: python benches/suite/suite.py ledger {shown}"
          " (then standings --write)")
    # Every reason is in the record by now; a run of ours that stopped still fails the job.
    broken = [f"{case} ({label})" for case, r in report["cases"].items() for label, c in r["comparisons"].items()
              if "run" in c and stopped(c["run"])]
    if broken:
        print(f"suite runs not whole: {', '.join(broken)}")
    # So does one that ended otherwise than right (off its route it still is) or as its case declares.
    outcomes = {c["name"]: c.get("outcome", "ok") for c in cases}
    failed = {case: f"{r['status']} {r['detail']}" for case, found in report["cases"].items() for c in found["comparisons"].values()
              for r in c.get("nrese_runs", []) if r["status"] not in ("ok", "off-route", outcomes[case])}
    failed |= {case: why for case, found in report["cases"].items() for why in found["no_runner"] if "NRESE's" in why and " failed" in why}
    for case, why in failed.items():
        print(f"NRESE's own run failed: {case}: {why}")
    return 1 if broken or failed else 0


def print_case(name: str, result: dict):
    for semantics, comparison in result["comparisons"].items():
        if semantics == "dl":
            r = comparison
            print(f"  DL: NRESE {r['nrese_status']} {r['nrese_ms']} ms; its answer checked: {r['checked']}")
            for reasoner, v in r["results"].items():
                print(f"    {reasoner:<9} {v['status']:<13} {v['ms']} ms  answers {v['answers']}, NRESE / it {v.get('ratio', '-')}")
            continue
        if semantics == "nemo:custom":
            r = comparison
            print(f"  nemo (custom rules): {r['status']} {r['reason_ms']} ms, answers {r['answers']}; NRESE {r['nrese_status']} "
                  f"{r['nrese_reason_ms']} ms, checked: {r['checked']}; NRESE / it {r.get('ratio', '-')}")
            continue
        if semantics.endswith(":rewritten"):
            print(f"  rewritten  {semantics.split(':')[0]:<9} {comparison['status']}: {comparison['why']}")
            continue
        for system, v in comparison["verdicts"].items():
            restricted = " (restricted: stays local)" if v["publish"] != "free" else ""
            print(f"  {semantics:<10} {system:<9} {v['status']:<8} answers {v['answers']:<10} "
                  f"queries {v['their_query_ms']} ms, NRESE's {v['nrese_query_ms']} (plain client), "
                  f"{v.get('prompt_their_query_ms', 'not measured')} ms, NRESE's {v.get('prompt_nrese_query_ms', 'not measured')} "
                  f"(acknowledging at once, answers {v.get('prompt_answers', 'not checked')}); "
                  f"load {v['load_ms']} ms ({v['load_holds']}), NRESE's {v['nrese_load_ms']} ({v['nrese_load_holds']})"
                  + (f"; no verdict: {v['why']}" if "why" in v else "") + restricted)
    for missing in result["no_runner"]:
        print(f"  no runner: {missing}")
