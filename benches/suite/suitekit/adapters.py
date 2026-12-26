"""One adapter per system: how it loads (and reasons), serves, and is reached.

The contract (`Adapter`):

- `regimes`: the entailment regimes the system runs, each with its own setting (none,
  rdfs, owl-horst, owl2-rl, owl2-ql); a workload runs under the first regime of its
  preference the system has.
- `images(ctx)` / `builds()`: the images it needs (pulled) and the ones this repository
  builds (benches/<dir>).
- `supports(ctx, plan, regime)`: None, or why it can't run this workload here (a licence
  missing, an input format it doesn't read, a runtime it has no path for).
- `load(ctx, store, inputs, regime) -> Step`: bulk load into a fresh store, reasoning
  included where the system reasons at load; wall time, peak memory, the statement counts
  it reports.
- `serve(ctx, store, regime) -> Endpoint`: the server on the loaded store, until its
  endpoint answers (the driver times this as the restart).
- `stop(ctx) -> peak MiB`: stops what serve started.

Systems that serve from memory load in `load` and keep that server (`serves_from_load`).
Systems without SPARQL (Nemo, the owlrl oracle) have their closure answered by Oxigraph
(`answers_only`: the answers count, their times don't).

The start commands are those of the kits (benches/competitors/scorecard.sh,
benches/reasoning/reasoning-scorecard.sh, benches/integration/run.sh). What no kit has run
yet is marked UNVERIFIED: the first run with a licence confirms it (RDFox; GraphDB with a
ruleset; AnzoGraph through the suite).
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field, replace
from pathlib import Path

from . import hosts, ns
from .manifest import docker_memory_bytes
from .runtime import DockerRuntime, Measured, Mount, Runtime, Server, Spec, memory_now, slice_limit_mib

ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


class DeclaredRuntime:
    """A runtime that says only its kind and that it runs nothing: what an adapter's declarations
    (images, builds, script_builds, rust_image) may ask of one. Anything else is an AttributeError."""
    __slots__ = ("kind",)
    dry = True

    def __init__(self, kind: str):
        self.kind = kind


def declared_context(root: Path, kind: str) -> "Context":
    """The context an adapter declares its images and builds in for runtime `kind`: `root`, no
    settings (the defaults), never the environment (suite.py coverage: a receipt's own runtime)."""
    return Context(DeclaredRuntime(kind), root, root, root, Mount("-", "/data"), [], 0, {}, "declared")


def images_for(adapter, root: Path) -> list[str]:
    """The images an adapter's containers run, the pulled (`images`) and the built here (`builds`),
    as `suite.py images` asks: the pin set of the tools that pin them at their start
    (DockerRuntime.pin). An adapter's containers take their image from the same declarations."""
    ctx = Context(None, root, root, root, Mount("-", "/data"), [], 0, dict(os.environ), "images")
    return [*adapter.images(ctx), *(image for image, _ in adapter.builds())]


def target_mount(kind: str) -> str:
    """A build's /target: a directory of prebuilt binaries the job names (NRESE_TARGET_VOLUME,
    an absolute path), else this checkout's own volume. A volume name from outside is refused:
    another job's name would be its build to time and its volume to remove."""
    given = os.environ.get("NRESE_TARGET_VOLUME", "")
    if given and kind == "target":
        if not os.path.isabs(given):
            raise SystemExit(f"NRESE_TARGET_VOLUME={given}: a directory of binaries (absolute), not a volume name")
        return given
    return ns.name(kind, Path(__file__).resolve().parents[3])


@dataclass
class Context:
    runtime: Runtime
    root: Path  # the repository
    work: Path  # this run's scratch directory (host), mounted at /work
    logs: Path  # this run's logs (host)
    data: Mount  # the datasets, at /data
    extra: list[Mount]  # a workload's own inputs (the integration workload's checkout at /rggs)
    timeout_s: int
    settings: dict  # the environment: images, licences, heap sizes
    run_id: str
    tier_small: bool = False
    # The result cache of a system that has one (`result_cache`): off, or on (its default).
    cache: str = "off"
    # The services the workload needs beyond SPARQL (`geosparql`, `fulltext`): an adapter
    # configures its own index for each, as its documentation recommends for the workload.
    services: tuple[str, ...] = ()
    # The most clients the workload's queries come from at once (Plan.clients): a server is given the threads
    # its documentation recommends for them.
    clients: int = 0

    @property
    def dry(self) -> bool:
        return self.runtime.dry

    def name(self, part: str) -> str:
        return ns.name(f"suite-{self.run_id}-{part}", self.root)

    def mounts(self, *more: Mount) -> list[Mount]:
        return [self.data, Mount(str(self.work), "/work", readonly=False), *self.extra, *more]

    def listen(self, port: int, fixed: bool = False) -> int:
        """The port a server listens on: its usual one in a container (Docker maps the
        suite's port to it); the suite's port on the host, unless the system can't move."""
        if fixed or isinstance(getattr(self.runtime, "inner", self.runtime), DockerRuntime):
            return port
        return self.runtime.port

    def setting(self, key: str, default: str = "") -> str:
        return self.settings.get(key) or default

    def licence(self, key: str, file: str) -> str:
        """A licence file: the setting `key`, else `file` in the licences directory
        (NRESE_LICENSES, default ~/nrese-bench/licenses) if it is there; "" if neither."""
        if self.setting(key):
            return self.setting(key)
        path = Path(self.setting("NRESE_LICENSES", str(Path.home() / "nrese-bench" / "licenses"))) / file
        return str(path) if path.is_file() else ""

    @property
    def heap(self) -> str:
        return self.setting("JAVA_HEAP", "16g")

    @property
    def memory(self) -> str | None:
        """Every container's hard memory cap, without swap: DOCKER_MEMORY, "0" for none,
        by default 90 % of Docker's memory. A run past it is killed in its container
        instead of making the host thrash (nemo-sparq on LUBM 1000, 5 October 2026); it
        couldn't have finished within the memory anyway. In a fleet job that declares its
        containers, the declaration's (ns.declared_memory): the fleet holds it outside the step's
        slice, so the slice's ceiling below isn't its (#132, fleet Spec 9)."""
        if declared := ns.declared_memory():
            return declared
        setting = self.setting("DOCKER_MEMORY")
        # Under fleet no container runs uncapped or past what the job declared: Docker can't
        # join the step's slice, so its ceiling is the slice's limit less a GiB for the driver
        # (14 Oct 2026: an uncounted 10.7 GB container in a whole-host OOM on the shared host). An
        # explicit cap above that ceiling is refused, never shrunk (PROTOCOL.md §3).
        declared = slice_limit_mib()
        ceiling = max(declared - 1024, 512) if declared is not None else None
        if setting and setting != "0":
            asked = docker_mib(setting)
            if ceiling is not None and asked > ceiling:
                raise ValueError(f"DOCKER_MEMORY={setting} ({asked} MiB) exceeds the fleet step's slice "
                                 f"({declared} MiB, {ceiling} MiB for containers): declare more ram_gb")
            return setting
        if setting == "0" and declared is None:
            return None
        total = docker_memory_bytes()
        cap = total * 9 // 10 // 1048576 if total else None
        if ceiling is not None:
            cap = min(cap or ceiling, ceiling)
        return f"{cap}m" if cap else None

    def within(self, share: float, most: int) -> str:
        """A system's own memory setting inside its container: `share` of the container's memory in whole GB, at most
        `most`; `most` itself in an uncapped one."""
        return f"{most if not self.memory else max(1, min(most, int(docker_mib(self.memory) / 1024 * share)))}G"


def docker_mib(setting: str) -> int:
    """A memory size in Docker's notation (bytes, or a number with b, k, m, g), in MiB."""
    match = re.fullmatch(r"(\d+)([bkmg]?)", setting.strip().lower())
    if not match:
        raise ValueError(f"DOCKER_MEMORY={setting}: not a size in Docker's notation (12g, 900m)")
    scale = {"": 1, "b": 1, "k": 2**10, "m": 2**20, "g": 2**30}[match.group(2)]
    return int(match.group(1)) * scale // 2**20


@dataclass
class Step:
    measured: Measured
    asserted: int | None = None
    inferred: int | None = None
    reason_ms: float | None = None  # when the system reports its reasoning time apart
    note: str = ""


@dataclass
class Endpoint:
    query: str
    update: str | None = None
    write_graph: str | None = None
    ready: str | None = None  # a GET URL that answers 200 when ready (else ASK {} on query)
    server: Server | None = None
    restart_ms: float | None = None
    # A service index built after the server started (GraphDB's GeoSPARQL plugin), apart
    # from the restart: its time, what it was and its status.
    index_ms: float | None = None
    index_note: str = ""
    index_status: str = "ok"


# --- HTTP -----------------------------------------------------------------------------------

# What post() and upload() answer, with status 0, when no answer came within their bound: a timeout of the cell,
# never the other system's fault (the bench-adoption wave recorded such counts as "failed, HTTP 0").
NO_ANSWER = "no answer within"


def timed_out(status: int, body: str) -> bool:
    """Whether a post() or upload() result is its bound running out."""
    return status == 0 and body.startswith(NO_ANSWER)


def no_answer(error: OSError, timeout: float) -> str:
    """Status 0's body: the bound when it ran out, else the reason there was no response."""
    reason = error.reason if isinstance(error, urllib.error.URLError) else error
    if isinstance(reason, TimeoutError):
        return f"{NO_ANSWER} {timeout:g} s"
    return f"no response: {reason}"[:300]


def answer(status: int, body: str) -> str:
    """A post() or upload() result for a note: its HTTP status, or why there was none."""
    return (body if status == 0 else f"HTTP {status} {body}")[:200]


def post(url: str, data: dict, accept: str = "application/sparql-results+json", timeout: float = 30) -> tuple[int, str]:
    body = urllib.parse.urlencode(data).encode()
    request = urllib.request.Request(url, data=body, headers={"Accept": accept})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")
    except OSError as e:  # URLError, ConnectionError and TimeoutError among them
        return 0, no_answer(e, timeout)


def upload(url: str, data_source: str, path: str, content_type: str, timeout: float) -> tuple[int, str]:
    """POSTs a data file (`/data/...` under `data_source`, a host directory) as the body,
    streamed from the host; a Docker volume isn't a host path, so it needs --data DIR."""
    relative = path[len("/data/"):]
    source = Path(data_source)
    if source.is_dir():
        with open(source / relative, "rb") as body:
            request = urllib.request.Request(url, data=body, method="POST",
                                             headers={"Content-Type": content_type,
                                                      "Content-Length": str((source / relative).stat().st_size)})
            try:
                with urllib.request.urlopen(request, timeout=timeout) as response:
                    return response.status, response.read().decode("utf-8", "replace")
            except urllib.error.HTTPError as e:
                return e.code, e.read().decode("utf-8", "replace")
            except OSError as e:
                return 0, no_answer(e, timeout)
    return 0, f"{path}: uploading from a Docker volume isn't supported; run with --data DIR"


def put(url: str, body: str, content_type: str, timeout: float = 60) -> int:
    request = urllib.request.Request(url, data=body.encode(), method="PUT",
                                     headers={"Content-Type": content_type})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status
    except urllib.error.HTTPError as e:
        return e.code
    except (urllib.error.URLError, ConnectionError, TimeoutError, OSError):
        return 0


def get(url: str, timeout: float = 10) -> int:
    try:
        with urllib.request.urlopen(url, timeout=timeout) as response:
            return response.status
    except urllib.error.HTTPError as e:
        return e.code
    except (urllib.error.URLError, ConnectionError, TimeoutError, OSError):
        return 0


def query_limit(ctx: "Context") -> int:
    """A server's own limit per query: the suite's query timeout (QUERY_TIMEOUT_S, which the
    driver sets), so that a query the client gave up on doesn't run on in the server beside
    the next ones; the load timeout where none is set."""
    return int(ctx.setting("QUERY_TIMEOUT_S", "0") or 0) or ctx.timeout_s


def wait_ready(ctx: Context, endpoint: Endpoint, timeout_s: float) -> bool:
    if ctx.dry:
        return True
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if endpoint.server is not None and not ctx.runtime.alive(endpoint.server):
            return False
        if endpoint.ready:
            if get(endpoint.ready) == 200:
                return True
        elif post(endpoint.query, {"query": "ASK {}"}, timeout=10)[0] == 200:
            return True
        time.sleep(0.3)
    return False


def count_all(ctx: Context, endpoint: Endpoint) -> tuple[int | None, float, str]:
    """Every statement the endpoint answers with (asserted and inferred): count, ms, error. Of a store whose data went
    into a graph of its own (Virtuoso, whose other graphs are its system's), those of that graph."""
    if ctx.dry:
        return None, 0.0, ""
    started = time.monotonic()
    graph = f"FROM <{endpoint.write_graph}> " if endpoint.write_graph else ""
    status, body = post(endpoint.query, {"query": f"SELECT (COUNT(*) AS ?n) {graph}WHERE {{ ?s ?p ?o }}"},
                        timeout=ctx.timeout_s)
    ms = (time.monotonic() - started) * 1000
    if status == 0:
        return None, ms, body  # the bound, or why nothing answered
    if status != 200:
        return None, ms, f"HTTP {status}: {body[:200]}"
    try:
        binding = json.loads(body)["results"]["bindings"][0]
        return int(next(iter(binding.values()))["value"]), ms, ""
    except (ValueError, KeyError, IndexError, StopIteration) as e:
        return None, ms, f"unreadable count: {e}"


def read_text(path: Path) -> str:
    try:
        return ANSI.sub("", path.read_text(encoding="utf-8", errors="replace"))
    except OSError:
        return ""


def last_int(pattern: str, text: str) -> int | None:
    found = re.findall(pattern, text)
    return int(found[-1]) if found else None


def image_tag(image: str) -> str:
    return image.rsplit(":", 1)[1] if ":" in image.rsplit("/", 1)[-1] else "latest"


def all_ntriples(inputs: list[str]) -> bool:
    return all(i.endswith(".nt") for i in inputs)


# --- the contract ---------------------------------------------------------------------------

class Adapter:
    key = ""
    regimes: dict[str, str] = {"none": ""}
    runtimes = {"docker", "apptainer", "rootfs"}
    answers_only = False
    serves_from_load = False
    persistent = True  # the store is on disk (a size and a restart are measured)
    # Whether the system keeps query results for repeated queries; then the suite runs the
    # queries with it off and on (ctx.cache), and `serve` must honour the setting.
    result_cache = False

    def __init__(self):
        self.server: Server | None = None

    def lazy(self, regime: str) -> bool:
        """Whether the system reasons when first asked (the count), not at load."""
        return False

    def in_memory(self, regime: str) -> bool:
        """Whether `load` leaves the server running: it serves from memory, and has no
        store size or restart to measure."""
        return self.serves_from_load

    def images(self, ctx: Context) -> list[str]:
        return []

    def builds(self) -> list[tuple[str, str]]:
        """(image, build context under benches/) for images this repository builds."""
        return []

    def script_builds(self, ctx: Context) -> list[tuple[str, str, str]]:
        """(image, build context under benches/, the Dockerfile ARG naming its source commit) for
        images a script builds from a source chosen apart from their context (benches/sparql/images.sh):
        their build label names that source commit, and a receipt without it is
        unknown."""
        return []

    def supports(self, ctx: Context, inputs: list[str], regime: str) -> str | None:
        if ctx.runtime.kind not in self.runtimes:
            return f"no {ctx.runtime.kind} path (runs: {', '.join(sorted(self.runtimes))})"
        return None

    def load(self, ctx: Context, store: str, inputs: list[str], regime: str) -> Step:
        raise NotImplementedError

    def serve(self, ctx: Context, store: str, regime: str) -> Endpoint:
        raise NotImplementedError

    def after_load(self, ctx: Context, what: str, spec: Spec) -> str:
        """A step the system's documentation runs once the data is loaded, timed apart from the load: what the
        load's note says of it."""
        done = ctx.runtime.run(spec, ctx.logs / f"{what.split()[-1]}.log", ctx.timeout_s)
        return f"{what} after it, {done.ms:.0f} ms{'' if done.ok else ', FAILED'}, not in this time"

    def start(self, ctx: Context, spec: Spec, endpoint: Endpoint, timeout_s: float | None = None) -> Endpoint:
        """Starts a server and waits until its endpoint answers; sets restart_ms."""
        started = time.monotonic()
        self.server = ctx.runtime.start(spec, ctx.logs / "server.log")
        endpoint.server = self.server
        if not wait_ready(ctx, endpoint, timeout_s or max(ctx.timeout_s, 1800)):
            raise RuntimeError(f"{self.key}: the server didn't answer; see {ctx.logs / 'server.log'}")
        endpoint.restart_ms = (time.monotonic() - started) * 1000
        return endpoint

    def stop(self, ctx: Context) -> int | None:
        if self.server is None:
            return None
        peak = ctx.runtime.stop(self.server)
        self.server = None
        return peak

    def stop_memory(self, ctx: Context) -> tuple[int | None, str, str]:
        """stop, with the peak's kind and note where the runtime knows them (Docker: anon-kernel
        or unknown, runtime.container_memory); a row of the peak carries all three."""
        ctx.runtime.last_memory = ("", "")
        peak = self.stop(ctx)
        return (peak, *ctx.runtime.last_memory)

    def version(self, ctx: Context, endpoint: Endpoint | None) -> str:
        images = self.images(ctx)
        return image_tag(images[0]) if images else "-"


# --- NRESE ----------------------------------------------------------------------------------

class Nrese(Adapter):
    key = "nrese"
    result_cache = True
    regimes = {"none": "disabled", "rdfs": "rdfs", "owl-horst": "owl-horst",
               "owl2-rl": "owl2-rl", "owl2-ql": "owl2-ql"}
    runtimes = {"docker", "apptainer", "rootfs", "process"}
    # The Docker build's output, mounted at /target: this checkout's own volume (ns.py), or a
    # directory of prebuilt binaries a job names (NRESE_TARGET_VOLUME, an absolute path).
    target_volume = target_mount("target")
    bin_setting = "NRESE_BIN"

    def source(self, ctx: Context) -> Path:
        """The source tree the server is built from."""
        return ctx.root

    def supports(self, ctx, inputs, regime):
        if not (self.source(ctx) / "Cargo.toml").is_file():
            return f"no source tree at {self.source(ctx)}"
        return super().supports(ctx, inputs, regime)

    def rust_image(self, ctx: Context) -> str:
        toolchain = (self.source(ctx) / "rust-toolchain.toml").read_text()
        channel = re.search(r'channel = "(.*)"', toolchain).group(1)
        return ctx.setting("RUST_IMAGE", f"rust:{channel}-bookworm")

    def images(self, ctx):
        # Docker runs the build in the Rust image; elsewhere NRESE is a host process.
        docker = ctx.runtime is not None and ctx.runtime.kind == "docker"
        return [self.rust_image(ctx)] if docker else []

    def binary(self, ctx: Context) -> str:
        if ctx.setting(self.bin_setting):
            return ctx.setting(self.bin_setting)
        target = self.target_dir(ctx)
        return str(target / "release" / ("nrese-server.exe" if os.name == "nt" else "nrese-server"))

    def target_dir(self, ctx: Context) -> Path:
        """The host build's output directory; a relative CARGO_TARGET_DIR is the repository's (the
        build runs in an export, removed after it)."""
        target = Path(ctx.setting("CARGO_TARGET_DIR", str(ctx.root / "target")))
        return target if target.is_absolute() else ctx.root / target

    def spec(self, ctx: Context, name: str, store: str, command: list[str], env: dict) -> Spec:
        env = {"NRESE_STORE_MODE": "on-disk", "NRESE_DATA_DIR": "/store", "RUST_LOG": "info", **env}
        if ctx.runtime.kind == "docker":
            return Spec(name, self.rust_image(ctx), ["/target/release/nrese-server", *command], env,
                        ctx.mounts(Mount(self.target_volume, "/target"), Mount(store, "/store", readonly=False)),
                        memory=ctx.memory)
        # Apptainer and processes: the host's release build, on the host.
        return Spec(name, None, [self.binary(ctx), *command], env,
                    ctx.mounts(Mount(store, "/store", readonly=False)))

    def load(self, ctx, store, inputs, regime):
        spec = self.spec(ctx, ctx.name("load"), store, ["load", *inputs],
                         {"NRESE_REASONING_MODE": self.regimes[regime]})
        log = ctx.logs / "load.log"
        measured = ctx.runtime.run(spec, log, ctx.timeout_s)
        text = read_text(log)
        return Step(measured,
                    asserted=last_int(r"bulk load complete.*?inserted=(\d+)", text),
                    inferred=last_int(r"inferred stack rematerialised.*?inferred=(\d+)", text),
                    note="load time: container start, parsing, the indexes, a synced checkpoint, the planner's statistics" +
                    (", the reasoning" if regime != "none" else ""))

    def serve(self, ctx, store, regime):
        port = ctx.listen(8080)
        host = "0.0.0.0" if ctx.runtime.kind == "docker" else "127.0.0.1"
        env = {
            "NRESE_REASONING_MODE": self.regimes[regime],
            "NRESE_BIND_ADDR": f"{host}:{port}",
            "NRESE_QUERY_TIMEOUT_MS": str(query_limit(ctx) * 1000),
            # No rate limits.
            "NRESE_READ_REQUESTS_PER_WINDOW": "100000000",
        }
        if ctx.cache == "off":
            # Repeated runs measure evaluation; on, the default cache (2% of memory) answers them.
            env["NRESE_QUERY_CACHE_BYTES"] = "0"
        if ctx.setting("QUERY_MEMORY_MIB"):
            env["NRESE_MAX_QUERY_MEMORY_BYTES"] = str(int(ctx.setting("QUERY_MEMORY_MIB")) * 1048576)
        # All queries together (default half the memory): TOTAL_QUERY_MEMORY_MIB, set to what a
        # competitor's documented configuration gives its queries (QLever's 26 GB on DBLP).
        if ctx.setting("TOTAL_QUERY_MEMORY_MIB"):
            env["NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES"] = str(int(ctx.setting("TOTAL_QUERY_MEMORY_MIB")) * 1048576)
        spec = self.spec(ctx, ctx.name("serve"), store, [], env)
        spec.port = port
        base = ctx.runtime.url(spec)
        endpoint = self.start(ctx, spec, Endpoint(f"{base}/dataset/query", f"{base}/dataset/update",
                                                ready=f"{base}/readyz"))
        if not ctx.dry:
            self.wait_write_program(base, max(ctx.timeout_s, 1800))
        return endpoint

    def wait_write_program(self, base: str, timeout_s: float) -> None:
        """Wait for preparation before timing requests. Older binaries omit the metric."""
        deadline = time.monotonic() + timeout_s
        present = False
        while (left := deadline - time.monotonic()) > 0:
            try:
                with urllib.request.urlopen(f"{base}/metrics", timeout=min(2.0, left)) as response:
                    metrics = response.read().decode("utf-8", "replace")
            except urllib.error.HTTPError as error:
                if error.code == 404 and not present:
                    return
                raise
            present |= "nrese_write_program_state" in metrics
            phase = re.search(r'^nrese_write_program_state\{repository="nrese"\} ([0123])$', metrics, re.M)
            if not present or (phase and phase[1] in "02"):
                return
            if not phase or phase[1] == "3":
                raise RuntimeError(f"{self.key}: write program preparation failed or has no valid state")
            time.sleep(min(0.3, max(0, deadline - time.monotonic())))
        raise RuntimeError(f"{self.key}: write program preparation did not finish within {timeout_s:g} s")

    def version(self, ctx, endpoint):
        if endpoint is None or ctx.dry:
            return "-"
        base = endpoint.query.rsplit("/dataset/", 1)[0]
        try:
            with urllib.request.urlopen(f"{base}/version", timeout=10) as response:
                return json.loads(response.read()).get("version", "-")
        except (OSError, ValueError):
            return "-"


class NreseOxigraph(Nrese):
    """NRESE on the Oxigraph libraries: the same server built from the branch
    baseline/pre-oxigraph-migration, the last commit before the migration to the own RDF
    libraries. Next to `nrese` it shows what the migration changed, end to end. The branch
    is checked out beside this repository (`git worktree add ../OWL-RS-baseline
    baseline/pre-oxigraph-migration`) or wherever NRESE_OXIGRAPH_SRC points."""

    key = "nrese-oxigraph"
    target_volume = target_mount("oxigraph-target")
    bin_setting = "NRESE_OXIGRAPH_BIN"

    def source(self, ctx):
        return Path(ctx.setting("NRESE_OXIGRAPH_SRC", str(ctx.root.parent / "OWL-RS-baseline")))

    def target_dir(self, ctx):
        return self.source(ctx) / "target"


class NreseFsst(Nrese):
    """NRESE with FSST-compressed vocabularies (`store.vocabulary = "fsst"`): the same build,
    its checkpoints keeping the dictionary's keys compressed. Next to `nrese` (plain, the
    default) it shows the trade-off: a smaller store and less memory against decoding."""

    key = "nrese-fsst"

    def spec(self, ctx, name, store, command, env):
        return super().spec(ctx, name, store, command, {"NRESE_VOCABULARY": "fsst", **env})


# --- the other SPARQL stores ------------------------------------------------------------------

class Qlever(Adapter):
    key = "qlever"
    result_cache = True

    def images(self, ctx):
        return [ctx.setting("QLEVER_IMAGE", "adfreiburg/qlever:0.7.0")]

    def load(self, ctx, store, inputs, regime):
        fmt = "nt" if all_ntriples(inputs) else "nq" if all(i.endswith(".nq") for i in inputs) else "ttl"
        # A dataset's documented index configuration (its Qleverfile): QLEVER_INDEX_SETTINGS,
        # the settings JSON (SETTINGS_JSON), and QLEVER_VOCABULARY_TYPE (VOCABULARY_TYPE).
        env, extra, prefix = {}, "", ""
        if ctx.setting("QLEVER_INDEX_SETTINGS"):
            env["QLEVER_INDEX_SETTINGS"] = ctx.setting("QLEVER_INDEX_SETTINGS")
            prefix = 'printf "%s" "$QLEVER_INDEX_SETTINGS" > /index/settings.json && '
            extra += " -s /index/settings.json"
        if ctx.setting("QLEVER_VOCABULARY_TYPE"):
            extra += " --vocabulary-type " + ctx.setting("QLEVER_VOCABULARY_TYPE")
        # The open-files limit raised as qlever-control's `qlever index` raises it for inputs
        # past 10 GB (ulimit -Sn 500000): the index builder writes a partial vocabulary per
        # batch, past the default 1024 (DBLP: 592 batches). One input stream: the Turtle files
        # concatenated are one Turtle document.
        prefix = 'ulimit -Sn 500000 2>/dev/null || ulimit -Sn "$(ulimit -Hn)"; ' + prefix
        script = (prefix + 'cat "$@" | /qlever/qlever-index -i /index/idx -f /dev/stdin -F ' + fmt +
                  ' -p true --stxxl-memory ' + ctx.setting("QLEVER_SORT_MEMORY", ctx.within(1 / 2, 8)) + extra)
        spec = Spec(ctx.name("load"), self.images(ctx)[0], ["sh", "-c", script, "sh", *inputs], env,
                    mounts=ctx.mounts(Mount(store, "/index", readonly=False)), workdir="/index",
                    user="root", memory=ctx.memory)
        return Step(ctx.runtime.run(spec, ctx.logs / "load.log", ctx.timeout_s),
                    note="load time: container start, parsing, all six permutations, the pattern index")

    def serve(self, ctx, store, regime):
        port = ctx.listen(7001)
        # Cache off: `-k 0`, no entries (size caps alone would still keep every small
        # result, such as a count, so a repeated run would be a cache hit). On: bounded below.
        cache = ["-k", "0"] if ctx.cache == "off" else []
        # Queries answered at once (`-j`, --num-simultaneous-queries; QLever's own default
        # is 1): QLEVER_SIMULTANEOUS_QUERIES, 8 unless set (the concurrency case's defaults
        # track sets 1, its best-configuration track the core count).
        simultaneous = ctx.setting("QLEVER_SIMULTANEOUS_QUERIES", "8")
        # The memory of queries and cache together (`-m`, MEMORY_FOR_QUERIES of a Qleverfile) and, with the cache on,
        # the cache's part of it (`-c`, CACHE_MAX_SIZE; both as `qlever-server --help` has them): QLEVER_MEMORY and
        # QLEVER_CACHE_MAX_SIZE, else three quarters (at most 16 GB) and one quarter (at most all of `-m`) of the container's.
        memory = ctx.setting("QLEVER_MEMORY", ctx.within(3 / 4, 16))
        if ctx.cache != "off":
            cache = ["-c", ctx.setting("QLEVER_CACHE_MAX_SIZE") or min(ctx.within(2 / 8, 30), memory, key=ns._bytes)]
        spec = Spec(ctx.name("serve"), self.images(ctx)[0],
                    ["/qlever/qlever-server", "-i", "/index/idx", "-p", str(port), "-n", "-j", simultaneous,
                     "-m", memory, *cache, "-s", f"{query_limit(ctx)}s"],
                    mounts=ctx.mounts(Mount(store, "/index", readonly=False)), port=port,
                    workdir="/index", user="root", memory=ctx.memory)
        base = ctx.runtime.url(spec) + "/"
        endpoint = self.start(ctx, spec, Endpoint(base, base))
        # Runtime parameters a dataset's documentation sets after the start (`qlever settings
        # KEY=VALUE`, e.g. group-by-hash-map-enabled=true for Sparqloscope): QLEVER_RUNTIME,
        # space-separated KEY=VALUE pairs, each sent as the server's own settings request.
        for pair in ctx.setting("QLEVER_RUNTIME").split():
            key, _, value = pair.partition("=")
            if not ctx.dry and get(f"{base}?{urllib.parse.urlencode({key: value})}") != 200:
                raise RuntimeError(f"qlever: the runtime parameter {pair} was not accepted")
        return endpoint


class Oxigraph(Adapter):
    key = "oxigraph"

    def images(self, ctx):
        return [ctx.setting("OXIGRAPH_IMAGE", "ghcr.io/oxigraph/oxigraph:0.5.14")]

    def load(self, ctx, store, inputs, regime, log_name="load.log"):
        files = [a for i in inputs for a in ("--file", i)]
        spec = Spec(ctx.name("load"), self.images(ctx)[0], ["load", "--location", "/store", *files],
                    mounts=ctx.mounts(Mount(store, "/store", readonly=False)), entrypoint=True,
                    memory=ctx.memory)
        loaded = ctx.runtime.run(spec, ctx.logs / log_name, ctx.timeout_s)
        note = "load time: container start, parsing, all indexes"
        if loaded.ok:
            # Its README: after the last load, to compact the database and refresh the optimizer's statistics.
            note += "; " + self.after_load(ctx, "oxigraph optimize", replace(
                spec, name=ctx.name("optimize"), command=["optimize", "--location", "/store"]))
        return Step(loaded, note=note)

    def serve(self, ctx, store, regime):
        port = ctx.listen(7878)
        spec = Spec(ctx.name("serve"), self.images(ctx)[0],
                    ["serve", "--location", "/store", "--bind", f"0.0.0.0:{port}"],
                    mounts=ctx.mounts(Mount(store, "/store", readonly=False)), port=port,
                    entrypoint=True, memory=ctx.memory)
        base = ctx.runtime.url(spec)
        return self.start(ctx, spec, Endpoint(f"{base}/query", f"{base}/update"))


# Jena's rule reasoners by regime (the reasoning kit's default for OWL is OWL Micro; set
# JENA_OWL_REASONER=OWLMiniFBRuleReasoner or OWLFBRuleReasoner for more of OWL).
JENA_REASONERS = {"rdfs": "RDFSExptRuleReasoner", "owl-horst": None}


class Jena(Adapter):
    key = "jena"
    regimes = {"none": "", "rdfs": "rdfs", "owl-horst": "owl"}

    def images(self, ctx):
        return []

    def builds(self):
        return [("nrese-bench/jena:6.3.0", "competitors/jena")]

    def image(self, ctx):
        return ctx.setting("JENA_IMAGE", "nrese-bench/jena:6.3.0")

    def in_memory(self, regime):
        return regime != "none"

    def lazy(self, regime):
        return regime != "none"

    def jvm(self, ctx):
        # Jena follows a path (`+`, `*`) by recursion (PathEngineSPARQL.ALP_1): with the JVM's default stack one through
        # 300 k nodes ended in a StackOverflowError, with this one it is answered. A stack takes the memory it uses.
        return {"JVM_ARGS": f"-Xmx{ctx.heap} -Xss1g"}

    def load(self, ctx, store, inputs, regime):
        env = self.jvm(ctx)
        if regime == "none":
            # JENA_LOADER=xloader: tdb2.xloader, Jena's loader for large data (as Sparqloscope
            # loads DBLP); else tdb2.tdbloader's parallel loader.
            command = (["tdb2.xloader", "--loc", "/store/db", "--tmpdir", "/store/tmp", *inputs]
                       if ctx.setting("JENA_LOADER") == "xloader" else
                       ["tdb2.tdbloader", "--loader=parallel", "--loc", "/store/db", *inputs])
            spec = Spec(ctx.name("load"), self.image(ctx), command, env,
                        ctx.mounts(Mount(store, "/store", readonly=False)), memory=ctx.memory)
            loaded = ctx.runtime.run(spec, ctx.logs / "load.log", ctx.timeout_s)
            note = "load time: container and JVM start, parsing, the node table, the triple indexes"
            if loaded.ok and all_ntriples(inputs):
                # Its optimizer page (https://jena.apache.org/documentation/tdb/optimizer.html): load, then tdbstats, its
                # output moved into the database once whole. It reads the default graph, so not for quads.
                note += "; " + self.after_load(ctx, "tdb2.tdbstats", replace(spec, name=ctx.name("stats"), command=[
                    "sh", "-c", "tdb2.tdbstats --loc /store/db > /store/stats.opt && mv /store/stats.opt /store/db/Data-0001/"]))
            return Step(loaded, note=note)
        # A rule reasoner over an in-memory model: Fuseki reads the data at start-up, the
        # rules run when the model is first asked (the count).
        reasoner = JENA_REASONERS[regime] or ctx.setting("JENA_OWL_REASONER", "OWLMicroFBRuleReasoner")
        content = " , ".join(f"[ ja:externalContent <file://{i}> ]" for i in inputs)
        (ctx.work / "fuseki.ttl").write_text(f"""\
@prefix fuseki: <http://jena.apache.org/fuseki#> .
@prefix ja: <http://jena.hpl.hp.com/2005/11/Assembler#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
<#service> a fuseki:Service ; fuseki:name "ds" ;
  fuseki:endpoint [ fuseki:operation fuseki:query ; fuseki:name "query" ] ,
                  [ fuseki:operation fuseki:update ; fuseki:name "update" ] ;
  fuseki:dataset <#dataset> .
<#dataset> a ja:RDFDataset ; ja:defaultGraph <#inferred> .
<#inferred> a ja:InfModel ;
  ja:reasoner [ ja:reasonerURL <http://jena.hpl.hp.com/2003/{reasoner}> ] ;
  ja:baseModel <#asserted> .
<#asserted> a ja:MemoryModel ; ja:content {content} .
""", encoding="utf-8")
        self.endpoint = self.serve_config(ctx, env, store)
        return Step(Measured(self.endpoint.restart_ms or 0.0, None, 0),
                    note=f"load time: the server's start with the data read into memory, no rule run yet; {reasoner}, "
                         "its rules run when it is first asked")

    def serve_config(self, ctx, env, store):
        port = ctx.listen(3030)
        # Fuseki's own state (FUSEKI_BASE, by default $PWD/run) goes into the run's store, which the runtime owns and
        # removes on every runtime: written into /work as the container's user (root on Docker), the suite couldn't
        # remove it and the run's cleanup failed.
        spec = Spec(ctx.name("serve"), self.image(ctx),
                    ["fuseki-server", "--config=/work/fuseki.ttl", f"--port={port}"],
                    {**env, "FUSEKI_BASE": "/store/fuseki"}, ctx.mounts(Mount(store, "/store", readonly=False)),
                    port=port, workdir="/work", memory=ctx.memory)
        base = ctx.runtime.url(spec)
        return self.start(ctx, spec, Endpoint(f"{base}/ds/query", f"{base}/ds/update"))

    def serve(self, ctx, store, regime):
        if regime != "none":
            return self.endpoint
        port = ctx.listen(3030)
        # --timeout: Fuseki stops a query at the suite's limit, as the harness does, so that a
        # query past it doesn't run on beside the next ones.
        timeout = f"--timeout={query_limit(ctx) * 1000}"
        command = ["fuseki-server", "--update", "--tdb2", "--loc=/store/db", f"--port={port}", timeout, "/ds"]
        if "geosparql" in ctx.services:
            # Jena's GeoSPARQL dataset over the TDB2 store, its documented defaults
            # (inference, query rewriting, the spatial index), the index kept in the store:
            # built at the first start, so the restart includes it.
            (ctx.work / "fuseki.ttl").write_text("""\
@prefix fuseki: <http://jena.apache.org/fuseki#> .
@prefix tdb2: <http://jena.apache.org/2016/tdb#> .
@prefix geosparql: <http://jena.apache.org/geosparql#> .
<#service> a fuseki:Service ; fuseki:name "ds" ;
  fuseki:endpoint [ fuseki:operation fuseki:query ; fuseki:name "query" ] ,
                  [ fuseki:operation fuseki:update ; fuseki:name "update" ] ;
  fuseki:dataset <#geo> .
<#geo> a geosparql:GeosparqlDataset ;
  geosparql:spatialIndexFile "/store/spatial.index" ;
  geosparql:dataset <#tdb> .
<#tdb> a tdb2:DatasetTDB2 ; tdb2:location "/store/db" .
""", encoding="utf-8")
            command = ["fuseki-server", "--config=/work/fuseki.ttl", f"--port={port}", timeout]
        spec = Spec(ctx.name("serve"), self.image(ctx), command,
                    self.jvm(ctx), ctx.mounts(Mount(store, "/store", readonly=False)),
                    port=port, memory=ctx.memory)
        base = ctx.runtime.url(spec)
        return self.start(ctx, spec, Endpoint(f"{base}/ds/query", f"{base}/ds/update"))

    def version(self, ctx, endpoint):
        return image_tag(self.image(ctx))


VIRTUOSO_ENV = {
    "DBA_PASSWORD": "bench",
    "VIRT_PARAMETERS_DIRSALLOWED": "., /data, /database, /rggs, /work, ../vad, /usr/share/proj",
    # Complete results: no row cap, no cost-based rejection.
    "VIRT_SPARQL_RESULTSETMAXROWS": "1000000000",
    "VIRT_SPARQL_MAXQUERYEXECUTIONTIME": "0",
    "VIRT_SPARQL_MAXQUERYCOSTESTIMATIONTIME": "0",
}


# NumberOfBuffers and MaxDirtyBuffers by memory in GB, its documentation's table
# (https://docs.openlinksw.com/virtuoso/rdfperformancetuning/, 16.18).
VIRTUOSO_BUFFERS = {2: (170000, 130000), 4: (340000, 250000), 8: (680000, 500000), 16: (1360000, 1000000),
                    32: (2720000, 2000000), 48: (4000000, 3000000), 64: (5450000, 4000000)}


class Virtuoso(Adapter):
    """Loads through its running server: ld_dir, its loaders, checkpoint (start-up excluded)."""

    key = "virtuoso"

    def images(self, ctx):
        return [ctx.setting("VIRTUOSO_IMAGE", "openlink/virtuoso-opensource-7:7.2.17")]

    def spec(self, ctx, name, store, port=None):
        env = dict(VIRTUOSO_ENV)
        # Worker threads (ServerThreads; Virtuoso's default 10): VIRTUOSO_SERVER_THREADS, set by the
        # concurrency case's defaults track. Else, for a workload with clients, its ini reference's
        # (https://docs.openlinksw.com/virtuoso/ch-server/): an HTTP thread and a kept connection for each
        # client, and the server's threads, which those are taken from, above them: 100 in most places.
        if ctx.setting("VIRTUOSO_SERVER_THREADS"):
            env["VIRT_PARAMETERS_SERVERTHREADS"] = ctx.setting("VIRTUOSO_SERVER_THREADS")
        elif ctx.clients:
            env["VIRT_PARAMETERS_SERVERTHREADS"] = str(max(100, 2 * ctx.clients))
            env["VIRT_HTTPSERVER_SERVERTHREADS"] = env["VIRT_HTTPSERVER_MAXKEEPALIVES"] = str(ctx.clients)
        # The buffers of its documentation's table for the container's memory (the 16 GB row where it has no
        # cap), or the case's own: VIRTUOSO_NUMBER_OF_BUFFERS and
        # VIRTUOSO_MAX_DIRTY_BUFFERS; VIRTUOSO_THREADS_PER_QUERY (ThreadsPerQuery) as the
        # BSBM V3.1 configuration sets it.
        memory = docker_mib(ctx.memory) // 1024 if ctx.memory else 16
        row = max((gb for gb in VIRTUOSO_BUFFERS if gb <= memory), default=2)
        env["VIRT_PARAMETERS_NUMBEROFBUFFERS"], env["VIRT_PARAMETERS_MAXDIRTYBUFFERS"] = map(str, VIRTUOSO_BUFFERS[row])
        for setting, parameter in (("VIRTUOSO_NUMBER_OF_BUFFERS", "NUMBEROFBUFFERS"),
                                   ("VIRTUOSO_MAX_DIRTY_BUFFERS", "MAXDIRTYBUFFERS"),
                                   ("VIRTUOSO_THREADS_PER_QUERY", "THREADSPERQUERY")):
            if ctx.setting(setting):
                env[f"VIRT_PARAMETERS_{parameter}"] = ctx.setting(setting)
        # The HTTP listener's own threads ([HTTPServer] ServerThreads; 30 in the V3.1 report's
        # virtuoso.ini): VIRTUOSO_HTTP_THREADS.
        if ctx.setting("VIRTUOSO_HTTP_THREADS"):
            env["VIRT_HTTPSERVER_SERVERTHREADS"] = ctx.setting("VIRTUOSO_HTTP_THREADS")
        # The image's virtuoso.ini calls both MaxClientConnections, which the server reads where it finds no
        # ServerThreads (viconfig.c cfg_setup): the same value under that name too.
        for section in ("PARAMETERS", "HTTPSERVER"):
            if threads := env.get(f"VIRT_{section}_SERVERTHREADS"):
                env[f"VIRT_{section}_MAXCLIENTCONNECTIONS"] = threads
        return Spec(name, self.images(ctx)[0], [], env,
                    ctx.mounts(Mount(store, "/database", readonly=False)), port=port, entrypoint=True,
                    memory=ctx.memory)

    def isql(self, ctx, command: str) -> tuple[int, str]:
        return ctx.runtime.exec(self.server, ["isql", "1111", "dba", "bench", f"exec={command}"], ctx.timeout_s)

    def parts(self, ctx, inputs: list[str], loaders: int) -> list[tuple[str, str]]:
        """Directory and mask of what each input is loaded from. One loader reads one file, so the bulk loader guide
        (https://vos.openlinksw.com/dataspace/owiki/wiki/VOS/VirtBulkRDFLoader) splits a data set into several:
        N-Triples, cut at line ends into a part for each loader, in the database's directory. A file with blank
        nodes stays whole, as a label names one node within its file only."""
        out = []
        for n, path in enumerate(inputs):
            directory, file = path.rsplit("/", 1)
            cut = f"/database/parts/{n}"
            if loaders > 1 and path.endswith(".nt") and ctx.runtime.exec(self.server, [
                    "sh", "-c", f"! grep -q -m1 '_:' {path} && mkdir -p {cut} && split -n l/{loaders} "
                                f"--additional-suffix=.nt {path} {cut}/part-"], ctx.timeout_s)[0] == 0:
                directory, file = cut, "*.nt"
            out.append((directory, file))
        return out

    def load(self, ctx, store, inputs, regime):
        self.server = ctx.runtime.start(self.spec(ctx, ctx.name("load"), store), ctx.logs / "load-server.log")
        deadline = time.monotonic() + 600
        while not ctx.dry and "Server online at 1111" not in server_log(ctx, self.server):
            if time.monotonic() > deadline or not ctx.runtime.alive(self.server):
                self.stop(ctx)
                return Step(Measured(0.0, None, 1), note="the server didn't start")
            time.sleep(0.3)
        # The guide's most: cores / 2.5.
        loaders = max(1, int(float(ns.declared_cpus() or ctx.setting("DOCKER_CPUS") or os.cpu_count() or 1) / 2.5))
        parts = self.parts(ctx, inputs, loaders)
        started = time.monotonic()
        output = []
        for directory, file in parts:
            output.append(self.isql(ctx, f"ld_dir('{directory}', '{file}', 'http://bench');")[1])
        with ThreadPoolExecutor(loaders) as pool:
            output += [r[1] for r in pool.map(lambda _: self.isql(ctx, "rdf_loader_run();"), range(loaders))]
        rc, text = self.isql(ctx, "checkpoint;")
        output.append(text)
        ms = (time.monotonic() - started) * 1000
        hosts.evidence_path(ctx.logs / "load.log").write_text("\n".join(output), encoding="utf-8")
        ctx.runtime.exec(self.server, ["sh", "-c", "rm -rf /database/parts"], ctx.timeout_s)
        peak, kind, memory_note = self.stop_memory(ctx)
        return Step(Measured(ms, peak, rc, memory_kind=kind, memory_note=memory_note),
                    note=f"load time: parsing, all indexes, the checkpoint, by {loaders} loaders; not in it: the server's "
                         f"start and cutting {sum(file == '*.nt' for _, file in parts)} of {len(inputs)} files into parts")

    def serve(self, ctx, store, regime):
        port = ctx.listen(8890, fixed=True)
        spec = self.spec(ctx, ctx.name("serve"), store, port)
        base = ctx.runtime.url(spec)
        # Every query asks for all its rows: unasked, the endpoint cuts an answer at 1,048,576 and says so only in a header.
        # Above 2,097,151, the most it can collect, it then answers with an error.
        rows = VIRTUOSO_ENV["VIRT_SPARQL_RESULTSETMAXROWS"]
        endpoint = self.start(ctx, spec, Endpoint(f"{base}/sparql?maxrows={rows}", f"{base}/sparql", write_graph="http://bench"))
        self.isql(ctx, "GRANT SPARQL_UPDATE TO \"SPARQL\"; DB.DBA.RDF_DEFAULT_USER_PERMS_SET('nobody', 7);")
        return endpoint


class MillenniumDB(Adapter):
    """MillenniumDB (benches/competitors/millenniumdb): `mdb import` builds the database,
    `mdb server` answers SPARQL at /sparql. The buffers are its documented configuration for a
    32 GB machine (Sparqloscope's docs/setup.md, DBLP): MDB_VERSIONED_BUFFER 22GB,
    MDB_UNVERSIONED_BUFFER 2GB, MDB_STRINGS_STATIC and MDB_STRINGS_DYNAMIC 4GB, and
    MDB_THREADS 2 worker threads as there (a concurrency track sets the core count); the import
    buffers MDB_IMPORT_BUFFER (4GB each for strings and tensors)."""

    key = "millenniumdb"
    runtimes = {"docker", "rootfs"}

    def images(self, ctx):
        return [ctx.setting("MILLENNIUMDB_IMAGE", "nrese-bench/millenniumdb:f1141c3")]

    def script_builds(self, ctx):
        # benches/sparql/images.sh millenniumdb: its source at MDB_COMMIT (the Dockerfile's default).
        return [(self.images(ctx)[0], "competitors/millenniumdb", "MDB_COMMIT")]

    def load(self, ctx, store, inputs, regime):
        buffer = ctx.setting("MDB_IMPORT_BUFFER", "4GB")
        spec = Spec(ctx.name("load"), self.images(ctx)[0],
                    ["mdb", "import", *inputs, "/store/db", "--buffer-strings", buffer, "--buffer-tensors", buffer],
                    mounts=ctx.mounts(Mount(store, "/store", readonly=False)), memory=ctx.memory)
        return Step(ctx.runtime.run(spec, ctx.logs / "load.log", ctx.timeout_s))

    def serve(self, ctx, store, regime):
        port = ctx.listen(1234)
        spec = Spec(ctx.name("serve"), self.images(ctx)[0],
                    ["mdb", "server", "/store/db", "--port", str(port), "--timeout", str(query_limit(ctx)),
                     "--threads", ctx.setting("MDB_THREADS", "2"),
                     "--versioned-buffer", ctx.setting("MDB_VERSIONED_BUFFER", "22GB"),
                     "--unversioned-buffer", ctx.setting("MDB_UNVERSIONED_BUFFER", "2GB"),
                     "--strings-static", ctx.setting("MDB_STRINGS_STATIC", "4GB"),
                     "--strings-dynamic", ctx.setting("MDB_STRINGS_DYNAMIC", "4GB")],
                    mounts=ctx.mounts(Mount(store, "/store", readonly=False)), port=port, memory=ctx.memory)
        base = ctx.runtime.url(spec)
        return self.start(ctx, spec, Endpoint(f"{base}/sparql"))


def server_log(ctx: Context, server: Server) -> str:
    runtime = getattr(ctx.runtime, "inner", ctx.runtime)
    if isinstance(runtime, DockerRuntime):
        return runtime.logs(server)
    return read_text(server.log) if server.log else ""


# A native store with the indexes RDF4J recommends for mixed queries.
RDF4J_REPOSITORY = """\
@prefix rep: <http://www.openrdf.org/config/repository#> .
@prefix sr: <http://www.openrdf.org/config/repository/sail#> .
@prefix sail: <http://www.openrdf.org/config/sail#> .
@prefix ns: <http://www.openrdf.org/config/sail/native#> .
[] a rep:Repository ; rep:repositoryID "bench" ;
   rep:repositoryImpl [ rep:repositoryType "openrdf:SailRepository" ;
     sr:sailImpl [ sail:sailType "openrdf:NativeStore" ; ns:tripleIndexes "spoc,posc,opsc" ] ] .
"""


class Rdf4j(Adapter):
    """Eclipse RDF4J server with a native store. Loads through the running server: the
    repository created over the REST API, each file read by SPARQL `LOAD <file:///data/…>`
    from the mounted data (server start-up excluded)."""

    key = "rdf4j"

    def images(self, ctx):
        return [ctx.setting("RDF4J_IMAGE", "eclipse/rdf4j-workbench:6.1.0-tomcat")]

    def spec(self, ctx, name, store, port):
        env = {"JAVA_OPTS": f"-Xmx{ctx.heap} -Dorg.eclipse.rdf4j.appdata.basedir=/var/rdf4j"}
        return Spec(name, self.images(ctx)[0], [], env,
                    ctx.mounts(Mount(store, "/var/rdf4j", readonly=False)), port=port,
                    entrypoint=True, memory=ctx.memory)

    def endpoint(self, ctx, spec) -> Endpoint:
        base = ctx.runtime.url(spec) + "/rdf4j-server"
        return Endpoint(f"{base}/repositories/bench", f"{base}/repositories/bench/statements",
                        ready=f"{base}/protocol")

    def load(self, ctx, store, inputs, regime):
        spec = self.spec(ctx, ctx.name("load"), store, ctx.listen(8080))
        endpoint = self.start(ctx, spec, self.endpoint(ctx, spec))
        if ctx.dry:
            self.stop(ctx)
            return Step(Measured(0.0, None, 0))
        started = time.monotonic()
        log = []
        created = put(endpoint.query, RDF4J_REPOSITORY, "text/turtle")
        rc = 0 if created in (200, 201, 204) else 1
        log.append(f"create repository: HTTP {created}")
        late, why = False, ""
        for path in inputs:
            if rc != 0:
                break
            if path.endswith(".nq"):
                # SPARQL LOAD reads into one graph; quads keep theirs through the REST API.
                status, text = upload(endpoint.update, ctx.data.source, path, "application/n-quads",
                                      ctx.timeout_s)
            else:
                status, text = post(endpoint.update, {"update": f"LOAD <file://{path}>"},
                                    timeout=ctx.timeout_s)
            log.append(f"LOAD {path}: HTTP {status} {text[:500]}")
            rc = 0 if status in (200, 204) else 1
            late, why = timed_out(status, text), f"; LOAD {path}: {answer(status, text)}" if rc else ""
        ms = (time.monotonic() - started) * 1000
        hosts.evidence_path(ctx.logs / "load.log").write_text("\n".join(log), encoding="utf-8")
        peak, kind, memory_note = self.stop_memory(ctx)
        return Step(Measured(ms, peak, rc, late, memory_kind=kind, memory_note=memory_note),
                    note="load time: SPARQL LOAD per file, all indexes; not in it: the server's start" + why)

    def serve(self, ctx, store, regime):
        spec = self.spec(ctx, ctx.name("serve"), store, ctx.listen(8080))
        return self.start(ctx, spec, self.endpoint(ctx, spec))


GRAPHDB_RULESETS = {"none": "empty", "rdfs": "rdfs", "owl-horst": "owl-horst",
                    "owl2-rl": "owl2-rl", "owl2-ql": "owl2-ql"}


class Graphdb(Adapter):
    """Offline preload for plain data, parallel load including inference otherwise.

    11.5 Free: one licensed core, two concurrent queries, five repositories; EE uses
    its licensed core count, not necessarily the host's. Edition is a requested
    configuration, not proof of entitlement. Verify the actual license before runs.
    40-bit IDs require EE here and are useful above 2**31 unique RDF values, not
    merely because EE is selected. Size the entity index for each workload.
    See 11.5/{licensing,configuring-a-repository,configuring-graphdb-memory}.html.
    The total runtime memory cap includes heap, native/direct memory and file cache.
    """

    key = "graphdb"
    regimes = GRAPHDB_RULESETS
    defaults = {"GRAPHDB_IMAGE": "ontotext/graphdb:11.5.2", "GRAPHDB_EDITION": "free",
                "GRAPHDB_ENTITY_ID_SIZE": "32", "GRAPHDB_ENTITY_INDEX_SIZE": "10000000",
                "GRAPHDB_CONTEXT_INDEX": "false", "GRAPHDB_CHECK_INCONSISTENCIES": "false"}

    def images(self, ctx):
        return [ctx.setting("GRAPHDB_IMAGE", self.defaults["GRAPHDB_IMAGE"])]

    def enterprise(self, ctx) -> bool:
        edition = ctx.setting("GRAPHDB_EDITION", self.defaults["GRAPHDB_EDITION"])
        if edition not in ("free", "enterprise"):
            raise ValueError("GRAPHDB_EDITION must be free or enterprise")
        return edition == "enterprise"

    def licence(self, ctx) -> str:
        if self.enterprise(ctx):
            return ctx.licence("GRAPHDB_LICENSE", "graphdb-enterprise.license")
        return ctx.licence("GRAPHDB_LICENSE", "graphdb.license")

    def supports(self, ctx, inputs, regime):
        unsupported = super().supports(ctx, inputs, regime)
        if unsupported:
            return unsupported
        if regime not in self.regimes:
            return f"no GraphDB ruleset for {regime}"
        try:
            self.repository_settings(ctx, regime)
            self.env(ctx, "")
        except ValueError as error:
            return str(error)
        if not self.licence(ctx):
            file = "graphdb-enterprise.license" if self.enterprise(ctx) else "graphdb.license"
            return (f"needs {file} in the licences directory, or GRAPHDB_LICENSE=/path "
                    "(it answers no queries without one)")
        return None

    def repository_settings(self, ctx, regime) -> dict[str, str]:
        enterprise = self.enterprise(ctx)
        width = ctx.setting("GRAPHDB_ENTITY_ID_SIZE", self.defaults["GRAPHDB_ENTITY_ID_SIZE"])
        if width not in ("32", "40") or (width == "40" and not enterprise):
            raise ValueError("GRAPHDB_ENTITY_ID_SIZE must be 32, or 40 with an Enterprise license")
        size = ctx.setting("GRAPHDB_ENTITY_INDEX_SIZE", self.defaults["GRAPHDB_ENTITY_INDEX_SIZE"])
        if not re.fullmatch(r"[0-9]+", size) or not 1 <= int(size) <= 2147483647:
            raise ValueError("GRAPHDB_ENTITY_INDEX_SIZE must be 1..2147483647")
        values = {"ruleset": self.regimes[regime], "entity-id-size": width, "entity-index-size": size,
                  # 11.5 reasoning.html: native equality belongs to the OWL regimes.
                  "disable-sameAs": "false" if regime in ("owl-horst", "owl2-rl", "owl2-ql") else "true"}
        for setting, predicate in (("GRAPHDB_CONTEXT_INDEX", "enable-context-index"),
                                   ("GRAPHDB_CHECK_INCONSISTENCIES", "check-for-inconsistencies")):
            value = ctx.setting(setting, self.defaults[setting])
            if value not in ("true", "false"):
                raise ValueError(f"{setting} must be true or false")
            values[predicate] = value
        return values

    def env(self, ctx, options: str) -> dict:
        for setting, option in (("GRAPHDB_PAGE_CACHE_SIZE", "-Dgraphdb.page.cache.size="),
                                ("GRAPHDB_QUERY_MEMORY_THRESHOLD", "-Dgraphdb.query.memory.threshold="),
                                ("GRAPHDB_MAX_DIRECT_MEMORY", "-XX:MaxDirectMemorySize="),
                                ("GRAPHDB_INFERENCE_CONCURRENCY", "-Dgraphdb.inference.concurrency="),
                                ("GRAPHDB_INFERENCE_BUFFER", "-Dgraphdb.inference.buffer=")):
            value = ctx.setting(setting)
            if not value:
                continue
            integer = setting in ("GRAPHDB_INFERENCE_CONCURRENCY", "GRAPHDB_INFERENCE_BUFFER")
            if not re.fullmatch(r"[1-9][0-9]*" + ("" if integer else "[kKmMgG]?"), value):
                raise ValueError(f"{setting} must be positive {'integer' if integer else 'bytes or K/M/G size'}")
            # 11.5 memory docs use page.cache.size=3G/5g and query threshold=250m.
            # Normalize our size syntax to bytes; do not rely on JVM flag parsing
            # for GraphDB properties. The native JVM flag keeps its own size syntax.
            amount = int(value[:-1]) * 1024 ** ("kmg".index(value[-1].lower()) + 1) if value[-1].isalpha() else int(value)
            if not integer and setting != "GRAPHDB_MAX_DIRECT_MEMORY":
                value = str(amount)
            options += " " + option + value
        return {"GDB_HEAP_SIZE": ctx.heap, "GDB_JAVA_OPTS": options.strip()}

    def configuration(self, ctx, regime) -> str:
        config = (ctx.root / "benches/competitors/graphdb/repo-owl2-rl.ttl").read_text(encoding="utf-8")
        for predicate, value in self.repository_settings(ctx, regime).items():
            config = re.sub(r'graphdb:' + re.escape(predicate) + r' "[^"\n]*"',
                            f'graphdb:{predicate} "{value}"', config)
        return config

    def record_configuration(self, ctx, spec, phase):
        env = dict(spec.env)
        env["GDB_JAVA_OPTS"] = re.sub(r"-Dgraphdb\.license\.file=\S+",
                                     "-Dgraphdb.license.file=<set>", env["GDB_JAVA_OPTS"])
        record = {"image": spec.image, "requested_edition": "enterprise" if self.enterprise(ctx) else "free",
                  "memory": spec.memory, "env": env}
        hosts.evidence_path(ctx.logs / f"graphdb-{phase}-config.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")

    def load(self, ctx, store, inputs, regime):
        config = self.configuration(ctx, regime)
        for path in (ctx.work / "repo.ttl", ctx.logs / "graphdb-repo.ttl"):
            path.write_text(config, encoding="utf-8")
        mode = ["preload", "-f"] if regime == "none" else ["load", "-f", "-s", "-m", "parallel"]
        # The load runs under the same licence as the server: the edition decides the cores
        # it may use and whether 40-bit IDs are allowed.
        spec = Spec(ctx.name("load"), self.images(ctx)[0],
                    ["/opt/graphdb/dist/bin/importrdf", *mode, "-c", "/work/repo.ttl", *inputs],
                    self.env(ctx, "-Dgraphdb.home=/opt/graphdb/home -Dgraphdb.license.file=/license/graphdb.license"),
                    ctx.mounts(Mount(self.licence(ctx), "/license/graphdb.license"),
                               Mount(store, "/opt/graphdb/home", readonly=False)), memory=ctx.memory)
        self.record_configuration(ctx, spec, "load")
        return Step(ctx.runtime.run(spec, ctx.logs / "load.log", ctx.timeout_s),
                    note="" if regime == "none" else "importrdf load includes inference; qualify each workload's answers")

    def serve(self, ctx, store, regime):
        port = ctx.listen(7200, fixed=True)
        licence = Mount(self.licence(ctx), "/license/graphdb.license")
        spec = Spec(ctx.name("serve"), self.images(ctx)[0], [],
                    self.env(ctx, "-Dgraphdb.license.file=/license/graphdb.license"),
                    ctx.mounts(licence, Mount(store, "/opt/graphdb/home", readonly=False)), port=port,
                    entrypoint=True, memory=ctx.memory)
        self.record_configuration(ctx, spec, "serve")
        base = ctx.runtime.url(spec)
        endpoint = self.start(ctx, spec, Endpoint(f"{base}/repositories/bench",
                                                  f"{base}/repositories/bench/statements"))
        if "geosparql" in ctx.services and not ctx.dry:
            # 11.5 geosparql-support.html: the plugin is enabled by an update, which builds
            # its index (the defaults: quad prefix tree, precision 11) before it returns.
            started = time.monotonic()
            status, text = post(endpoint.update, {"update": "INSERT DATA { [] "
                                "<http://www.ontotext.com/plugins/geosparql#enabled> \"true\" . }"},
                                timeout=ctx.timeout_s)
            endpoint.index_ms = (time.monotonic() - started) * 1000
            endpoint.index_note = f"GeoSPARQL plugin enabled (HTTP {status})"
            if timed_out(status, text):  # the driver records the index as a timeout
                endpoint.index_status, endpoint.index_note = "timeout", f"enabling GeoSPARQL: {text}"
            elif not 200 <= status < 300:
                raise RuntimeError(f"graphdb: enabling GeoSPARQL failed: {status} {text[:200]}")
        return endpoint

    def version(self, ctx, endpoint):
        if endpoint is None or ctx.dry:
            return "-"
        base = endpoint.query.rsplit("/repositories/", 1)[0]
        try:
            with urllib.request.urlopen(f"{base}/rest/info/version", timeout=10) as response:
                info = json.loads(response.read())
            metadata = {key: info[key] for key in ("productVersion", "productType")}
            if not all(isinstance(v, str) and len(v) < 80 for v in metadata.values()):
                return "-"
            hosts.evidence_path(ctx.logs / "graphdb-runtime.json").write_text(json.dumps(metadata) + "\n", encoding="utf-8")
            return metadata["productVersion"]
        except (OSError, ValueError, KeyError, TypeError):
            return "-"


class Rdfox(Adapter):
    """UNVERIFIED until a licensed run: an in-memory sandbox that imports the inputs (and,
    for OWL 2 RL, their OWL axioms as rules: importaxioms), then serves its endpoint."""

    key = "rdfox"
    regimes = {"none": "", "owl2-rl": "importaxioms"}
    serves_from_load = True
    persistent = False

    def images(self, ctx):
        return [ctx.setting("RDFOX_IMAGE", "oxfordsemantic/rdfox:7.6b")]

    def supports(self, ctx, inputs, regime):
        if not ctx.licence("RDFOX_LICENSE", "RDFox.lic"):
            return "needs RDFox.lic in the licences directory, or RDFOX_LICENSE=/path"
        return super().supports(ctx, inputs, regime)

    def load(self, ctx, store, inputs, regime):
        port = ctx.listen(12110)
        script = ["dstore create bench", "active bench", *(f"import {i}" for i in inputs)]
        if regime == "owl2-rl":
            script.append("importaxioms")
        script += [f"set endpoint.port {port}", "endpoint start"]
        (ctx.work / "load.rdfox").write_text("\n".join(script) + "\n", encoding="utf-8")
        spec = Spec(ctx.name("serve"), self.images(ctx)[0],
                    ["-license-file", "/license/RDFox.lic", "sandbox", "/work", "exec /work/load.rdfox"],
                    mounts=ctx.mounts(Mount(ctx.licence("RDFOX_LICENSE", "RDFox.lic"), "/license/RDFox.lic")),
                    port=port, entrypoint=True, keep_stdin=True, memory=ctx.memory)
        base = ctx.runtime.url(spec) + "/datastores/bench/sparql"
        self.endpoint = self.start(ctx, spec, Endpoint(base, base), timeout_s=ctx.timeout_s)
        return Step(Measured(self.endpoint.restart_ms or 0.0, None, 0),
                    note="in memory; start-up included; UNVERIFIED")

    def serve(self, ctx, store, regime):
        return self.endpoint


class Anzograph(Adapter):
    """In memory (at most 8 GB unregistered); loads with SPARQL LOAD into the running
    server, start-up excluded. Docker only."""

    key = "anzograph"
    serves_from_load = True
    persistent = False
    runtimes = {"docker"}

    def images(self, ctx):
        return [ctx.setting("ANZOGRAPH_IMAGE", "cambridgesemantics/anzograph:3.5.0")]

    def load(self, ctx, store, inputs, regime):
        port = ctx.listen(7070, fixed=True)
        # Its own files live in /data, so the datasets are mounted at /bench.
        mounts = [Mount(ctx.data.source, "/bench"), *ctx.extra]
        spec = Spec(ctx.name("serve"), self.images(ctx)[0], [], mounts=mounts, port=port, entrypoint=True)
        base = ctx.runtime.url(spec) + "/sparql"
        self.endpoint = self.start(ctx, spec, Endpoint(base, base), timeout_s=900)
        started, rc, output, late, why = time.monotonic(), 0, [], False, ""
        for path in inputs:
            path = "/bench/" + path[len("/data/"):] if path.startswith("/data/") else path
            if ctx.dry:
                ctx.runtime.echo(f"    [http] LOAD WITH 'global' <file:{path}>")
                continue
            status, body = post(base, {"update": f"LOAD WITH 'global' <file:{path}>"}, timeout=ctx.timeout_s)
            output.append(f"{path}: HTTP {status} {body[:500]}")
            if rc == 0 and status != 200:  # the first unsuccessful file decides
                rc, late, why = 1, timed_out(status, body), f"; LOAD {path}: {answer(status, body)}"
        ms = (time.monotonic() - started) * 1000
        hosts.evidence_path(ctx.logs / "load.log").write_text("\n".join(output), encoding="utf-8")
        peak, kind, memory_note = memory_now(self.server)  # it serves on: its peak so far
        return Step(Measured(ms, peak, rc, late, memory_kind=kind, memory_note=memory_note),
                    note="server start-up excluded; in memory" + why)

    def serve(self, ctx, store, regime):
        return self.endpoint


# --- reasoners without SPARQL: their closure answered by Oxigraph -----------------------------

class ClosureAdapter(Adapter):
    answers_only = True
    persistent = False  # the store and its restart are Oxigraph's

    def serve(self, ctx, store, regime):
        """Oxigraph over the inputs and the closure (its load isn't measured). Statements
        with a literal subject (generalised RDF, which the reference closure contains) are
        left out: no store holds them, and no query can ask for them."""
        closure = ctx.work / "closure.nt"
        if not ctx.dry and closure.exists():
            with open(closure, encoding="utf-8", errors="replace") as source, \
                    open(ctx.work / "closure.rdf.nt", "w", encoding="utf-8") as target:
                target.writelines(line for line in source if not line.startswith('"'))
        oxigraph = Oxigraph()
        step = oxigraph.load(ctx, store, [*self.inputs, "/work/closure.rdf.nt"], "none", "answer-store.log")
        if not step.measured.ok:
            raise RuntimeError(f"{self.key}: Oxigraph couldn't load the closure")
        endpoint = oxigraph.serve(ctx, store, "none")
        self.server = oxigraph.server
        endpoint.update = None
        return endpoint

    def images(self, ctx):
        return Oxigraph().images(ctx)

    def closure_size(self, ctx) -> int | None:
        path = ctx.work / "closure.nt"
        if ctx.dry or not path.exists():
            return None
        with open(path, "rb") as f:
            return sum(1 for _ in f)


class Nemo(ClosureAdapter):
    """Nemo (TU Dresden's Rust datalog engine) on an OWL 2 RL encoding. Three encodings, each
    a system of its own so that every Nemo number names its encoding
    (benches/reasoning/nemo/): `nemo`, the general translation of the W3C rule tables;
    `nemo-schemafirst`, the same rules with every schema pattern folded into a small
    relation first; `nemo-sparq`, sparq's LUBM-tailored encoding, vendored unchanged. The
    image holds only the pinned Nemo binary; the rules are mounted from the repository, so
    a run always uses the committed file, and its SHA-256 goes into the step's note."""

    key = "nemo"
    regimes = {"owl2-rl": "owl2-rl"}
    rules = "owl2rl.rls"

    def builds(self):
        return [("nrese-bench/nemo", "reasoning/nemo")]

    def supports(self, ctx, inputs, regime):
        if not all_ntriples(inputs):
            return "its rules read one N-Triples file; the inputs aren't N-Triples"
        return super().supports(ctx, inputs, regime)

    def program(self) -> str:
        """Shell lines that leave the program to run in /tmp/rules.rls."""
        return f"cp /rules/{self.rules} /tmp/rules.rls"

    def load(self, ctx, store, inputs, regime):
        self.inputs = inputs
        directory = ctx.root / "benches/reasoning/nemo"
        source = directory / self.rules
        digest = hashlib.sha256(source.read_bytes()).hexdigest()[:16] if source.exists() else "?"
        script = (f'mkdir -p /tmp/in /tmp/nemo && cat "$@" > /tmp/in/input.nt && {self.program()} && '
                  'nmo -I /tmp/in -D /tmp/nemo -o --report short /tmp/rules.rls && '
                  'cp /tmp/nemo/inferred.nt /work/closure.nt')
        spec = Spec(ctx.name("load"), self.builds()[0][0], ["sh", "-c", script, "sh", *inputs],
                    mounts=ctx.mounts(Mount(str(directory), "/rules")), memory=ctx.memory)
        log = ctx.logs / "load.log"
        measured = ctx.runtime.run(spec, log, ctx.timeout_s)
        reasoning = last_int(r"Reasoning: +(\d+)ms", read_text(log))
        return Step(measured, inferred=self.closure_size(ctx), reason_ms=reasoning,
                    note=f"encoding {self.rules} sha256 {digest}; load time includes concatenating the inputs")


class NemoSchemaFirst(Nemo):
    key = "nemo-schemafirst"
    rules = "owl2rl-schemafirst.rls"


class NemoSparq(Nemo):
    """sparq's LUBM-tailored encoding (benches/reasoning/nemo/sparq/README.md): the file
    unchanged; on a copy, its input placeholder filled in, its own export dropped, and the
    suite's output rule (the derived statements that weren't asserted) appended."""

    key = "nemo-sparq"
    rules = "sparq/owl-rl.rls"

    def supports(self, ctx, inputs, regime):
        # Its rules are the OWL rules the LUBM TBox uses: elsewhere its closure is
        # incomplete by design, not a result.
        if not any(Path(path).name == "univ-bench.nt" for path in inputs):
            return "LUBM-tailored: its rules cover the LUBM TBox (univ-bench) only"
        return super().supports(ctx, inputs, regime)

    def program(self) -> str:
        output = ("INFERRED(?s, ?p, ?o) :- closed(?s, ?p, ?o), ~triple(?s, ?p, ?o) .\n"
                  "@export INFERRED :- ntriples { resource = \"inferred.nt\" } .\n")
        return (f"sed -e 's/@@DATA@@/input.nt/' -e '/^@export closed/d' /rules/{self.rules} > /tmp/rules.rls && "
                f"printf '{output}' >> /tmp/rules.rls")


class Owlrl(ClosureAdapter):
    """The reference OWL 2 RL closure (pure Python): small tiers only."""

    key = "owlrl"
    regimes = {"rdfs": "rdfs", "owl2-rl": "owl2-rl"}

    def builds(self):
        return [("nrese-bench/owlrl-oracle", "reasoning/oracle")]

    def supports(self, ctx, inputs, regime):
        if not ctx.tier_small:
            return "the reference closure runs on the small tiers only"
        if not all_ntriples(inputs):
            return "reads N-Triples only"
        return super().supports(ctx, inputs, regime)

    def load(self, ctx, store, inputs, regime):
        self.inputs = inputs
        spec = Spec(ctx.name("load"), self.builds()[0][0],
                    ["python", "/oracle/owlrl_materialise.py", "--profile", self.regimes[regime],
                     "--out", "/work/closure.nt", *inputs], mounts=ctx.mounts(), memory=ctx.memory)
        log = ctx.logs / "load.log"
        measured = ctx.runtime.run(spec, log, ctx.timeout_s)
        seconds = re.findall(r"inferred triples in ([0-9.]+) s", read_text(log))
        return Step(measured, asserted=last_int(r"asserted: (\d+)", read_text(log)),
                    inferred=self.closure_size(ctx),
                    reason_ms=float(seconds[-1]) * 1000 if seconds else None)


ADAPTERS = {a.key: a for a in (Nrese, NreseOxigraph, NreseFsst, Qlever, Oxigraph, Jena, Virtuoso, MillenniumDB, Rdf4j,
                                 Graphdb, Rdfox, Anzograph, Nemo, NemoSchemaFirst, NemoSparq, Owlrl)}


def adapter(key: str) -> Adapter | None:
    cls = ADAPTERS.get(key)
    return cls() if cls else None


def warn(text: str):
    print(text, file=sys.stderr)
