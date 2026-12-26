"""A build made on a host whose C library is newer than the image's is refused before the run (suitekit/clib.py):
its programs wouldn't start in the image, once for every case.

    python benches/suite/tests/isolation.py test_library_check
"""
import os
import struct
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

READS = ("benches/fast/fast.py", "benches/hosts.toml", "benches/suite/suitekit/*", "rust-toolchain.toml")
SERVER, LAB = "release/nrese-server", "release/examples/perf_lab"
IMAGE = "rust:test-bookworm"


def program(path: Path, versions: list[str], text: bytes = b"", weak: str = "") -> None:
    """A 64-bit Linux program with a version table (.gnu.version_r) that needs `versions` of the C library, the one
    named `weak` only weakly, and carries `text`."""
    names = b"\0libc.so.6\0" + b"".join(v.encode() + b"\0" for v in versions)
    need = struct.pack("<HHIII", 1, len(versions), 1, 16, 0)
    for i, version in enumerate(versions):
        at = names.index(b"\0" + version.encode() + b"\0") + 1
        need += struct.pack("<IHHII", 0, 2 if version == weak else 0, 2, at, 16 if i + 1 < len(versions) else 0)
    strings, table = 64, 64 + len(names)
    sections = table + len(need) + len(text)

    def section(kind: int, at: int, size: int, link: int = 0, info: int = 0) -> bytes:
        return struct.pack("<IIQQQQIIQQ", 0, kind, 0, 0, at, size, link, info, 1, 0)

    head = b"\x7fELF\x02\x01\x01" + b"\0" * 9 + struct.pack("<HHIQQQIHHHHHH", 3, 62, 1, 0, 0, sections, 0, 64, 0, 0, 64, 3, 0)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(head + names + need + text + section(0, 0, 0) + section(3, strings, len(names))
                     + section(0x6FFFFFFE, table, len(need), 1, 1))


class Build(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.build = Path(folder.name).resolve()

    def refused(self, said: str = "glibc 2.36\n") -> str:
        """Why the build is refused for an image that says `said`; empty: it isn't."""
        try:
            clib.refuse_newer(self.build, IMAGE, lambda: said)
        except clib.TooNew as error:
            return str(error)
        return ""


class Refusal(Build):
    def test_a_program_that_asks_for_more_than_the_image_has_is_named_with_both_versions(self):
        program(self.build / SERVER, ["GLIBC_2.2.5", "GLIBC_2.38", "GLIBC_2.34"])
        program(self.build / LAB, ["GLIBC_2.36"])
        why = self.refused()
        for part in (f"{SERVER} asks for C library 2.38", IMAGE, "has 2.36"):
            self.assertIn(part, why)
        self.assertNotIn(LAB, why)

    def test_every_such_program_is_named_at_once(self):
        program(self.build / SERVER, ["GLIBC_2.38"])
        program(self.build / LAB, ["GLIBC_2.39"])
        why = self.refused()
        self.assertIn(f"{SERVER} asks for C library 2.38", why)
        self.assertIn(f"{LAB} asks for C library 2.39", why)

    def test_the_image_s_own_version_and_older_ones_pass(self):
        for version in ("GLIBC_2.36", "GLIBC_2.9", "GLIBC_2.2.5"):  # 2.9 is older than 2.36: numbers, not text
            with self.subTest(version):
                program(self.build / SERVER, [version])
                self.assertEqual(self.refused(), "")

    def test_a_version_that_is_only_a_text_in_the_program_isn_t_asked_for(self):
        program(self.build / SERVER, ["GLIBC_2.34"], text=b"\0needs GLIBC_2.99\0GLIBC_2.99\0")
        self.assertEqual(self.refused(), "")

    def test_a_weak_need_stops_no_program(self):
        # The loader starts a program whose weak need the library lacks (VER_FLG_WEAK).
        program(self.build / SERVER, ["GLIBC_2.34", "GLIBC_2.39"], weak="GLIBC_2.39")
        self.assertEqual(self.refused(), "")

    def test_an_image_that_doesn_t_say_its_version_is_no_pass(self):
        program(self.build / SERVER, ["GLIBC_2.34"])
        self.assertIn(f"image {IMAGE} can't be read", self.refused(said=""))

    def test_a_file_that_is_no_such_program_asks_for_nothing(self):
        (self.build / "release").mkdir()
        (self.build / SERVER).write_text("#!/bin/sh\nexec true\n")
        self.assertEqual(self.refused(said=""), "")


class BeforeTheRun(Build):
    """Both runners ask before they make data, build or start a case."""

    def docker(self, argv, **_):
        self.asked.append(argv)
        return SimpleNamespace(returncode=0, stdout="glibc 2.36\n", stderr="")

    def setUp(self):
        super().setUp()
        self.asked = []
        program(self.build / SERVER, ["GLIBC_2.38"])
        for held in (patch.object(ns, "pin_images"), patch.object(ns, "image_id", side_effect=lambda tag, *_: tag),
                     patch.object(ns, "docker", side_effect=self.docker),
                     patch.dict(os.environ, {"NRESE_TARGET_VOLUME": self.build.as_posix(), "RUST_IMAGE": IMAGE})):
            held.start()
            self.addCleanup(held.stop)

    def test_fast_py_stops_where_it_pins_its_images(self):
        with patch.object(fast, "docker", side_effect=self.docker), self.assertRaisesRegex(SystemExit, "asks for C library 2.38"):
            fast.pin_images([IMAGE])
        self.assertEqual([argv[-3:] for argv in self.asked], [[IMAGE, "getconf", "GNU_LIBC_VERSION"]])

    def test_a_build_of_the_checkout_s_own_isn_t_asked_about(self):
        # Made in the image itself (fast.py build), in the checkout's own volume.
        with patch.object(fast, "docker", side_effect=self.docker):
            os.environ.pop("NRESE_TARGET_VOLUME")
            fast.pin_images([IMAGE])
        self.assertEqual(self.asked, [])

    def test_the_container_that_is_asked_has_the_job_s_declared_memory(self):
        # The fleet stops a job at a container of any other size.
        with patch.dict(os.environ, {"FLEET_JOB": "j", "NRESE_SUITE_MEMORY_GB": "6"}), \
                patch.object(fast, "docker", side_effect=self.docker), self.assertRaises(SystemExit):
            fast.pin_images([IMAGE])
        argv = self.asked[0]
        self.assertEqual(argv[argv.index("--memory") + 1], f"{6 * 2**30}b")

    def test_the_suite_s_driver_ends_before_builds_and_data(self):
        with tempfile.TemporaryDirectory() as results:
            made = driver.Suite(driver.arguments(["--runtime", "docker", "--data", "volume:v", "--results", results,
                                                  "--systems", "nrese", "--workloads", "w"]),
                                {"nrese": {"capabilities": ["load"], "publish": "free"}},
                                {"w": {"needs": ["load"], "state": "ready", "kit": ""}}, ROOT)
            made.say = Mock()
            with patch.object(driver, "plans", return_value=[Plan("w", "1", inputs=["/data/a.nt"])]), \
                    patch.object(made, "ensure_images", return_value=True), \
                    patch.object(made, "build_nrese") as build, patch.object(made, "ensure_data") as data:
                self.assertEqual(made.run(), 1)
        self.assertIn("asks for C library 2.38", " ".join(str(c.args[0]) for c in made.say.call_args_list))
        build.assert_not_called()
        data.assert_not_called()


if __name__ == "__main__":
    unittest.main()
