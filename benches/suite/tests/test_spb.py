"""LDBC SPB's kit (benches/reasoning/spb/spb.py): the driver it installs, the rules NRESE runs, and the benchmark's own
validation, without which no system is timed."""
import contextlib
import csv
import importlib.util
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

READS = ("benches/",)
ROOT = Path(__file__).resolve().parents[3]
_spec = importlib.util.spec_from_file_location("spb_kit", ROOT / "benches/reasoning/spb/spb.py")
spb = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(spb)
from suitekit import summary  # noqa: E402  (spb.py puts benches/suite on the path)

ACCOUNT = "commit 91b98aaf\nsha256 b51cdf7d\n"
JAR = "semantic_publishing_benchmark-basic-standard.jar"


class Scratch(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name)
        self.home = self.tmp / "spb-driver"
        settings = mock.patch.dict(os.environ, {"SPB_HOME": str(self.home)})
        settings.start()
        self.addCleanup(settings.stop)


class Driver(Scratch):
    """The built benchmark at SPB_HOME comes from the driver image."""

    def docker(self, argv):
        """The image's /spb holds a jar and build.txt (ACCOUNT); `cp` writes them into the folder mounted for it."""
        self.calls = [*getattr(self, "calls", []), argv]
        if "cp" in argv:
            dest = Path(argv[argv.index("-v") + 1].removesuffix(":/out"))
            (dest / "build.txt").write_text(ACCOUNT, encoding="utf-8")
            (dest / JAR).write_bytes(b"jar")
        return subprocess.CompletedProcess(argv, 0, "" if "cp" in argv else ACCOUNT, "")

    def copies(self):
        return sum("cp" in argv for argv in self.calls)

    def test_a_missing_home_gets_the_images_build(self):
        self.assertEqual(spb.install_home(self.docker), ACCOUNT)
        self.assertEqual((self.home / "build.txt").read_text(encoding="utf-8"), ACCOUNT)
        self.assertTrue((self.home / JAR).exists())

    def test_every_container_it_makes_is_the_jobs_declared_one_and_goes_by_itself(self):
        # The fleet stops a job at a container without the declared limits.
        with mock.patch.dict(os.environ, {"FLEET_JOB": "spb-x", "NRESE_SUITE_MEMORY_GB": "8", "NRESE_SUITE_CPUS": "4"}):
            spb.install_home(self.docker)
        self.assertEqual([argv[0] for argv in self.calls], ["run", "run"])
        for argv in self.calls:
            self.assertIn("--rm", argv)
            pairs = list(zip(argv, argv[1:]))
            for pair in (("--label", "fleet.job=spb-x"), ("--memory", f"{8 * 2**30}b"), ("--memory-swap", f"{8 * 2**30}b"), ("--cpus", "4")):
                self.assertIn(pair, pairs)

    def test_the_images_own_build_is_kept_without_copying(self):
        self.home.mkdir()
        (self.home / "build.txt").write_text(ACCOUNT, encoding="utf-8")
        spb.install_home(self.docker)
        self.assertEqual(self.copies(), 0)

    def test_another_build_of_the_image_is_replaced(self):
        self.home.mkdir()
        (self.home / "build.txt").write_text("commit 00000000\n", encoding="utf-8")
        (self.home / "stale.jar").write_bytes(b"old")
        spb.install_home(self.docker)
        self.assertEqual((self.home / "build.txt").read_text(encoding="utf-8"), ACCOUNT)
        self.assertFalse((self.home / "stale.jar").exists())

    def test_a_build_the_kit_did_not_make_is_refused_and_left(self):
        self.home.mkdir()
        (self.home / JAR).write_bytes(b"someone's own")
        with self.assertRaisesRegex(SystemExit, "didn't make"):
            spb.install_home(self.docker)
        self.assertEqual((self.home / JAR).read_bytes(), b"someone's own")
        self.assertEqual(self.copies(), 0)


class DriverRun(Scratch):
    """The benchmark's driver runs in a container of its own beside the measured server."""

    def run_driver(self, launch):
        self.home.mkdir()
        (self.home / JAR).write_bytes(b"jar")
        with mock.patch.object(spb.hosts, "launch", launch), mock.patch.object(spb.ns, "image_id", lambda *a: "sha256:0"), \
                mock.patch.dict(os.environ, {"DOCKER_CPUS": "4"}):
            return spb.run_driver("d", self.tmp, self.tmp, self.tmp / "driver.log", 1)

    def test_at_its_time_limit_its_container_is_removed(self):
        # The limit ends the `docker` program only; the container would stay beside the next timed system.
        calls = []

        def launch(start, command, **kw):
            calls.append(command)
            if "run" in command:
                raise subprocess.TimeoutExpired(command, 1)
            return subprocess.CompletedProcess(command, 0, "", "")

        self.assertEqual(self.run_driver(launch), 124)
        name = calls[0][calls[0].index("--name") + 1]
        self.assertEqual(calls[1][1:], ["rm", "-f", name])

    def test_it_gets_the_cpus_the_servers_get(self):
        calls = []
        self.run_driver(lambda start, command, **kw: calls.append(command) or subprocess.CompletedProcess(command, 0))
        self.assertIn(("--cpus", "4"), list(zip(calls[0], calls[0][1:])))


# eq-sym, eq-trans, eq-rep-s, eq-rep-p and eq-rep-o of OWL 2 RL (W3C, OWL 2 Profiles, table 4): premises, conclusion.
SAME = "<owl:sameAs>"
EQUALITY = [
    ([("x", SAME, "y")], ("y", SAME, "x")),
    ([("x", SAME, "y"), ("y", SAME, "z")], ("x", SAME, "z")),
    ([("s", SAME, "s2"), ("s", "p", "o")], ("s2", "p", "o")),
    ([("p", SAME, "p2"), ("s", "p", "o")], ("s", "p2", "o")),
    ([("o", SAME, "o2"), ("s", "p", "o")], ("s", "p", "o2")),
]


def shape(premises, conclusion):
    """A rule without its variables' names: each is numbered as it first comes up."""
    seen = {}
    return tuple(term if term.startswith("<") else seen.setdefault(term, len(seen))
                 for atom in (*premises, conclusion) for term in atom)


class Rules(Scratch):
    def rules(self, system):
        """The rule file NRESE is started with (None: SPB's own), its text, and SPB's own text."""
        pie = "Prefices\n{\n\towl : http://www.w3.org/2002/07/owl#\n}\nRules\n{\n\tId: rdfs7\n\t  a b c\n}\n\n"
        (self.home / "data").mkdir(parents=True)
        (self.home / "data" / spb.RULESET).write_text(pie, encoding="utf-8")
        (self.tmp / "work").mkdir()
        (self.tmp / "logs").mkdir()
        with mock.patch.object(spb.NreseBinary, "spec", lambda *a: SimpleNamespace(env={}, mounts=[])):
            spec = system.spec(SimpleNamespace(work=self.tmp / "work", logs=self.tmp / "logs"), "n", "store", [], {})
        return spec.env["NRESE_REASONING_RULES"], pie

    def test_nrese_runs_spbs_rules_and_the_five_of_equality(self):
        path, pie = self.rules(spb.SpbNrese())
        rules = (self.tmp / path.removeprefix("/")).read_text(encoding="utf-8")
        own = pie.rstrip().removesuffix("}")
        self.assertTrue(rules.startswith(own))
        self.assertEqual((rules.count("{"), rules.count("}"), rules.rstrip()[-1]), (2, 2, "}"))
        found = []
        for rule in re.split(r"\n\s*Id: \w+\n", rules.removeprefix(own))[1:]:
            premises, conclusion = re.split(r"\n\s*-{3,}\n", rule.rstrip().removesuffix("}"))
            found.append(shape([line.split() for line in premises.splitlines() if line.strip()], conclusion.split()))
        self.assertEqual(sorted(found, key=str), sorted((shape(*rule) for rule in EQUALITY), key=str))

    def test_the_rules_it_ran_are_kept_with_the_runs_logs(self):
        path, _ = self.rules(spb.SpbNrese())
        self.assertEqual((self.tmp / "logs" / Path(path).name).read_bytes(), (self.tmp / path.removeprefix("/")).read_bytes())

    def test_the_generators_store_runs_spbs_file_alone(self):
        self.assertEqual(self.rules(spb.SpbNrese(same_as=False))[0], f"/spb/data/{spb.RULESET}")


class GeneratedData(Scratch):
    """The generated data are taken for whole only with the record of their rules and every statement written."""

    def generate(self, log, statements=7):
        """`spb.py generate` with a driver that ends with 0, leaves `statements` statements in two files and says `log`."""
        def driver(name, work, data, path, timeout_s):
            (data / "generated/generatedCreativeWorks-000001.nq").write_text("<s> <p> <o> <g> .\n" * (statements - 3), encoding="utf-8")
            (data / "generated/generatedCreativeWorks-000002.nq").write_text("<s> <p> <o> <g> .\n" * 3, encoding="utf-8")
            (data / "generated/dataset.info").write_text("one\ntwo\n", encoding="utf-8")
            path.write_text(log, encoding="utf-8")
            return 0

        self.home.mkdir(exist_ok=True)
        (self.home / JAR).write_bytes(b"jar")
        (self.home / "definitions.properties").write_text("", encoding="utf-8")
        runtime = self.runtime = mock.Mock(scratch=str(self.tmp / "scratch"))
        nrese = mock.Mock()
        with mock.patch.multiple(spb, run_driver=driver, install_home=lambda: ACCOUNT, DockerRuntime=lambda *a: runtime,
                                 SpbNrese=lambda same_as: nrese, images_for=lambda *a: ["the server's image"]), \
                mock.patch.object(spb.quiet, "wait_memory", lambda *a: None), \
                mock.patch.dict(os.environ, {"SPB_DATA": str(self.tmp / "data")}):
            nrese.serve.return_value = SimpleNamespace(query="q", update="u")
            spb.main(["generate", "--size", "1000000"])
        return self.tmp / "data/1m/generated"

    # RandomWorker.java and AbstractAsynchronousWorker.java print these lines; a thread's Error the JVM itself.
    SAVED = ("pool-1-thread-2 RandomWorker :: Saving file #2 with 1 Creative Works. Generated triples so far: 1,007. Target: 1,000 triples\n"
             "pool-1-thread-1 RandomWorker :: Saving file #1 with 9 Creative Works. Generated triples so far: 1,004. Target: 1,000 triples\n")

    def test_a_whole_generation_is_recorded_and_used(self):
        folder = self.generate(self.SAVED, 1007)
        self.assertEqual(json.loads((folder / "files.json").read_text(encoding="utf-8"))["generatedCreativeWorks-000001.nq"]["lines"], 1004)
        self.assertTrue(spb.generated(folder.parent))

    def test_the_generators_server_has_its_image_pinned_too(self):
        # A container whose image isn't pinned at the start is refused (suitekit/ns.py image_id).
        self.generate(self.SAVED, 1007)
        (images,), _ = self.runtime.pin.call_args
        self.assertEqual(images, ["eclipse-temurin:11-jre", "the server's image"])

    def test_a_generation_that_broke_inside_is_failed_though_the_driver_ends_with_0(self):
        for what, log, statements, says in (
                ("a thread's error", self.SAVED + "Exception caught by : pool-1-thread-3 : No space left on device\n", 1007, "No space left"),
                ("the JVM's error", self.SAVED + 'Exception in thread "pool-1-thread-3" java.lang.OutOfMemoryError\n', 1007, "OutOfMemory"),
                ("a cut file", self.SAVED, 1006, "wrote 1007 statements, its files hold 1006"),
                ("a log that names no file", "", 1007, "wrote 0 statements")):
            with self.subTest(what):
                with self.assertRaisesRegex(SystemExit, says):
                    self.generate(log, statements)
                self.assertFalse((self.tmp / "data/1m/generated/files.json").exists())
                shutil.rmtree(self.tmp / "data")

    def test_what_a_broken_generation_left_is_refused_and_left(self):
        with self.assertRaises(SystemExit):
            self.generate("", 1007)
        folder = self.tmp / "data/1m/generated"
        left = sorted(p.name for p in folder.iterdir())
        with self.assertRaisesRegex(SystemExit, "delete the whole folder"):
            self.generate(self.SAVED, 1007)
        self.assertEqual(sorted(p.name for p in folder.iterdir()), left)

    def test_a_set_without_the_record_of_its_rules_is_refused(self):
        self.assertFalse(spb.generated(self.tmp))
        (self.tmp / "generated").mkdir()
        (self.tmp / "generated/files.json").write_text("{}", encoding="utf-8")
        record = self.tmp / "generated/rules.txt"
        for text in (None, "other rules\n"):
            if text:
                record.write_text(text, encoding="utf-8")
            with self.subTest(text), self.assertRaisesRegex(SystemExit, "delete the whole folder"):
                spb.generated(self.tmp)
        record.write_text(spb.GENERATOR_RULES, encoding="utf-8")
        self.assertTrue(spb.generated(self.tmp))


# A log of the driver, verbatim (SPB 91b98aaf): it stops while it loads the aggregate queries' data.
REAL_LOG = (
    "Analyzing existing reference knowledge in database, it may take a while...\n"
    "\tInitialized info about dataset for validation...\n"
    "Validating reference data...\n"
    "\tWarning : Inconistent number of entities found in reference data! 1155229 expected, 1155283 found!\n"
    "\tWarning : Inconistent number of DBpedia locations found in reference data! 134431 expected, 295 found!\n"
    "\tWarning : Inconistent number of Geonames locations found in reference data! 642562 expected, 642071 found!\n"
    "Validating operations...\n"
    "\tvalidating INSERT operation :\n"
    "\t\t0 errors\n"
    "\tvalidating UPDATE operation :\n"
    "\t\t0 errors\n"
    "\tvalidating DELETE operation :\n"
    "\t\t0 errors\n"
    "\tvalidating AGGREGATE operations...\n"
    "Loading Validation Data...\n"
    'Exception in thread "main" java.io.IOException: Posting statements received error code : 415 from server.\n'
    "\tat eu.ldbc.semanticpublishing.util.RdfUtils.postStatements(Unknown Source)\n"
)


def whole_log(**changed):
    """The driver's log with all 15 results, 0 errors in 12 values each. `changed`: a query's own (errors, values),
    q3=(2, 40), or None for a query whose result line is missing."""
    # AggregateOperationsValidator prints `String.format("\tQuery %-1d : ", i + 1)` with println, then
    # `String.format("\t\t%d errors found in %d validation values\n", errors, results)`.
    log = REAL_LOG[:REAL_LOG.index("Exception in thread")]
    for n in range(1, 13):
        result = changed.get(f"q{n}", (0, 263 if n == 6 else 12))
        log += f"\tQuery {n} : \n" + ("\t\t%d errors found in %d validation values\n" % result if result else "")
    return log


EXPECTED = {"aggregate:q5": 12, "aggregate:q6": 263}


class Verdict(unittest.TestCase):
    """The validation is read by the benchmark's own verdict, on each of its 15 checks."""

    def statuses(self, log, exit_code):
        return {item: status for item, status, _ in spb.parse_validation(log, exit_code, EXPECTED)}

    def test_a_whole_log_without_errors_is_fifteen_checks_passed(self):
        checks = ["editorial:insert", "editorial:update", "editorial:delete", *(f"aggregate:q{n}" for n in range(1, 13))]
        self.assertEqual(self.statuses(whole_log(), 0), dict.fromkeys(checks, "ok"))

    def test_a_check_without_its_one_result_is_failed_whatever_the_exit_code(self):
        stopped = [f"aggregate:q{n}" for n in range(1, 13)]
        twice = whole_log() + "\tQuery 4 : \n\t\t0 errors found in 12 validation values\n"
        for what, log, code, missing in (("cut before the queries", whole_log()[:whole_log().index("\tQuery 1 :")], 0, stopped),
                                         ("one result line lost", whole_log(q6=None), 0, ["aggregate:q6"]),
                                         ("one query twice", twice, 0, ["aggregate:q4"]),
                                         ("the driver stopped", REAL_LOG, 1, stopped)):
            with self.subTest(what):
                found = self.statuses(log, code)
                self.assertEqual(len(found), 15)
                self.assertEqual([item for item, status in found.items() if status != "ok"], missing)
                self.assertEqual({found[item] for item in missing}, {"failed"})

    def test_an_empty_log_or_an_error_at_the_end_is_never_a_pass(self):
        self.assertEqual(set(self.statuses("", 0).values()), {"failed"})
        self.assertIn("failed", self.statuses(whole_log(), 1).values())

    def test_the_notes_say_what_stopped_it_and_what_the_reference_data_lack(self):
        rows = spb.parse_validation(REAL_LOG, 1, EXPECTED)
        self.assertIn("415", rows[-1][2])
        self.assertIn("DBpedia locations: 295 found, 134431 expected", rows[0][2])

    def test_a_query_with_missing_rows_is_wrong_and_the_note_counts_rows(self):
        # The driver's number is the rows returned; it looks for the expected ones in them and says nothing of others.
        rows = {item: rest for item, *rest in spb.parse_validation(whole_log(q2=(3, 40), q5=(0, 14)), 0, EXPECTED)}
        self.assertEqual(rows["aggregate:q2"], ["wrong", "40 rows, 3 missing"])
        self.assertEqual(rows["aggregate:q5"], ["ok", "14 rows, 12 expected, none missing"])


WORK = "\t\t<binding name='creativeWork'>\n\t\t\t<uri>http://example.org/1</uri>\n\t\t</binding>\n"
LAT = "\t\t<binding name='lat'>\n\t\t\t<literal>41.5</literal>\n\t\t</binding>\n"
ANSWERS_6 = f"[Results]\n<results>\n\t<result>\n{WORK}{LAT}\t</result>\n\t<result>\n{LAT}{WORK}\t</result>\n</results>\n"


class QuerySix(Scratch):
    """SPB's query 6 selects a column it never binds: it is judged by the others, and by its number of rows."""

    def test_the_column_it_never_binds_is_left_out_of_the_expected_answers(self):
        for n in range(1, 13):
            (self.tmp / f"query{n}Validation.txt").write_text(ANSWERS_6 if n == 6 else "[Results]\n<a> <b> <c> .\n", encoding="utf-8")
        spb.leave_out_unfillable(self.tmp)
        answers = (self.tmp / "query6Validation.txt").read_text(encoding="utf-8")
        self.assertNotIn("creativeWork", answers)
        self.assertNotIn("example.org", answers)
        self.assertEqual(answers.count("41.5"), 2)
        self.assertEqual(spb.expected_rows(self.tmp), {"aggregate:q6": 2})

    def test_a_row_too_many_or_too_few_is_wrong(self):
        # The driver looks for the expected rows only, and without the column many rows look alike.
        for rows, status in ((262, "wrong"), (263, "ok"), (264, "wrong")):
            with self.subTest(rows):
                found = {item: rest for item, *rest in spb.parse_validation(whole_log(q6=(0, rows)), 0, EXPECTED)}["aggregate:q6"]
                self.assertEqual(found[0], status)
                self.assertIn("never binds", found[1])


class Gate(Scratch):
    """Nothing is timed for a system whose validation didn't pass, and the suite's summary says so."""

    def run_kit(self, checks, unsupported=None, then_stops=False):
        """`spb.py run --runs 2` with a validation that says `checks` and a load that fails: its result rows, how
        often it validated, and the stores it made for timed loads. `then_stops`: a second system's validation raises."""
        validated, stores = [], []
        runtime = SimpleNamespace(scratch=str(self.tmp / "scratch"), new_store=lambda name: stores.append(name) or name,
                                  remove_store=lambda store: None, pin=lambda images: None, cleanup=lambda: None)
        step = SimpleNamespace(measured=SimpleNamespace(ok=False, timed_out=False, ms=None, peak_mib=None, memory_kind="",
                                                        memory_note=""))
        system = SimpleNamespace(supports=lambda *a: unsupported, load=lambda *a: step, account="rules: R; default graph: G")

        def validate(key, *a):
            if key == "graphdb":
                raise OSError("no space")
            validated.append(key)
            return checks

        for name, value in {"validate_one": validate, "system_for": lambda key: system,
                            "generated": lambda data: True, "install_home": lambda: ACCOUNT, "images_for": lambda *a: [],
                            "DockerRuntime": lambda *a: runtime, "Manifest": mock.Mock()}.items():
            patch = mock.patch.object(spb, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        (self.home).mkdir()
        (self.home / JAR).write_bytes(b"jar")
        results = self.tmp / "results"
        with mock.patch.object(spb.quiet, "wait_memory", lambda *a: None), \
                mock.patch.object(spb.quiet, "step", lambda *a, **kw: contextlib.nullcontext()), \
                self.assertRaises(OSError) if then_stops else contextlib.nullcontext():
            spb.main(["run", "--systems", "nrese,graphdb" if then_stops else "nrese", "--size", "1000000", "--runs", "2", "--results", str(results)])
        with open(results / "results.csv", encoding="utf-8") as f:
            return list(csv.DictReader(f)), len(validated), len(stores)

    def test_one_check_that_is_not_ok_stops_every_timed_step_and_the_outcome_is_failed(self):
        # The last check passes: the summary keeps a run's last status, and must not take that one for the outcome.
        rows, validated, stores = self.run_kit([("aggregate:q5", "wrong", "10 rows, 2 missing"), ("aggregate:q12", "ok", "")])
        self.assertEqual([(r["run"], r["task"], r["item"], r["status"]) for r in rows],
                         [("1", "conformance", "spb-validation:aggregate:q5", "wrong"),
                          ("1", "conformance", "spb-validation:aggregate:q12", "ok"),
                          ("1", "load", "", "failed"), ("2", "load", "", "failed")])
        self.assertEqual((validated, stores), (1, 0))
        (pair,) = summary.summarise(rows).values()
        outcome = pair.outcome()
        self.assertEqual((outcome["outcome"], outcome["runs"]), ("failed", 0))
        self.assertFalse((self.tmp / "scratch").exists(), "a scratch folder of a run that never was")

    def test_a_run_that_ends_after_a_failed_validation_reads_as_failed_too(self):
        rows, _, _ = self.run_kit([("aggregate:q5", "wrong", "10 rows, 2 missing"), ("aggregate:q12", "ok", "")], then_stops=True)
        (pair,) = summary.summarise(rows).values()
        self.assertEqual(pair.outcome()["outcome"], "failed")

    def test_after_a_passed_validation_every_repetition_is_loaded_and_says_which_rules_and_graph(self):
        rows, validated, stores = self.run_kit([("aggregate:q1", "ok", "")])
        self.assertEqual((validated, stores), (1, 2))
        self.assertIn("rules: R; default graph: G", rows[-1]["note"])

    def test_a_system_that_cannot_run_is_skipped(self):
        rows, validated, stores = self.run_kit([], unsupported="no licence")
        self.assertEqual([(r["task"], r["status"], r["note"]) for r in rows], [("load", "skipped", "no licence")] * 2)
        self.assertEqual((validated, stores), (0, 0))

    def test_a_server_that_does_not_start_is_a_failed_row_of_the_validation(self):
        def serve(*a):
            raise RuntimeError("nrese: the server didn't answer")

        stopped = []
        system = SimpleNamespace(load=lambda *a: SimpleNamespace(measured=SimpleNamespace(ok=True)), serve=serve,
                                 stop_memory=stopped.append)
        runtime = SimpleNamespace(scratch=str(self.tmp / "scratch"), new_store=lambda name: name, remove_store=lambda store: None)
        with mock.patch.object(spb, "system_for", lambda key: system):
            rows = spb.validate_one("nrese", runtime, self.tmp / "logs", "r", 1_000_000, 60)
        self.assertEqual(rows, [("serve", "failed", "nrese: the server didn't answer")])
        self.assertEqual(len(stopped), 1)


if __name__ == "__main__":
    unittest.main()
