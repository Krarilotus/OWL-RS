"""Comparison jobs on the fleet (benches/fast/compete_fleet.py): `fast.py compete` on named cases, one job per case
and kind of comparator, each timing a named NRESE revision's build.

Spec: benches/PROTOCOL.md (every system of a comparison on the same CPUs and the same kind of memory limit, the
container's) and fleet Spec 9 as tests/test_launch_owner.py reads it (every container of a declared job matches
one declared container, by memory and CPUs). So a job's one declaration is the memory and CPUs every container of
it runs under, NRESE's and its comparators' alike."""
import contextlib
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "fast"))
import isolation  # noqa: E402,F401
import compete_fleet  # noqa: E402
import fast  # noqa: E402
from suitekit import adapters  # noqa: E402
from test_job_namespace import BASH  # noqa: E402  (Git's bash on Windows, not WSL's launcher)

CASE = {"name": "mixed", "cap_gb": 4, "semantics": "none", "data": "gen:x", "tool": "tableau",
        "systems": ["oxigraph:plain", "jena:plain", "hermit:dl", "elk:el", "graphdb:plain", "qlever:rewritten"]}
REV = "a" * 40


def made(case=CASE, **given):
    args = {"runs": 3, "cpus": 8, "start_within_min": 240, "host": "lab", "harness": "b" * 40, "systems": None}
    return compete_fleet.jobs([case], REV, **{**args, **given})


def step(job) -> list[str]:
    return job["steps"][0]


def stepped(tmp: str, gate: str, quota="max 100000", cpuset="0-31", nproc="32",
            membership="0::/job.slice/step", unreadable="") -> subprocess.CompletedProcess:
    """A job's step run as far as its build, for which `gate` stands, on a host that gives it these CPUs: the quota on a
    group above the step's, the cpuset on its own; None: no such file. `membership`: its line of /proc/self/cgroup;
    `unreadable`: a limit of its own group that is there and can't be read (a directory, for any user on any system)."""
    root = Path(tmp)
    group, bin_ = root / "cgroup/job.slice/step", root / ".local/bin"
    for directory in (group, bin_, root / "out", root / "benches/suite"):  # the last a checkout's, which the library looks up
        directory.mkdir(parents=True)
    shutil.copytree(fast.ROOT / "scripts/lib", root / "scripts/lib")
    for path, text in ((root / "scripts/release-gate.sh", gate), (bin_ / "docker", "#!/bin/sh\n"),  # never the host's
                       (bin_ / "nproc", f"#!/bin/sh\necho {nproc}\n"), (group.parent / "cpu.max", quota and quota + "\n"),
                       (group / "cpuset.cpus.effective", cpuset and cpuset + "\n"),
                       (root / "cgroup/cpuset.cpus.effective", "0-31\n"), (root / "membership", membership + "\n")):
        if text:
            path.write_text(text, encoding="utf-8", newline="\n")
            path.chmod(0o755)
    if unreadable:
        (group / unreadable).mkdir()
    job = made()[0][0]
    return subprocess.run([BASH, *step(job)[1:]], cwd=tmp, capture_output=True, text=True, timeout=60, env={
        **os.environ, **job["env"], "HOME": tmp, "FLEET_JOB": "this-job", "GATE_NAME": "this-job", "FLEET_OUT": (root / "out").as_posix(),
        "NRESE_LOCK_DIR": (root / "locks").as_posix(), "NRESE_CGROUPS": (root / "cgroup").as_posix(),
        "NRESE_MEMBERSHIP": (root / "membership").as_posix()})


class CompeteJobs(unittest.TestCase):
    def test_each_kind_of_comparator_is_a_job_whose_one_declaration_every_container_runs_under(self):
        jobs, skipped = made()
        by_kind = {job["env"]["COMPETE_KIND"]: job for job in jobs}
        self.assertEqual(sorted(by_kind), ["dl", "rewritten", "suite"])
        # The suite's stores at the suite's floor of 8 GB, the DL kit's at its JVM's 10 GB (compete.DL_MEMORY_GB).
        for kind, memory in (("suite", 8), ("dl", 10)):
            job = by_kind[kind]
            self.assertEqual(job["containers"], [{"name": "compete", "memory_gb": memory, "cpus": 8}])
            self.assertEqual((job["env"]["NRESE_SUITE_MEMORY_GB"], job["env"]["NRESE_SUITE_CPUS"],
                              job["env"]["DOCKER_CPUS"]), (str(memory), "8", "8"))

    def test_a_job_competes_only_its_own_comparators_on_the_named_build(self):
        jobs, _ = made()
        argv = {job["env"]["COMPETE_KIND"]: step(job) for job in jobs}
        self.assertIn("oxigraph:plain,jena:plain", argv["suite"])
        self.assertIn("hermit:dl,elk:el", argv["dl"])
        for job_argv in argv.values():
            self.assertEqual(job_argv[-5:], [REV, "mixed", job_argv[-3], "3", job_argv[-1]])
            self.assertIn("release-gate.sh build", job_argv[2])
            self.assertIn('NRESE_FAST_REVISION="$rev"', job_argv[2])
            # The suite times through its own client, built before compete runs (compete passes --skip-build).
            self.assertLess(job_argv[2].index("benches/nrese-bench-harness/Cargo.toml"), job_argv[2].index("fast.py compete"))

    def test_a_rewritten_pair_has_a_job_of_its_own_whose_declaration_its_printer_asks_for(self):
        # A name alone selected both of a store's pairs inside one job: the rewritten one asked for more memory than
        # the job declares, and the job ended before any store ran.
        for cap, memory in ((4, 8), (6, 12)):
            case = {**CASE, "cap_gb": cap, "semantics": "owl2-rl", "queries": "lubm", "systems": ["qlever:closure", "qlever:rewritten"]}
            by_kind = {job["env"]["COMPETE_KIND"]: job for job in made(case)[0]}
            pairs = {kind: compete_fleet.compete.comparators(case, set(step(job)[-3].split(","))) for kind, job in by_kind.items()}
            self.assertEqual(pairs, {"suite": [("qlever", "closure")], "rewritten": [("qlever", "rewritten")]})
            asked, job = [], by_kind["rewritten"]
            with self.subTest(cap=cap), tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {**job["env"], "FLEET_JOB": job["id"]}), \
                    patch.object(fast, "RUNTIME", "docker"), patch.object(fast, "SCRATCH", Path(tmp)), patch.object(fast, "pinned", side_effect=str), \
                    patch.object(fast, "queries_path", return_value="/q"), patch.object(fast, "data_file", return_value="/d"), \
                    patch.object(fast, "docker", lambda argv, **_: asked.append(argv) or subprocess.CompletedProcess(argv, 0, "", "")):
                compete_fleet.compete.print_queries(case)
                self.assertEqual(job["containers"], [{"name": "compete", "memory_gb": memory, "cpus": 8}])
                self.assertEqual(asked[0][asked[0].index("--memory") + 1], f"{memory * 2**30}b")
                # Its stores run under the same, and the suite is told so: what it is told is what its record names.
                with patch.object(fast, "quiet_slot", lambda _: contextlib.nullcontext()), \
                        patch.object(compete_fleet.compete, "results_home", lambda: Path(tmp).resolve()), \
                        patch.object(fast.hosts, "launch", return_value=subprocess.CompletedProcess([], 0)) as launched:
                    compete_fleet.compete.suite_run(case, "plain", ["qlever"], 1, "stamp")
                told = launched.call_args.kwargs["environ"]
                store = adapters.Context(None, fast.ROOT, fast.ROOT, fast.ROOT, adapters.Mount("-", "/data"), [], 60, told, "t")
                self.assertEqual((told["DOCKER_MEMORY"], store.memory), (f"{memory}g", f"{memory * 2**30}b"))

    def test_a_dl_job_runs_the_kit_s_image_of_its_own_checkout(self):
        # Under its one tag a host may still have an older image, whose runner starts Konclude without its CPUs. The
        # job's own image has the job's own tag, gone with the job: other runs on the host keep the image they had.
        script = step(next(job for job in made()[0] if job["env"]["COMPETE_KIND"] == "dl"))[2]
        own = "nrese-bench/dl-reference:$GATE_NAME"
        self.assertIn(f'export NRESE_DL_IMAGE="{own}"', script)
        self.assertIn('docker build -q -t "$NRESE_DL_IMAGE" benches/reasoning/dl', script)
        self.assertLess(script.index("docker build"), script.index("fast.py compete"))
        self.assertIn(f"docker image rm {own}", script[script.index("trap "):script.index(" EXIT")])
        with patch.dict(os.environ, {"NRESE_DL_IMAGE": "nrese-bench/dl-reference:x"}):
            self.assertEqual(fast.dl_image.__wrapped__(), "nrese-bench/dl-reference:x")  # not the name another test asked for before

    def test_a_job_takes_one_git_input_its_checkout(self):
        # The fleet stages one git input per job, its checkout (F150): a second would never be staged.
        for job in made()[0]:
            self.assertEqual(job["inputs"], [{"name": "checkout", "source": {"git": str(fast.ROOT), "rev": "b" * 40}}])

    def test_a_named_build_is_held_only_when_the_harness_history_holds_it(self):
        # release-gate.sh build REV runs in the job's checkout of the harness: a revision its history lacks (a
        # release head on another line) is never found there, so no job is written for it (merge it in first).
        head = compete_fleet.git_rev("HEAD")
        parent = compete_fleet.git_rev("HEAD~1")
        self.assertTrue(compete_fleet.held(parent, head))
        self.assertTrue(compete_fleet.held(head, head))
        self.assertFalse(compete_fleet.held(head, parent))
        self.assertFalse(compete_fleet.held("0" * 40, head))

    def test_what_these_jobs_cannot_run_is_listed_not_run(self):
        # A licensed store needs its licence.
        jobs, skipped = made()
        self.assertEqual([entry.split(" (")[0] for entry in sorted(skipped)], ["mixed graphdb:plain"])
        self.assertNotIn("graphdb", " ".join(" ".join(step(job)) for job in jobs))

    def test_the_cases_with_small_answers_run_every_store_they_declare(self):
        for name in ("clients-lookups", "clients-sweep", "q-path-ends", "q-path-teams"):
            with self.subTest(case=name):
                (job,), skipped = made(next(c for c in fast.load_cases() if c["name"] == name))
                self.assertEqual(sorted(step(job)[-3].split(",")), ["jena:plain", "oxigraph:plain", "qlever:plain", "virtuoso:plain"])
                self.assertEqual(skipped, [])

    def test_a_licensed_system_is_the_registry_s_word_whichever_it_is(self):
        # suite/systems.toml `publish`: permission. A list beside it had left one of them out.
        import tomllib
        registry = tomllib.loads((fast.ROOT / "benches/suite/systems.toml").read_text(encoding="utf-8"))
        licensed = sorted(name for name, system in registry.items() if system.get("publish") == "permission")
        self.assertGreater(len(licensed), 3)
        for name in licensed:
            jobs, (entry,) = made({**CASE, "systems": [f"{name}:plain"]})
            why = "licensed; fast.py compete --licensed" if name in compete_fleet.compete.SUITE_SYSTEMS else compete_fleet.compete.NOT_STARTED
            self.assertEqual((jobs, entry), ([], f"mixed {name}:plain ({why})"))

    def test_a_system_compete_cannot_start_is_never_compared_and_the_reason_says_so(self):
        # The stores run through the suite's adapters. A system may stand in the registry for its published figures alone:
        # no licence makes it comparable, so the reason isn't the licence.
        import tomllib
        compete = compete_fleet.compete
        self.assertEqual(compete.SUITE_SYSTEMS - set(adapters.ADAPTERS), set())
        registry = tomllib.loads((fast.ROOT / "benches/suite/systems.toml").read_text(encoding="utf-8"))
        refused = [name for name, system in registry.items() if system.get("refused")]
        self.assertGreater(len(refused), 1)
        for name in refused:
            for licensed in (False, True):
                with self.subTest(system=name, licensed=licensed):
                    of, why = compete.runner(CASE, name, "plain", licensed)
                    self.assertIsNone(of)
                    self.assertEqual(why, "compete can't start it, so it isn't compared")

    def test_asking_for_a_system_compete_cannot_start_ends_with_that_sentence(self):
        # Asked for by name it would else be left out without a word: no case declares it.
        asked = compete_fleet.compete.asked
        for systems in ("nosuch", "jena,nosuch:plain"):
            with self.subTest(systems=systems), self.assertRaisesRegex(SystemExit, "^nosuch: compete can't start it, so it isn't compared$"):
                asked(systems)
        self.assertEqual(asked("jena,hermit:dl"), {"jena", "hermit:dl"})
        self.assertIsNone(asked(None))

    def test_a_case_with_no_runner_writes_no_job_and_is_listed_with_its_reason(self):
        # Spec: PROTOCOL.md section 3, a pairing that can't run is reported as such. A job for it would only take a
        # host and end without a statement, as one did for a series of commits.
        for change, reasons in (
                ({"args": ["--commits", "x.ru"], "systems": ["rdf4j:plain", "jena:plain"]},
                 ["mixed rdf4j:plain (a commit series has no suite runner yet)",
                  "mixed jena:plain (a commit series has no suite runner yet)"]),
                ({"systems": ["qlever:text"]}, ["mixed qlever:text (no runner for these semantics)"]),
                ({"systems": ["jena:plain"], "hangs": {"jena:plain": "no answer in 2 h"}},
                 ["mixed jena:plain (hangs: no answer in 2 h)"]),
                # The store's classification reports counts, so a reference's taxonomy has nothing to stand beside.
                ({"tool": "perf_lab", "systems": ["hermit:dl"]},
                 ["mixed hermit:dl (NRESE reports counts there, no answer a reference's could be compared with)"]),
                ({"systems": []}, ["mixed (declares no comparator)"])):
            with self.subTest(change=change):
                jobs, not_run = made({**CASE, **change})
                self.assertEqual(jobs, [])
                self.assertEqual(not_run, reasons)

    @unittest.skipUnless(BASH, "needs bash")
    def test_a_step_the_fleet_runs_again_forgets_the_images_its_stopped_run_pinned(self):
        # Spec 9: a step its host stopped runs again under the job's id. The images it built are gone or built anew.
        with tempfile.TemporaryDirectory() as tmp:
            pins = Path(tmp) / "locks/pins"
            pins.mkdir(parents=True)
            for job in ("this-job", "another-job"):
                (pins / f"{job}.tsv").write_text("nrese-bench/nemo\tsha256:gone\n")
            done = stepped(tmp, '[ "$1" = clean ] || { ls "$NRESE_LOCK_DIR/pins"; exit 3; }\n')
        self.assertEqual((done.returncode, done.stdout.split()[-1:]), (3, ["another-job.tsv"]), done.stderr)

    def test_a_step_with_fewer_cpus_than_its_plan_stops_before_any_work(self):
        """The plan asks for 8. What the step gets is the least of its cgroups' quotas, its cpuset and nproc; where its own
        cgroup can't be read, it gets none, whatever the root says. The pins of a stopped run are still there after a refusal."""
        for what, given, cores in (("all of the host", {}, "32"), ("just enough", {"quota": "800000 100000", "cpuset": "0-3,8-11", "nproc": "8"}, "8"),
                                   ("a quota above its own group", {"quota": "400000 100000"}, "4"), ("a broken quota", {"quota": "750000 100000"}, "7.5"),
                                   ("a cpuset", {"cpuset": "2-4,9"}, "4"), ("an affinity", {"nproc": "4"}, "4"),
                                   ("a millionth short", {"quota": "7999999 1000000"}, "7.999999"),
                                   ("a quota there but unreadable", {"unreadable": "cpu.max"}, "0"),
                                   ("a cpuset there but unreadable", {"cpuset": None, "unreadable": "cpuset.cpus.effective"}, "0"),
                                   ("no line of its own", {"membership": "12:cpu:/job.slice/step"}, "0"),
                                   ("a line to no directory", {"membership": "0::/gone.slice/step"}, "0")):
            with self.subTest(what), tempfile.TemporaryDirectory() as tmp:
                pin = Path(tmp) / "locks/pins/this-job.tsv"
                pin.parent.mkdir(parents=True)
                pin.write_text("nrese-bench/nemo\tsha256:gone\n", encoding="utf-8", newline="\n")
                done = stepped(tmp, '[ "$1" = clean ] || { echo "built on $NRESE_STEP_CORES"; exit 3; }\n', **given)
                enough = float(cores) >= 8
                self.assertEqual((done.returncode, f"built on {cores}" in done.stdout), (3, True) if enough else (4, False), done.stderr)
                self.assertEqual((Path(tmp) / "out/cores.txt").read_text(encoding="utf-8"), f"{cores} of 8\n")
                self.assertEqual((f"gets {cores} CPUs, its plan asks for 8" in done.stderr, pin.exists()), (not enough, not enough))

    def test_a_job_waits_on_free_capacity_and_never_starts_after_its_deadline(self):
        for job in made(start_within_min=90)[0]:
            self.assertEqual((job["purpose"], job["start_deadline_min"], job["requires"]["hosts"]),
                             ("background", 90, ["lab"]))

    def test_without_a_host_the_fleet_places_each_job_its_systems_together(self):
        # A job is the unit of like with like: wherever the fleet puts it, all its systems share that host.
        for job in made(host=None)[0]:
            self.assertNotIn("hosts", job["requires"])
            self.assertNotIn("pin_reason", job)
            self.assertEqual(len(job["steps"]), 1)

    def test_systems_narrow_the_comparators(self):
        jobs, _ = made(systems={"hermit"})
        self.assertEqual([job["env"]["COMPETE_KIND"] for job in jobs], ["dl"])
        self.assertEqual(step(jobs[0])[-3], "hermit:dl")


class UnmeasuredUnderADeclaration(unittest.TestCase):
    def test_a_data_generator_runs_under_a_larger_declaration_a_measured_container_does_not(self):
        # A generator's cap is a ceiling, not a measurement: under a job declaring 10 GB it takes the declaration.
        declared = {"FLEET_JOB": "j", "NRESE_SUITE_MEMORY_GB": "10", "NRESE_SUITE_CPUS": "8"}
        done = SimpleNamespace(returncode=0, stdout="", stderr="")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, declared), \
                patch.object(fast, "RUNTIME", "docker"), patch.object(fast, "SCRATCH", Path(tmp)), \
                patch.object(fast, "pinned", side_effect=lambda tag: tag), \
                patch.object(fast, "docker", return_value=done) as docker:
            fast.container("gen", 8, ["true"], measured=False)
            argv = docker.call_args.args[0]
            self.assertEqual(argv[argv.index("--memory") + 1], f"{10 * 2**30}b")
            with self.assertRaises(ValueError):
                fast.container("case", 8, ["true"])

    def test_a_data_generator_keeps_to_a_smaller_declaration(self):
        # custom-tc's job declares the case's 6 GB for its containers; its data is made within them.
        case = next(c for c in fast.load_cases() if c["name"] == "custom-tc")
        self.assertEqual(case["cap_gb"], 6)
        declared = {"FLEET_JOB": "j", "NRESE_SUITE_MEMORY_GB": "6", "NRESE_SUITE_CPUS": "4"}
        found = [SimpleNamespace(returncode=1, stdout="", stderr="")] * 2
        made = SimpleNamespace(returncode=0, stdout='{"expect": {"pairs": 1}}', stderr="")
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, declared), \
                patch.object(fast, "RUNTIME", "docker"), patch.object(fast, "SCRATCH", Path(tmp)), \
                patch.object(fast, "FAST_LOCK", Path(tmp) / "fast.lock"), \
                patch.object(fast, "seed_from_inputs", return_value=False), \
                patch.object(fast, "files", side_effect=found), \
                patch.object(fast, "pinned", side_effect=lambda tag: tag), \
                patch.object(fast, "docker", return_value=made) as docker:
            self.assertEqual(fast.ensure_data(case["data"]), {"pairs": 1})
        argv = docker.call_args.args[0]
        self.assertEqual(argv[argv.index("--memory") + 1], f"{6 * 2**30}b")


if __name__ == "__main__":
    unittest.main()
