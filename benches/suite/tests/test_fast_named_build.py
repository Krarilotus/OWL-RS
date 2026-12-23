"""fast.py under Docker times the NRESE build a job names (NRESE_TARGET_VOLUME, a directory of binaries), as the
suite's adapters do (suitekit/adapters.target_mount), so one harness can time any revision's build."""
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


def mounted_target(environ: dict) -> str:
    """The host side of the /target mount fast.container gives Docker under `environ`."""
    done = SimpleNamespace(returncode=0, stdout="", stderr="")
    with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, environ, clear=False), \
            patch.object(fast, "RUNTIME", "docker"), patch.object(fast, "SCRATCH", Path(tmp)), \
            patch.object(fast, "pinned", side_effect=lambda tag: tag), \
            patch.object(fast, "docker", return_value=done) as docker:
        fast.container("named", 2, ["example"])
    argv = docker.call_args.args[0]
    mounts = [argv[i + 1] for i, a in enumerate(argv) if a == "-v" and argv[i + 1].endswith(":/target:ro")]
    assert len(mounts) == 1, argv
    return mounts[0].removesuffix(":/target:ro")


class NamedBuild(unittest.TestCase):
    def test_a_named_build_is_what_the_containers_time(self):
        built = Path(tempfile.gettempdir()).resolve().as_posix() + "/bin-v150"
        self.assertEqual(mounted_target({"NRESE_TARGET_VOLUME": built}), built)

    def test_without_one_the_checkout_s_own_build_is_timed(self):
        with patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NRESE_TARGET_VOLUME", None)
            self.assertEqual(mounted_target({}), fast.TARGET_VOLUME)

    def test_a_named_build_must_be_a_directory_not_a_volume_name(self):
        # Another job's volume name would be its build to time and its volume to remove.
        with self.assertRaisesRegex(SystemExit, "a directory of binaries"):
            mounted_target({"NRESE_TARGET_VOLUME": "nrese-target-of-someone"})

    def test_with_a_named_build_fast_py_builds_nothing(self):
        built = Path(tempfile.gettempdir()).resolve().as_posix() + "/bin-v150"
        with patch.dict(os.environ, {"NRESE_TARGET_VOLUME": built}), patch.object(fast, "RUNTIME", "docker"), \
                patch.object(fast, "docker") as docker, patch.object(fast, "pin_images"):
            with self.assertRaisesRegex(SystemExit, "builds nothing"):
                fast.build(SimpleNamespace())
        docker.assert_not_called()


if __name__ == "__main__":
    unittest.main()
