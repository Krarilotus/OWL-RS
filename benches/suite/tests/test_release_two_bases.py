"""The release gate against two releases (benches/PROTOCOL.md section 5, "Two releases"): the last release decides, an
earlier one only tells, and what it tells is listed whole.

Every expectation is that section's text; the readings are made up."""
from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import isolation
import test_release_acceptance as acceptance
import test_release_gate as fixtures
from suitekit import cases

READS = ("benches/cases/core.toml", "benches/cases/sparql.toml", "benches/fast/fast.py", "benches/fast/release_gate.py",
         "benches/release-tradeoffs.toml", "benches/suite/suitekit/", "benches/suite/tests/test_release_gate.py",
         "benches/suite/tests/test_release_acceptance.py", "benches/fast/w3c-expected.toml", "docs/design/performance.md")
rg, fast = fixtures.gate_module, fixtures.fast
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
        patched = patch.dict(fixtures.REVS, {"base": LAST, "release": LAST, "main": EARLIER})
        patched.start()
        self.addCleanup(patched.stop)

    def rounds(self, records_of, releases=BOTH, n=2, catalog=(CASE,), plan=None, sides=("base", "main")):
        """N rounds of the SIDES; PLAN: the baselines (name: commit) and releases the family was made for, where not these."""
        family = rg.family_of(list(catalog), ["lab-olympics"], *(plan or ({"base": LAST, "main": EARLIER}, releases)))
        return [fixtures.run_gate(fixtures.passes(records_of, blocks=3, layouts=fixtures.round_layouts(k, 3), sides=(*sides, "cand")),
                                  sides=("cand", *sides), require=sides, releases=releases, catalog=list(catalog), family=family,
                                  context={**fixtures.CONTEXT, "round": k}) for k in range(n)]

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

    def test_a_plan_without_the_rows_of_a_side_that_decides_passes_nothing(self):
        # Spec: "A plan that lacks a row of a side that decides is an error of the round"; and names what it lacks.
        absent = {**CASE, "absent": {"base": "a capability"}}  # said of the old build, which a hand-written plan named
        load = {k: v for k, v in {**CASE, "metric": "load_s"}.items() if k != "sweep"}

        def loaded(side, r):
            r["samples"].clear()  # its observation's too: one table
            r["samples"].update(_=[5.0, 5.1], ready=[6.0, 6.1])
        main, slow = {"main": EARLIER}, {"base": 1.2, "main": 1.2}
        for name, times, kw, lacking in (
                ("only the told side planned, slower than both", slow, {"plan": (main, BOTH)}, "lab-olympics against base"),
                ("only the told side planned, slower than the last", {"base": 1.2}, {"plan": (main, BOTH)}, "lab-olympics against base"),
                ("absent on the old base, the last release timed", {"base": 1.2},
                 {"plan": ({"base": rg.BASE, **main}, {"main": "v1.5.0"}), "catalog": (absent,)}, "lab-olympics against base"),
                ("planned under other names", slow, {"plan": ({"base": "", "main": ""}, {}), "sides": ("release", "main"),
                                                     "releases": {"release": "v1.5.1", "main": "v1.5.0"}}, "lab-olympics against release"),
                ("one row dropped for the old base", {}, {"plan": ({"base": rg.BASE, **main}, {"main": "v1.5.0"}), "catalog": (load,)},
                 "lab-olympics against base: time/ready")):
            with self.subTest(name):
                word, text = self.verdict(self.rounds(against(times, loaded if load in kw.get("catalog", ()) else None), **kw))
                self.assertIs(word, False, text)
                self.assertIn(f"{lacking}: not in the plan", text)
        # The other way round it only tells: the word stands.
        self.assertIsNone(self.verdict(self.rounds(against({"main": 1.2}), plan=({"base": LAST}, BOTH)))[0])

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
        plan = rg.set_plan(job, "rg-test", "c" * 40, "c" * 40, LAST, EARLIER, None)
        self.assertRegex(plan, r"the second base costs about \d+ of the \d+ timed min, .* main \(v1\.5\.0\) only tells")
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


class OwnCount(Bases):
    OLDER = {**CASE, "older": {"v1.5.0": {"check": {"reason.inferred": 100}, "why": "it derives 15 fewer"}}}

    def test_a_block_holds_each_side_to_its_release_s_count_and_the_candidate_only_to_the_case_s(self):
        # Spec: "`older` ... that side is checked against it, no other; a third count is wrong on either side."
        def block(counts, releases="base=v1.5.1,main=v1.5.0"):
            def run_case(case, label, rep):
                side = label.rsplit("-", 1)[-1]
                r = fixtures.record()
                r["checks"] = [fast.check(p, want, {"reason": {"inferred": counts[side]}}, {}, {}) for p, want in case["check"].items()]
                r["status"] = "wrong" if fast.failing(r["checks"], {}) else "ok"
                return r
            sides = [fast.parse_side(f"{s}:bin-{s}:{fixtures.REVS[s]}") for s in fixtures.SIDES]
            with tempfile.TemporaryDirectory(dir=isolation.SCRATCH) as tmp, contextlib.ExitStack() as stack:
                for name, value in (("RUNTIME", "native"), ("run_case", run_case), ("host_state", lambda: fixtures.DECLARED_HOST),
                                    ("binaries", lambda: {"verified": True}), ("case_inputs", lambda case: {}),
                                    ("changed_inputs", lambda files: []),
                                    ("watched", lambda what: contextlib.nullcontext(dict(fixtures.QUIET)))):
                    stack.enter_context(patch.object(fast, name, value))
                stack.enter_context(patch.object(fast.manifest, "git", return_value={"commit": fixtures.HARNESS, "dirty": 0}))
                stack.enter_context(patch.object(fast.manifest, "machine", return_value=fixtures.MACHINE))
                stack.enter_context(patch.dict(os.environ, {"GATE_RELEASES": releases}))
                stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
                order = fast.palindrome(list(fixtures.SIDES), 1)
                fast.timed_block(argparse.Namespace(block=1, layout=1, out=Path(tmp)), sides, [self.OLDER], [self.OLDER],
                                 {"sha256": "p", "files": {}}, order, {run: i for i, run in enumerate(order, 1)}, None)
                found = [json.loads(p.read_text(encoding="utf-8")) for p in Path(tmp).glob("pass-*.json")]
            return {r["side"]: (r["records"][0]["status"], r["records"][0].get("held_to")) for r in found}
        right = {"cand": 115, "base": 115, "main": 100}
        self.assertEqual(block(right), {"cand": ("ok", None), "base": ("ok", None), "main": ("ok", "v1.5.0")})
        for side, count in (("cand", 100), ("base", 100), ("main", 115), ("main", 101)):
            with self.subTest(side=side, count=count):
                self.assertEqual(block({**right, side: count})[side][0], "wrong")
        self.assertEqual(block(right, "")["main"], ("wrong", None))  # no release named: the case's own count

    def test_a_run_held_to_a_release_its_side_isn_t_is_an_error(self):
        for side in ("cand", "base"):
            def held(at, r):
                if at == side:
                    r["held_to"] = "v1.5.0"
            word, text = self.verdict(self.rounds(against({}, held), catalog=(self.OLDER,)))
            self.assertIs(word, False)
            self.assertIn(f"held to v1.5.0's own count, and {side} isn't that release", text)

    def test_the_catalogue_takes_only_another_count_of_a_pinned_number_with_its_reason(self):
        good = {"check": {"reason.inferred": 100}, "why": "w"}
        case = {**CASE, "check": {"reason.inferred": 115, "q.q06.rows": 5}}
        for older, fine in (({"v1.5.0": good}, True), ({"v9": good}, False), ({"v1.5.0": {"check": {"reason.inferred": 100}}}, False),
                            ({"v1.5.0": {**good, "check": {"reason.inferred": 115}}}, False),
                            ({"v1.5.0": {**good, "check": {"reason.rounds": 4}}}, False),
                            ({"v1.5.0": {**good, "check": {"q.q06.rows": 4}}}, False), ("v1.5.0", False)):
            with self.subTest(older=older):
                self.assertEqual(not [p for p in cases.problems([{**case, "older": older}], {}) if "older:" in p], fine)


class Listed(Bases):
    def listed(self, timed, policy=""):
        return rg.verdict_record(timed, rg.load_policy(policy))["slower"][0]

    def test_a_row_above_1_is_listed_with_both_times_its_rounds_and_open_until_allowed_by_name(self):
        # Spec: "each row whose interval lies on the worse side against it ... open until a trade-off naming that release".
        timed = self.rounds(against({"main": 1.2}), catalog=(OwnCount.OLDER,))
        found = self.listed(timed)
        self.assertEqual((found["release"], found["open"], found["allowed"]), ("v1.5.0", 1, 0))
        row, = found["rows"]
        self.assertEqual((row["case"], row["what"], row["series"], row["shown"], len(row["rounds"])),
                         ("lab-olympics", "the olympics lab", "time of q06", 2, 2))
        self.assertAlmostEqual(row["rounds"][0]["ratio"], 1.2, delta=0.03)
        self.assertGreater(row["rounds"][0]["interval"][0], 1)
        self.assertEqual(row["rounds"][0]["new"], 4.8)
        self.assertEqual(row["counts"], {"reason.inferred": [100, 115]})
        text = self.verdict(timed)[1]
        self.assertIn("Slower than v1.5.0: 1 open, 0 allowed by name, 0 not compared", text)
        self.assertRegex(text, r"- \*\*open\*\*: lab-olympics \(the olympics lab\): time of q06 \(ms\), shown in 2 of 2 rounds: ")
        self.assertIn("reason.inferred 100 there, 115 here", text)
        for named, allowed in (('against = "v1.5.0"', 1), ('against = "v1.5.1"', 0), ('against = "main"', 0), ("", 0)):
            with self.subTest(named):
                self.assertEqual(self.listed(timed, tradeoff(named))["allowed"], allowed)
        self.assertEqual(self.listed(timed, tradeoff('against = "v1.5.0"', 1.01))["allowed"], 0)  # past its bound
        steeper = self.rounds(against({"main": 1.5}), catalog=(OwnCount.OLDER,))[1]
        self.assertEqual(self.listed([timed[0], steeper], tradeoff('against = "v1.5.0"', 1.35))["allowed"], 0)  # one round of two
        self.assertEqual(self.listed(self.rounds(against({"base": 1.2})))["rows"], [])

    def test_the_command_writes_the_list_and_refuses_a_release_whose_tree_isn_t_the_baseline_s(self):
        with tempfile.TemporaryDirectory(dir=isolation.SCRATCH, ignore_cleanup_errors=True) as tmp:
            repo = acceptance.Repository(Path(tmp, "repo"))
            candidate, timed = repo.commit(), self.rounds(against({"main": 1.2}))
            for r in timed:
                r["candidate"]["revision"] = candidate
            done = acceptance.verdict(repo.path, candidate, timed, *acceptance.checks(candidate, repo.tree(candidate)),
                                      flags=("--json", str(Path(tmp, "verdict.json"))))
            found = json.loads(Path(tmp, "verdict.json").read_text(encoding="utf-8"))
        self.assertEqual((done.returncode, found["word"], found["candidate"]), (1, "NOT PASSED", candidate), done.stderr)
        self.assertIn(f"baseline base {LAST[:12]} is called v1.5.1", done.stdout)  # LAST is no commit there
        self.assertEqual((found["decided"], found["told"]), ({"base": {"revision": LAST, "release": "v1.5.1"}},
                                                             {"main": {"revision": EARLIER, "release": "v1.5.0"}}))
        self.assertEqual([(r["case"], r["dimension"], r["allowed"]) for r in found["slower"][0]["rows"]], [("lab-olympics", "time/q06", None)])

    def test_a_row_that_can_t_be_compared_stands_in_the_list_with_why(self):
        def wrong(side, r):
            if side == "main":
                r.update(status="wrong", checks=[{"path": "reason.inferred", "expected": 100, "got": 101, "ok": False}])

        def lost(side, r):
            if side == "main":
                r["samples"].pop("q06")  # its observation's too: one table
        for change, catalog, series, why in (
                (wrong, CASE, "every series", "reason.inferred: expected 100, got 101"),
                (lost, CASE, "time of q06", "not on every pass of main"),
                (None, {**CASE, "absent": {"v1.5.0": "recovery mode"}}, "every series", "main has no recovery mode")):
            with self.subTest(why):
                timed = self.rounds(against({}, change), catalog=(catalog,))
                row, = self.listed(timed)["not_compared"]
                self.assertEqual((row["case"], row["series"]), ("lab-olympics", series))
                self.assertIn(why, row["why"])
                word, text = self.verdict(timed)
                self.assertIsNone(word, text)
                self.assertIn(f"- not compared: lab-olympics: {series}: ", text)

    def test_open_rows_shown_in_more_rounds_stand_first_then_the_larger_ratio(self):
        def reading(ratio, shown):
            return {"status": "loss shown", "unit": "ms", "higher_is_better": False, "base": 1.0, "new": ratio, "ratio": ratio, "p": 0.5,
                    "ci": [ratio - 0.01 if shown else 0.9, ratio + 0.01]}
        timed = self.rounds(against({}))
        for k, report in enumerate(timed):
            report["comparisons"]["main"]["lab-olympics"]["dimensions"] = {
                "time/once": reading(1.9, k == 0), "time/small": reading(1.1, True), "time/large": reading(1.3, True)}
        for r in timed:
            r["family"] += [f"main|lab-olympics|time/{d}" for d in ("once", "small", "large")]
        found = self.listed(timed)
        self.assertEqual([(r["dimension"], r["shown"]) for r in found["rows"]], [("time/large", 2), ("time/small", 2), ("time/once", 1)])
        self.assertEqual(found["readings"], 6)
        self.assertAlmostEqual(found["by_chance"], 6 * 0.025, delta=0.051)  # to a tenth

    def test_the_verdict_names_what_no_part_planned(self):
        # Spec: "over all parts, the catalogue's cases none of them planned"; it blocks nothing.
        other = {**CASE, "name": "lab-yago"}
        timed = self.rounds(against({}), catalog=(CASE, other))
        word, text = self.verdict(timed)
        self.assertIsNone(word)
        self.assertIn("Not planned: 1 of 2 cases (named at the end).", text)
        self.assertIn("## Not planned\n\nlab-yago\n", text)
        big = {**timed[0], "planned": ["lab-yago"], "context": {**fixtures.CONTEXT, "prefix": "big"}}
        self.assertEqual(rg.verdict_record([*timed, big], rg.NO_POLICY)["not_planned"], [])
        self.assertIsNone(rg.verdict_record([{**timed[0], "catalogue": {}}], rg.NO_POLICY)["not_planned"])


if __name__ == "__main__":
    unittest.main()
