"""What the suite's adapters give each comparator: its documentation's settings for the container it runs in
(benches/PROTOCOL.md section 3: suitable documented settings within the scenario's envelope, nothing switched off)."""
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "fast"))
import isolation  # noqa: E402,F401
from suitekit import adapters  # noqa: E402
from suitekit.runtime import Measured, Mount  # noqa: E402

READS = ("benches/",)


class Box:
    """A container runtime that runs nothing: the containers it was asked for (`specs`) and the commands inside them
    (`commands`), each answered by `answer` (exit code 0 unless it says otherwise)."""

    kind, dry, port = "docker", False, 1
    last_memory = ("", "")

    def __init__(self, answer=lambda command: 0):
        self.specs, self.commands, self.answer = [], [], answer

    def run(self, spec, log, timeout_s):
        self.specs.append(spec)
        return Measured(5.0, None, 0)

    def start(self, spec, log):
        self.specs.append(spec)
        return SimpleNamespace(spec=spec)

    def exec(self, server, command, timeout_s=0):
        self.commands.append(command)
        return self.answer(command), ""

    def url(self, spec):
        return "http://box"

    def alive(self, server):
        return True

    def stop(self, server):
        return None


class Settings(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.scratch = Path(temporary.name)
        environment = {k: v for k, v in os.environ.items() if k not in ("FLEET_JOB", "DOCKER_CPUS")}
        for patched in (patch.dict(os.environ, environment, clear=True), patch.object(adapters, "wait_ready", return_value=True),
                        patch.object(adapters, "slice_limit_mib", return_value=None),
                        patch.object(adapters, "server_log", return_value="Server online at 1111")):
            patched.start()
            self.addCleanup(patched.stop)

    def context(self, box, **settings):
        return adapters.Context(box, Path(__file__).resolve().parents[3], self.scratch, self.scratch, Mount("data", "/data"),
                                [], 60, settings, "t")

    def test_qlever_s_memory_and_cache_fit_its_container(self):
        # `qlever-server --help`: -m limits queries and cache together ("the cache is part of the total memory limited by
        # --memory-for-queries"). In 8 GB the adapter allowed 16 GB, and the index build's sort 8 GB.
        def flags(cache, **settings):
            box = Box()
            ctx = self.context(box, **settings)
            ctx.cache = cache
            adapters.Qlever().load(ctx, "store", ["/data/x.nt"], "none")
            adapters.Qlever().serve(ctx, "store", "none")
            index, serve = " ".join(box.specs[0].command).split(), box.specs[1].command
            return [argv[argv.index(flag) + 1] if flag in argv else None
                    for argv, flag in ((index, "--stxxl-memory"), (serve, "-m"), (serve, "-c"))]

        self.assertEqual(flags("off", DOCKER_MEMORY="8g"), ["4G", "6G", None])
        self.assertEqual(flags("on", DOCKER_MEMORY="8g"), ["4G", "6G", "2G"])
        # A larger container changes nothing of what earlier runs gave it, and a case's own settings stay its own.
        self.assertEqual(flags("off", DOCKER_MEMORY="28g"), ["8G", "16G", None])
        self.assertEqual(flags("on", DOCKER_MEMORY="32g", QLEVER_MEMORY="26G", QLEVER_CACHE_MAX_SIZE="6G"),
                         ["8G", "26G", "6G"])
        # The cache is a part of -m, so it never gets more: uncapped, in a large container, or where a case sets -m alone.
        self.assertEqual(flags("on", DOCKER_MEMORY="0"), ["8G", "16G", "16G"])
        self.assertEqual(flags("on", DOCKER_MEMORY="96g"), ["8G", "16G", "16G"])
        self.assertEqual(flags("on", DOCKER_MEMORY="32g", QLEVER_MEMORY="4G"), ["8G", "4G", "4G"])

    def virtuoso(self, clients=0, **settings):
        box = Box()
        ctx = self.context(box, **settings)
        ctx.clients = clients
        adapters.Virtuoso().serve(ctx, "store", "none")
        return box.specs[0].env

    def test_virtuoso_s_buffers_are_its_documentation_s_for_the_container_s_memory(self):
        # https://docs.openlinksw.com/virtuoso/rdfperformancetuning/ (table 16.18, by memory: buffers, dirty buffers).
        for memory, buffers, dirty in (("4g", 340000, 250000), ("8g", 680000, 500000), ("10g", 680000, 500000),
                                       ("28g", 1360000, 1000000), ("32g", 2720000, 2000000)):
            env = self.virtuoso(DOCKER_MEMORY=memory)
            self.assertEqual((env["VIRT_PARAMETERS_NUMBEROFBUFFERS"], env["VIRT_PARAMETERS_MAXDIRTYBUFFERS"]),
                             (str(buffers), str(dirty)), memory)
        self.assertEqual(self.virtuoso(DOCKER_MEMORY="8g", VIRTUOSO_NUMBER_OF_BUFFERS="7")["VIRT_PARAMETERS_NUMBEROFBUFFERS"],
                         "7")

    def test_every_query_asks_virtuoso_for_all_its_rows(self):
        """Its endpoint cuts an answer at 1,048,576 rows and says nothing (sparql_io.sql, 7.2.17) unless a request names more,
        up to the server's own ceiling. A benchmark's own driver gets the address without a parameter."""
        box = Box()
        endpoint = adapters.Virtuoso().serve(self.context(box, DOCKER_MEMORY="8g"), "store", "none")
        ceiling = box.specs[0].env["VIRT_SPARQL_RESULTSETMAXROWS"]
        self.assertEqual((endpoint.query, endpoint.update), (f"http://box/sparql?maxrows={ceiling}", "http://box/sparql"))
        self.assertGreater(int(ceiling), 1 << 21)
        from suitekit import driver
        suite = SimpleNamespace(host_command=lambda command, log: commands.append(command) or 0, args=SimpleNamespace(dry_run=True))
        commands = []
        driver.Suite.external(suite, self.context(box), SimpleNamespace(external=["drive", "{endpoint}"], queries=None), "virtuoso", endpoint, {"cache": "-"}, 1)
        self.assertEqual(commands, [["drive", "http://box/sparql"]])

    def test_virtuoso_has_a_thread_and_a_kept_connection_for_every_client(self):
        # Its ini reference (https://docs.openlinksw.com/virtuoso/ch-server/): [HTTPServer] ServerThreads requests are
        # served at once, MaxKeepAlives connections kept, [Parameters] ServerThreads near the number of connections,
        # 100 in most places, and above the HTTP server's. With 10 of each, 64 clients waited up to 100 s.
        import fast
        sweep = next(c for c in fast.load_cases() if c["name"] == "clients-sweep")
        env = self.virtuoso(clients=64, DOCKER_MEMORY="8g", **sweep["tracks"]["best"])
        self.assertEqual((env.get("VIRT_HTTPSERVER_SERVERTHREADS"), env.get("VIRT_HTTPSERVER_MAXKEEPALIVES")), ("64", "64"))
        self.assertGreater(int(env["VIRT_PARAMETERS_SERVERTHREADS"]), 64)
        self.assertGreaterEqual(int(env["VIRT_PARAMETERS_SERVERTHREADS"]), 100)
        # The image's virtuoso.ini names both MaxClientConnections (10), which the server reads where it finds no
        # ServerThreads (viconfig.c): one value under both names.
        for section in ("PARAMETERS", "HTTPSERVER"):
            self.assertEqual(env.get(f"VIRT_{section}_MAXCLIENTCONNECTIONS"), env[f"VIRT_{section}_SERVERTHREADS"])
        # The track of the defaults stays Virtuoso's own.
        env = self.virtuoso(clients=64, DOCKER_MEMORY="8g", **sweep["tracks"]["defaults"])
        self.assertEqual((env["VIRT_PARAMETERS_SERVERTHREADS"], env.get("VIRT_HTTPSERVER_SERVERTHREADS")), ("10", None))

    def test_jena_has_the_stack_a_long_path_needs(self):
        box = Box()
        adapters.Jena().serve(self.context(box, DOCKER_MEMORY="8g", JAVA_HEAP="4g"), "store", "none")
        self.assertEqual(box.specs[0].env["JVM_ARGS"].split(), ["-Xmx4g", "-Xss1g"])

    def load(self, adapter, inputs=("/data/x.nt",), answer=lambda command: 0, **settings):
        box = Box(answer)
        step = adapter.load(self.context(box, DOCKER_MEMORY="8g", DOCKER_CPUS="8", **settings), "store", list(inputs), "none")
        return box, step

    def test_every_store_s_load_says_what_its_time_holds(self):
        for adapter in (adapters.Nrese, adapters.Qlever, adapters.Oxigraph, adapters.Jena, adapters.Virtuoso):
            with self.subTest(adapter.key):
                self.assertIn("load time:", self.load(adapter())[1].note)

    def test_the_count_of_every_statement_is_of_the_data_loaded(self):
        # Virtuoso answers a query without a graph from its own system graphs too: 5,763 statements nobody loaded.
        asked = []

        def post(url, data, timeout=0):
            asked.append(data["query"])
            return 200, '{"results": {"bindings": [{"n": {"value": "7"}}]}}'

        with patch.object(adapters, "post", side_effect=post):
            for graph in (None, "http://bench"):
                adapters.count_all(self.context(Box()), adapters.Endpoint("http://q", write_graph=graph))
        self.assertEqual(["FROM <http://bench>" in query for query in asked], [False, True])

    def test_a_reasoner_that_works_when_asked_says_that_its_load_holds_no_rules(self):
        box = Box()
        note = adapters.Jena().load(self.context(box, DOCKER_MEMORY="8g"), "store", ["/data/x.nt"], "owl-horst").note
        self.assertIn("load time:", note)
        self.assertIn("no rule", note)
        self.assertNotIn("(count)", note)

    def test_virtuoso_loads_a_file_in_parts_with_its_guide_s_number_of_loaders(self):
        # Its bulk loader guide: at most cores / 2.5 loaders, and a data set split into several files, as one loader
        # reads one file. One file for six loaders left five of them idle.
        box, step = self.load(adapters.Virtuoso())
        sent = [" ".join(command) for command in box.commands]
        self.assertEqual(sum("rdf_loader_run()" in c for c in sent), 3)
        self.assertEqual(["ld_dir('/data'," in c for c in sent if "ld_dir(" in c], [False])
        self.assertTrue(any("split " in c and "/data/x.nt" in c for c in sent))
        self.assertTrue(any(c.endswith("rm -rf /database/parts") for c in sent), sent[-1])

    def test_a_file_virtuoso_can_t_have_in_parts_stays_whole(self):
        # A blank node's label names one node within its file only: cut in two, the data would change.
        box, _ = self.load(adapters.Virtuoso(), answer=lambda command: 1 if "split " in " ".join(command) else 0)
        self.assertTrue(any("ld_dir('/data', 'x.nt'" in " ".join(c) for c in box.commands))

    def test_what_the_documentation_runs_after_a_load_runs_apart_from_its_time(self):
        # Oxigraph's README: `oxigraph optimize` after the last load. Jena's optimizer page: load, then tdbstats.
        for adapter, command in ((adapters.Oxigraph, "optimize"), (adapters.Jena, "tdb2.tdbstats")):
            with self.subTest(adapter.key):
                box, step = self.load(adapter())
                self.assertEqual(len(box.specs), 2)
                self.assertIn(command, " ".join(box.specs[1].command))
                self.assertEqual(step.measured.ms, 5.0)
                self.assertIn("not in this time", step.note)


if __name__ == "__main__":
    unittest.main()
