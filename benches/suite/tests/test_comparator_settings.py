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
        # QLever's own control tool gives queries 5 GB and the cache 2 GB (qleverfile.py: --memory-for-queries,
        # --cache-max-size); in 8 GB the adapter allowed the queries 16 GB and the index build's sort 8 GB.
        def flags(cache, **settings):
            box = Box()
            ctx = self.context(box, **settings)
            ctx.cache = cache
            adapters.Qlever().load(ctx, "store", ["/data/x.nt"], "none")
            adapters.Qlever().serve(ctx, "store", "none")
            index, serve = " ".join(box.specs[0].command).split(), box.specs[1].command
            return [argv[argv.index(flag) + 1] if flag in argv else None
                    for argv, flag in ((index, "--stxxl-memory"), (serve, "-m"), (serve, "-c"))]

        self.assertEqual(flags("off", DOCKER_MEMORY="8g"), ["4G", "5G", None])
        self.assertEqual(flags("on", DOCKER_MEMORY="8g"), ["4G", "5G", "2G"])
        # A larger container changes nothing of what earlier runs gave it, and a case's own settings stay its own.
        self.assertEqual(flags("off", DOCKER_MEMORY="28g"), ["8G", "16G", None])
        self.assertEqual(flags("on", DOCKER_MEMORY="32g", QLEVER_MEMORY="26G", QLEVER_CACHE_MAX_SIZE="6G"),
                         ["8G", "26G", "6G"])


if __name__ == "__main__":
    unittest.main()
