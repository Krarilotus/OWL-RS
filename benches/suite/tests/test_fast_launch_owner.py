"""fast.py's and compete.py's containers in a fleet job that declares its containers: each goes through the suite's
one launcher (suitekit/ns.py run_args), so it carries the job's label and the declared memory and CPUs.

Spec: fleet Spec 9, as tests/test_launch_owner.py reads it: a container made during a declared job's step needs a
declared container of its own, matched by its memory (and its CPUs, where declared); one without stops the step.
A comparison job on a shared host runs `fast.py compete`, whose helpers and measured containers are all its own."""
import contextlib
import io
import json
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
import fast  # noqa: E402

JOB = "compete-x"
DECLARED = {"FLEET_JOB": JOB, "NRESE_SUITE_MEMORY_GB": "8", "NRESE_SUITE_CPUS": "4"}


def started(call, environ: dict) -> list[list[str]]:
    """Every `docker run` argv `call` makes under `environ`, none executed."""
    done = SimpleNamespace(returncode=0, stdout="", stderr="")
    with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, environ), \
            patch.object(fast, "RUNTIME", "docker"), patch.object(fast, "SCRATCH", Path(tmp)), \
            patch.object(fast, "pinned", side_effect=lambda tag: tag), \
            patch.object(fast, "docker", return_value=done) as docker:
        call()
    return [c.args[0] for c in docker.call_args_list if c.args[0][:1] == ["run"]]


class FastLaunchOwner(unittest.TestCase):
    def assert_declared(self, argv):
        pairs = list(zip(argv, argv[1:]))
        self.assertEqual([v for k, v in pairs if k == "--label" and v.startswith("fleet.job=")], [f"fleet.job={JOB}"], argv)
        self.assertEqual([v for k, v in pairs if k in ("--memory", "--memory-swap")], [f"{8 * 2**30}b"] * 2, argv)
        self.assertEqual([v for k, v in pairs if k == "--cpus"], ["4"], argv)

    def test_a_helper_and_a_measured_container_are_the_jobs_declared_ones(self):
        for call in (lambda: fast.files("true"), lambda: fast.container("case", 8, ["true"])):
            runs = started(call, DECLARED)
            self.assertEqual(len(runs), 1)
            self.assert_declared(runs[0])

    def test_under_fast_s_quiet_slot_its_helpers_and_measured_containers_carry_the_token_once(self):
        # fast.quiet_slot keeps the token in fast.ENV; the slot's watcher pauses a job's container without it.
        with patch.dict(fast.ENV, {"NRESE_QUIET_TOKEN": "tok-2"}):
            for call in (lambda: fast.files("true"), lambda: fast.container("case", 8, ["true"])):
                runs = started(call, DECLARED)
                self.assertEqual(runs[0].count("nrese.quiet=tok-2"), 1, runs[0])

    def test_the_suite_compete_runs_under_the_slot_gets_the_slots_token(self):
        # The suite's driver starts its systems' containers through ns.run_args, which reads the token from its own
        # environment. Without it, the slot's watcher pauses them and every load times out.
        import compete

        @contextlib.contextmanager
        def slot(what):
            fast.ENV["NRESE_QUIET_TOKEN"] = "tok-3"
            try:
                yield {}
            finally:
                fast.ENV.pop("NRESE_QUIET_TOKEN", None)

        seen = {}

        def launch(start, command, *, environ=None, **kwargs):
            seen.update(environ)
            raise RuntimeError("stop: the suite is not run")

        case = {"name": "open-first-query", "cap_gb": 4}
        with tempfile.TemporaryDirectory() as tmp, patch.object(compete, "results_home", return_value=Path(tmp)), \
                patch.object(fast, "quiet_slot", slot), patch.object(fast.hosts, "launch", launch), \
                patch.object(fast.hosts, "evidence_path", side_effect=lambda p: p):
            with self.assertRaises(RuntimeError):
                compete.suite_run(case, "plain", ["oxigraph"], 1, "stamp")
        self.assertEqual(seen.get("NRESE_QUIET_TOKEN"), "tok-3")

    @unittest.skipUnless(Path("/proc").is_dir(), "the slot's watcher runs on Linux")
    def test_a_comparison_s_slot_leaves_the_watcher_s_words_with_the_results(self):
        # In Docker too: the slot's containers carry its token. Nobody watches a ten-hour run, so what disturbed it is read after.
        verdict = {"verdict": "disturbed", "watcher": 2, "samples": 9, "unowned_share": 0.5, "disturbers": {"postgres in database": 60}}

        def launch(_start, _command, environ, **_):
            Path(environ["NRESE_QUIET_VERDICT"]).write_text(json.dumps(verdict), encoding="utf-8")
            return SimpleNamespace(stdout=io.StringIO("held tok-4\n"), stdin=io.StringIO(), wait=lambda timeout: 0)

        with tempfile.TemporaryDirectory() as tmp, patch.object(fast.hosts, "launch", launch), patch.dict(os.environ), \
                patch.object(fast, "runtime", return_value="docker"), patch.object(fast, "SLOT_LOG", Path(tmp) / "watch.jsonl", create=True):
            os.environ.pop("NRESE_QUIET_SLOT", None)
            for what in ("one", "two"):
                with fast.quiet_slot(what) as reading:
                    pass
            lines = [json.loads(line) for line in (Path(tmp) / "watch.jsonl").read_text(encoding="utf-8").splitlines()]
        self.assertEqual((reading["verdict"], reading["disturbers"]), ("disturbed", {"postgres in database": 60}))
        self.assertEqual([(line["what"], line["verdict"], line["disturbers"]) for line in lines],
                         [(what, "disturbed", {"postgres in database": 60}) for what in ("one", "two")])

    def test_who_disturbed_a_run_stays_out_of_the_record_for_the_repository(self):
        # The names are other people's processes and containers.
        seen = {"verdict": "disturbed", "watcher": 2, "samples": 9, "unowned_share": 0.5}
        watch = {**seen, "disturbers": {"postgres in database": 60}}
        with tempfile.TemporaryDirectory() as tmp:
            full = Path(tmp) / "full.json"
            full.write_text(json.dumps({"machine": {}, "watch": watch, "records": [{"case": "c", "watch": watch}]}), encoding="utf-8")
            kept = json.loads(fast.write_compact(full, Path(tmp) / "compact.json").read_text(encoding="utf-8"))
        self.assertEqual([kept["watch"], kept["records"][0]["watch"]], [seen, seen])

    def test_a_container_asking_another_memory_is_refused_before_it_starts(self):
        # The watcher would stop the whole step at it; refused here, nothing runs.
        with self.assertRaises(ValueError):
            started(lambda: fast.container("case", 10, ["true"]), DECLARED)


if __name__ == "__main__":
    unittest.main()
