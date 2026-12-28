#!/usr/bin/env python3
"""LDBC Semantic Publishing Benchmark 2.0 (Apache-2.0, github.com/ldbc/ldbc_spb_bm_2.0): GraphDB's
home turf, on NRESE and GraphDB with the same ruleset (the benchmark's own
RdfsRules-optimized-spb.pie), the same generated data and the benchmark's own driver.

    spb.py generate --size 50000000                  data, generated once and frozen (NRESE hosts it)
    spb.py run --systems nrese,graphdb --size 50000000 --agents 8,2 --runs 3 --results DIR

Unaudited results are "not an LDBC benchmark result" (LDBC fair-use policy).

**Generation** (once per size): the ontologies and reference datasets bulk-loaded into NRESE
with the SPB ruleset (`nrese-server load`: the reference files, up to 472 MB each, exceed the
server's upload budget), then the driver's generateCreativeWorks phase against its RDF4J
endpoint; the creative works are written as N-Quads and frozen (their SHA-256 in
generated/files.json, the rules they were made with in generated/rules.txt), once as many statements are there as
the generator says it wrote.

**A run**:
1. **validate** (answers before times), once per system: the driver's validateQueryResults phase against the
   reference answers (data/validation), on a store of its own holding the ontologies and reference
   data only. Each of its 15 checks is a `conformance` row (item `spb-validation:<check>`): `ok`, `wrong`
   (errors found) or `failed` (no result in the driver's log). The driver looks for
   expected rows that are missing, not for extra ones. Unless every check is `ok`, nothing of
   this system is timed (its `load` rows are `failed` and say so). `spb.py validate` runs this
   step alone;

then, per system and repetition:

2. **load**, from a fresh store: the ontologies, the reference datasets and the creative works with
   the system's own bulk loader (NRESE `nrese-server load`, GraphDB `importrdf load` with the ruleset),
   inference included; wall time and peak memory;
3. **benchmark**: generateQuerySubstitutionParameters, warmUp, then runBenchmark: A
   aggregation agents and E editorial agents at once (`--agents A,E`; the concurrent mode),
   for --duration-s. The driver's own summary (operations per second, per query) is parsed
   into `query` rows (`aggregation:<query>`, `editorial:<op>`: the average ms, the count in
   the note) and the totals into `serve`-free `query` rows `rate:aggregation`,
   `rate:editorial` (rows = operations per second, rounded).

**The driver** is the image nrese-bench/spb-driver (benches/reasoning/spb/Dockerfile: the README's Ant build
at a pinned commit). Both commands first copy its /spb (the build's dist/) to SPB_HOME, which the systems'
containers mount, and keep its account (commit, the jar's SHA-256) beside their output as spb-build.txt.

Settings: SPB_HOME (where the image's dist/ is copied, default ~/nrese-reasoning-suite/spb-driver), SPB_DATA (generated data, default
~/nrese-reasoning-suite/data/spb), NRESE_BIN, NRESE_LICENSES (GraphDB), DOCKER_MEMORY, DOCKER_CPUS, SPB_DRIVER_MEMORY (the driver's container, default 10g),
JAVA (default `java` in the image SPB_IMAGE, eclipse-temurin:11-jre).
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(HERE.parent))
sys.path.insert(0, str(HERE.parent / "maintenance"))

from maintenance import NreseBinary  # noqa: E402
from suitekit import hosts, ns, quiet  # noqa: E402
from suitekit.adapters import Context, Graphdb, images_for  # noqa: E402
from suitekit.manifest import Manifest  # noqa: E402
from suitekit.runtime import DockerRuntime, Mount, Spec, memory_fields  # noqa: E402
from suitekit.schema import Result, Writer  # noqa: E402

WORKLOAD = "ldbc-spb"
RULESET = "RdfsRules-optimized-spb.pie"
# SPB's README asks for owl:sameAs with its ruleset, whose file has no rule for it: GraphDB, for which the file is
# written, adds it by itself. These are OWL 2 RL's eq-sym, eq-trans, eq-rep-s, eq-rep-p and eq-rep-o.
SAME_AS_RULES = """
	Id: sameAs_symmetric

	  a <owl:sameAs> b
	------------------------------------
	  b <owl:sameAs> a


	Id: sameAs_transitive

	  a <owl:sameAs> b
	  b <owl:sameAs> c
	------------------------------------
	  a <owl:sameAs> c


	Id: sameAs_subject

	  a <owl:sameAs> b
	  a p c
	------------------------------------
	  b p c


	Id: sameAs_predicate

	  p <owl:sameAs> q
	  a p b
	------------------------------------
	  a q b


	Id: sameAs_object

	  a <owl:sameAs> b
	  c p a
	------------------------------------
	  c p b
"""


def setting(key: str, default: str = "") -> str:
    return os.environ.get(key) or default


IMAGE = "nrese-bench/spb-driver"


def spb_home() -> Path:
    return Path(setting("SPB_HOME", str(Path.home() / "nrese-reasoning-suite/spb-driver")))


def as_me() -> list[str]:
    """`docker run`'s user: ours, so that what a container writes into a mounted folder is ours too."""
    return ["-u", f"{os.getuid()}:{os.getgid()}"] if hasattr(os, "getuid") else []


def install_home(run=ns.docker) -> str:
    """The built benchmark at SPB_HOME: the driver image's /spb (benches/reasoning/spb/Dockerfile, built by
    benches/suite/install-tools.sh), copied out when SPB_HOME is missing or holds another build of the image.
    Returns the build's account (/spb/build.txt: commit, Ant, JDK, the jar's SHA-256). Refuses an
    SPB_HOME that holds files without that account (a build this kit didn't make) and leaves it as it is."""
    home = spb_home()
    found = run([*ns.run_args(ROOT, "reasoning"), "--rm", IMAGE, "cat", "/spb/build.txt"])
    if found.returncode != 0 or not found.stdout.strip():
        raise SystemExit(f"no {IMAGE} image: run benches/suite/install-tools.sh ({found.stderr.strip()})")
    account = found.stdout
    mine = home / "build.txt"
    if mine.exists() and mine.read_text(encoding="utf-8") == account:
        return account
    if home.exists() and any(home.iterdir()) and not mine.exists():
        raise SystemExit(f"{home} holds a build this kit didn't make: set SPB_HOME to another directory")
    fresh = home.with_name(home.name + ".new")
    shutil.rmtree(fresh, ignore_errors=True)
    fresh.mkdir(parents=True)
    copied = run([*ns.run_args(ROOT, "reasoning"), "--rm", *as_me(), "-v", f"{fresh}:/out", IMAGE, "cp", "-r", "/spb/.", "/out"])
    copy = fresh / "build.txt"
    if copied.returncode != 0 or not copy.is_file() or copy.read_text(encoding="utf-8") != account:
        raise SystemExit(f"copying {IMAGE}'s /spb to {fresh} failed: {copied.stderr.strip()}")
    shutil.rmtree(home, ignore_errors=True)
    fresh.rename(home)
    return account


def data_root(size: int) -> Path:
    return Path(setting("SPB_DATA", str(Path.home() / "nrese-reasoning-suite/data/spb"))) / f"{size // 1_000_000}m"


def tier(size: int) -> str:
    return f"{size // 1_000_000}m"


def properties(path: Path, endpoint: str, update: str, size: int, phases: set[str], agents=(8, 2),
               duration_s: int = 600, warmup_s: int = 60, generated: str = "/spb-data/generated",
               validation: str = "/spb/data/validation"):
    """The driver's test.properties: the shipped file's keys, every phase off except `phases`."""
    every = ["loadOntologies", "loadReferenceDatasets", "generateCreativeWorks", "loadCreativeWorks",
             "generateQuerySubstitutionParameters", "validateQueryResults", "warmUp", "runBenchmark",
             "runBenchmarkOnlineReplicationAndBackup", "checkConformance", "cleanupDatabase"]
    values = {
        "aggregationAgents": agents[0], "editorialAgents": agents[1], "dataGeneratorWorkers": 4,
        "warmupPeriodSeconds": warmup_s, "benchmarkRunPeriodSeconds": duration_s, "datasetSize": size,
        "generatedTriplesPerFile": 500000, "queryTimeoutSeconds": 300, "querySubstitutionParameters": 100000,
        "benchmarkByQueryMixRuns": 0, "minUpdateRateThresholdOps": 0.0, "minUpdateRateThresholdReachTimePercent": 0,
        "maxUpdateRateThresholdOps": 0.0, "endpointURL": endpoint, "endpointUpdateURL": update,
        "ontologiesPath": "/spb/data/ontologies", "referenceDatasetsPath": "/spb/data/datasets",
        "creativeWorksPath": generated, "queriesPath": "/spb/data/sparql", "validationPath": validation,
        "definitionsPath": "/spb/definitions.properties", "scriptsPath": "/spb/data/scripts",
        "enableCompressionOnGeneratedData": "false", "creativeWorksInfo": "dataset.info",
        "generateCreativeWorksFormat": "n-quads", "currentRateReportPeriodSeconds": 0,
        "saveDetailedQueryLogs": "true", "verbose": "false",
    }
    values |= {phase: "true" if phase in phases else "false" for phase in every}
    path.write_text("".join(f"{k}={v}\n" for k, v in values.items()), encoding="utf-8")


def driver_spec(name: str, work: Path, data: Path, memory: str | None) -> Spec:
    """The SPB driver in a JRE container on the host network (it reaches the endpoints the
    runtime published on localhost)."""
    # The heap is 75 % of the driver's container (SPB_DRIVER_MEMORY), never a fixed -Xmx past it; the rest is
    # the JVM's own memory and its agents' threads.
    return Spec(name, setting("SPB_IMAGE", "eclipse-temurin:11-jre"),
                ["sh", "-c", f"cd /work && java -XX:MaxRAMPercentage=75 -jar /spb/{jar().name} /work/test.properties"],
                {}, [Mount(str(spb_home()), "/spb"), Mount(str(data), "/spb-data", readonly=False),
                     Mount(str(work), "/work", readonly=False)], memory=memory)


def jar() -> Path:
    return next(spb_home().glob("semantic_publishing_benchmark-basic-standard*.jar"))


def run_driver(name: str, work: Path, data: Path, log: Path, timeout_s: int) -> int:
    """Runs the driver with host networking (the endpoints listen on localhost)."""
    spec = driver_spec(name, work, data, setting("SPB_DRIVER_MEMORY", "10g"))
    container = ns.name(name, ROOT)
    command = [ns.executable(), *ns.run_args(ROOT, "reasoning", container, spec.memory, cpus=setting("DOCKER_CPUS") or None),
               "--rm", "--network", "host", *as_me(), "-e", "HOME=/tmp"]
    for m in spec.mounts:
        command += ["-v", f"{m.source}:{m.target}{':ro' if m.readonly else ''}"]
    command += [ns.image_id(spec.image, ROOT), *spec.command]
    with open(hosts.evidence_path(log), "w", encoding="utf-8") as out:
        try:
            return hosts.launch(subprocess.run, command, stdout=out, stderr=subprocess.STDOUT, timeout=timeout_s).returncode
        except subprocess.TimeoutExpired:
            ns.docker(["rm", "-f", container])
            return 124


def account_of(path: Path) -> dict:
    """A generated file's size, SHA-256 and lines (one statement each in N-Quads), in one reading."""
    digest, size, lines = hashlib.sha256(), 0, 0
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
            size, lines = size + len(block), lines + block.count(b"\n")
    return {"bytes": size, "sha256": digest.hexdigest(), "lines": lines}


def context(runtime, work: Path, logs: Path, data: Path, run_id: str, timeout_s: int) -> Context:
    settings = dict(os.environ)
    settings.setdefault("DOCKER_MEMORY", "28g")
    return Context(runtime, ROOT, work, logs, Mount(str(data), "/spb-data"),
                   [Mount(str(spb_home()), "/spb")], timeout_s, settings, run_id)


class SpbNrese(NreseBinary):
    """NRESE with the SPB ruleset: mode `custom`, its whole program the .pie file and SAME_AS_RULES (without them
    where it only lists the entities for the generator: generate_now). Queries that
    name no dataset read the merge of all graphs (`store.default_graph = union`): the driver writes the creative works
    into named graphs and asks without naming them, the client pattern the configuration reference gives `union` for."""
    regimes = {"spb": "custom"}
    account = f"rules: {RULESET} and five for owl:sameAs (spb-same-as.pie in the logs); default graph: the merge of all graphs"

    def __init__(self, same_as: bool = True):
        super().__init__()
        self.same_as = same_as

    def spec(self, ctx, name, store, command, env):
        spec = super().spec(ctx, name, store, command, env)
        spec.env["NRESE_REASONING_RULES"] = f"/spb/data/{RULESET}"
        if self.same_as:
            rules = (spb_home() / "data" / RULESET).read_text(encoding="utf-8").rstrip()
            if not rules.endswith("}"):
                raise SystemExit(f"{RULESET} doesn't end with its rules")
            rules = f"{rules[:-1]}{SAME_AS_RULES}}}\n"
            (Path(ctx.work) / "spb-same-as.pie").write_text(rules, encoding="utf-8")
            hosts.evidence_path(Path(ctx.logs) / "spb-same-as.pie").write_text(rules, encoding="utf-8")
            spec.env["NRESE_REASONING_RULES"] = "/work/spb-same-as.pie"
        spec.env["NRESE_DEFAULT_GRAPH"] = "union"
        spec.mounts.append(Mount(str(spb_home()), "/spb"))
        return spec

    def serve(self, ctx, store, regime):
        """The driver speaks the RDF4J protocol, as it does with GraphDB: queries to the
        repository, RDF payloads and updates to its statements."""
        endpoint = super().serve(ctx, store, regime)
        base = endpoint.query.rsplit("/dataset/", 1)[0]
        endpoint.query, endpoint.update = f"{base}/repositories/nrese", f"{base}/repositories/nrese/statements"
        return endpoint


class SpbGraphdb(Graphdb):
    """GraphDB with the benchmark's ruleset file, as the SPB documentation configures the
    repository: the .pie file as its ruleset, the context index on (the creative works are
    N-Quads), native sameAs on (the README asks for it)."""
    regimes = {"spb": f"/spb/data/{RULESET}"}
    account = f"rules: {RULESET}, owl:sameAs by the system itself; default graph: the merge of all graphs, as it reads every query without FROM"

    def repository_settings(self, ctx, regime):
        values = super().repository_settings(ctx, regime)
        values["disable-sameAs"] = "false"
        values["enable-context-index"] = "true"
        return values


def system_for(key: str):
    return {"nrese": SpbNrese, "graphdb": SpbGraphdb}[key]()


# --- generate ---------------------------------------------------------------------------------

# The generator asks the store for its entities, and SPB counts them without owl:sameAs: its text of that query for
# GraphDB switches equality off. With the five rules every further name of a thing would be one more.
GENERATOR_RULES = f"{RULESET} alone, no rule for owl:sameAs\n"


def generated(out: Path) -> bool:
    """Whether `out` holds a whole generated set. Refuses, and leaves as they are, one that doesn't say it was made with
    GENERATOR_RULES and what a broken generation left: the next one would load it and count on from its works."""
    folder = out / "generated"
    if not folder.is_dir() or not any(folder.iterdir()):
        return False
    anew = f"to generate the data anew, delete the whole folder {folder}, not single files"
    if not (folder / "files.json").exists():
        raise SystemExit(f"{folder} holds files of a generation that didn't finish: {anew}")
    record = folder / "rules.txt"
    if not record.exists() or record.read_text(encoding="utf-8") != GENERATOR_RULES:
        raise SystemExit(f"{record} doesn't say `{GENERATOR_RULES.strip()}`: write that line there if the data were made "
                         f"so; {anew}")
    return True


def broken_generation(log: str, files: dict[str, dict]) -> str | None:
    """Why a generation isn't whole though the driver ended with 0, or None. Its threads print their own errors and the
    others go on; each says at every file it saves how many statements all of them have written so far."""
    if error := re.search(r"^.*Exception (?:caught by|in thread).*", log, re.M):
        return error[0].strip()[:300]
    said = max((int(re.sub(r"\D", "", n)) for n in re.findall(r"Generated triples so far: ([\d.,]+)\. Target", log)), default=0)
    there = sum(f["lines"] for name, f in files.items() if name.endswith(".nq"))
    return None if said == there > 0 else f"the generator says it wrote {said} statements, its files hold {there}"


def generate_now(args):
    out = data_root(args.size)
    if generated(out):
        print(f"{out}: already generated")
        return
    (out / "generated").mkdir(parents=True, exist_ok=True)
    (out / "spb-build.txt").write_text(install_home(), encoding="utf-8")
    runtime = DockerRuntime(Path(setting("SPB_SCRATCH", str(Path.home() / "nrese-reasoning-suite/scratch"))), args.port)
    nrese = SpbNrese(same_as=False)
    runtime.pin([driver_spec("pin", Path("."), Path("."), None).image, *images_for(nrese, ROOT)])
    run_id = f"spb-generate-{tier(args.size)}"
    work = Path(runtime.scratch) / run_id
    work.mkdir(parents=True, exist_ok=True)
    logs = out / "logs"
    logs.mkdir(exist_ok=True)
    ctx = context(runtime, work, logs, out, run_id, 24 * 3600)
    store = runtime.new_store(ctx.name("store"))
    try:
        # The ontologies and reference datasets by the bulk loader (files up to 472 MB, past
        # the server's upload budget), then only the generator phase over HTTP.
        loaded = nrese.load(ctx, store, inputs(out), "spb")
        if not loaded.measured.ok:
            raise SystemExit(f"loading the reference data failed; see {logs / 'load.log'}")
        endpoint = nrese.serve(ctx, store, "spb")
        properties(work / "test.properties", endpoint.query, endpoint.update, args.size,
                   {"generateCreativeWorks"})
        shutil.copy(spb_home() / "definitions.properties", work / "definitions.properties")
        started = time.monotonic()
        rc = run_driver(f"suite-{run_id}-driver", work, out, logs / "generate.log", 24 * 3600)
        print(f"generation exit {rc} after {time.monotonic() - started:.0f} s")
        if rc != 0:
            raise SystemExit(f"generation failed; see {logs / 'generate.log'}")
    finally:
        nrese.stop(ctx)
        runtime.remove_store(store)
        runtime.cleanup()
    files = {p.name: account_of(p) for p in sorted((out / "generated").iterdir()) if p.is_file()}
    if why := broken_generation((logs / "generate.log").read_text(encoding="utf-8", errors="replace"), files):
        raise SystemExit(f"generation failed: {why}; see {logs / 'generate.log'}")
    (out / "generated" / "rules.txt").write_text(GENERATOR_RULES, encoding="utf-8")
    (out / "generated" / "files.json").write_text(json.dumps(files, indent=1) + "\n", encoding="utf-8")
    print(f"{len(files)} files, {sum(f['bytes'] for f in files.values()) / 1e9:.1f} GB")


def generate(args):
    """Generation is heavy (an hour at 50 M): it waits for the memory, untimed (no slot needed)."""
    quiet.wait_memory(quiet.gib(setting("DOCKER_MEMORY", "28g")))
    with quiet.step(f"spb generate {tier(args.size)}", timed=False):
        generate_now(args)


# --- run ----------------------------------------------------------------------------------------

def parse_summary(text: str) -> dict:
    """The driver's last results block: per-operation counts and averages, and the rates."""
    out = {"operations": {}, "rates": {}}
    for m in re.finditer(r"^\s*(\w[\w\-.]*)\s*:\s*(\d+)\s+ops?.*?avg\s*[:=]?\s*([0-9.]+)\s*ms", text, re.M | re.I):
        out["operations"][m.group(1)] = (int(m.group(2)), float(m.group(3)))
    for kind in ("editorial", "aggregation"):
        found = re.findall(rf"([0-9.]+)\s+average\s+{kind}\s+operations per second", text, re.I)
        if found:
            out["rates"][kind] = float(found[-1])
    return out


@hosts.run_snapshot
def cmd_run(args):
    results = hosts.evidence_path(Path(args.results), hosts.private_session(), ROOT)
    results.mkdir(parents=True, exist_ok=True)
    data = data_root(args.size)
    if not generated(data):
        raise SystemExit(f"no generated data for {tier(args.size)}: run `spb.py generate --size {args.size}`")
    hosts.evidence_path(results / "spb-build.txt").write_text(install_home(), encoding="utf-8")
    date = datetime.datetime.now().isoformat(timespec="minutes")
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    systems = args.systems.split(",")
    agents = tuple(int(a) for a in args.agents.split(","))
    protocol = argparse.Namespace(runs=args.runs, query_runs=0, cache="-", order="rotated", seed=0,
                                  timeout_s=args.timeout_s, query_timeout_s=300)
    manifest = Manifest(results, ROOT, sys.argv[1:], protocol, "docker", dict(os.environ))
    writer = Writer(results / "results.csv", echo=print)
    runtime = DockerRuntime(Path(setting("SPB_SCRATCH", str(Path.home() / "nrese-reasoning-suite/scratch"))), args.port)
    runtime.pin([driver_spec("pin", Path("."), Path("."), None).image,
                 *(i for key in systems for i in images_for(system_for(key), ROOT))])
    registry = __import__("tomllib").loads((ROOT / "benches/suite/systems.toml").read_text(encoding="utf-8"))

    def rows(key, rep):
        return lambda task, **fields: Result(
            date=date, host=platform.node(), runtime="docker", system=key, version="-",
            publish=registry.get(key, {}).get("publish", "free"), workload=WORKLOAD, tier=tier(args.size),
            regime="custom", run=rep, task=task, **fields)

    code, refused = 0, {}
    try:
        for key in systems:
            quiet.wait_memory(quiet.gib(setting("DOCKER_MEMORY", "28g")))
            refused[key] = refusal(args, key, runtime, writer, results, data, stamp, rows(key, 1))
            if refused[key]:  # said at once: without a load row a run that ends here would read as passed
                status, note = refused[key]
                for rep in range(1, args.runs + 1):
                    writer.write(rows(key, rep)("load", status=status, note=note))
        for rep in range(1, args.runs + 1):
            k = (rep - 1) % len(systems)
            for key in systems[k:] + systems[:k]:
                if refused[key]:
                    continue
                quiet.wait_memory(quiet.gib(setting("DOCKER_MEMORY", "28g")))
                with quiet.step(f"spb {key} {tier(args.size)} r{rep}", timed=True):
                    one(args, key, rep, runtime, writer, results, data, stamp, agents, rows(key, rep))
    except KeyboardInterrupt:
        code = 130
        raise
    finally:
        runtime.cleanup()
        manifest.finish(code)


# The driver's checks (Validator classes of SPB): three editorial operations, twelve aggregate queries.
CHECKS = [*(f"editorial:{name}" for name in ("insert", "update", "delete")), *(f"aggregate:q{n}" for n in range(1, 13))]


def parse_validation(text: str, exit_code: int, expected: dict[str, int]) -> list[tuple[str, str, str]]:
    """The driver's validateQueryResults log as (item, status, note) rows, one per check of CHECKS, by the benchmark's
    own verdict: the one result line under the check's heading, `ok` at 0 errors and `wrong` above. A check without
    exactly one is `failed`, whatever the exit code. `expected`: the queries' expected rows (expected_rows). The
    reference-data counts the driver only warns about go into the first row's note."""
    results = {item: [] for item in CHECKS}
    parts = re.split(r"^[ \t]*(?:validating ([A-Z]+) operation|Query (\d+))[ \t]*:[ \t]*$", text, flags=re.M)
    for operation, query, body in zip(parts[1::3], parts[2::3], parts[3::3]):
        item = f"aggregate:q{query}" if query else f"editorial:{operation.lower()}"
        results.setdefault(item, []).extend(
            re.findall(r"^[ \t]*(\d+) errors(?: found in (\d+) validation values)?[ \t]*$", body, re.M))
    stopped = re.search(r"^Exception in thread.*", text, re.M)
    cause = f"; {stopped[0].strip()[:300]}" if stopped else f"; driver exit {exit_code}" if exit_code else ""
    rows = []
    for item, found in results.items():
        if len(found) != 1:
            rows.append((item, "failed", f"{len(found)} results in the driver's log, not one{cause}"))
            continue
        (errors, returned), status = found[0], "ok"
        note = f"{errors} errors"
        if returned:  # the driver counts what the system returned and looks for the expected rows in it
            size = f", {expected[item]} expected" if item in expected else ""
            note = f"{returned} rows{size}, {'none' if errors == '0' else errors} missing"
        if item == "aggregate:q6":
            note += "; judged by its number of rows and the columns it can fill: SPB's query never binds ?creativeWork"
            status = "ok" if int(returned or -1) == expected.get(item) else "wrong"
        rows.append((item, status if errors == "0" else "wrong", note))
    if exit_code != 0 and all(status != "failed" for _, status, _ in rows):
        rows.append(("driver", "failed", f"driver exit {exit_code}"))
    warnings = re.findall(r"Inconistent number of (.+?) found in reference data! (\d+) expected, (\d+) found", text)
    if warnings:
        (item, status, note), counts = rows[0], "; ".join(f"{what}: {n} found, {want} expected" for what, want, n in warnings)
        rows[0] = (item, status, f"{note}; reference data: {counts}")
    return rows


def leave_out_unfillable(answers: Path):
    """SPB's query 6 selects ?creativeWork and never binds it (its works are ?cwork), so no system that follows SPARQL
    fills that column. The run's copy of the expected `answers` goes without it, and the driver judges the others."""
    path = answers / "query6Validation.txt"
    path.write_text(re.sub(r"<binding name='creativeWork'>.*?</binding>\s*", "", path.read_text(encoding="utf-8"),
                           flags=re.DOTALL), encoding="utf-8")


def expected_rows(answers: Path) -> dict[str, int]:
    """The expected rows of each query that SELECTs. A CONSTRUCT's are left out: its file counts statements in another
    way than the driver does."""
    counts = {f"aggregate:q{n}": (answers / f"query{n}Validation.txt").read_text(encoding="utf-8").count("<result>")
              for n in range(1, 13)}
    return {item: rows for item, rows in counts.items() if rows}


@hosts.run_snapshot
def cmd_validate(args):
    """The driver's validateQueryResults phase on each system, from a fresh store holding the ontologies and
    reference datasets only (the generated data plays no part in it). Its log is kept as logs/<system>/validate.log."""
    results = hosts.evidence_path(Path(args.results), hosts.private_session(), ROOT)
    results.mkdir(parents=True, exist_ok=True)
    hosts.evidence_path(results / "spb-build.txt").write_text(install_home(), encoding="utf-8")
    systems = args.systems.split(",")
    runtime = DockerRuntime(Path(setting("SPB_SCRATCH", str(Path.home() / "nrese-reasoning-suite/scratch"))), args.port)
    runtime.pin([driver_spec("pin", Path("."), Path("."), None).image,
                 *(i for key in systems for i in images_for(system_for(key), ROOT))])
    code = 0
    try:
        for key in systems:
            for item, status, note in validate_one(key, runtime, results / "logs" / key, f"spb-validate-{key}",
                                                   args.size, args.timeout_s):
                print(f"{key}: validate {item}: {status} ({note})")
                code = code or int(status != "ok")
    finally:
        runtime.cleanup()
    if code:
        raise SystemExit(code)


def validate_one(key, runtime, logs: Path, run_id: str, size: int, timeout_s: int) -> list[tuple[str, str, str]]:
    """One system's validation rows (parse_validation), from a fresh store of its own
    holding the ontologies and reference datasets only; a load that fails is a `failed` row. The store and scratch
    go at its end."""
    work = Path(runtime.scratch) / run_id
    empty = work / "data"
    empty.mkdir(parents=True, exist_ok=True)
    logs.mkdir(parents=True, exist_ok=True)
    ctx = context(runtime, work, logs, empty, run_id, timeout_s)
    system = system_for(key)
    store = runtime.new_store(ctx.name("validation-store"))
    try:
        step = system.load(ctx, store, inputs(empty), "spb")
        if not step.measured.ok:
            return [("load", "failed", "loading the ontologies and reference datasets failed; see load.log")]
        try:
            try:
                endpoint = system.serve(ctx, store, "spb")
            except RuntimeError as error:  # Adapter.start: it didn't answer in time
                return [("serve", "failed", str(error))]
            shutil.copy(spb_home() / "definitions.properties", work / "definitions.properties")
            # The validator writes its substitution parameters into its validation folder
            # (EditorialOperationsValidator: insertSubstParameters.txt), so it gets a copy of its own.
            shutil.copytree(spb_home() / "data/validation", work / "validation")
            leave_out_unfillable(work / "validation")
            properties(work / "test.properties", endpoint.query, endpoint.update or endpoint.query, size,
                       {"validateQueryResults"}, validation="/work/validation")
            rc = run_driver(f"suite-{run_id}-driver", work, empty, logs / "validate.log", timeout_s)
            text = (logs / "validate.log").read_text(encoding="utf-8", errors="replace")
            return parse_validation(text, rc, expected_rows(work / "validation"))
        finally:
            system.stop_memory(ctx)
    finally:
        runtime.remove_store(store)
        shutil.rmtree(work, ignore_errors=True)


def inputs(data: Path) -> list[str]:
    """Every file the benchmark's database holds, as the systems see them."""
    files = [f"/spb/data/ontologies/{p.relative_to(spb_home() / 'data/ontologies').as_posix()}"
             for p in sorted((spb_home() / "data/ontologies").rglob("*.ttl"))]
    files += [f"/spb/data/datasets/{p.name}" for p in sorted((spb_home() / "data/datasets").glob("*.ttl"))]
    files += [f"/spb-data/generated/{p.name}" for p in sorted((data / "generated").glob("*.nq"))]
    return files


def refusal(args, key, runtime, writer, results, data, stamp, row) -> tuple[str, str] | None:
    """Answers before times: why `key` isn't timed, as the status and note of its load rows, or None once every
    check of the benchmark's own validation passed. The checks are its `conformance` rows."""
    run_id = f"{stamp}-spb-{key}-{tier(args.size)}-validate"
    logs = results / "logs" / run_id
    why = system_for(key).supports(context(runtime, Path(runtime.scratch) / run_id, logs, data, run_id, args.timeout_s),
                                   inputs(data), "spb")
    if why:
        return "skipped", why
    checks = validate_one(key, runtime, logs, run_id, args.size, args.timeout_s)
    for item, status, note in checks:
        writer.write(row("conformance", item=f"spb-validation:{item}", status=status, note=note))
    if any(status != "ok" for _, status, _ in checks):
        return "failed", "not timed: the benchmark's validation didn't pass (conformance rows)"
    return None


def one(args, key, rep, runtime, writer, results, data, stamp, agents, row):
    run_id = f"{stamp}-spb-{key}-{tier(args.size)}-r{rep}"
    work = Path(runtime.scratch) / run_id
    work.mkdir(parents=True, exist_ok=True)
    logs = results / "logs" / run_id
    logs.mkdir(parents=True, exist_ok=True)
    ctx = context(runtime, work, logs, data, run_id, args.timeout_s)
    system = system_for(key)
    regime = "spb"
    store = runtime.new_store(ctx.name("store"))
    try:
        step = system.load(ctx, store, inputs(data), regime)
        m = step.measured
        writer.write(row("load", status="ok" if m.ok else "timeout" if m.timed_out else "failed", ms=m.ms,
                         **memory_fields(m.peak_mib, m.memory_kind, m.memory_note,
                                         before="ontologies, reference datasets and creative works, inference included; "
                                                + system.account)))
        if not m.ok:
            return
        endpoint = system.serve(ctx, store, regime)
        try:
            update = endpoint.update or endpoint.query
            shutil.copy(spb_home() / "definitions.properties", work / "definitions.properties")
            properties(work / "test.properties", endpoint.query, update, args.size,
                       {"generateQuerySubstitutionParameters", "warmUp", "runBenchmark"}, agents,
                       args.duration_s, args.warmup_s, generated="/work/generated")
            (work / "generated").mkdir(exist_ok=True)
            # The generator's account of what it made (the editorial agents read it).
            for info in (data / "generated").glob("*.info"):
                shutil.copy(info, work / "generated" / info.name)
            started = time.monotonic()
            rc = run_driver(f"suite-{run_id}-driver", work, data, logs / "benchmark.log",
                            args.duration_s + args.warmup_s + 3600)
            text = (logs / "benchmark.log").read_text(encoding="utf-8", errors="replace")
            summary = parse_summary(text)
            status = "ok" if rc == 0 else "failed"
            for name, (count, avg) in summary["operations"].items():
                writer.write(row("query", item=name, repeat=1, status=status, ms=avg, rows=count,
                                 note=f"{agents[0]} aggregation and {agents[1]} editorial agents; average ms, count in rows"))
            for kind, rate in summary["rates"].items():
                writer.write(row("query", item=f"rate:{kind}", repeat=1, status=status, rows=round(rate),
                                 note=f"{rate} {kind} operations per second over {args.duration_s} s"))
            if not summary["operations"]:
                writer.write(row("query", item="benchmark", repeat=1, status="failed",
                                 note=f"no summary parsed (exit {rc}, {time.monotonic() - started:.0f} s); see benchmark.log"))
        finally:
            peak, kind, memory_note = system.stop_memory(ctx)
            writer.write(row("serve", **memory_fields(peak, kind, memory_note, before="the server's peak over the benchmark")))
    finally:
        runtime.remove_store(store)
        shutil.rmtree(work, ignore_errors=True)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="command", required=True)
    pg = sub.add_parser("generate")
    pg.add_argument("--size", type=int, default=50_000_000)
    pg.add_argument("--port", type=int, default=19353)
    pr = sub.add_parser("run")
    pr.add_argument("--systems", default="nrese,graphdb")
    pr.add_argument("--size", type=int, default=50_000_000)
    pr.add_argument("--agents", default="8,2", help="aggregation,editorial agents (the concurrent mode)")
    pr.add_argument("--runs", type=int, default=3)
    pr.add_argument("--duration-s", type=int, default=600)
    pr.add_argument("--warmup-s", type=int, default=60)
    pr.add_argument("--timeout-s", type=int, default=7200)
    pr.add_argument("--port", type=int, default=19353)
    pr.add_argument("--results", required=True)
    pv = sub.add_parser("validate")
    pv.add_argument("--systems", default="nrese")
    pv.add_argument("--size", type=int, default=1_000_000)
    pv.add_argument("--timeout-s", type=int, default=3600)
    pv.add_argument("--port", type=int, default=19353)
    pv.add_argument("--results", required=True)
    args = p.parse_args(argv)
    {"generate": generate, "run": cmd_run, "validate": cmd_validate}[args.command](args)


if __name__ == "__main__":
    main()
