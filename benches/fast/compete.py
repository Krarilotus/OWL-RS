"""`fast.py compete`: each case on NRESE and on the comparators it declares, each under
the semantics it names (cases.toml `systems`), so that a case added once runs for NRESE
and for whoever supports it.

Who runs what:
- SPARQL stores and rule reasoners (QLever, Oxigraph, Virtuoso, Jena, RDF4J, Nemo's
  OWL 2 RL encoding, owlrl, and the licensed ones) go through the suite's driver
  (benches/suite, workload `fast`, tier `CASE~SEMANTICS`), beside an NRESE server on the
  same data and semantics: loads, statement counts and the case's queries, cache off.
  `closure` loads the closure NRESE exported (perf_lab --export); `plain` the data as it
  is.
- The DL reasoners (HermiT, Openllet, Konclude, ELK) run in the DL kit's image
  (benches/reasoning/dl): consistency for `tableau` cases, classification for the
  `classify-*` ones, taxonomies compared by their canonical hash.
- Nemo under `custom` runs the case's Datalog program (rules/*.rls).
- Licensed systems run only with `--licensed` and their licence files; their results stay
  in benches/fast/results/ (git-ignored) and are printed as restricted.

Answer counts must match NRESE's before a time counts: a differing count is reported as
`differs`, never as a time. Every suite run also captures each system's full answers and
classifies them against the reference systems (ANSWER_REFERENCES, in order; the case's own
checks of single answers are the known answers): benches/suite/suitekit/answers.py; a query
whose answer the contract doesn't time (answers.timed: any but ok and the reference's own, so
also unchecked, which no reference answered, missing, which its run recorded no verdict for,
and a name it doesn't know) gives no time either.
Results:
benches/fast/results/<stamp>/compete.json, and answers.json with one verdict per distinct
query over all the runs.
"""
from __future__ import annotations

import csv
from dataclasses import replace
import datetime
import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path

import fast
from suitekit.answers import TimingVerdicts, timed as answer_timed
from suitekit.workloads import FAST_REGIMES, fast_data_name
from suitekit.summary import summarise
from suitekit.versus import answer_verdicts

DL_TIMEOUT_S = 120  # per reference reasoner and task in the comparisons
# The reference image starts its JVM with -Xmx8g: its container gets that and room around it,
# whatever the case's own cap (below it the kernel kills the JVM before it reports).
DL_MEMORY_GB = 10

SUITE_SYSTEMS = {"qlever", "oxigraph", "virtuoso", "jena", "rdf4j", "nemo", "owlrl",
                 "graphdb", "rdfox", "anzograph", "stardog"}
DL_SYSTEMS = {"hermit", "openllet", "konclude", "elk"}
LICENSED = {"graphdb", "rdfox", "stardog", "anzograph"}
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
    if system in LICENSED and not licensed:
        return None, "licensed; fast.py compete --licensed"
    if system in DL_SYSTEMS and semantics in ("dl", "el"):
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
    return {"verdicts": verdicts, "exit": code, "wall_s": round(wall, 1),
            "error": err.strip().splitlines()[-1][:200] if code not in (0, 1) and err.strip() else ""}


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


def comparators(case: dict, only: set[str] | None) -> list[tuple[str, str]]:
    out = []
    for entry in case.get("systems", []):
        system, _, semantics = entry.partition(":")
        if only and system not in only:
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
              cache: str = "off", expect: dict | None = None) -> tuple[list[dict], TimingVerdicts]:
    """The suite's driver on tier CASE~SEMANTICS for NRESE and `systems`; its rows and its
    answer verdicts (answers.json, as answers.TimingVerdicts). A track
    (the case's `tracks`) adds its settings, such as how many queries a store answers at
    once; `cache` the result-cache modes of the systems that have one (`off,on` for a
    replayed log)."""
    tier = f"{case['name']}~{semantics}"
    out = results_home() / stamp / (tier.replace("~", "-") + (f"-{track}" if track else ""))
    cap = int(fast.capped(max(int(case["cap_gb"]), 8)))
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
               "--runs", str(runs), "--query-runs", "2", "--cache", cache, "--skip-build",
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
        fast.hosts.launch(subprocess.run, command, stdout=f, stderr=subprocess.STDOUT, environ={**env, **token},
                          cwd=fast.ROOT)
    path = out / "results.csv"
    if not path.exists():
        print(f"  no results; see {log}")
        return [], TimingVerdicts()
    return list(csv.DictReader(open(path, encoding="utf-8"))), answer_verdicts(out)


def summarise_suite(rows: list[dict], answered: TimingVerdicts | None = None) -> dict[str, dict]:
    """Per system: load (with reasoning), statements, per-query median ms, rows, answer verdict
    (ANSWERED, from suite_run), status. With its result cache on, a system is its own entry
    (`qlever (cache on)`)."""
    # Completed client counts measure throughput, not equal query answers.
    pairs = summarise([r for r in rows if not (r["task"] == "query" and r["item"].startswith("clients-"))])
    out: dict[str, dict] = {}
    for r in rows:
        system = r["system"] + (" (cache on)" if r.get("cache") == "on" else "")
        s = out.setdefault(system, {"queries": {}, "status": "ok", "notes": [], "publish": r["publish"]})
        s["_pair"] = pairs.get((r["workload"], r["tier"], r["system"]))
        if r["status"] not in ("ok", ""):
            s["status"] = r["status"] if s["status"] == "ok" else s["status"]
            if r.get("note"):
                s["notes"].append(f"{r['task']} {r['item']}: {r['note'][:120]}")
        if r["task"] == "load" and r["ms"]:
            s["load_ms"] = float(r["ms"])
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
            q = s["queries"].setdefault(r["item"], {"ms": [], "rows": r["rows"], "executions": [], "answer": (
                answered or TimingVerdicts()).of(r["workload"], r["tier"], r["regime"], r["item"], r["system"])})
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


def verdicts(summary: dict[str, dict]) -> dict[str, dict]:
    """Per system against NRESE (in the same cache mode): answers match?, query sum ratio,
    load ratio."""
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
        if not eligible:
            answers += "; incomplete, disputed or incompatible comparison"
        v = {"status": s["status"], "answers": answers,
             "queries_compared": len(same), "their_query_ms": round(theirs, 2), "nrese_query_ms": round(ours, 2),
             "query_winner": None, "load_ms": s.get("load_ms"), "nrese_load_ms": nrese.get("load_ms"),
             "statements": s.get("statements"), "nrese_statements": nrese.get("statements"),
             "publish": s["publish"], "notes": s["notes"][:3]}
        if eligible and timed and len(timed) == len(same):
            v["query_winner"] = "nrese" if ours < theirs else system
        if eligible and v["load_ms"] and v["nrese_load_ms"]:
            v["load_winner"] = "nrese" if v["nrese_load_ms"] < v["load_ms"] else system
        out[system] = v
    return out


def dl_run(case: dict, systems: list[str], nrese_ms: float | None, stamp: str) -> dict:
    """The DL kit's reference reasoners on the case's ontology."""
    # The ontology as the fast suite's volume holds it, mounted at /work here.
    file = fast.data_file(case["data"]).removeprefix("/fast/")
    task = "consistency" if case.get("tool", "") == "tableau" else "classify"
    # Its files in the shared fast volume: this job's own (another may run the case too).
    work = f"{fast.ns.name('dl', fast.ROOT)}-{case['name']}"
    lines = "\n".join(f"{case['name']}\t{s}\t{task}\t/work/{file}" for s in systems) + "\n"
    manifest_path = f"/work/{work}.manifest.tsv"
    script = (f"printf '%s' '{lines}' > {manifest_path} && rm -f /work/{work}.results.tsv /work/{work}.part.tsv && "
              f"mkdir -p /work/{work}-tax")
    fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "sh", "-c", script])
    started = time.monotonic()
    # One JVM per batch; after a timeout the runner exits (3) for a fresh one, so the rest
    # of the manifest runs again until every reasoner has a result (as reference.py does).
    timeout_s = DL_TIMEOUT_S
    for _ in systems:
        rest = (f"cut -f1,2 /work/{work}.results.tsv 2>/dev/null > /tmp/done; "
                f"grep -v -F -f /tmp/done {manifest_path} > /work/{work}.rest.tsv || true; "
                f"test -s /tmp/done || cp {manifest_path} /work/{work}.rest.tsv; wc -l < /work/{work}.rest.tsv")
        left = fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "sh", "-c", rest])
        if left.stdout.strip() in ("", "0"):
            break
        with fast.quiet_slot(f"compete {case['name']} dl"):
            done = fast.docker([*fast.run_args(work, f"{DL_MEMORY_GB}g", fast.cpus()), "--rm", "-v", f"{fast.data_volume()}:/work",
                                fast.pinned(fast.dl_image()), "batch", f"/work/{work}.rest.tsv", f"/work/{work}.part.tsv",
                                f"/work/{work}-tax", str(timeout_s)], timeout=timeout_s * len(systems) + 300)
        # Results so far, and a timeout for the task the runner stopped at.
        merge = (f"cat /work/{work}.part.tsv >> /work/{work}.results.tsv 2>/dev/null; rm -f /work/{work}.part.tsv; "
                 f"cut -f1,2 /work/{work}.results.tsv > /tmp/done; "
                 f"next=$(grep -v -F -f /tmp/done /work/{work}.rest.tsv | head -1); "
                 f"if [ {done.returncode} -eq 3 ] && [ -n \"$next\" ]; then "
                 f"echo \"$next\" | awk -F'\\t' -v OFS='\\t' '{{print $1,$2,$3,\"timeout\",{timeout_s * 1000},\"\"}}' "
                 f">> /work/{work}.results.tsv; fi; "
                 # Killed at the memory cap (137): the task it stopped at is recorded as such.
                 f"if [ {done.returncode} -eq 137 ] && [ -n \"$next\" ]; then "
                 f"echo \"$next\" | awk -F'\\t' -v OFS='\\t' '{{print $1,$2,$3,\"memory-limit\",0,\"killed at {DL_MEMORY_GB} GB\"}}' "
                 f">> /work/{work}.results.tsv; fi")
        fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "sh", "-c", merge])
    wall = time.monotonic() - started
    out = fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "sh", "-c",
                       f"cat /work/{work}.results.tsv; for f in /work/{work}-tax/*.tax; do [ -e \"$f\" ] || continue; "
                       f"echo \"TAX $(basename $f) $(sha256sum < $f | cut -c1-16)\"; done"])
    results = {}
    for line in out.stdout.splitlines():
        parts = line.split("\t")
        if line.startswith("TAX "):
            fields = line.split()
            if len(fields) != 3:
                continue
            _, name, digest = fields
            reasoner = name.split(".")[-2]
            results.setdefault(reasoner, {})["taxonomy"] = digest
        elif len(parts) >= 5:
            results.setdefault(parts[1], {}).update({"status": parts[3], "ms": float(parts[4]),
                                                     "detail": parts[5] if len(parts) > 5 else ""})
    out = {"results": results, "wall_s": round(wall, 1), "nrese_ms": nrese_ms}
    if task == "classify":
        out["nrese_taxonomy"] = nrese_taxonomy(case, work, results)
        # A reference taxonomy for the fast run's check (`reference` in cases.toml): ELK's
        # for EL cases, else the first reasoner's that classified.
        keep = next((r for r in ("elk", "konclude", "hermit", "openllet") if results.get(r, {}).get("status") == "classified"), None)
        if keep and case.get("reference"):
            fast.docker([*fast.run_args(), "--rm", "-v", f"{fast.data_volume()}:/work", "alpine", "sh", "-c",
                         f"mkdir -p /work/ref && cp /work/{work}-tax/{case['name']}.{keep}.tax "
                         f"/work/{case['reference'].removeprefix('/fast/')}"])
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


def nemo_custom(case: dict) -> dict:
    """Nemo on the case's Datalog program (rules/<name>.rls, the same rules as the N3)."""
    rules = fast.HERE / "rules" / "tc.rls"
    data = fast.data_file(case["data"])
    script = (f"mkdir -p /tmp/in /tmp/nemo && cp {data} /tmp/in/input.nt && "
              "nmo -I /tmp/in -D /tmp/nemo -o --report short /rules/tc.rls 2>&1 && wc -l < /tmp/nemo/path.csv")
    with fast.quiet_slot(f"compete {case['name']} nemo"):
        started = time.monotonic()
        done = fast.docker([*fast.run_args(memory=f"{case['cap_gb']}g", cpus=fast.cpus()), "--rm", "-v", f"{fast.data_volume()}:/fast", "-v", f"{rules.parent.as_posix()}:/rules:ro",
                            "--entrypoint", "sh", fast.pinned(fast.hosts.image("nrese-bench/nemo")), "-c", script], timeout=900)
        wall = time.monotonic() - started
    text = done.stdout
    import re
    reasoning = re.search(r"Reasoning: +(\d+)ms", text)
    pairs = text.strip().splitlines()[-1] if text.strip() else ""
    return {"status": "ok" if done.returncode == 0 else "failed", "reason_ms": int(reasoning.group(1)) if reasoning else None,
            "wall_s": round(wall, 2), "pairs": int(pairs) if pairs.isdigit() else None}


def nrese_metric(case: dict) -> tuple[float | None, dict]:
    """NRESE's own number for the case, from one fast-suite run (perf lab or DL tool)."""
    record = fast.run_case(case, "compete", 1)
    return record.get("metric"), record


def merged_queries(cases: list[dict], key: str) -> Path | None:
    """The queries of `cases` in one directory, each named CASE--QUERY.rq; None if a case
    has none."""
    directory = fast.SCRATCH / "queries" / "merged" / key
    if directory.exists():
        for old in directory.glob("*.rq"):
            old.unlink()
    directory.mkdir(parents=True, exist_ok=True)
    for case in cases:
        name = case.get("queries", "")
        if not name or name.startswith("@"):
            return None
        source = (fast.ROOT / "benches/reasoning/queries" / name if name in ("lubm", "owl2bench")
                  else fast.HERE / "queries" / name)
        for query in sorted(source.glob("*.rq")):
            (directory / f"{case['name']}--{query.name}").write_text(query.read_text(encoding="utf-8"),
                                                                      encoding="utf-8")
    return directory


def split(summary: dict[str, dict], case: str) -> dict[str, dict]:
    """A merged run's summary restricted to one case's queries (renamed back)."""
    out = {}
    for system, s in summary.items():
        queries = {q.split("--", 1)[1]: v for q, v in s["queries"].items() if q.startswith(f"{case}--")}
        out[system] = {**s, "queries": queries}
    return out


@fast.hosts.run_snapshot
def compete(args) -> int:
    cases = fast.select(fast.load_cases(), args)
    only = set(args.systems.split(",")) if args.systems else None
    stamp = datetime.datetime.now().strftime("%Y-%m-%d-%H%M")
    report = {"started": stamp, "git": fast.manifest.git(fast.ROOT), "cases": {}}
    licensed = getattr(args, "licensed", False)
    batch = fast.hosts.evidence_path(results_home() / stamp, fast.hosts.private_session(), fast.ROOT)
    report_path = fast.hosts.evidence_path(batch / "compete.json", fast.hosts.private_session(), fast.ROOT)
    batch.mkdir(parents=True, exist_ok=True)

    def save():
        fast.hosts.evidence_path(report_path).write_text(json.dumps(report, indent=1), encoding="utf-8")

    # Every image the comparisons' containers run, pinned before the first one (fast.pin_images);
    # the suite's systems are pinned by the suite's own run.
    wanted = [fast.rust_image()]
    for case in cases:
        for system, semantics in comparators(case, only):
            if system in DL_SYSTEMS and semantics in ("dl", "el") and not args.counts_only:
                wanted.append(fast.dl_image())
            elif system == "nemo" and semantics == "custom" and not args.counts_only:
                wanted.append(fast.hosts.image("nrese-bench/nemo"))
    fast.pin_images(wanted)

    # Suite jobs, grouped: the cases on the same data and semantics load it once per system.
    groups: dict[tuple, dict] = {}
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
                    result["comparisons"]["nemo:custom"] = nemo_custom(case)
            elif not args.counts_only:
                clients = "--clients" in case.get("args", [])
                data = (case["name"],) if semantics == "closure" else (case["data"], *case.get("extra", []))
                # Per case unless merged: each suite run holds the quiet slot for one case.
                if not args.merge:
                    data = (*data, case["name"])
                group = groups.setdefault((data, semantics, clients), {"cases": [], "systems": set()})
                if case not in group["cases"]:
                    group["cases"].append(case)
                group["systems"].add(system)
        if dl:
            # NRESE under the same memory as the reference reasoners (and the same CPUs, DOCKER_CPUS).
            metric, record = nrese_metric({**case, "cap_gb": max(int(case["cap_gb"]), DL_MEMORY_GB)})
            dl_result = dl_run(case, dl, metric, stamp)
            dl_result["nrese_answer"] = record.get("result", {}).get("answer")
            dl_result["nrese_hash"] = record.get("result", {}).get("hash")
            dl_result["nrese_status"] = record.get("status")
            result["comparisons"]["dl"] = dl_result
        if rewritten:
            # Counts first: the printer's queries answer as NRESE does before any store runs them.
            printed = print_queries(case)
            result["printer"] = printed
            fast_counts = {form: sum(1 for f in printed["verdicts"].values() if f.get(form, {}).get("same"))
                           for form in ("paths", "values")}
            not_expressible = sum(1 for f in printed["verdicts"].values() if not f.get("paths", {}).get("expressible", True))
            print(f"  printer: {len(printed['verdicts'])} queries; same rows as NRESE: paths {fast_counts['paths']}, "
                  f"values {fast_counts['values']}; not expressible: {not_expressible}")
            for form in () if args.counts_only else ("paths", "values"):
                directory = printed_dir(case, form, printed["verdicts"])
                if directory is None:
                    result["no_runner"].append(f"rewritten-{form}: no printed query with NRESE's rows")
                    continue
                copy_volume_files(case)
                rows, answered = suite_run(case, "plain", rewritten, args.runs, stamp, directory, f"rewritten-{form}",
                                           expect=expects.get(case["name"]))
                summary = summarise_suite(rows, answered)
                result["comparisons"][f"rewritten-{form}"] = {"summary": summary, "verdicts": verdicts(summary)}
        if "nemo:custom" in result["comparisons"]:
            metric, record = nrese_metric(case)
            result["comparisons"]["nemo:custom"]["nrese_reason_ms"] = record.get("metric")
            result["comparisons"]["nemo:custom"]["nrese_pairs"] =                 next((c["got"] for c in record.get("checks", []) if c["path"].startswith("q.paths")), None)
        print_case(case["name"], result)
        save()
    for (data, semantics, clients), group in groups.items():
        first = group["cases"][0]
        copy_volume_files(first)
        if semantics == "closure" and export_closure(first) is None:
            for case in group["cases"]:
                report["cases"][case["name"]]["no_runner"].append("closure export failed")
            continue
        key = f"{first['name']}-{semantics}" + ("-clients" if clients else "")
        queries = merged_queries(group["cases"], key) if len(group["cases"]) > 1 else None
        if first.get("queries") == "@cache-log":
            queries = fast.cache_log()
        # A case's tracks (defaults, best configuration) each run with their own settings.
        tracks = first.get("tracks") or {"": {}}
        for track, settings in tracks.items():
            rows, answered = suite_run(first, semantics, sorted(group["systems"]), args.runs, stamp, queries,
                                       track, {k: str(v) for k, v in settings.items()},
                                       "off,on" if first.get("queries") == "@cache-log" else "off",
                                       expect=expects.get(first["name"]))
            summary = summarise_suite(rows, answered)
            label = f"{semantics}@{track}" if track else semantics
            for case in group["cases"]:
                mine = split(summary, case["name"]) if queries else summary
                report["cases"][case["name"]]["comparisons"][label] = {"summary": mine, "verdicts": verdicts(mine)}
                print(f"\n{case['name']} ({label})")
                print_case(case["name"], {"comparisons": {label: report["cases"][case["name"]]["comparisons"][label]},
                                          "no_runner": []})
        save()
    save()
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
    return 0


def print_case(name: str, result: dict):
    for semantics, comparison in result["comparisons"].items():
        if semantics == "dl":
            r = comparison
            print(f"  DL: NRESE {r['nrese_ms']} ms (answer {r.get('nrese_answer')}, hash {r.get('nrese_hash')})")
            ours = r.get("nrese_taxonomy")
            if ours:
                print(f"    NRESE's taxonomy {ours[:16]}")
            for reasoner, v in r["results"].items():
                same = ""
                if ours and v.get("status") == "classified":
                    same = "taxonomy equal" if v.get("detail", "").startswith(ours) else "TAXONOMY DIFFERS"
                print(f"    {reasoner:<9} {v.get('status', '-'):<13} {v.get('ms', '-')} ms  {same}")
            continue
        if semantics == "nemo:custom":
            print(f"  nemo (custom rules): {comparison}")
            continue
        if semantics.endswith(":rewritten"):
            print(f"  rewritten  {semantics.split(':')[0]:<9} {comparison['status']}: {comparison['why']}")
            continue
        for system, v in comparison["verdicts"].items():
            restricted = " (restricted: stays local)" if v["publish"] != "free" else ""
            print(f"  {semantics:<10} {system:<9} {v['status']:<8} answers {v['answers']:<10} "
                  f"queries {v['their_query_ms']} vs NRESE {v['nrese_query_ms']} ms → {v['query_winner']}; "
                  f"load {v['load_ms']} vs {v['nrese_load_ms']} ms → {v.get('load_winner')}{restricted}")
    for missing in result["no_runner"]:
        print(f"  no runner: {missing}")
