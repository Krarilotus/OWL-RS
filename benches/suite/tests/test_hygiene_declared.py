"""A timing host's state against what it declares (scripts/hosts/hygiene.py undeclared()): the CPU governor its
configuration names (hosts.toml `config` `governor`) and the background processes it keeps (`background`). Each
difference is a reason to refuse a timed block (fast.py) and an error in a round's verdict (release_gate.py): a host
that is wrong throughout passes no comparison between passes, so only its declaration can catch it."""
import importlib.util
import unittest
from pathlib import Path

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


if __name__ == "__main__":
    unittest.main()
