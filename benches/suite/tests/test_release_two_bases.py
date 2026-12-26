"""The release gate against two releases (benches/PROTOCOL.md section 5, "Two releases"): the last release decides, an
earlier one only tells, and what it tells is listed whole.

Every expectation is that section's text; the readings are made up."""
from __future__ import annotations

import os
import unittest
from unittest.mock import patch

import isolation
import test_release_gate as fixtures
from suitekit import cases

READS = ("benches/cases/core.toml", "benches/cases/sparql.toml", "benches/fast/fast.py", "benches/fast/release_gate.py",
         "benches/release-tradeoffs.toml", "benches/suite/suitekit/", "benches/suite/tests/test_release_gate.py",
         "benches/suite/tests/test_release_acceptance.py", "benches/fast/w3c-expected.toml", "docs/design/performance.md")
rg = fixtures.gate_module
LAST, EARLIER = "9" * 40, "8" * 40  # the two releases' commits here
BOTH = {"base": "v1.5.1", "main": "v1.5.0"}
CASE = {"name": "lab-olympics", "area": "query", "what": "the olympics lab", "semantics": "none", "data": "none", "metric": "p50_ms",
        "cap_gb": 1, "systems": [], "sweep": [["q01"], ["q06"]], "check": {"reason.inferred": 115}}
APPROVED = 'approved = "2026-12-26"\nby = "the maintainer"\nreason = "r"\nquote = "q"\nsource = "s"\n'


def setUpModule():  # noqa: N802
    """The job writers stop without the private bench overlay: this module's own."""
    isolation.writers_overlay()


def tradeoff(against: str = "", bound: float = 2.0) -> str:
    return (f'[[tradeoff]]\ncase = "lab-olympics"\ndimension = "time/q06"\nmax_ratio = {bound}\n{against}\n{APPROVED}'
            'pays_with = { case = "lab-olympics", dimension = "time/q01" }\n')


def against(times: dict[str, float], change=None):
    """records_of: q06 takes 4.8 ms on the candidate and 4.8 / TIMES[side] on a side, q01 three times as long on every
    side as on the candidate (a trade-off's win); CHANGE(side, record) edits a run."""
    def records_of(side, n):
        cand = side == "cand"
        q06 = [v * (1 if cand else 1 / fixtures.worse(times.get(side, 1.0), n)) for v in (4.8, 4.85, 4.8)]
        r = fixtures.record(samples={"q01": [v / (fixtures.worse(3, n) if cand else 1) for v in (10.0, 10.1, 9.9)], "q06": q06}, anon=1000)
        if change:
            change(side, r)
        return [r]
    return records_of


class Bases(unittest.TestCase):
    def setUp(self):
        patched = patch.dict(fixtures.REVS, {"base": LAST, "main": EARLIER})
        patched.start()
        self.addCleanup(patched.stop)

    def rounds(self, records_of, releases=BOTH, n=2, catalog=(CASE,)):
        family = rg.family_of(list(catalog), ["lab-olympics"], {"base": LAST, "main": EARLIER}, releases)
        return [fixtures.run_gate(fixtures.passes(records_of, blocks=3, layouts=fixtures.round_layouts(k, 3)), releases=releases,
                                  catalog=list(catalog), family=family, context={**fixtures.CONTEXT, "round": k}) for k in range(n)]

    def verdict(self, timed, policy=""):
        ok = {"passed": True, "errors": [], "guards": 81}
        return rg.verdict(timed, ok, ok, rg.load_policy(policy))


class Roles(Bases):
    def test_the_last_release_decides_whatever_it_is_called_and_an_earlier_one_beside_it_only_tells(self):
        # Spec: "The newest release timed decides ... whatever a job calls it"; any other pair of baselines both decide.
        swapped = {"base": "v1.5.0", "main": "v1.5.1"}
        for releases, slower, blocks in ((BOTH, "base", True), (BOTH, "main", False), (swapped, "base", False), (swapped, "main", True),
                                         ({}, "main", True), ({"main": "v1.5.0"}, "main", True),
                                         ({"base": "v1.5.1"}, "main", True),
                                         ({"base": "v1.5.0", "main": "v1.5.0"}, "main", True)):
            with self.subTest(releases=releases, slower=slower):
                timed = self.rounds(against({slower: 1.2}), releases)
                word, text = self.verdict(timed)
                self.assertIs(word, False if blocks else None, text)
                self.assertEqual(f"**confirmed loss**: lab-olympics against {slower}: time/q06" in text, blocks)
                # A confirmation is due after round 1 only for a side that decides.
                self.assertEqual(any(h.startswith(slower) for h in rg.decide([timed[:1]])["pending"]), blocks)

    def test_the_verdict_names_who_decided_by_release_and_commit(self):
        text = self.verdict(self.rounds(against({})))[1]
        self.assertIn(f"Decided against: base {LAST[:12]} (v1.5.1). Only told: main {EARLIER[:12]} (v1.5.0).", text)
        text = self.verdict(self.rounds(against({}), {}))[1]
        self.assertIn(f"base {LAST[:12]} (no release named); main {EARLIER[:12]} (no release named). Only told: none.", text)

    def test_what_blocks_against_the_last_release_blocks_nothing_against_the_earlier(self):
        def lost(side, r):  # a series only that side still has
            if side == at:
                r["samples"]["q09"] = [1.0, 1.1]  # its observation's too: one table

        def refused(side, r):
            if side == at:
                r.update(status="failed", notes=["Error: unknown argument --x"])

        def emerged(side, r):
            r["samples"]["q06"] = [0.0, 0.0] if side == at else [5.0, 5.1]
        for change, words in ((lost, "time/q09: lost"), (refused, "can't run it"), (emerged, "**emerged**")):
            for at, word in (("base", False), ("main", None)):
                with self.subTest(change=change.__name__, at=at):
                    found, text = self.verdict(self.rounds(against({}, change)))
                    self.assertIs(found, word, text)
                    if word is False:
                        self.assertIn(words, text)

    def test_a_report_from_before_the_roles_is_read_as_it_was_made_and_never_mixed(self):
        # Spec: "A report that records no releases: every baseline decides"; reports that disagree pass nothing.
        new = self.rounds(against({"main": 1.2}))
        old = [{k: v for k, v in r.items() if k not in ("releases", "tells", "catalogue")} for r in new]
        word, text = self.verdict(old)
        self.assertIs(word, False)
        self.assertIn("**confirmed loss**: lab-olympics against main", text)
        word, text = self.verdict([new[0], old[1]])
        self.assertIs(word, False)
        self.assertIn("the reports name different releases, or roles", text)
        self.assertIn("**confirmed loss**: lab-olympics against main", text)  # and every baseline decides

    def test_a_release_is_named_by_its_tree_and_a_false_name_is_refused(self):
        # Spec: "The planner names a baseline's release by its commit's tree, and the verdict checks it."
        trees = {LAST: cases.RELEASES["v1.5.1"], EARLIER: cases.RELEASES["v1.5.0"], "c" * 40: "t"}
        self.assertEqual(rg.release_names(trees.get, {"base": LAST, "main": EARLIER, "x": "7" * 40, "y": "c" * 40}), BOTH)
        timed = self.rounds(against({}), n=1)

        def said(tree_of):
            errors = rg.evidence_errors(timed, {}, rg.Candidate("c" * 40, "t", tree_of), rg.Contract({}, [], [], []), {}, [(None, None)],
                                        (False, None, None))
            return [e for e in errors if "is called" in e]
        self.assertEqual(said(trees.get), [])
        self.assertEqual(len(said({**trees, LAST: cases.RELEASES["v1.5.0"]}.get)), 1)
        self.assertEqual(len(said({"c" * 40: "t"}.get)), 2)  # not to be checked here: not taken

    def test_a_job_states_its_baselines_releases_and_the_candidate_has_none(self):
        trees = {LAST: cases.RELEASES["v1.5.1"], EARLIER: cases.RELEASES["v1.5.0"]}
        with patch.object(rg, "tree_at", lambda checkout, rev: trees.get(rev)), \
                patch.object(rg, "harness_tables", fixtures.LOCAL_TABLES):  # a fake harness: this tree's metadata
            job = rg.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, None, LAST, EARLIER)
        env = job["rg-test-timed"]["env"]
        self.assertEqual((env["GATE_RELEASES"], env["GATE_BASELINES"]), ("base=v1.5.1,main=v1.5.0", f"base={LAST},main={EARLIER}"))
        with patch.dict(os.environ, {"GATE_RELEASES": env["GATE_RELEASES"]}):
            self.assertEqual(rg.stated_releases(), BOTH)
        for wrong in ("cand=v1.5.1", "base=v9"):
            with patch.dict(os.environ, {"GATE_RELEASES": wrong}), self.assertRaises(SystemExit):
                rg.stated_releases()
        with patch.object(rg, "checkout_rev", lambda checkout, cand, harness: harness):
            confirm = rg.confirm_job(self.rounds(against({"base": 1.2}), n=1), "C:/repo")
        self.assertEqual(confirm["env"]["GATE_RELEASES"], env["GATE_RELEASES"])


class Entries(Bases):
    def test_an_entry_for_base_or_main_speaks_of_the_build_it_was_written_for(self):
        # Spec: "`base` and `main` in an entry mean the two builds they were written for, whatever a gate calls so now."
        catalog = cases.load()
        policy = rg.load_policy((fixtures.ROOT / rg.POLICY_FILE).read_text(encoding="utf-8"))
        old = rg.declared_absent(catalog, policy, {"base": rg.BASE, "main": rg.MAIN})
        self.assertIn(("dl-datatypes", "base"), old)
        self.assertIn(("dl-datatypes", "main"), old)
        self.assertEqual(rg.declared_absent(catalog, policy, {"base": LAST, "main": EARLIER}, BOTH), {})
        family = rg.family_of(catalog, ["dl-datatypes", "load-entities"], {"base": LAST, "main": EARLIER}, BOTH)
        for h in ("base|dl-datatypes|time/wall", "main|dl-datatypes|time/wall", "base|load-entities|time/ready"):
            self.assertIn(h, family)
        # An entry for a release speaks of it, whatever the side is called.
        case = {**CASE, "absent": {"v1.5.0": "recovery mode"}}
        for releases, side in ((BOTH, "main"), ({"base": "v1.5.0", "main": "v1.5.1"}, "base")):
            self.assertEqual(list(rg.declared_absent([case], rg.NO_POLICY, {"base": LAST, "main": EARLIER}, releases)),
                             [("lab-olympics", side)])

    def test_a_trade_off_covers_only_the_baseline_it_names(self):
        # Spec: as above; without `against` it means either old build and no release.
        timed = self.rounds(against({"base": 1.2}))
        for named, covers in (('against = "v1.5.1"', True), ('against = "v1.5.0"', False), ('against = "base"', False), ("", False)):
            with self.subTest(named):
                self.assertIs(self.verdict(timed, tradeoff(named))[0], None if covers else False)
        with patch.dict(fixtures.REVS, {"base": rg.BASE, "main": rg.MAIN}):
            old = self.rounds(against({"base": 1.2}), {})
        for named, covers in (('against = "base"', True), ("", True), ('against = "main"', False), ('against = "v1.5.1"', False)):
            with self.subTest(old=named):
                self.assertIs(self.verdict(old, tradeoff(named))[0], None if covers else False)


if __name__ == "__main__":
    unittest.main()
