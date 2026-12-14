"""A timing host's state against what it declares (scripts/hosts/hygiene.py undeclared()): the CPU governor its
configuration names (hosts.toml `config` `governor`) and the background processes it keeps (`background`). Each
difference is a reason to refuse a timed block (fast.py) and an error in a round's verdict (release_gate.py): a host
that is wrong throughout passes no comparison between passes, so only its declaration can catch it."""
import importlib.util
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

READS = ("scripts/hosts/hygiene.py",)

spec = importlib.util.spec_from_file_location(
    "hygiene", Path(__file__).resolve().parents[3] / "scripts" / "hosts" / "hygiene.py")
hygiene = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hygiene)


def state(governor=("performance",), indexers=()):
    return {"frequency": {"governor": list(governor)}, "presence": {"indexers_running": list(indexers)}}


class Declared(unittest.TestCase):
    def test_a_host_in_its_declared_state_has_no_difference(self):
        self.assertEqual(hygiene.undeclared(state(), {"governor": "performance"}), [])

    def test_a_governor_other_than_the_declared_one_is_named_with_both(self):
        found = hygiene.undeclared(state(["powersave"]), {"governor": "performance"})
        self.assertEqual(len(found), 1)
        self.assertIn("powersave", found[0])
        self.assertIn("declared performance", found[0])

    def test_a_policy_that_differs_between_cpus_is_not_the_declared_governor(self):
        self.assertEqual(len(hygiene.undeclared(state(["performance", "powersave"]), {"governor": "performance"})), 1)

    def test_the_declaration_decides_so_a_host_declared_powersave_passes_on_powersave(self):
        # The owner may declare the host's governor to be powersave: then powersave is its state, no code change.
        self.assertEqual(hygiene.undeclared(state(["powersave"]), {"governor": "powersave"}), [])
        self.assertEqual(len(hygiene.undeclared(state(["performance"]), {"governor": "powersave"})), 1)

    def test_a_declared_governor_is_its_first_word_before_the_note(self):
        declared = {"governor": "powersave: amd-pstate-epp active, energy preference balance_performance"}
        self.assertEqual(hygiene.undeclared(state(["powersave"]), declared), [])

    def test_no_governor_reading_on_a_host_that_declares_one_is_a_difference(self):
        # Fail closed: an unread governor is never taken for the declared one.
        found = hygiene.undeclared(state([]), {"governor": "performance"})
        self.assertEqual(len(found), 1)
        self.assertIn("no governor reading", found[0])

    def test_a_host_that_declares_no_governor_is_not_checked_for_one(self):
        self.assertEqual(hygiene.undeclared(state(["powersave"]), {}), [])

    def test_a_running_indexer_is_a_difference_unless_the_host_declares_it(self):
        found = hygiene.undeclared(state(indexers=["localsearch-3"]), {"governor": "performance"})
        self.assertEqual(len(found), 1)
        self.assertIn("localsearch-3", found[0])
        kept = {"governor": "performance", "background": ["localsearch-3"]}
        self.assertEqual(hygiene.undeclared(state(indexers=["localsearch-3"]), kept), [])
        # A host that declares nothing is still checked for indexers.
        self.assertEqual(len(hygiene.undeclared(state(indexers=["baloo_file"]), {})), 1)

    def test_the_differences_add_up(self):
        found = hygiene.undeclared(state(["powersave"], ["localsearch-3"]), {"governor": "performance"})
        self.assertEqual(len(found), 2)

    def test_an_unreadable_cpu_policy_is_a_difference_where_a_governor_is_declared(self):
        # Fail closed: one readable performance policy beside an unreadable one is not the declared state.
        s = state(["performance"])
        s["frequency"]["governor_unread"] = 1
        found = hygiene.undeclared(s, {"governor": "performance"})
        self.assertEqual(len(found), 1)
        self.assertIn("unreadable", found[0])

    def test_a_declared_governor_is_read_past_leading_space_and_a_malformed_one_fails_closed(self):
        # Fail closed: a declaration that names no governor is never taken as "no governor declared".
        self.assertEqual(len(hygiene.undeclared(state(["powersave"]), {"governor": " performance"})), 1)
        self.assertEqual(hygiene.undeclared(state(["performance"]), {"governor": "\tperformance: note"}), [])
        for malformed in ("", "  ", ": performance", None):
            found = hygiene.undeclared(state(["powersave"]), {"governor": malformed})
            self.assertEqual(len(found), 1, malformed)
            self.assertIn("names no governor", found[0])

    def test_an_indexer_that_could_not_be_looked_for_is_a_difference(self):
        s = state()
        s["presence"]["indexers_unknown"] = ["baloo_file"]
        found = hygiene.undeclared(s, {"governor": "performance"})
        self.assertEqual(len(found), 1)
        self.assertIn("baloo_file", found[0])


class Readings(unittest.TestCase):
    """What hygiene.py reads is kept whole: a policy it can't read and an indexer it can't look for
    are counted, never dropped as if absent."""

    def test_frequency_counts_the_policies_whose_governor_it_could_not_read(self):
        with tempfile.TemporaryDirectory() as tmp:
            sys_ = Path(tmp)
            for name, governor in (("policy0", "performance"), ("policy1", None)):
                d = sys_ / "cpu" / "cpufreq" / name
                d.mkdir(parents=True)
                if governor:
                    (d / "scaling_governor").write_text(governor + "\n")
            with patch.object(hygiene, "SYS", sys_):
                f = hygiene.frequency()
        self.assertEqual(f["governor"], ["performance"])
        self.assertEqual(f["governor_unread"], 1)

    def test_a_policy_whose_governor_changes_between_reads_is_read_once(self):
        # The governors and the unread count are one reading: a policy unreadable at first and powersave when
        # read again is never dropped from both (a performance host beside it would pass).
        seen = {}
        real = hygiene.read

        def flaky(path, default=None):
            if str(path).replace("\\", "/").endswith("policy1/scaling_governor"):
                seen[path] = seen.get(path, 0) + 1
                return None if seen[path] == 1 else "powersave"
            return real(path, default)
        with tempfile.TemporaryDirectory() as tmp:
            sys_ = Path(tmp)
            for name in ("policy0", "policy1"):
                d = sys_ / "cpu" / "cpufreq" / name
                d.mkdir(parents=True)
                (d / "scaling_governor").write_text("performance\n")
            with patch.object(hygiene, "SYS", sys_), patch.object(hygiene, "read", flaky):
                f = hygiene.frequency()
        self.assertNotEqual(hygiene.undeclared({"frequency": f, "presence": {"indexers_running": []}},
                                               {"governor": "performance"}), [])

    def test_presence_tells_a_failed_look_from_an_absent_indexer(self):
        # pgrep(1): exit 0 found, 1 none found, 2 and 3 an error.
        codes = {"localsearch-3": 0, "tracker-miner-f": 1, "tracker-miner-fs-3": 1, "baloo_file": 2}

        def run(argv, **kwargs):
            if argv[0] == "who":
                return SimpleNamespace(returncode=0, stdout="", stderr="")
            return SimpleNamespace(returncode=codes[argv[-1]], stdout="", stderr="")
        with patch.object(hygiene.subprocess, "run", run):
            p = hygiene.presence()
        self.assertEqual(p["indexers_running"], ["localsearch-3"])
        self.assertEqual(p["indexers_unknown"], ["baloo_file"])

        def missing(argv, **kwargs):
            if argv[0] == "who":
                return SimpleNamespace(returncode=0, stdout="", stderr="")
            raise FileNotFoundError("pgrep")
        with patch.object(hygiene.subprocess, "run", missing):
            p = hygiene.presence()
        self.assertEqual((p["indexers_running"], p["indexers_unknown"]), ([], list(hygiene.INDEXERS)))


if __name__ == "__main__":
    unittest.main()
