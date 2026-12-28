"""A build whose programs wouldn't start in the image is refused before the run (suitekit/clib.py): the image's own
loader is asked, once, about the programs the run starts.

    python benches/suite/tests/isolation.py test_library_check
"""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/fast"))
import isolation  # noqa: E402,F401
import fast  # noqa: E402
from suitekit import clib, driver, ns  # noqa: E402
from suitekit.workloads import Plan  # noqa: E402

READS = ("benches/cases/", "benches/fast/compete.py", "benches/fast/fast.py", "benches/fast/release_gate.py", "benches/hosts.toml",
         "benches/suite/suitekit/*", "rust-toolchain.toml")
SERVER, LAB, TABLEAU = "release/nrese-server", "release/examples/perf_lab", "release/examples/tableau_consistency"
IMAGE = "rust:test-bookworm"
# As ldd prints it in an image with C library 2.36.
FITS = "\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007ce8a2d3e000)\n"


def too_new(program: str, version: str = "2.38") -> str:
    return (f"/target/{program}: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_{version}' not found "
            f"(required by /target/{program})\n")


class Asked(unittest.TestCase):
    """A named build with a server, a perf lab and a tableau, and an image that answers `out` and `err`."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.build = Path(folder.name).resolve()
        for name in (SERVER, LAB, TABLEAU):
            (self.build / name).parent.mkdir(parents=True, exist_ok=True)
            (self.build / name).touch()
        self.out, self.err, self.code, self.asked = "glibc 2.36\n" + FITS, "", 0, []
        for held in (patch.object(ns, "pin_images"), patch.object(ns, "image_id", side_effect=lambda tag, *_: tag),
                     patch.object(ns, "docker", side_effect=self.docker),
                     patch.dict(os.environ, {"NRESE_TARGET_VOLUME": str(self.build), "RUST_IMAGE": IMAGE})):
            held.start()
            self.addCleanup(held.stop)

    def docker(self, argv, timeout=None, **_):
        self.asked.append((argv, timeout))
        return SimpleNamespace(returncode=self.code, stdout=self.out, stderr=self.err)

    def refused(self, *programs: str) -> str:
        """Why the build is refused; empty: it isn't."""
        try:
            clib.refuse_newer(programs or (SERVER, LAB), IMAGE, ROOT, "test")
        except clib.TooNew as error:
            return str(error)
        return ""


class Refusal(Asked):
    def test_every_program_that_is_too_new_is_named_with_both_versions(self):
        self.err = too_new(SERVER) + too_new(LAB, "2.39")
        why = self.refused()
        for part in (f"{SERVER}: ", "GLIBC_2.38", f"{LAB}: ", "GLIBC_2.39", IMAGE, "glibc 2.36"):
            self.assertIn(part, why)
        self.assertEqual(len(self.asked), 1)

    def test_a_library_the_image_lacks_is_refused_too(self):
        self.out += "\tlibssl.so.3 => not found\n"
        self.assertIn("libssl.so.3 => not found", self.refused())

    def test_a_build_that_starts_passes(self):
        self.assertEqual(self.refused(), "")

    def test_only_the_programs_named_and_there_are_asked_about(self):
        with patch("builtins.print") as told:
            self.assertEqual(self.refused(LAB, "release/examples/classify"), "")
        self.assertEqual([a for a in self.asked[0][0] if a.startswith("/target/")], [f"/target/{LAB}"])
        self.assertIn("not checked: release/examples/classify", told.call_args.args[0])

    def test_a_build_that_holds_none_of_them_is_no_pass(self):
        # As a directory named with a typing error: every case would fail by itself.
        os.environ["NRESE_TARGET_VOLUME"] = str(self.build / "no-such-build")
        self.assertIn("holds none of release/examples/perf_lab, release/nrese-server", self.refused())
        self.assertEqual(self.asked, [])

    def test_an_image_that_gives_no_answer_is_no_pass_and_its_error_is_told(self):
        self.out, self.err, self.code = "", "docker: no space left on device", 125
        self.assertIn("no space left on device", self.refused())

    def test_an_image_that_doesn_t_answer_in_a_minute_is_no_pass(self):
        with patch.object(ns, "docker", side_effect=subprocess.TimeoutExpired("docker", 60)) as docker:
            self.assertIn("60 s", self.refused())
        self.assertEqual(docker.call_args.kwargs["timeout"], 60)


class BeforeTheRun(Asked):
    """Both runners ask before they make data, build or start a case."""

    def programs(self) -> set[str]:
        return {a.removeprefix("/target/") for argv, _ in self.asked for a in argv if a.startswith("/target/")}

    def suite(self, system: str) -> tuple[int, str, Mock, Mock]:
        """A Docker run of the suite with `system`: its exit, what it said, its build and its data step. Every step after
        the question is a stand-in: nothing is built here."""
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ, {"NRESE_BENCH_SCRATCH": folder}):
            made = driver.Suite(driver.arguments(["--runtime", "docker", "--data", "volume:v", "--results", f"{folder}/results",
                                                  "--systems", system, "--workloads", "w"]),
                                {system: {"capabilities": ["load"], "publish": "free"}},
                                {"w": {"needs": ["load"], "state": "ready", "kit": ""}}, ROOT)
            made.say = Mock()
            with patch.object(driver, "plans", return_value=[Plan("w", "1", inputs=["/data/a.nt"])]), \
                    patch.object(made, "ensure_images", return_value=True), \
                    patch.object(made, "build_nrese", return_value=False) as build, \
                    patch.object(made, "build_harness", return_value=False), patch.object(made, "ensure_data") as data:
                code = made.run()
        return code, " ".join(str(c.args[0]) for c in made.say.call_args_list), build, data

    def test_fast_py_stops_where_it_pins_its_images(self):
        self.err = too_new(LAB)
        with self.assertRaisesRegex(SystemExit, "GLIBC_2.38"):
            fast.pin_images([IMAGE], fast.programs([{"name": "a"}]))

    def test_fast_py_asks_about_the_perf_lab_and_its_cases_tools(self):
        fast.pin_images([IMAGE], fast.programs([{"name": "a"}, {"name": "b", "tool": "tableau"}]))
        self.assertEqual(self.programs(), {LAB, TABLEAU})

    def test_every_tool_in_the_catalogue_has_a_program_to_ask_about(self):
        self.assertLessEqual({LAB, TABLEAU, SERVER}, set(fast.programs(fast.load_cases())))

    def test_a_build_of_the_checkout_s_own_isn_t_asked_about(self):
        # Made in the image itself (fast.py build), in the checkout's own volume.
        del os.environ["NRESE_TARGET_VOLUME"]
        fast.pin_images([IMAGE], [LAB])
        self.assertEqual(self.asked, [])

    def test_the_suite_ends_before_builds_and_data(self):
        self.err = too_new(SERVER)
        code, said, build, data = self.suite("nrese")
        self.assertEqual((code, self.programs()), (1, {SERVER}))
        self.assertIn("GLIBC_2.38", said)
        build.assert_not_called()
        data.assert_not_called()

    def test_a_suite_run_that_doesn_t_mount_the_build_isn_t_asked(self):
        # nrese-oxigraph has a build of its own, from a checkout beside this one (here: this one stands in).
        self.err = too_new(SERVER)
        with patch.dict(os.environ, {"NRESE_OXIGRAPH_SRC": str(ROOT)}):
            _, _, build, _ = self.suite("nrese-oxigraph")
        build.assert_called_once()  # so the run got past the question
        self.suite("oxigraph")
        self.assertEqual(self.programs(), set())


if __name__ == "__main__":
    unittest.main()
