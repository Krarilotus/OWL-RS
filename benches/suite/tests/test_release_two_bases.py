"""The release gate against two releases (benches/PROTOCOL.md section 5, "Two releases"): the last release decides, an
earlier one only tells, and what it tells is listed whole.

Every expectation is that section's text; the readings are made up."""
from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import re
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

import isolation
import test_release_acceptance as acceptance
import test_release_gate as fixtures
from suitekit import cases

READS = ("benches/cases/core.toml", "benches/cases/sparql.toml", "benches/count/night.toml", "benches/fast/fast.py", "benches/fast/release_gate.py",
         "benches/release-tradeoffs.toml", "benches/suite/suitekit/", "benches/suite/tests/test_release_gate.py",
         "benches/suite/tests/test_release_acceptance.py", "benches/fast/w3c-expected.toml", "docs/design/performance.md")
rg, fast = fixtures.gate_module, fixtures.fast
LAST, EARLIER = "9" * 40, "8" * 40  # the two releases' commits here
OLD, NEW = sorted(cases.RELEASES, key=lambda release: [int(n) for n in release[1:].split(".")])[-2:]
BOTH = {"base": NEW, "main": OLD}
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

    def rounds(self, records_of, releases=BOTH, n=2, catalog=(CASE,), plan=None, sides=("base", "main"), planned=None):
        """N rounds of the SIDES; PLAN: the baselines (name: commit) and releases the family was made for, PLANNED: the
        catalogue it was made from, where not these."""
        family = rg.family_of(list(planned or catalog), ["lab-olympics"], *(plan or ({"base": LAST, "main": EARLIER}, releases)))
        return [fixtures.run_gate(fixtures.passes(records_of, blocks=3, layouts=fixtures.round_layouts(k, 3), sides=(*sides, "cand")),
                                  sides=("cand", *sides), require=sides, releases=releases, catalog=list(catalog), family=family,
                                  context={**fixtures.CONTEXT, "round": k}) for k in range(n)]

    def verdict(self, timed, policy=""):
        ok = {"passed": True, "errors": [], "guards": 81}
        return rg.verdict(timed, ok, ok, rg.load_policy(policy))


class Roles(Bases):
    def test_the_last_release_decides_whatever_it_is_called_and_an_earlier_one_beside_it_only_tells(self):
        # Spec: "The newest release timed decides ... whatever a job calls it"; any other pair of baselines both decide.
        swapped = {"base": OLD, "main": NEW}
        for releases, slower, blocks in ((BOTH, "base", True), (BOTH, "main", False), (swapped, "base", False), (swapped, "main", True),
                                         ({}, "main", True), ({"main": OLD}, "main", True),
                                         ({"base": NEW}, "main", True),
                                         ({"base": OLD, "main": OLD}, "main", True)):
            with self.subTest(releases=releases, slower=slower):
                timed = self.rounds(against({slower: 1.2}), releases)
                word, text = self.verdict(timed)
                self.assertIs(word, False if blocks else None, text)
                self.assertEqual(f"**confirmed loss**: lab-olympics against {slower}: time/q06" in text, blocks)
                # A confirmation is due after round 1 only for a side that decides.
                self.assertEqual(any(h.startswith(slower) for h in rg.decide([timed[:1]])["pending"]), blocks)

    def test_a_release_that_wasn_t_timed_takes_the_decision_from_nobody(self):
        # Spec: "Only a baseline the job times can decide: a release named for a side it doesn't time is an error of the round."
        plan = ({"base": LAST}, {"base": OLD})
        for releases in ({"base": OLD, "main": NEW}, {"base": OLD, "x": NEW}):
            timed = self.rounds(against({"base": 1.2}), releases, plan=plan, sides=("base",))
            self.assertEqual([r["tells"] for r in timed], [[], []], "SPEC roles: of the timed baselines alone")
            self.assertTrue(any(h.startswith("base") for h in rg.decide([timed[:1]])["pending"]), "SPEC roles: a confirmation is due")
            word, text = self.verdict(timed)
            self.assertIs(word, False, text)
            self.assertIn(f"GATE_RELEASES names {[*releases][1]}: no baseline of this round", text)

    def test_a_plan_without_the_rows_of_a_side_that_decides_passes_nothing(self):
        # Spec: "A row of a side that decides which was timed and isn't in the plan's family is an error of the round".
        absent = {**CASE, "absent": {"base": "a capability"}}  # said of the old build, which a hand-written plan named
        load = {k: v for k, v in {**CASE, "metric": "load_s"}.items() if k != "sweep"}

        def loaded(side, r):
            r["samples"].clear()  # its observation's too: one table
            r["samples"].update(_=[5.0, 5.1], ready=[6.0, 6.1])

        def unread_once(gap):
            """The same, but the first run of side GAP printed no `ready`: the row is then "not compared"."""
            left = [gap]

            def change(side, r):
                loaded(side, r)
                if side in left:
                    left.remove(side)
                    del r["samples"]["ready"]
            return change
        main, slow = {"main": EARLIER}, {"base": 1.2, "main": 1.2}
        for name, times, kw, lacking in (
                ("only the told side planned, slower than both", slow, {"plan": (main, BOTH)}, "lab-olympics against base: every row"),
                ("only the told side planned, slower than the last", {"base": 1.2}, {"plan": (main, BOTH)}, "lab-olympics against base: every row"),
                ("absent on the old base, the last release timed", {"base": 1.2},
                 {"plan": ({"base": rg.BASE, **main}, {"main": OLD}), "catalog": (absent,)}, "lab-olympics against base: every row"),
                ("planned under other names", slow, {"plan": ({"base": "", "main": ""}, {}), "sides": ("release", "main"),
                                                     "releases": {"release": NEW, "main": OLD}},
                 "lab-olympics against release: every row"),
                ("one row dropped for the old base", {}, {"plan": ({"base": rg.BASE, **main}, {"main": OLD}), "catalog": (load,)},
                 "lab-olympics against base: time/ready")):
            with self.subTest(name):
                word, text = self.verdict(self.rounds(against(times, loaded if load in kw.get("catalog", ()) else None), **kw))
                self.assertIs(word, False, text)
                self.assertIn(f"{lacking}: not in the plan", text)
        old_plan = {"plan": ({"base": rg.BASE, **main}, {"main": OLD}), "catalog": (load,), "n": 1}
        word, text = self.verdict(self.rounds(against({}, unread_once("base")), **old_plan))
        self.assertIn("lab-olympics against base: time/ready: not in the plan", text, "a row one pass didn't read")
        self.assertIs(word, False)
        no_ready = {"plan": ({"base": LAST, "main": rg.BASE}, {"base": NEW}), "catalog": (load,), "n": 1}
        _, text = self.verdict(self.rounds(against({}, unread_once("main")), **no_ready))
        self.assertIn("- not compared: lab-olympics: time of ready: not planned", text, "the same of the side that only tells")
        # Of a side that only tells it blocks nothing, and the list says so, never "nothing slower".
        timed = self.rounds(against({"main": 1.2}), plan=({"base": LAST}, BOTH))
        word, text = self.verdict(timed)
        self.assertIsNone(word)
        self.assertIn("- not compared: lab-olympics: every series: not planned", text)
        self.assertNotIn("- nothing", text)

    def test_a_plan_without_a_query_that_can_t_be_compared_passes_nothing_either(self):
        # Spec: the same sentence. The query was timed; that its ratio can't be formed doesn't excuse the plan. Planned, it
        # is "not compared" and blocks.
        def lost(side, r):
            if side == "cand":
                r["samples"].pop("q06")  # its observation's too: one table

        def other_rows(side, r):
            r["observations"][0]["rows"] = {"q01": 5, "q06": 1033 if side == "cand" else 1000}
        case = {**CASE, "check": {**CASE["check"], "q.q06.rows": 1033}}
        for name, change in (("lost on the candidate", lost), ("other rows than the pinned ones", other_rows)):
            for planned in (case, {**case, "sweep": [["q01"]]}):
                with self.subTest(name, planned=planned["sweep"]):
                    word, text = self.verdict(self.rounds(against({}, change), catalog=(case,), planned=(planned,)))
                    self.assertIs(word, False, text)
                    self.assertEqual("lab-olympics against base: time/q06: not in the plan" in text, planned is not case, text)

    def test_the_newest_release_is_the_highest_version_wherever_its_line_stands(self):
        # Spec: "the newest by its version number".
        for more in ({}, {"v1.4.9": "t"}):
            with patch.dict(cases.RELEASES, {**dict(reversed(list(cases.RELEASES.items()))), **more}, clear=True):
                self.assertEqual(cases.only_tell(BOTH), ["main"])
        with patch.dict(cases.RELEASES, {"v1.5.10": "t", "v1.5.9": "u"}):  # by number, not by letters
            self.assertEqual(cases.only_tell({"base": "v1.5.10", "main": "v1.5.9"}), ["main"])

    def test_the_last_release_is_the_same_one_in_every_list(self):
        # Spec: "a line more at each release"; benches/count/night.toml's `[release]` is the last release too.
        listed = tomllib.loads((fixtures.ROOT / "benches/count/night.toml").read_text(encoding="utf-8"))
        self.assertEqual(listed["release"]["name"], NEW)
        for one in (listed["release"], listed["first"], *listed["released"].values()):
            self.assertEqual(cases.RELEASES.get(one["name"]), one["tree"], one["name"])

    def test_the_verdict_names_who_decided_by_release_and_commit(self):
        text = self.verdict(self.rounds(against({})))[1]
        self.assertIn(f"Decided against: base {LAST[:12]} ({NEW}). Only told: main {EARLIER[:12]} ({OLD}).", text)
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
                    self.assertIn(words if word is False else {"lost": "time of q09: lost on the candidate"}.get(
                        change.__name__, f"Slower than {OLD}"), text)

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
        with patch.dict(cases.RELEASES, {"v1.5.9": "t"}):  # a release since: neither side is the newest now
            word, text = self.verdict(new)
        self.assertIs(word, False)
        self.assertIn("main only told in a report, but decides by its release", text)

    def test_a_confirmation_without_the_release_that_only_tells_confirms_as_one_with_it(self):
        # Spec: "Nothing against it blocks, and no confirmation times it"; the list shows how many of the rounds that timed it.
        slow = against({"base": 1.2, "main": 1.2})
        first, second = self.rounds(slow)
        alone = self.rounds(slow, {"base": NEW}, sides=("base",))[1]
        self.assertEqual((alone["errors"], alone["tells"]), ([], []), "SPEC roles: planned for both, timed against one")
        for later, shown in ((second, "2 of 2"), (alone, "1 of 1")):
            for given in ([first, later], [later, first]):
                word, text = self.verdict(given)
                self.assertIs(word, False)
                self.assertIn("**confirmed loss**: lab-olympics against base: time/q06", text)
                self.assertNotIn("against main: time/q06", text, "SPEC roles: it still only tells")
                self.assertIn(f"Decided against: base {LAST[:12]} ({NEW}). Only told: main {EARLIER[:12]} ({OLD}).", text)
                self.assertRegex(text, rf"lab-olympics \(the olympics lab\): time of q06 \(ms\), shown in {shown} rounds")
                self.assertNotIn("the reports name different", text)

    def test_a_confirmation_may_leave_out_nothing_else(self):
        same = against({})  # nothing else blocks: the refusal alone makes the word
        first = self.rounds(same, n=1)[0]
        for left_out, releases, sides, said in (
                ("the one that decides", {"main": OLD}, ("main",), "its candidate and baselines are not round 1's"),
                ("the release's name", {}, ("base",), "the reports name different releases, or roles"),
                ("the name of the one that only tells, which it times", {"base": NEW}, ("base", "main"),
                 "the reports name different releases, or roles")):
            with self.subTest(left_out=left_out):
                later = self.rounds(same, releases, sides=sides)[1]
                word, text = self.verdict([first, later])
                self.assertIs(word, False, "SPEC roles: refused, not undecided")
                self.assertIn(said, text)
                with self.assertRaisesRegex(SystemExit, "confirmation refused"):  # nor is a third round planned on it
                    rg.confirm_job([first, later], "C:/repo")

    def test_the_list_of_the_earlier_release_reads_only_the_rounds_that_timed_it(self):
        # Spec: "in any round that timed it": what a confirmation without it lost is no gap in its list.
        def refused(side, r):
            if side == "cand":
                r.update(status="failed", notes=["Error: unknown argument --x"])
        first = self.rounds(against({"base": 1.2}), n=1)[0]
        later = self.rounds(against({}, refused), {"base": NEW}, sides=("base",))[1]
        word, text = self.verdict([first, later])
        self.assertIs(word, False)
        self.assertIn("the candidate fails", text, "SPEC: it blocks by itself")
        self.assertIn(f"## Slower than {OLD}\n\n- nothing", text)

    def test_a_release_is_named_by_its_tree_and_a_false_name_is_refused(self):
        # Spec: "The planner names a baseline's release by its commit's tree, and the verdict checks it."
        trees = {LAST: cases.RELEASES[NEW], EARLIER: cases.RELEASES[OLD], "c" * 40: "t"}
        self.assertEqual(rg.release_names(trees.get, {"base": LAST, "main": EARLIER, "x": "7" * 40, "y": "c" * 40}), BOTH)
        timed = self.rounds(against({}), n=1)

        def said(tree_of):
            errors = rg.evidence_errors(timed, {}, rg.Candidate("c" * 40, "t", tree_of), rg.Contract({}, [], [], []), {}, [(None, None)],
                                        (False, None, None))
            return [e for e in errors if "is called" in e]
        self.assertEqual(said(trees.get), [])
        self.assertEqual(len(said({**trees, LAST: cases.RELEASES[OLD]}.get)), 1)
        self.assertEqual(len(said({"c" * 40: "t"}.get)), 2)  # not to be checked here: not taken

    def test_a_gate_s_jobs_time_their_releases_in_the_right_roles(self):
        # Spec: "The planner names a baseline's release by its commit's tree"; a confirmation keeps the name of the
        # one that decides, the candidate has none, and the plan prints what the second base costs.
        trees = {LAST: cases.RELEASES[NEW], EARLIER: cases.RELEASES[OLD]}
        with patch.object(rg, "tree_at", lambda checkout, rev: trees.get(rev)), \
                patch.object(rg, "harness_tables", fixtures.LOCAL_TABLES), \
                patch.object(rg, "checkout_rev", lambda checkout, cand, harness: harness):  # a fake harness: this tree's metadata
            job = rg.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, None, LAST, EARLIER)
            confirm = rg.confirm_job(self.rounds(against({"base": 1.2}), n=1), "C:/repo")
        self.assertEqual(rg.stated_releases(job["rg-test-timed"]["env"]), BOTH)
        # Spec: "no confirmation times it": the one that only tells is neither built, nor timed, nor asked of the report.
        self.assertEqual(rg.stated_releases(confirm["env"]), {"base": NEW})
        steps = confirm["steps"]
        self.assertEqual([s for s in steps if EARLIER in " ".join(s)], [])
        self.assertEqual({s[-1] for s in steps if "release-gate.sh build" in s[2]}, {LAST, "c" * 40})
        for step in (s for s in steps if s[2] in ("block", "report")):
            self.assertEqual({w for w in step if re.match(r"(base|main|cand)=", w)}, {f"base={LAST}", f"cand={'c' * 40}"})
        self.assertEqual(sum(s[2] == "block" for s in steps) % 2, 0, "SPEC whole squares: of the two sides it times")
        self.assertRegex(rg.set_plan(job, "rg-test", "c" * 40, "c" * 40, LAST, EARLIER, None),
                         rf"the second base costs about \d+ of the \d+ timed min, .* main \({re.escape(OLD)}\) only tells")
        for wrong in (f"cand={NEW}", "base=v9"):
            with self.assertRaises(SystemExit):
                rg.stated_releases({"GATE_RELEASES": wrong})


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
        case = {**CASE, "absent": {OLD: "recovery mode"}}
        for releases, side in ((BOTH, "main"), ({"base": OLD, "main": NEW}, "base")):
            self.assertEqual(list(rg.declared_absent([case], rg.NO_POLICY, {"base": LAST, "main": EARLIER}, releases)),
                             [("lab-olympics", side)])

    def test_a_trade_off_covers_only_the_baseline_it_names(self):
        # Spec: as above; without `against` it means either old build and no release.
        timed = self.rounds(against({"base": 1.2}))
        for named, covers in ((f'against = "{NEW}"', True), (f'against = "{OLD}"', False), ('against = "base"', False), ("", False)):
            with self.subTest(named):
                self.assertIs(self.verdict(timed, tradeoff(named))[0], None if covers else False)
        with patch.dict(fixtures.REVS, {"base": rg.BASE, "main": rg.MAIN}):
            old = self.rounds(against({"base": 1.2}), {})
        for named, covers in (('against = "base"', True), ("", True), ('against = "main"', False), (f'against = "{NEW}"', False)):
            with self.subTest(old=named):
                self.assertIs(self.verdict(old, tradeoff(named))[0], None if covers else False)


class OwnCount(Bases):
    OLDER = {**CASE, "older": {OLD: {"check": {"reason.inferred": 100}, "why": "it derives 15 fewer"}}}

    def test_a_third_count_is_wrong_on_either_side(self):
        # Spec: "that side is checked against it, no other; a third count is wrong on either side".
        for release, right in ((OLD, 100), (NEW, 115), (None, 115)):
            for count in (100, 101, 115):
                case = cases.held_to(self.OLDER, release)
                said = [fast.check(p, want, {"reason": {"inferred": count}}, {}, {})["ok"] for p, want in case["check"].items()]
                self.assertEqual(said, [count == right], (release, count))

    def test_a_block_holds_only_the_named_release_to_its_count_and_none_in_a_paired_look(self):
        def block(**env):
            sides = [fast.parse_side(f"{s}:bin-{s}:{fixtures.REVS[s]}") for s in fixtures.SIDES]
            order = fast.palindrome(list(fixtures.SIDES), 1)
            with tempfile.TemporaryDirectory(dir=isolation.SCRATCH) as tmp, patch.dict(os.environ, env), patch.multiple(
                    fast, RUNTIME="native", run_case=lambda case, label, rep: {**fixtures.record(), "asked": case["check"]["reason.inferred"]},
                    host_state=lambda: fixtures.DECLARED_HOST, binaries=dict, case_inputs=dict, changed_inputs=lambda files: [],
                    watched=lambda what: contextlib.nullcontext(dict(fixtures.QUIET))), patch.multiple(
                    fast.manifest, git=lambda root: {}, machine=lambda runtime: fixtures.MACHINE), contextlib.redirect_stdout(io.StringIO()):
                fast.timed_block(argparse.Namespace(block=1, layout=1, out=Path(tmp)), sides, [self.OLDER], [self.OLDER],
                                 {"sha256": "p", "files": {}}, order, {run: i for i, run in enumerate(order, 1)}, None)
                found = [json.loads(p.read_text(encoding="utf-8")) for p in Path(tmp).glob("pass-*.json")]
            return {r["side"]: (r["records"][0]["asked"], r["records"][0].get("held_to")) for r in found}
        named, own = {"GATE_RELEASES": f"base={NEW},main={OLD}"}, (115, None)
        self.assertEqual(block(**named), {"cand": own, "base": own, "main": (100, OLD)})
        self.assertEqual(block(**named, GATE_PAIRED="{}"), dict.fromkeys(fixtures.SIDES, own))

    def test_the_verdict_names_each_case_held_to_an_own_count_with_both(self):
        older = {**CASE, "older": {NEW: {"check": {"reason.inferred": 90}, "why": "a fault since repaired"}}}
        text = self.verdict(self.rounds(against({}), catalog=(older,)))[1]
        self.assertEqual(text.count("held to its own count"), 1)
        self.assertIn(f"- held to its own count: lab-olympics against base ({NEW}): reason.inferred 90 there, 115 here "
                      "(a fault since repaired)", text)

    # A path that this case checks and that the tools report from v1.5.9 on: not v1.5.1's, but v1.5.10's.
    SILENT = {**CASE, "check": {"reason.inferred": 115, "commits.statements_after": 8}}
    TABLE = {"commits.statements_after": ("v1.5.9", "its perf lab doesn't count them")}

    def test_a_missing_value_is_right_only_for_a_release_before_the_first_that_reports_it(self):
        # Spec: a program that stops printing a value never passes unseen, on a baseline's side either. A side
        # that is no release is held to every value.
        with patch.object(cases, "REPORTED_FROM", self.TABLE):
            for release, reported, right in (("v1.5.1", None, True), ("v1.5.1", 8, False), ("v1.5.9", None, False), ("v1.5.9", 8, True),
                                             ("v1.5.10", None, False), ("v1.5.10", 8, True), (None, None, False), (None, 8, True)):
                with self.subTest(release=release, reported=reported):
                    case = cases.held_to(self.SILENT, release)
                    result = {"reason": {"inferred": 115}, "commits": {} if reported is None else {"statements_after": reported}}
                    said = {p: fast.check(p, want, result, {}, {})["ok"] for p, want in case["check"].items()}
                    self.assertEqual(said, {"reason.inferred": True, "commits.statements_after": right})
            # A value whose source couldn't be read is a failure, declared or not.
            unread = {"_unreadable": {"commits.statements_after": "no file"}}
            self.assertIs(fast.check("commits.statements_after", cases.NOT_REPORTED, unread, {}, {})["ok"], False)

    def test_the_verdict_names_what_a_release_was_not_checked_for(self):
        with patch.object(cases, "REPORTED_FROM", self.TABLE):
            text = self.verdict(self.rounds(against({}), catalog=(self.SILENT,)))[1]
        self.assertEqual(text.count("- not checked: "), 2)  # both baselines come before the first release that reports it
        for side, release in BOTH.items():
            self.assertIn(f"- not checked: lab-olympics against {side} ({release}): commits.statements_after (its perf lab doesn't count them)", text)

    def test_the_table_holds_versions_and_paths_that_a_case_checks(self):
        self.assertLessEqual(set(cases.REPORTED_FROM), {p for c in cases.load() for p in c.get("check") or {}})
        for path, (first, why) in cases.REPORTED_FROM.items():
            self.assertRegex(first, r"\Av\d+\.\d+\.\d+\Z", path)
            self.assertTrue(why.strip(), path)

    def test_a_run_held_to_a_release_its_side_isn_t_is_an_error(self):
        for side in ("cand", "base"):
            def held(at, r):
                if at == side:
                    r["held_to"] = OLD
            word, text = self.verdict(self.rounds(against({}, held), catalog=(self.OLDER,)))
            self.assertIs(word, False)
            self.assertIn(f"held to {OLD}'s own count, and {side} isn't that release", text)

    def test_the_catalogue_takes_only_another_count_of_a_pinned_number_with_its_reason(self):
        good = {"check": {"reason.inferred": 100}, "why": "w"}
        case = {**CASE, "check": {"reason.inferred": 115, "q.q06.rows": 5}}
        for older, fine in (({OLD: good}, True), ({"v9": good}, False), ({OLD: {"check": {"reason.inferred": 100}}}, False),
                            ({OLD: {**good, "check": {"reason.inferred": 115}}}, False),
                            ({OLD: {**good, "check": {"reason.rounds": 4}}}, False),
                            ({OLD: {**good, "check": {"q.q06.rows": 4}}}, False), (OLD, False)):
            with self.subTest(older=older):
                self.assertEqual(not [p for p in cases.problems([{**case, "older": older}], {}) if "older:" in p], fine)


class Listed(Bases):
    def listed(self, timed, policy=""):
        return rg.verdict_record(timed, rg.load_policy(policy))["slower"][0]

    def test_a_row_above_1_is_listed_with_both_times_its_rounds_and_open_until_allowed_by_name(self):
        # Spec: "each row whose interval lies on the worse side against it ... open until a trade-off naming that release".
        timed = self.rounds(against({"main": 1.2}))
        found = self.listed(timed)
        self.assertEqual((found["release"], found["open"], found["allowed"]), (OLD, 1, 0))
        row, = found["rows"]
        self.assertEqual((row["case"], row["what"], row["series"], row["shown"], len(row["rounds"])),
                         ("lab-olympics", "the olympics lab", "time of q06", 2, 2))
        self.assertAlmostEqual(row["rounds"][0]["ratio"], 1.2, delta=0.03)
        self.assertGreater(row["rounds"][0]["interval"][0], 1)
        self.assertEqual(row["rounds"][0]["new"], 4.8)
        text = self.verdict(timed)[1]
        self.assertIn(f"Slower than {OLD}: 1 open, 0 allowed by name, 0 not compared", text)
        self.assertRegex(text, r"- \*\*open\*\*: lab-olympics \(the olympics lab\): time of q06 \(ms\), shown in 2 of 2 rounds: ")
        for named, allowed in ((f'against = "{OLD}"', 1), (f'against = "{NEW}"', 0), ('against = "main"', 0), ("", 0)):
            with self.subTest(named):
                self.assertEqual(self.listed(timed, tradeoff(named))["allowed"], allowed)
        self.assertEqual(self.listed(timed, tradeoff(f'against = "{OLD}"', 1.01))["allowed"], 0)  # past its bound
        steeper = self.rounds(against({"main": 1.5}))[1]
        self.assertEqual(self.listed([timed[0], steeper], tradeoff(f'against = "{OLD}"', 1.35))["allowed"], 0)  # one round of two
        self.assertEqual(self.listed(self.rounds(against({"base": 1.2})))["rows"], [])
        self.assertEqual(self.listed([{**r, "comparisons": None} for r in timed])["readings"], 0)  # a report that holds none: no raise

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
        self.assertIn(f"baseline base {LAST[:12]} is called {NEW}", done.stdout)  # LAST is no commit there
        self.assertEqual([found["slower"][0][k] for k in ("side", "release", "open")], ["main", OLD, 1])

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
                (None, {**CASE, "absent": {OLD: "recovery mode"}}, "every series", "main has no recovery mode")):
            with self.subTest(why):
                timed = self.rounds(against({}, change), catalog=(catalog,))
                row, = self.listed(timed)["not_compared"]
                self.assertEqual((row["case"], row["series"]), ("lab-olympics", series))
                self.assertIn(why, row["why"])
                word, text = self.verdict(timed)
                self.assertIsNone(word, text)
                self.assertIn(f"- not compared: lab-olympics: {series}: ", text)

    def test_open_rows_shown_in_more_rounds_stand_first_then_the_larger_ratio(self):
        # Spec: "the rows more rounds showed stand first", then the larger ratio: a find by chance stands at the end.
        slower = [{"q06": 1.3, "q07": 1.1, "q08": 1.9}, {"q06": 1.3, "q07": 1.1, "q08": 1.0}]  # by round

        def round_(k):
            def records_of(side, n):
                return [fixtures.record(samples={q: [4.8 / (fixtures.worse(x, n) if side == "main" else 1)] * 3 for q, x in slower[k].items()},
                                        anon=1000)]
            return self.rounds(records_of, catalog=({**CASE, "sweep": [["q06"], ["q07"], ["q08"]]},))[k]
        self.assertEqual([(r["dimension"], r["shown"]) for r in self.listed([round_(0), round_(1)])["rows"]],
                         [("time/q06", 2), ("time/q07", 2), ("time/q08", 1)])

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
