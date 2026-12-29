"""What a comparison's record says (benches/fast/compete.py, compete.json): a statement for each comparator, or
exactly why there is none.

Spec: benches/PROTOCOL.md §2 (a time counts only when its answer has been checked), §3 (a system with a result cache
runs with it off and on, both reported) and §4 (independent repetitions, interleaved)."""
import contextlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "fast"))
import isolation  # noqa: E402,F401
import compete  # noqa: E402
import fast  # noqa: E402
from suitekit import driver, runtime, versus  # noqa: E402
from suitekit.adapters import Endpoint, Step  # noqa: E402
from suitekit.answers import TimingVerdicts  # noqa: E402
from suitekit.schema import Result, Writer, read  # noqa: E402
from suitekit.workloads import Plan  # noqa: E402

READS = ("benches/",)


def competed(case: dict, runs: int, run_case=None, docker=None, suite=None, failing=None, then=(),
             counts_only=False) -> tuple[dict, list[list[str]]]:
    """`fast.py compete` on CASE alone: its entry in compete.json, and the argv of every suite run it starts. Nothing
    runs: NRESE's own runs are `run_case`'s records, its containers `docker`'s answers, a suite run is `suite`'s (its
    options) and leaves no rows; `failing`: a suite run ends with this code, having said this much; `then`: the cases
    asked for after it. The entry's `exit` is compete's own exit code, its `programs` those of the build that the image
    is asked about (clib.py)."""
    done = subprocess.CompletedProcess([], 0, "", "")
    suites, asked = [], []

    def launch(start, command, **kwargs):
        if command[0] == "git":
            return start(command, **{k: v for k, v in kwargs.items() if k != "environ"})
        if any(str(part).endswith("suite.py") for part in command):
            suites.append(command)
            if failing:
                kwargs["stdout"].write(failing[1])
            if suite and not failing:
                options = driver.arguments(command[command.index("run") + 1:])
                options.environ = kwargs["environ"]
                suite(options)
        return subprocess.CompletedProcess(command, failing[0], "", "") if failing else done

    args = SimpleNamespace(cases=",".join(c["name"] for c in (case, *then)), areas=None, systems=None, runs=runs, licensed=False,
                           counts_only=counts_only)
    with tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as patched:
        root = Path(tmp).resolve()
        for target, name, value in (
                (fast, "load_cases", lambda: [case, *then]), (fast, "ensure_data", lambda spec: {}),
                (fast.manifest, "git", lambda root: {}),
                (fast, "pin_images", lambda tags, programs=(): asked.extend(programs)), (fast, "pinned", lambda tag: tag),
                (fast, "quiet_slot", lambda what: contextlib.nullcontext({})), (fast, "SCRATCH", root / "scratch"),
                (fast, "run_case", run_case), (fast, "docker", docker or (lambda argv, **kwargs: done)),
                (fast.hosts, "launch", launch), (compete, "results_home", lambda: root)):
            patched.enter_context(patch.object(target, name, value))
        (root / "scratch").mkdir()
        code = compete.compete(args)
        report = json.loads(next(root.glob("*/compete.json")).read_text(encoding="utf-8"))
    return {**report["cases"][case["name"]], "exit": code, "nrese": report.get("nrese"), "cores": report.get("cores"),
            "programs": set(asked)}, suites


class TheSameWork(unittest.TestCase):
    """Spec: PROTOCOL.md §2, both sides of a comparison do the same work. A reference reasoner reads the case's
    ontology alone, so NRESE is timed on that one too, not on the second file its own case also checks."""

    def test_a_case_s_second_file_stays_out_of_its_comparison(self):
        case = next(c for c in fast.load_cases() if c["name"] == "dl-datatypes")
        self.assertIn("data_alt", case)
        self.assertEqual(compete.runner(case, "hermit", "dl"), ("dl", ""))
        timed = compete.once(case)
        self.assertNotIn("data_alt", timed)
        self.assertEqual((timed["data"], timed["check"]), (case["data"], {"answer": "expect.answer"}))

    def test_the_record_names_the_file_both_sides_read(self):
        sides = Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30)])
        case = {**DL, "systems": ["hermit:dl"], "data_alt": "another file"}
        found = competed(case, 1, sides.run_case, sides.docker)[0]["comparisons"]["dl"]
        self.assertEqual((found.get("data"), sides.cases[0]["data"]), (DL["data"], DL["data"]))


class FailedStart(unittest.TestCase):
    def test_a_container_docker_refuses_to_start_keeps_docker_s_whole_error(self):
        # A store's load failed at every start and its record held the head of the command line, cut, so the
        # cause was lost. The whole error, and never the command: it carries the container's environment.
        why = ("docker: Error response from daemon: failed to create task for container: " + "the reason, at length; " * 20
               + "no space left on device")

        def docker(argv, check=False, text=False, **kwargs):
            if check:
                raise subprocess.CalledProcessError(125, argv, stderr=why if text else why.encode())
            return subprocess.CompletedProcess(argv, 125, "" if text else b"", why if text else why.encode())

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            suite = driver.Suite(driver.arguments(["--runtime", "process", "--data", tmp, "--results", str(root / "r")]),
                                 {}, {}, root)
            suite.say = Mock()
            suite.runtime = rt = runtime.DockerRuntime(suite.scratch, 1, echo=Mock())
            rt.by_id = False  # images by tag: the pins are test_job_namespace's
            spec = runtime.Spec("loader", "image", ["load"], {"PASSWORD": "never-log-this"})
            system = SimpleNamespace(load=lambda ctx, *_: Step(rt.run(spec, ctx.logs / "load.log", 5)),
                                     stop=lambda ctx: None)
            with patch.object(rt, "new_store", return_value="store"), patch.object(rt, "names", return_value=[]), \
                    patch.object(runtime, "run_quiet", return_value=subprocess.CompletedProcess([], 0, "", "")), \
                    patch.object(runtime.subprocess, "run", side_effect=docker):
                suite.cycle(Plan("fast", "case~plain"), "jena", system, "none", 1)
            rows = read(suite.results / "results.csv")
        notes = compete.summarise_suite(rows)["jena"]["notes"]
        self.assertEqual(len(notes), 1, notes)
        self.assertIn(why, notes[0])
        self.assertNotIn("never-log-this", notes[0])


class FailedRequests(unittest.TestCase):
    def test_the_first_error_of_each_kind_under_load_is_in_the_record(self):
        # A store broke down at 64 clients and the record held only a number of errors: nobody could say why.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "queries").mkdir()
            (root / "queries" / "q1.rq").write_text("ASK {}", encoding="utf-8")
            (root / "logs").mkdir()
            suite = driver.Suite(driver.arguments(["--runtime", "process", "--data", tmp, "--results", str(root / "r"),
                                                   "--query-runs", "1"]), {}, {}, root)
            suite.say = Mock()

            def client(command, log):
                report = {"queries": [{"id": "q1", "rows": 1, "first_ms": 1.0, "latencies_ms": [1.0]}]}
                if "--clients" in command:
                    report["throughput"] = {
                        "errors": 7, "completed": 40, "queries_per_s": 10.0, "per_query": [{"id": "q1", "p99_ms": 9.0}],
                        "first_errors": [{"kind": "HTTP 503 Service Unavailable", "count": 6, "first": "no free thread"},
                                         {"kind": "timeout", "count": 1, "first": "operation timed out"}]}
                Path(command[command.index("--report-json") + 1]).write_text(json.dumps(report), encoding="utf-8")
                return 0

            suite.host_command = client
            base = dict(date="d", host="h", runtime="docker", system="virtuoso", version="-", publish="free",
                        workload="fast", tier="c~plain", regime="none", run=1, cache="-")
            suite.queries(SimpleNamespace(logs=root / "logs"),
                          Plan("fast", "c~plain", queries=root / "queries", clients=[64]), "virtuoso",
                          SimpleNamespace(answers_only=False), SimpleNamespace(query="http://x/sparql"), base, 1)
            rows = read(suite.results / "results.csv")
        note = compete.summarise_suite(rows)["virtuoso"]["clients"]["clients-64"]["note"]
        self.assertIn("no free thread", note)
        self.assertIn("operation timed out", note)


class BothViews(unittest.TestCase):
    """Every query is asked by a plain client and by the same client acknowledging at once, each view from the same
    start: a server of its own, its caches empty. The second would else time what the first left in them."""

    def cycle(self, received="9", clients=(), wrong="", fails=False, lost=False, **system):
        """The servers' life, results.csv, prompt.csv and the prompt view's answer verdicts of NRESE and QLever, each in
        both cache modes; `received`: how often the library says it acknowledged a receipt; `wrong`: whose server
        answers otherwise at its own address; `fails`: every query does; `lost`: a restarted server has no such address."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "queries").mkdir()
            (root / "queries" / "q1.rq").write_text("ASK {}", encoding="utf-8")
            suite = driver.Suite(driver.arguments(["--runtime", "process", "--data", tmp, "--results", str(root / "r"),
                                                   "--query-runs", "1", "--cache", "off,on", "--answers", "full",
                                                   "--answers-reference", "qlever"]), {}, {}, root)
            life = []

            def client(command, log, environ=None):
                life.append("prompt" if environ else "plain")
                if environ and received is not None:
                    Path(environ["PROMPT_ACK_COUNT"]).write_text(received, encoding="utf-8")
                ms = 1.0 if environ else 44.0
                level = {"errors": 0, "completed": 40, "queries_per_s": 1.0, "per_query": [{"id": "q1", "p99_ms": ms}]}
                Path(command[command.index("--report-json") + 1]).write_text(json.dumps(
                    {"queries": [{"id": "q1", "error": "HTTP 500"} if fails else {"id": "q1", "rows": 1, "first_ms": ms, "latencies_ms": [ms]}],
                     "throughput": level if "--clients" in command else None}), encoding="utf-8")
                return 0

            suite.say, suite.host_command, suite.prompt_library = Mock(), client, root / "library.so"
            suite.runtime.direct = Mock(side_effect=["direct", None, None] * 2) if lost else lambda server, url: f"{url}?direct"
            answer = lambda url, *_, **__: (200, json.dumps({"head": {"vars": ["x"]}, "results": {"bindings": [
                {"x": {"type": "literal", "value": "wrong" if wrong and "direct" in url and key == wrong else "right"}}]}}))
            store = SimpleNamespace(**{**dict(
                result_cache=True, persistent=True, answers_only=False, in_memory=lambda regime: False, lazy=lambda regime: False,
                load=lambda *_: Step(runtime.Measured(1.0, None, 0)), version=lambda *_: life.append("version") or "-",
                serve=lambda ctx, *_: life.append(f"start, cache {ctx.cache}") or Endpoint("http://x/sparql"),
                stop=lambda ctx: life.append("stop") or 23), **system})
            with patch.object(driver, "count_all", side_effect=lambda *_: life.append("count") or (1, 1.0, "")), \
                    patch.object(driver, "capped_post", answer):
                for key in ("nrese", "qlever"):
                    suite.cycle(Plan("fast", "c~plain", queries=root / "queries", clients=list(clients)), key, store, "none", 1)
            rows, prompt = (read(p) if (p := suite.results / f"{name}.csv").exists() else [] for name in ("results", "prompt"))
            self.assertEqual([r.task for r in suite.written], [r["task"] for r in rows])
            answered = {v["system"]: v["verdict"] for v in suite.prompt_answers.verdicts()}
        return life[:len(life) // 2], rows, prompt, answered

    def test_each_view_and_cache_mode_starts_on_a_fresh_server(self):
        life, rows, prompt, answered = self.cycle()
        self.assertEqual(life, [step for cache in ("off", "on") for view in ("plain", "prompt")
                                for step in (f"start, cache {cache}", "version", "count", view, "stop")])
        self.assertEqual(answered, {"nrese": "ok", "qlever": "reference"})
        times = lambda found: {(r["cache"], r["ms"]) for r in found if r["task"] == "query"}
        self.assertEqual(times(rows), {("off", "44.00"), ("on", "44.00")})
        self.assertEqual(times(prompt), {("off", "1.00"), ("on", "1.00")})
        found = compete.with_prompt(compete.verdicts(compete.summarise_suite(rows)), rows, prompt)
        for system in ("qlever", "qlever (cache on)"):
            self.assertEqual([found[system][k] for k in ("their_query_ms", "nrese_query_ms", "prompt_their_query_ms",
                                                         "prompt_nrese_query_ms")], [44.0, 44.0, 1.0, 1.0])

    def test_a_store_that_can_t_start_again_keeps_the_plain_view_alone(self):
        life, _, prompt, _ = self.cycle(persistent=False)
        self.assertEqual((life, prompt), (["start, cache off", "version", "count", "plain", "stop"], []))

    def test_a_prompt_server_that_doesn_t_start_costs_its_own_view_alone(self):
        starts = []

        def serve(ctx, *_):
            starts.append(ctx.cache)
            if len(starts) == 2:  # NRESE's prompt server with the cache off
                raise RuntimeError("the port is taken")
            return Endpoint("http://x/sparql")

        _, rows, prompt, _ = self.cycle(serve=serve)
        self.assertEqual(starts, ["off", "off", "on", "on"] * 2)
        self.assertEqual({(r["system"], r["cache"]) for r in rows if r["task"] == "query" and r["status"] == "ok"},
                         {(s, c) for s in ("nrese", "qlever") for c in ("off", "on")})
        self.assertEqual({r["status"] for r in rows}, {"ok"})
        self.assertEqual([(r["system"], r["cache"], r["item"], r["note"]) for r in prompt if r["status"] != "ok"],
                         [("nrese", "off", "*", "the port is taken")])

    def test_the_timed_server_s_own_answers_are_the_ones_checked(self):
        self.assertEqual(self.cycle(wrong="nrese")[3], {"nrese": "wrong", "qlever": "reference"})

    def test_a_client_that_acknowledged_nothing_at_once_is_refused(self):
        # Two queries are sent one after the other; one, then 40 under 32 clients: fewer receipts acknowledged are no such view.
        for received in (None, "", "0", "1"):
            with self.subTest(received=received):
                _, rows, prompt, _ = self.cycle(received=received)
                self.assertEqual({(r["item"], r["status"], r["ms"]) for r in prompt if r["task"] == "query"}, {("*", "failed", "")})
                self.assertEqual({r["status"] for r in rows}, {"ok"})
        level = lambda received: {r["status"] for r in self.cycle(received=received, clients=(32,))[2] if r["item"] == "clients-32"}
        self.assertEqual((level("40"), level("41")), ({"failed"}, {"ok"}))
        refused = {r["note"] for r in self.cycle(received="40", clients=(32,))[2] if r["item"] == "clients-32"}
        self.assertEqual(refused, {"no throughput report: the client acknowledged 40 receives at once for 41 queries"})

    def test_only_a_view_that_took_place_can_hold_a_store_s_failure(self):
        # Every query failed. The library leaves its count at the client's end, 0 too: without one it never loaded, and a server
        # without an address was never asked.
        for what, received, lost, items in (("no count", None, False, {"*"}), ("a count of 0", "0", False, {"q1"}), ("no address", "0", True, {"*"})):
            with self.subTest(what):
                prompt = self.cycle(received, fails=True, lost=lost)[2]
                self.assertEqual({(r["item"], r["status"]) for r in prompt if r["task"] == "query"}, {(item, "failed") for item in items})

    def test_a_query_that_timed_out_at_first_is_owed_no_receipt(self):
        # One query answered three times, one never: three receipts are all there can be.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            report = {"queries": [{"id": "a", "first_ms": 1.0, "latencies_ms": [1.0, 1.0]},
                                  {"id": "b", "first_ms": None, "latencies_ms": [], "error": "operation timed out"}], "throughput": None}
            (root / "r.json").write_text(json.dumps(report), encoding="utf-8")
            suite = driver.Suite.__new__(driver.Suite)
            suite.prompt_library = root / "library.so"
            command = ["harness", "--warmup", "1", "--report-json", str(root / "r.json")]
            for received in (3, 2):
                suite.host_command = lambda *_, environ: Path(environ["PROMPT_ACK_COUNT"]).write_text(str(received), encoding="utf-8")
                if received == 3:
                    suite.client(command, root / "r.txt", True)
                else:
                    self.assertRaises(ValueError, suite.client, command, root / "r.txt", True)


class ReplayedLog(unittest.TestCase):
    def test_its_queries_are_in_the_record(self):
        # They were taken for several cases' and split by a name they don't carry: none was left.
        case = {"name": "log", "semantics": "none", "data": "social people=10", "queries": "@cache-log", "cap_gb": 4,
                "systems": ["qlever:plain"]}

        def suite(options):
            writer = Writer(Path(options.results) / "results.csv")
            for system in ("nrese", "qlever"):
                base = dict(date="d", host="h", runtime="docker", version="-", publish="free", workload="fast",
                            tier="log~plain", regime="none", run=1, system=system)
                writer.write(Result(**base, task="load", ms=1.0))
                writer.write(Result(**base, task="query", item="00000", repeat=1, ms=5.0, rows=1))

        found, _ = competed(case, 1, suite=suite)
        self.assertEqual(found["comparisons"]["plain"]["verdicts"]["qlever"]["queries_compared"], 1)


class CountOfEverything(unittest.TestCase):
    """LUBM under OWL-Horst beside a store that reasons when it is asked: counting every statement, a step of the
    suite's own and no query of the benchmark, made it derive everything at once and run out of memory."""

    def test_the_case_leaves_the_count_out(self):
        case = next(c for c in fast.load_cases() if c["name"] == "horst-lubm10")
        seen = []
        competed({**case, "systems": ["jena:owl-horst"]}, 1, suite=lambda options: seen.append(options.environ.get("SKIP_COUNT")))
        self.assertEqual(seen, ["1"])

    def test_a_count_left_out_costs_no_verdict(self):
        base = dict(date="d", host="h", runtime="docker", version="-", publish="free", workload="fast", tier="c~plain",
                    regime="none", run=1)
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system, ms in (("nrese", 10.0), ("jena", 40.0)):
                writer.write(Result(**base, system=system, task="load", ms=1000.0))
                writer.write(Result(**base, system=system, task="count", status="skipped", note="SKIP_COUNT=1"))
                writer.write(Result(**base, system=system, task="query", item="q1", repeat=1, ms=ms, rows=5))
            rows = read(Path(tmp) / "results.csv")
        found = compete.verdicts(compete.summarise_suite(rows))["jena"]
        self.assertEqual((found["nrese_query_ms"], found["their_query_ms"]), (10.0, 40.0))


class Images(unittest.TestCase):
    def test_an_image_one_track_built_serves_the_next_and_goes_after_the_last(self):
        # A job runs an image by the ID it had at its first use (ns.pin_images). The first track removed the image it
        # had built, so the second built another and still asked for the first one's ID: every load failed.
        tag, images, pins, served = "nrese-bench/jena:6.3.0", {}, {}, []

        def suite(options):
            made = [] if tag in images else [tag]
            for image in made:
                images[image] = f"sha256:{len(served)}"
            served.append(pins.setdefault(tag, images[tag]) in images.values())
            if not options.keep:
                for image in made:
                    del images[image]
            results = Path(options.results)
            results.mkdir(parents=True, exist_ok=True)
            left = {"images": made if options.keep else []}
            (results / "manifest.json").write_text(json.dumps({"invocations": [{"cleanup": {"residuals": left}}]}),
                                                   encoding="utf-8")

        def docker(argv, **kwargs):
            if argv[:2] == ["image", "rm"]:
                images.pop(argv[2])
            return subprocess.CompletedProcess(argv, 0, "", "")

        with patch.object(compete, "TOOLBOX", Path("no-toolbox-here"), create=True):
            competed({"name": "lookups", "semantics": "none", "data": "social people=10", "queries": "lookups",
                      "cap_gb": 4, "tracks": {"defaults": {}, "best": {}}, "systems": ["jena:plain"]}, 1, docker=docker,
                     suite=suite)
        self.assertEqual(served, [True, True])
        self.assertEqual(images, {})


class CacheModes(unittest.TestCase):
    def test_every_suite_run_measures_the_result_caches_off_then_on(self):
        # PROTOCOL.md section 3: a system with a result cache runs twice, off, then on after a restart. The driver
        # does so for each system that has one when it is asked for both modes.
        case = {"name": "lookups", "semantics": "none", "data": "social people=10", "queries": "lookups", "cap_gb": 4,
                "tracks": {"defaults": {}, "best": {"QLEVER_SIMULTANEOUS_QUERIES": "16"}},
                "systems": ["qlever:plain", "oxigraph:plain"]}
        _, suites = competed(case, 3)
        self.assertEqual([driver.arguments(argv[argv.index("run") + 1:]).cache for argv in suites], [["off", "on"]] * 2)

    def test_memory_is_compared_in_the_cache_mode_the_times_are(self):
        # versus.py: cache modes are compared like with like, NRESE's off against a system without a cache. The peak
        # of the server that filled its result cache is another mode's.
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system, peaks in (("nrese", {"off": 300, "on": 900}), ("oxigraph", {"-": 600})):
                base = dict(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                            workload="fast", tier="c~plain", regime="none", run=1)
                writer.write(Result(**base, task="load", ms=1000.0))
                for cache, peak in peaks.items():
                    writer.write(Result(**base, cache=cache, task="query", item="q1", repeat=1, ms=10.0, rows=1))
                    writer.write(Result(**base, cache=cache, task="serve", peak_mib=peak, memory_kind="anon-kernel"))
            (entry,) = versus.versus(Path(tmp))
        self.assertEqual(entry["memory"]["ratio"], 0.5)


DL = {"name": "number", "semantics": "dl", "data": "dl-number n=4", "tool": "tableau", "repeat": 5, "cap_gb": 4,
      "metric": "whole_ms", "check": {"answer": "expect.answer"}, "systems": ["hermit:dl", "konclude:dl"]}
RULES = {"name": "closure", "semantics": "custom", "data": "graph nodes=4", "cap_gb": 6, "metric": "reason.p50_ms",
         "args": ["--reason", "custom", "--reason-runs", "15"], "check": {"q.paths.value": "expect.path_pairs"},
         "systems": ["nemo:custom"]}


class Sides:
    """Both sides of a reasoner comparison, scripted: each run of a side takes its next reading. `order` lists the
    sides as they ran, `cases` the case each of NRESE's runs was given."""

    def __init__(self, nrese, **others):
        self.readings = {"nrese": iter(nrese), **{name: iter(found) for name, found in others.items()}}
        self.order, self.cases, self.limits = [], [], []

    def run_case(self, case, label, rep):
        self.order.append("nrese")
        self.cases.append(case)
        status, ms, answer = next(self.readings["nrese"])
        (path,) = case.get("check") or {"answer": None}
        checks = [{"path": path, "expected": answer, "got": answer, "ok": True}] if case.get("check") else []
        # `read` and `write` as every classifier of ours prints them.
        return {"status": status, "metric": ms, "checks": checks, "notes": [], "result": {"answer": answer, "read": 0.0, "write": 0.0}}

    def docker(self, argv, **kwargs):
        done = subprocess.CompletedProcess(argv, 0, "", "")
        if "batch" in argv:
            self.limits.append(int(argv[-1]))
            mounts = dict(reversed(m.rsplit(":", 1)) for flag, m in zip(argv, argv[1:]) if flag == "-v")
            manifest, results = (Path(mounts["/out"]) / argv[argv.index("batch") + i].removeprefix("/out/") for i in (1, 2))
            rows = []
            for line in manifest.read_text(encoding="utf-8").splitlines():
                case, system, task, file = line.split("\t")
                if file == "/work/" + fast.data_file(compete.START).removeprefix("/fast/"):  # a process's own start
                    rows.append("\t".join((case, system, task, "consistent", "7", "", "")) + "\n")
                    continue
                self.order.append(system)
                status, ms = next(self.readings[system])
                if status == "killed":  # at the memory cap: the task it was on has no row
                    done.returncode = 137
                    break
                rows.append("\t".join((case, system, task, status, str(ms), "", "convert=40ms axioms=3" if system == "konclude" else "")) + "\n")
                if status == "timeout":  # Runner.java writes the row, then leaves the rest to a fresh JVM
                    done.returncode = 3
                    break
            results.write_text("".join(rows), encoding="utf-8")
        elif any("nmo " in part for part in argv):
            self.order.append("nemo")
            ms, pairs = next(self.readings["nemo"])
            done.stdout = f"Reasoning: {ms}ms\n{pairs}\n"
        return done


class Repeats(unittest.TestCase):
    """PROTOCOL.md section 4: `--runs` independent repetitions of each side, interleaved, each round's order rotated by
    one; a rule engine and a DL reasoner like any store."""

    def test_each_dl_reasoner_and_nrese_are_measured_once_in_every_repetition(self):
        sides = Sides([("ok", ms, "consistent") for ms in (3.0, 1.0, 2.0)],
                      hermit=[("consistent", ms) for ms in (30, 10, 20)],
                      konclude=[("consistent", ms) for ms in (6, 4, 5)])
        found = competed(DL, 3, sides.run_case, sides.docker)[0]["comparisons"]["dl"]
        self.assertEqual(found["nrese_ms"], 2.0)
        self.assertEqual({name: r["ms"] for name, r in found["results"].items()}, {"hermit": 20.0, "konclude": 5.0})
        self.assertEqual([r["ms"] for r in found["results"]["hermit"]["runs"]], [30.0, 10.0, 20.0])
        self.assertEqual(sides.order, ["nrese", "hermit", "konclude", "hermit", "konclude", "nrese",
                                       "konclude", "nrese", "hermit"])
        # A repetition is a fresh process on NRESE's side too: its own repeats inside one would warm it alone.
        self.assertEqual([(c["repeat"], c["cap_gb"]) for c in sides.cases], [(1, compete.DL_MEMORY_GB)] * 3)
        self.assertIn("reading the file", found["span"])

    def test_what_lies_beside_a_process_s_clock_is_on_record_and_its_own_start_too(self):
        """Konclude is a process of its own: its start is inside its time, our conversion of the file isn't."""
        sides = Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30)], konclude=[("consistent", 50)])
        found = competed(DL, 1, sides.run_case, sides.docker)[0]["comparisons"]["dl"]
        konclude, hermit = found["results"]["konclude"], found["results"]["hermit"]
        self.assertEqual((konclude["ms"], konclude["start_ms"], konclude["runs"][0]["beside"]), (50.0, 7.0, "convert=40ms axioms=3"))
        self.assertNotIn("start_ms", hermit)
        self.assertIn("start_ms", found["span"])

    def test_a_reasoner_that_ran_out_of_time_never_ends_the_next_one(self):
        # A reasoner behind one that timed out was recorded as a timeout of exactly the limit and never started.
        sides = Sides([("ok", 2.0, "consistent")], hermit=[("timeout", 120003)], konclude=[("consistent", 500)],
                      openllet=[("killed", None)])
        case = {**DL, "systems": ["hermit:dl", "konclude:dl", "openllet:dl"]}
        found = competed(case, 1, sides.run_case, sides.docker)[0]["comparisons"]["dl"]["results"]
        self.assertEqual({name: (r["status"], r["ms"]) for name, r in found.items()},
                         {"hermit": ("timeout", None), "konclude": ("consistent", 500.0), "openllet": ("memory-limit", None)})
        self.assertEqual(sides.order, ["nrese", "hermit", "konclude", "openllet"])

    def test_a_dl_comparison_has_one_time_limit_and_records_it(self):
        # The references had 120 s; NRESE its case's own: 30, 300 or 900 s.
        for own, limit in ((None, 120), (30, 120), (300, 300)):
            with self.subTest(own=own):
                sides = Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30)])
                case = {**DL, "systems": ["hermit:dl"], **({"timeout_s": own} if own else {})}
                found = competed(case, 1, sides.run_case, sides.docker)[0]["comparisons"]["dl"]
                self.assertEqual((found.get("limit_s"), sides.cases[0].get("timeout_s"), sides.limits), (limit, limit, [limit]))

    def test_a_case_whose_known_answers_are_too_old_is_booked_as_failed_and_the_next_one_runs(self):
        sides = Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30), ("consistent", 30)])
        old, following = ({**DL, "name": name, "systems": ["hermit:dl"], "check": {"answer": "expect.answer"}} for name in ("old", "following"))
        refuse = fast.run_case  # its data's known answers, which competed() leaves empty, lack the one asked for
        found = competed(old, 1, lambda case, *given: (refuse if case["name"] == "old" else sides.run_case)(case, *given),
                         sides.docker, then=[following])[0]
        dl = found["comparisons"]["dl"]
        self.assertEqual((dl["nrese_status"], dl["nrese_ms"], "ratio" in dl["results"]["hermit"], found["exit"]), ("failed", None, False, 1))
        self.assertRegex(dl["nrese_runs"][0]["detail"], "missing input: .*expect.json.* answer")
        self.assertEqual(sides.order, ["hermit", "nrese", "hermit"])

    def test_a_run_of_ours_that_failed_fails_the_comparison_unless_the_case_declares_it(self):
        for status, declared, code in (("ok", None, 0), ("off-route", None, 0), ("gave-up", "gave-up", 0), ("ok", "gave-up", 0),
                                       ("failed", None, 1), ("wrong", None, 1), ("gave-up", None, 1), ("failed", "gave-up", 1)):
            with self.subTest(status=status, declared=declared):
                sides = Sides([(status, 2.0, "consistent")], hermit=[("consistent", 30)])
                case = {**DL, "systems": ["hermit:dl"], **({"outcome": declared} if declared else {})}
                self.assertEqual(competed(case, 1, sides.run_case, sides.docker)[0]["exit"], code)

    def test_every_tool_of_ours_is_timed_from_the_file_to_its_answer(self):
        """A reference's time holds its reading of the file and ends with its answer, so each tool's does, whatever its case is timed by:
        `classify` counts the writing of its result too, `context_classify` leaves its reading out, the server its load."""
        parts = {"read": 5.0, "write": 30.0, "load_ms": 40.0}
        for tool, ms in (("classify-el", 70.0), ("classify-horn", 105.0), ("endpoint-classify", 140.0), ("endpoint-consistency", 100.0), ("tableau", 100.0)):
            record = {"status": "ok", "metric": 100.0, "result": {**parts, "hash": "h"}}
            with self.subTest(tool), patch.object(fast, "run_case", return_value=record):
                self.assertEqual(compete.nrese_reading({"name": "c", "tool": tool}, 1)["ms"], ms)

    def test_the_limit_holds_until_nrese_s_answer_whatever_tool_gives_it(self):
        """As for a reference: an answer inside the limit counts with its time, one after it is a timeout, though the process was given
        longer. The classifiers write their result after the answer and have room for it; the tableau's own limit starts late."""
        for tool, given in (("classify-el", 120 + compete.BESIDE_S), ("classify-horn", 120 + compete.BESIDE_S), ("tableau", 120), ("endpoint-consistency", 120)):
            for metric, ends in ((119_000.0, ("ok", 119_000.0)), (121_000.0, ("timeout", None))):
                record = {"status": "ok", "metric": metric, "result": {"read": 0.0, "write": 0.0, "hash": "h"}}
                with self.subTest(tool=tool, metric=metric), patch.object(fast, "run_case", return_value=record) as run:
                    found = compete.nrese_reading({"name": "c", "tool": tool, "timeout_s": 120}, 1)
                    self.assertEqual((found["status"], found["ms"]), ends)
                    self.assertEqual(found["answer"] is None, ends[1] is None)
                    self.assertEqual(run.call_args.args[0]["timeout_s"], given)

    def test_an_answer_we_could_not_read_is_no_timeout_and_the_runner_has_room_to_say_so(self):
        """The runner's words stand in the record, without a time; it is waited for past the reasoner's limit and its own."""
        why = "answered in 48.0 s, our reading of the answer ended at its limit"

        def runner(what, argv, timeout, memory_gb, name):
            waited.append(timeout)
            (fast.SCRATCH / "w.results.tsv").write_text(f"c\thermit\tclassify\terror\t48000\t{why}\t\n", encoding="utf-8")

        waited = []
        with tempfile.TemporaryDirectory() as tmp, patch.object(fast, "SCRATCH", Path(tmp)), patch.object(fast, "pinned", side_effect=str), \
                patch.object(fast, "data_file", return_value="/fast/c.nt"), patch.object(compete, "comparator", side_effect=runner):
            found = compete.dl_reading({"name": "c", "data": "x", "timeout_s": 120}, "hermit", "classify", "w", 1)
        self.assertEqual((found["status"], found["answer"], found["ms"], found["detail"]), ("error", None, None, why))
        self.assertGreater(waited[0], 120 + compete.BESIDE_S)

    def test_a_printer_or_an_export_of_ours_that_failed_fails_the_comparison_and_no_store_runs(self):
        """The printer ends with 1 both where a printed query answers differently, which it then says, and where it broke off:
        the queries it never reached would be missing without a word."""
        line = "q01       paths            3        3  yes  complete          90      1.0      1.0      1.0"
        head, differ = f"query form\n{line}", "1 printed queries answer differently"
        case = {"name": "ql", "semantics": "owl2-ql", "data": "graph nodes=4", "cap_gb": 4, "metric": "sum_p50_ms", "queries": "lubm", "check": {}, "rewrite": "expressible"}
        for pair, code, out, err, failed in (("rewritten", 0, head, "", False), ("rewritten", 1, head, differ, False), ("rewritten", 1, head, "Error: no room", True),
                                             ("rewritten", 137, "", "", True), ("closure", 0, "", "", False), ("closure", 3, "", "no room", True)):
            with self.subTest(pair=pair, code=code, err=err), patch.object(fast, "container", return_value=(code, out, err, 1.0)), \
                    patch.object(compete, "printed_dir", return_value=Path("printed")):
                # No closure lies there from before: `test -s` finds none.
                found, suites = competed({**case, "systems": [f"qlever:{pair}"]}, 1, docker=lambda argv, **_: subprocess.CompletedProcess(argv, int("test" in argv), "", ""))
                self.assertEqual(not suites, failed)
                self.assertEqual([why for why in found["no_runner"] if "NRESE's" in why and " failed" in why] != [], failed)
                if failed:  # else the stand-in for the suite, which leaves no rows, decides the exit
                    self.assertEqual(found["exit"], 1)

    def test_nemo_and_nrese_reason_once_in_every_repetition(self):
        sides = Sides([("ok", ms, "42") for ms in (3.0, 1.0, 2.0)], nemo=[(30, 42), (10, 42), (20, 42)])
        found = competed(RULES, 3, sides.run_case, sides.docker)[0]["comparisons"]["nemo:custom"]
        self.assertEqual((found["reason_ms"], found["nrese_reason_ms"]), (20.0, 2.0))
        self.assertEqual([r["ms"] for r in found["runs"]], [30.0, 10.0, 20.0])
        self.assertEqual(sides.order, ["nrese", "nemo", "nemo", "nrese", "nrese", "nemo"])
        self.assertEqual([c["args"][-2:] for c in sides.cases], [["--reason-runs", "1"]] * 3)
        self.assertIn("loading", found["span"])

    def test_repetitions_that_answer_differently_have_no_time(self):
        # A time counts only with its answer: one that changes from run to run is no answer.
        sides = Sides([("ok", 2.0, "42")] * 3, nemo=[(10, 42), (10, 42), (10, 41)])
        found = competed(RULES, 3, sides.run_case, sides.docker)[0]["comparisons"]["nemo:custom"]
        self.assertIsNone(found["reason_ms"])
        self.assertIn("varies", found["status"])


class LoadSpans(unittest.TestCase):
    """A load's time stands beside what it holds: two loads that hold different work have no ratio."""

    def rows(self, tmp, ours, theirs):
        writer = Writer(Path(tmp) / "results.csv")
        for system, notes in (("nrese", ours), ("oxigraph", theirs)):
            for run, note in enumerate(notes, start=1):
                base = dict(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                            workload="fast", tier="c~plain", regime="none", run=run)
                writer.write(Result(**base, task="load", ms=1000.0 * run, note=note))
                writer.write(Result(**base, task="query", item="q1", repeat=1, ms=10.0, rows=100))
        return read(Path(tmp) / "results.csv")

    def test_the_record_carries_each_load_s_note_and_a_failed_step_after_it(self):
        with tempfile.TemporaryDirectory() as tmp:
            rows = self.rows(tmp, ["load time: parsing, statistics; docker stats 9 MiB"] * 3,
                             ["load time: parsing; optimize after it, 5 ms, not in this time",
                              "load time: parsing; optimize after it, 5 ms, FAILED, not in this time",
                              "load time: parsing; optimize after it, 6 ms, not in this time"])
        found = compete.verdicts(compete.summarise_suite(rows))["oxigraph"]
        self.assertEqual((found["load_ms"], found["nrese_load_ms"]), (2000.0, 2000.0))
        self.assertIn("statistics", found.get("nrese_load_holds", ""))
        self.assertIn("FAILED", found.get("load_holds", ""))

    def test_a_ratio_of_loads_needs_the_same_declared_span(self):
        alike, other = "load time: parsing, all indexes", "load time: parsing, all indexes, the statistics"
        for ours, theirs, ratio in ((alike + "; docker stats 9 MiB", alike, True), (other, alike, False), ("", "", False)):
            with self.subTest(ours=ours, theirs=theirs), tempfile.TemporaryDirectory() as tmp:
                self.rows(tmp, [ours], [theirs])
                (entry,) = versus.versus(Path(tmp))
                if ratio:
                    self.assertEqual(entry["load"], 1.0)
                else:
                    self.assertEqual(entry["load"], {"nrese_ms": 1000.0, "their_ms": 1000.0, "nrese_holds": ours.partition(": ")[2],
                                                     "their_holds": theirs.partition(": ")[2]})


class ReasonsWhenAsked(unittest.TestCase):
    """Jena's rules run when it is first asked: its load doesn't hold them, and its queries are timed after they ran.
    Neither is comparable with a store that reasons at its load."""

    def test_such_a_store_has_no_verdict_and_both_records_say_why(self):
        for semantics, regime, judged in (("owl-horst", "owl-horst", False), ("plain", "none", True)):
            with self.subTest(semantics), tempfile.TemporaryDirectory() as tmp:
                writer = Writer(Path(tmp) / "results.csv")
                for system, ms in (("nrese", 10.0), ("jena", 40.0)):
                    base = dict(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                                workload="fast", tier=f"c~{semantics}", regime=regime, run=1)
                    writer.write(Result(**base, task="load", ms=1000.0))
                    for repeat in (0, 1):
                        writer.write(Result(**base, task="query", item="q1", repeat=repeat, ms=ms, rows=100))
                (entry,) = versus.versus(Path(tmp))
                found = compete.verdicts(compete.summarise_suite(read(Path(tmp) / "results.csv")))["jena"]
                self.assertEqual((entry["verdict"], "time" in entry), ("win", True) if judged else ("no-verdict", False))
                self.assertEqual((found["nrese_query_ms"], found["their_query_ms"]), (10.0, 40.0) if judged else (None, None))
                for record in (entry, found):
                    self.assertEqual("reasons when it is first asked" in record.get("why", ""), not judged)


class AskedPrograms(unittest.TestCase):
    """The image is asked about the programs that the comparison starts, no others: a build made on a newer host is
    refused for a program that would not start, never for one that isn't used."""
    LAB, SERVER, PRINTER = "release/examples/perf_lab", "release/nrese-server", "release/examples/ql_print_check"
    STORE = {"name": "lookups", "semantics": "none", "data": "social people=10", "queries": "@none", "cap_gb": 4,
             "metric": "sum_p50_ms", "check": {}}

    def programs(self, systems: list[str], counts_only: bool = False) -> set[str]:
        return competed({**self.STORE, "systems": systems}, 1, counts_only=counts_only)[0]["programs"]

    def test_beside_a_store_the_server_too(self):
        self.assertEqual(self.programs(["jena:plain"]), {self.LAB, self.SERVER})

    def test_for_rewritten_queries_their_printer_too(self):
        self.assertEqual(self.programs(["jena:rewritten"]), {self.LAB, self.SERVER, self.PRINTER})

    def test_for_the_counts_alone_no_server(self):
        self.assertEqual(self.programs(["jena:plain", "jena:rewritten"], counts_only=True), {self.LAB, self.PRINTER})

    def test_beside_a_reasoner_the_case_s_own_tool(self):
        sides = Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30)])
        found, _ = competed({**DL, "systems": ["hermit:dl"]}, 1, sides.run_case, sides.docker)
        self.assertEqual(found["programs"], {self.LAB, "release/examples/tableau_consistency"})


class StoppedRuns(unittest.TestCase):
    """Every comparison gives a statement or says why not: a suite run that ended early, or before its first row."""

    CASE = {"name": "lookups", "semantics": "none", "data": "social people=10", "queries": "lookups", "cap_gb": 4,
            "systems": ["oxigraph:plain"]}

    def test_a_suite_run_that_died_leaves_its_reason_and_fails_the_job(self):
        found, _ = competed(self.CASE, 3, failing=(1, "starting\nimages: its pin can't be pulled\n"))
        ran = found["comparisons"]["plain"].get("run", {})
        self.assertEqual((ran.get("exit"), ran.get("runs_asked"), ran.get("runs_done")), (1, 3, {"nrese": 0, "oxigraph": 0}))
        self.assertIn("its pin can't be pulled", ran["log_end"])
        self.assertEqual(found["exit"], 1)

    def rows(self, directory, done, asked):
        writer = Writer(directory / "results.csv")
        for system, ms in (("nrese", 10.0), ("oxigraph", 40.0)):
            for run in range(1, done[system] + 1):
                base = dict(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                            workload="fast", tier="c~plain", regime="none", run=run)
                writer.write(Result(**base, task="load", ms=1000.0))
                writer.write(Result(**base, task="query", item="q1", repeat=1, ms=ms, rows=100))
        (directory / "manifest.json").write_text(json.dumps({"invocations": [{"protocol": {"runs": asked}}]}), encoding="utf-8")

    def test_a_failed_suite_run_gives_no_times(self):
        done = {"nrese": 3, "oxigraph": 3}
        with tempfile.TemporaryDirectory() as tmp:
            self.rows(Path(tmp), done, 3)
            rows = read(Path(tmp) / "results.csv")
        for code, times in ((0, (10.0, 40.0)), (9, (None, None))):
            with self.subTest(exit=code):
                ran = {"exit": code, "runs_asked": 3, "runs_done": done}
                found = compete.verdicts(compete.summarise_suite(rows), ran)["oxigraph"]
                self.assertEqual((found["nrese_query_ms"], found["their_query_ms"]), times)

    def test_no_ratio_from_fewer_repetitions_than_asked_for(self):
        for nrese, other, asked, whole in ((3, 3, 3, True), (1, 1, 3, False), (3, 2, 3, False)):
            with self.subTest(nrese=nrese, other=other), tempfile.TemporaryDirectory() as tmp:
                done = {"nrese": nrese, "oxigraph": other}
                self.rows(Path(tmp), done, asked)
                (entry,) = versus.versus(Path(tmp))
                self.assertEqual("time" in entry, whole, entry)

                def suite(options):
                    Path(options.results).mkdir(parents=True)
                    self.rows(Path(options.results), done, asked)

                record, _ = competed(self.CASE, asked, suite=suite)
                found = record["comparisons"]["plain"]["verdicts"]["oxigraph"]
                self.assertEqual((found["nrese_query_ms"], record["exit"]), (10.0, 0) if whole else (None, 1))
                if not whole:
                    self.assertIn(f"{min(nrese, other)} of 3", entry["answers"])
                    self.assertIn(f"{min(nrese, other)} of 3", found["answers"])


class LostRepetitions(unittest.TestCase):
    """A repetition is done when all its steps ended, not when its load did."""

    def entry(self, tier, regime, system, lost):
        """versus.py's entry for three repetitions a side; in `system`'s second, `lost` takes the place of what follows
        its load."""
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for who, ms in (("nrese", 10.0), (system, 40.0)):
                for run in (1, 2, 3):
                    base = dict(date="d", host="h", runtime="docker", system=who, version="-", publish="free",
                                workload="fast", tier=f"c~{tier}", regime=regime, run=run)
                    writer.write(Result(**base, task="load", ms=1000.0))
                    steps = [dict(task="count", ms=1.0, rows=7), *(dict(task="query", item="q1", repeat=i, ms=ms, rows=100) for i in (0, 1))]
                    for step in lost(steps) if (who, run) == (system, 2) else steps:
                        writer.write(Result(**base, **step))
            (Path(tmp) / "manifest.json").write_text(json.dumps({"invocations": [{"protocol": {"runs": 3}}]}), encoding="utf-8")
            (entry,) = versus.versus(Path(tmp))
        return entry

    def test_a_repetition_lost_after_its_load_is_missing(self):
        for name, tier, regime, system, lost in (
                ("its server didn't start", "plain", "none", "oxigraph", lambda steps: [dict(task="serve", status="failed", note="no start")]),
                ("its count timed out", "plain", "none", "jena", lambda steps: [dict(task="count", status="timeout"), *steps[1:]])):
            with self.subTest(name):
                self.assertIn("time", self.entry(tier, regime, system, lambda steps: steps))
                entry = self.entry(tier, regime, system, lost)
                self.assertNotIn("time", entry)
                self.assertIn(f"repetitions: 2 of 3 ({system})", entry["answers"])


class TimedBuild(unittest.TestCase):
    def test_the_record_names_the_build_it_timed_not_only_the_harness(self):
        # A comparison job times the build of a named revision from a checkout that is another one.
        def git(*argv):
            return subprocess.run(["git", "-C", str(fast.ROOT), *argv], capture_output=True, text=True, check=True).stdout.strip()

        revision = git("rev-parse", "HEAD")
        with patch.dict("os.environ", {"NRESE_FAST_REVISION": revision, "NRESE_STEP_CORES": "8"}):
            found, _ = competed({**DL, "systems": ["hermit:dl"]}, 1, *(lambda s: (s.run_case, s.docker))(
                Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30)])))
        self.assertEqual(found["nrese"], {"commit": revision, "tree": git("rev-parse", "HEAD^{tree}")})
        self.assertEqual(found["cores"], "8")  # the CPUs its job found

    def test_a_build_without_a_stated_revision_is_never_said_to_be_the_harness_s(self):
        with patch.dict("os.environ", {"NRESE_FAST_REVISION": ""}):
            sides = Sides([("ok", 2.0, "consistent")], hermit=[("consistent", 30)])
            found, _ = competed({**DL, "systems": ["hermit:dl"]}, 1, sides.run_case, sides.docker)
        self.assertEqual(found["nrese"], {"commit": "revision not given", "tree": ""})


class StatementCounts(unittest.TestCase):
    """On the same plain data two stores hold the same statements; one that holds fewer loaded less, and is no match."""

    def test_unequal_counts_leave_no_ratio_and_are_said(self):
        for theirs, whole in ((500, True), (499, False)):
            with self.subTest(theirs=theirs), tempfile.TemporaryDirectory() as tmp:
                writer = Writer(Path(tmp) / "results.csv")
                for system, count, ms in (("nrese", 500, 10.0), ("oxigraph", theirs, 40.0)):
                    base = dict(date="d", host="h", runtime="docker", system=system, version="-", publish="free",
                                workload="fast", tier="c~plain", regime="none", run=1)
                    writer.write(Result(**base, task="load", ms=1000.0))
                    writer.write(Result(**base, task="count", ms=1.0, rows=count))
                    writer.write(Result(**base, task="query", item="q1", repeat=1, ms=ms, rows=100))
                (entry,) = versus.versus(Path(tmp))
                found = compete.verdicts(compete.summarise_suite(read(Path(tmp) / "results.csv")))["oxigraph"]
                self.assertEqual(("time" in entry, found["nrese_query_ms"]), (whole, 10.0 if whole else None))
                for said in () if whole else (entry["answers"], found["answers"]):
                    self.assertIn("statements: 499 against NRESE's 500", said)


class Checked(unittest.TestCase):
    """PROTOCOL.md section 2: a time counts only when its answer has been checked, by a known answer or a reference. The
    record names who checked NRESE's answer, or says "unchecked"; a ratio stands only between two checked answers."""

    def dl(self, nrese, check, **references):
        case = {**DL, "check": check, "systems": [f"{name}:dl" for name in references]}
        sides = Sides([nrese], **{name: [reading] for name, reading in references.items()})
        return competed(case, 1, sides.run_case, sides.docker)[0]["comparisons"]["dl"]

    def test_a_dl_answer_says_who_checked_it_and_has_a_ratio_only_with_a_checked_one(self):
        ours, generated, pinned = ("ok", 2.0, "consistent"), {"answer": "expect.answer"}, {"answer": "consistent"}
        for name, nrese, check, references, checked, ratios in (
                ("no reference answered", ours, {}, {"hermit": ("timeout", 120000), "konclude": ("timeout", 120000)},
                 "unchecked", {}),
                ("a pinned answer may be NRESE's own", ours, pinned, {"hermit": ("timeout", 120000)}, "unchecked", {}),
                ("the generator knows it", ours, generated, {"hermit": ("timeout", 120000)},
                 "by the generator's known answer", {}),
                ("one reference agrees", ours, {}, {"hermit": ("timeout", 120000), "konclude": ("consistent", 8)},
                 "by konclude", {"konclude": 0.25}),
                ("the references disagree", ours, {}, {"hermit": ("inconsistent", 4), "konclude": ("consistent", 8)},
                 "disputed: differs from hermit", {}),
                ("NRESE gave up", ("gave-up", None, "gave-up"), {}, {"konclude": ("consistent", 8)},
                 "NRESE gave no answer (gave-up)", {})):
            with self.subTest(name):
                found = self.dl(nrese, check, **references)
                self.assertEqual(found.get("checked"), checked)
                self.assertEqual({r: v["ratio"] for r, v in found["results"].items() if "ratio" in v}, ratios)

    def test_a_reference_that_finds_the_ontology_inconsistent_disagrees_with_a_classification(self):
        case = {**DL, "tool": "classify-horn", "check": {}, "systems": ["hermit:dl"]}
        sides = Sides([("ok", 2.0, "a hash")], hermit=[("inconsistent", 30)])
        found = competed(case, 1, sides.run_case, sides.docker)[0]["comparisons"]["dl"]
        self.assertEqual((found["checked"], found["results"]["hermit"]["answers"]), ("disputed: differs from hermit", "differs"))

    def test_a_rule_engine_s_ratio_needs_equal_answers(self):
        for pairs, answers, ratio in ((42, "alike", 0.2), (41, "differs", None)):
            with self.subTest(pairs=pairs):
                sides = Sides([("ok", 2.0, "42")], nemo=[(10, pairs)])
                found = competed(RULES, 1, sides.run_case, sides.docker)[0]["comparisons"]["nemo:custom"]
                self.assertEqual((found.get("answers"), found.get("ratio")), (answers, ratio))

    def test_a_store_s_answers_no_reference_gave_are_said_unchecked(self):
        # A store out of memory at every query: nothing answered beside NRESE, whose answers nobody checked.
        base = dict(date="d", host="h", runtime="docker", version="-", publish="free", workload="fast", tier="c~plain",
                    regime="none", run=1)
        with tempfile.TemporaryDirectory() as tmp:
            writer = Writer(Path(tmp) / "results.csv")
            for system in ("nrese", "jena"):
                writer.write(Result(**base, system=system, task="load", ms=1000.0))
            writer.write(Result(**base, system="nrese", cache="off", task="query", item="q1", repeat=1, ms=10.0, rows=5))
            writer.write(Result(**base, system="jena", task="query", item="q1", status="failed", note="Java heap space"))
            rows = read(Path(tmp) / "results.csv")
        verdict = {"workload": "fast", "tier": "c~plain", "regime": "none", "query": "q1.rq", "verdict": "incomplete"}
        recorded = TimingVerdicts([{**verdict, "system": "nrese", "note": "no reference answered"},
                                   {**verdict, "system": "jena", "note": "Java heap space"}])
        found = compete.verdicts(compete.summarise_suite(rows, recorded))["jena"]
        self.assertIn("unchecked", found["answers"])
        self.assertIsNone(found["nrese_query_ms"])


if __name__ == "__main__":
    unittest.main()
