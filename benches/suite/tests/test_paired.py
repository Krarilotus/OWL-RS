"""The bounded paired comparison (suitekit/paired.py; release_gate.py paired, paired-again, bounded;
benches/PROTOCOL.md §5, "The paired comparison").

Spec: its design, accepted 22 Dec 2026. A correctness fix clears only where every required row of a
nearby correct control is bounded: the ranked upper end over link orders drawn at random is at most
log(1 + precision) and no loss is signalled. At most two looks, one attempt each. Every expected
value here is worked by hand from that page or from the binomial, never from the code.

Run: python benches/suite/tests/isolation.py test_paired
"""
from __future__ import annotations

import argparse
import contextlib
import copy
import importlib.util
import io
import itertools
import json
import math
import random
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches" / "suite"))
sys.path.insert(0, str(ROOT / "benches" / "fast"))
import fast  # noqa: E402
import isolation  # noqa: E402
import release_gate as rg  # noqa: E402
from suitekit import paired  # noqa: E402

spec = importlib.util.spec_from_file_location("paired_rule", ROOT / "benches/probes/paired-rule.py")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

READS = (".gitignore", "benches/cases/core.toml", "benches/cases/sparql.toml", "benches/competitors/queries/",
         "benches/datasets.toml", "benches/fast/compete.py", "benches/fast/fast.py",
         "benches/fast/measurement-sides.toml", "benches/fast/queries/", "benches/fast/release_gate.py",
         "benches/hosts.toml", "benches/probes/paired-rule.py", "benches/suite/suitekit/")

ORDERS = [101, 102, 103, 104, 105]


FLAT, SLOWER, MIXED = (lambda o: 0.999), (lambda o: 1.01), (lambda o: 1.04 if o == 103 else 0.99)


def look(ratio_of, edit=lambda passes: None, **declares):
    """One look over synthetic passes, `edit`ed before they are read: `ratio_of(order)` the candidate's time over the
    reference's there. Its declaration and its reading."""
    declared = {**probe.declaration(ORDERS, **{k: declares.pop(k) for k in ("controls", "failing") if k in declares}), **declares}
    passes = probe.passes(declared, lambda side, order, block: ratio_of(order) if side == "cand" else 1.0)
    edit(passes)
    return declared, paired.read(rg, probe.CATALOG, declared, passes, [])


def word(declared, found):
    return paired.decide(declared, found)[0]


def setUpModule():  # noqa: N802
    """The job writer stops without the private bench overlay: this module's own."""
    isolation.writers_overlay()


class Orders(unittest.TestCase):
    def test_link_orders_are_drawn_from_the_whole_range_never_the_plain_build_nor_one_used(self):
        """Spec §4: uniformly from 2 to 2^31 - 1, 1 being the plain build; a second look uses none of the first's."""
        ends = iter([0, 2 ** 31 - 3, 5, 5, 7])
        self.assertEqual(paired.draw_orders(3, used=[9], below=lambda n: next(ends)), [2, 2 ** 31 - 1, 7],
                         "SPEC the range's two ends, a repeat (7) kept once; 7 = 5 + 2")
        again = iter([0, 1])
        self.assertEqual(paired.draw_orders(1, used=[2], below=lambda n: next(again)), [3], "SPEC a used order is drawn again")

    def test_an_order_s_two_blocks_are_opened_once_by_each_tree(self):
        """Spec §3 and §4: a first run has cost 15.8 % on one series, so an order whose two blocks the same tree
        opens reads shifted. The gate's own rotation leaves such an order in 88 % of runs."""
        layouts = paired.schedule(ORDERS)
        self.assertEqual(sorted(set(layouts)), [1, *ORDERS])
        for seed in range(200):
            openers = {}
            for block, layout in enumerate(layouts, 1):
                openers.setdefault(layout, []).append(fast.palindrome(["base", "cand"], block, f"{seed:016x}")[0][0])
            self.assertTrue(all(sorted(v) == ["base", "cand"] for v in openers.values()), (seed, openers))

    def test_four_orders_or_an_unlisted_count_is_refused(self):
        """Spec §2: four orders miss the median in 6.25 % of runs, above 5 %."""
        self.assertAlmostEqual(paired.miss(4, 1), 1 / 16)
        self.assertEqual([round(paired.miss(k, r), 6) for k, r in (*paired.FIRST.items(), paired.SECOND)],
                         [round(x, 6) for x in (1 / 32, 9 / 256, 67 / 2048, 11 / 1024)])
        with self.assertRaises(paired.Refused):
            paired.declare(probe.PLAN, 4)

    def test_evidence_that_is_not_the_declared_schedule_gives_no_verdict(self):
        """Spec §4, "Checked by the reader": the orders as declared, two builds never one, an opener each."""
        def each(when, change):
            return lambda ps: [change(p["report"]) for p in ps if when(p)]

        def order(n):
            return lambda p: p["report"]["layout"] == n
        for name, edit in (
                ("another order", each(order(101), lambda r: r.update(layout=999))),
                ("order 102's label on order 101's build", each(order(102), lambda r: r["binaries"].update(layout=101))),
                ("two orders, one build", each(lambda p: order(102)(p) and p["side"] == "cand",
                                               lambda r: r["binaries"].update(sha256=dict.fromkeys(r["binaries"]["sha256"], "cand-101")))),
                ("one opener", each(lambda p: True, lambda r: r.update(orientation=["base", "cand"]))),
                ("a block gone", lambda ps: ps.__setitem__(slice(None), [p for p in ps if p["report"]["block"] != 3]))):
            with self.subTest(name):
                self.assertEqual(word(*look(FLAT, edit)), "no verdict")


class Clock(unittest.TestCase):
    """Spec §5: each raw reading is checked by its printed unit; the endpoint error widens the ratio only."""

    def test_the_print_s_step_decides_as_worked_by_hand(self):
        """Rows that differ by one step of a coarse print: the simulation's own table of single comparisons (paired-rule.py)."""
        for what, ok in probe.clocks():
            with self.subTest(what):
                self.assertTrue(ok)

    def test_the_shell_s_wall_clock_is_read_by_its_microsecond_and_widened_by_three(self):
        step = paired.step_of({"name": "horn", "tool": "classify-horn"}, "time/wall", 6, False, 1)
        self.assertAlmostEqual(step.unit, 0.001)
        self.assertAlmostEqual(step.error, 0.003)

    def test_the_clock_s_step_is_the_one_it_moves_in(self):
        """Each reading is a whole nanosecond, at uneven moments, on a fast host and on a slow one. The timing hosts'
        clocks move in steps of a little under and a little over 10 ns."""
        for step, (soonest, latest) in itertools.product((1, 9.98, 10, 10.02, 16.67, 41.7), ((32, 67), (140, 430))):
            uneven = random.Random(0)
            moments = itertools.accumulate(uneven.uniform(soonest, latest) for _ in range(10_000))
            with self.subTest(step=step, latest=latest):
                self.assertEqual(fast.clock_grid_ns([int(at // step * step) for at in moments]), round(step))
        self.assertIsNone(fast.clock_grid_ns([5] * 100), "a clock that stood still has no step")

    def test_a_throughput_that_falls_is_the_loss(self):
        blocks = {o: (2 * i + 1, 2 * i + 2) for i, o in enumerate(ORDERS)}
        step = {"ref": paired.Step(0.1, 0.1), "cand": paired.Step(0.1, 0.1)}
        ref, up, down = ({b: [v] for bs in blocks.values() for b in bs} for v in (1000.0, 1100.0, 900.0))
        self.assertFalse(paired.read_row(ref, up, blocks, 1, 0.03, step, higher=True)["signalled"])
        self.assertTrue(paired.read_row(ref, down, blocks, 1, 0.03, step, higher=True)["signalled"])

    def test_a_time_printed_in_seconds_is_read_by_its_own_decimals(self):
        """Review F2: `open_s` has six decimals of a second (0.001 ms) and `commits.whole_s` three (1 ms), whatever the
        tool says of its milliseconds; four such readings were refused as printed too coarsely."""
        by_name = {c["name"]: c for c in rg.cases_registry.load()}
        for case, row, unit, seconds in (("open-first-query", "time/warm/open", 1e-3, (0.012345, 0.012346, 0.012351, 0.012344)),
                                         ("rule-delta-sweep", "time/_", 1.0, (2.345, 2.351, 2.344, 2.346))):
            with self.subTest(case):
                step = paired.step_of(by_name[case], row, 6, False, 1)
                self.assertAlmostEqual(step.unit, unit)
                self.assertIsNone(paired.unit_problem([s * 1000 for s in seconds], step.unit))
        self.assertAlmostEqual(paired.step_of(by_name["open-first-query"], "time/warm/name/first", 6, False, 1).unit, 1e-6)

    def test_every_pooled_process_says_what_it_ran_with_and_answered(self):
        """Review W4 and W2: the last process's settings and answer stood for all, whose times are pooled."""
        case = {"name": "p", "data": "none", "args": [], "queries": "", "metric": "whole_ms", "cap_gb": 2, "processes": 2}
        said = 'settings "max_nodes: 7"\n'
        horn = "profile read=1.0 owl=2.0 total=3.0 write=0.5{}\nfast-process-wall 100.000000 100.025000\n"
        for tool, ends in (("tableau", ((0, "none\tconsistent\twhole_ms=1.0\t\n", "", 1),
                                        (0, "none\tconsistent\twhole_ms=1.0\t\n", said + "times\tnone\twhole_ms=1.000001 time_digits=6\n", 1))),
                           ("classify-horn", ((0, "aa\n7\n", horn.format(""), 1), (0, "bb\n7\n", said + horn.format(" time_digits=6"), 1)))):
            with self.subTest(tool), patch.object(fast, "native", side_effect=lambda text: text), \
                    patch.object(fast, "container", side_effect=list(ends)):
                seen = fast.measure({**case, "tool": tool}, "contract", 1, {}, {}, "none")["observations"][0]
                self.assertEqual([(p["settings"], p["time_digits"]) for p in seen.get("processes", [])],
                                 [(None, None), ("max_nodes: 7", 6)])
                self.assertEqual(seen.get("taxonomies", []), [] if tool == "tableau" else ["7 subsumptions, hash aa", "7 subsumptions, hash bb"])

    def test_both_printed_precisions_are_parsed(self):
        """Spec §5: the readers take a tool of either precision (one of v1.5.0 prints fewer decimals)."""
        old = fast.profile_line("profile read=1.5 normalise=0.9 total=511.2", "")
        new = fast.profile_line("profile read=1.500123 normalise=0.9 total=511.200001 normalise=0.900456 time_digits=6", "")
        self.assertEqual((old["normalise"], "time_digits" in old), (0.9, False))
        self.assertEqual((new["normalise"], new["time_digits"]), (0.900456, 6.0))
        out = "f\tconsistent\tcompile_ms=0.003 whole_ms=4.100\t\ng\tparse-error\t\tx\nf\tconsistent\tcompile_ms=0.004 whole_ms=4.2\t\n"
        err = "times\tf\tcompile_ms=0.003412 time_digits=6\ntimes\tf\tcompile_ms=0.003999 time_digits=6\n"
        self.assertEqual([r.get("compile_ms") for r in fast.parse_tableau(out)], [0.003, None, 0.004])
        self.assertEqual([(r.get("compile_ms"), r.get("time_digits")) for r in fast.parse_tableau(out, err)],
                         [(0.003412, 6.0), (None, None), (0.003999, 6.0)], "SPEC each run its own finer times")

    def test_a_settings_line_is_read_and_is_no_word_of_the_run_s_own(self):
        """Spec: one line of stderr, a tool of v1.5.0 has none. `MemoryLimit` in a setting's name is no failed run."""
        kept = fast.slim({"settings": "data_dir: /x", "open_s": 1})
        self.assertEqual(kept, {"open_s": 1}, "SPEC settings: once in the record, with each process, not in its summaries")
        err, said = fast.settings_line('settings "Config {\\n    max_nodes: None,\\n    of: MemoryLimit,\\n}"\nwarned\n')
        self.assertEqual((err, paired.settings_of(said)), ("warned\n", {"max_nodes": "None", "of": "MemoryLimit"}))
        self.assertEqual(fast.classify_failure(1, err, {}), "failed")
        self.assertEqual(fast.settings_line("warned\n"), ("warned\n", None))


class Looks(unittest.TestCase):
    """Spec §3: the decision table, fixed before the first run."""

    def test_the_first_look(self):
        """Orders 101 to 105. A loss of 1 % on every order is a loss, never "bounded at 3 %". Exit 0 is only for
        cleared (§8)."""
        for name, ratio_of, want in (("no loss", FLAT, ("cleared", 0)), ("1 % on every order", SLOWER, ("loss signalled", 1)),
                                     ("one order past 3 %", MIXED, ("undecided", 6))):
            with self.subTest(name):
                declared, found = look(ratio_of)
                self.assertEqual(paired.decide(declared, found), want)
                self.assertTrue(paired.render(declared, found).splitlines()[2].lower().startswith(f"**{want[0]}**: "))

    def second(self, first_ratio, second_ratio, keep=lambda ps: None):
        declared, found = look(first_ratio)
        again = paired.declare_again(declared, found, below=random.Random(7).randrange)
        passes = probe.passes(again, lambda side, order, block: second_ratio(again["orders"].index(order)
                              if order != 1 else 0) if side == "cand" else 1.0, start=10 ** 9)
        keep(passes)
        return again, word(again, paired.read(rg, probe.CATALOG, again, passes, []))

    def test_the_second_look_decides_alone(self):
        """Ten orders at rank 2: one order past the precision is allowed, two are not; a loss is confirmed only on
        a row the first look signalled."""
        for name, a, b, want in (
                ("signalled twice", SLOWER, lambda i: 1.01, "confirmed loss"),
                ("signalled once, then bounded", SLOWER, lambda i: 0.999, "cleared"),
                ("undecided, then one order slow", MIXED, lambda i: 1.05 if i == 0 else 0.999, "cleared"),
                ("undecided, then two orders slow", MIXED, lambda i: 1.05 if i < 2 else 0.999, "undecided"),
                ("undecided, then signalled for the first time", MIXED, lambda i: 1.01, "undecided")):
            with self.subTest(name):
                self.assertEqual(self.second(a, b)[1], want)

    def test_a_cleared_look_has_no_second_and_a_second_no_third(self):
        declared, found = look(FLAT)
        with self.assertRaises(paired.Refused):
            paired.declare_again(declared, found)
        declared, found = look(SLOWER)
        again = paired.declare_again(declared, found)
        self.assertEqual((len(again["orders"]), again["rank"], again["look"]), (10, 2, 2))
        self.assertFalse(set(again["orders"]) & set(declared["orders"]))
        self.assertEqual({k: again[k] for k in paired.FROZEN}, {k: declared[k] for k in paired.FROZEN})
        with self.assertRaises(paired.Refused):
            paired.declare_again(again, found)

    def test_a_second_look_on_the_first_s_evidence_gives_no_verdict(self):
        """Fresh noise: no pass shared, nothing timed before the first look ended."""
        def early(ps):
            for p in ps:
                p["report"]["started_ns"] -= 10 ** 9
        self.assertEqual(self.second(SLOWER, SLOWER, early)[1], "no verdict")

    def test_a_tree_without_a_settings_line_runs_and_clears_nothing(self):
        """Spec §4: a tool of v1.5.0 prints none; the pair runs, its report says the
        settings weren't checked, and what would clear a fix doesn't. A loss it shows is still shown."""
        for silent in (("base",), ("base", "cand")):
            def edit(ps):
                for p in ps:
                    if p["side"] in silent:
                        del p["report"]["records"][0]["observations"][0]["settings"]
            for ratio_of, want in ((FLAT, "not cleared"), (SLOWER, "loss signalled")):
                with self.subTest(silent=silent, want=want):
                    declared, found = look(ratio_of, edit)
                    self.assertEqual(paired.decide(declared, found), (want, 3))
                    self.assertIn("settings not checked", paired.render(declared, found))


class Evidence(unittest.TestCase):
    """Spec §3 and §6: a required row without evidence gives no verdict, and the look is spent."""

    def test_a_metric_missing_on_one_pass_is_no_verdict_and_prints_no_ratio(self):
        declared, found = look(FLAT, lambda ps: ps[5]["report"]["records"][0]["observations"][0].pop("anon_kernel_peak_bytes"))
        self.assertEqual((word(declared, found), found["rows"]), ("no verdict", {}))
        self.assertEqual(paired.declare_again(declared, found)["look"], 2, "SPEC the look is spent: only the second is left")

    def test_one_failing_control_is_not_skipped(self):
        def edit(ps):
            for p in ps:
                if p["side"] == "base":
                    p["report"]["records"][1]["status"] = "failed"
        self.assertEqual(word(*look(FLAT, edit, controls=("ctl-a", "ctl-b"))), "no verdict")

    def test_the_failing_input_s_costs_are_shown_and_clear_nothing(self):
        """Its answer is wrong on the reference, whose timed samples fast.py leaves out: what both trees keep is the
        case's wall time and its peak memory."""
        def edit(ps):
            for p in ps:
                p["report"]["records"][1].update(**({"status": "wrong", "samples": {}, "wall_s": 2.0} if p["side"] == "base"
                                                    else {"wall_s": 3.0}))
        declared, found = look(FLAT, edit, failing=("ctl-b",))
        self.assertEqual(word(declared, found), "cleared")
        self.assertRegex(paired.render(declared, found), r"ctl-b.*answer changed.*2 s.*3 s")

    def test_a_phase_summed_over_unrecorded_readings_is_never_a_required_row(self):
        tableau = {"name": "dl", "tool": "tableau"}
        for phase, bounded in (("compile", True), ("wall", True), ("saturate", False), ("search", False)):
            self.assertEqual(paired.unbounded(tableau, f"time/{phase}") is None, bounded, phase)


class Saved(unittest.TestCase):
    """Review round 1: a look's saved results, read as its job reads them (release_gate.py paired_read()). What the
    gate qualified is what is read, a control's answers are compared, and every process speaks for itself."""

    def word(self, ratio_of=FLAT, edit=lambda passes: None, before=lambda out: None, after=lambda out: None,
             catalog=probe.CATALOG, declared=None, start=1000, then=lambda out, catalog: paired.decide(*rg.paired_read(out, catalog))):
        declared = declared or probe.declaration(ORDERS)
        passes = probe.passes(declared, lambda side, order, block: ratio_of(order) if side == "cand" else 1.0, start=start)
        edit(passes)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "passes").mkdir()
            for p in passes:
                self.save(out, f"passes/{p['path']}", p["report"])
            self.save(out, "paired.json", declared)
            self.save(out, "settings.json", {"attempt": "1" * 32, **{side: {"ctl-a": [probe.SETTINGS]} for side in ("base", "cand")}})
            self.attempt(out, 1, declared)
            before(out)
            (out / "gate").mkdir()
            self.assertIsNone(paired.spend(out / "gate", out, 1))
            for rev in (declared["reference"], declared["candidate"]):
                (out / f"build-{rev[:8]}.txt").write_text(f"revision {rev}\n", encoding="utf-8")
            self.save(out, "release-gate.json", {
                "errors": [], "candidate": {"revision": declared["candidate"]}, "baselines": {"base": declared["reference"]},
                "harness": declared["harness"], "context": {"host": declared["host"]}, "attempt": "1" * 32,
                "paired": paired.digest(declared),
                "passes": [{"file": p["path"], "sha256": paired.digest(p["report"])} for p in passes]})
            after(out)
            return then(out, catalog)

    @staticmethod
    def save(out, name, value):
        (out / name).write_text(json.dumps(value), encoding="utf-8")

    def attempt(self, out, n, declared):
        self.save(out, f"timed.attempt.{n:09d}.json", {"kind": "timed", "attempt": str(n) * 32, "tree": "t", "sequence": n,
                                                       "paired": paired.digest(declared)})

    def edited(self, name, change):
        def after(out):
            value = json.loads((out / name).read_text(encoding="utf-8"))
            change(value)
            self.save(out, name, value)
        return after

    def read_settings(self, out, sides=("base", "cand")):
        """The settings command itself, over tools that all say theirs."""
        with patch.dict(fast.OPTIONS), patch.multiple(
                fast, runtime=lambda: "native", load_cases=lambda: [{**probe.CATALOG[0], "data": "none"}],
                select=lambda cases, args: cases, pinned_cpus=lambda: None, parse_side=lambda name: {"name": name},
                use_side=lambda side: None, ensure_data=lambda data: {}, data_file=lambda data: data,
                measure=lambda *a: {"settings": [probe.SETTINGS]}):
            return fast.settings(argparse.Namespace(side=list(sides), out=out / "settings.json"))

    def test_a_whole_look_is_read_from_its_results(self):
        self.assertEqual(self.word(), ("cleared", 0))

    def test_a_control_whose_trees_answer_differently_gives_no_verdict(self):
        """W2: a candidate that drops OPTIONAL's rows is faster; two taxonomies are two answers."""
        def answered(**by_side):
            def edit(ps):
                for p in ps:
                    p["report"]["records"][0]["observations"][0].update(by_side[p["side"]])
            return edit
        for name, edit in (("rows", answered(base={"rows": {"optional-chain": 10}}, cand={"rows": {"optional-chain": 9}})),
                           ("taxonomy", answered(base={"taxonomies": ["7 subsumptions, hash a"]}, cand={"taxonomies": ["7 subsumptions, hash b"]}))):
            with self.subTest(name):
                self.assertEqual(self.word(edit=edit), ("no verdict", 3))

    def test_a_case_that_digests_several_whole_answers_can_be_a_control(self):
        """A query set's checked answers (`answers.NAME`, benches/cases/README.md) are one digest a query: the names of
        two queries read as two answers of one, and such a control never had a verdict."""
        case = {"name": "ctl-a", "data": "none", "queries": "q", "metric": "sum_p50_ms", "cap_gb": 1,
                "check": {"answers.first": "a" * 16, "answers.second": "b" * 16}}
        seen = fast.invocation_observation(case, {"answers": {"first": "a" * 16, "second": "b" * 16}, "queries": []}, "", {})

        def edit(ps):
            for p in ps:
                one = p["report"]["records"][0]["observations"][0]
                p["report"]["records"][0]["observations"][0] = {**seen, **one}
        self.assertEqual(self.word(edit=edit), ("cleared", 0))

    def test_every_process_s_count_of_rows_is_compared_not_the_last_one_s(self):
        """W2: a case of 20 fresh processes pools their times; one whose earlier, faster processes drop rows and whose last
        agree timed other work. A sweep entry may have an answer of its own."""
        def counted(base, cand, sweeps=(0, 0)):
            def edit(ps):
                for p in ps:
                    (one,) = p["report"]["records"][0]["observations"]
                    p["report"]["records"][0]["observations"] = [
                        {**one, "identity": {"sweep": sweep, "repeat": k, "cache": "warm"}, "rows": {"followers": n}}
                        for k, (n, sweep) in enumerate(zip(base if p["side"] == "base" else cand, sweeps))]
            return edit
        for name, edit, want in (("alike", counted((9, 9), (9, 9)), ("cleared", 0)),
                                 ("an earlier process's", counted((9, 9), (8, 9)), ("no verdict", 3)),
                                 ("the same two on both", counted((8, 9), (8, 9)), ("no verdict", 3)),
                                 ("by sweep entry", counted((8, 9), (8, 9), sweeps=(0, 1)), ("cleared", 0))):
            with self.subTest(name):
                self.assertEqual(self.word(edit=edit), want)

    def test_a_control_no_check_judged_clears_nothing(self):
        """W2: both trees may be wrong alike; and a check the catalogue gained since then judged no pass of these."""
        def edit(ps):
            for p in ps:
                p["report"]["records"][0]["checks"] = []

        def one(ps):
            ps[5]["report"]["records"][0]["checks"] = []
        self.assertEqual(self.word(edit=edit), ("not cleared", 3))
        self.assertEqual(self.word(edit=one), ("not cleared", 3))
        self.assertEqual(self.word(SLOWER, edit), ("loss signalled", 3), "SPEC what it shows is still shown")

    def test_a_look_is_read_by_its_harness_s_cases_not_by_this_checkout_s(self):
        """W2 (docs/architecture/contracts.md, a result's own catalogue): its case times commits by now, in whole ms."""
        since = [{**case, "metric": "commits.whole_s"} for case in probe.CATALOG]

        def main(out, _):
            with patch.object(sys, "argv", ["release_gate.py", "bounded", str(out)]), \
                    patch.object(rg.cases_registry, "load", return_value=since), \
                    patch.object(rg.cases_registry, "load_at", return_value=probe.CATALOG) as at, \
                    contextlib.redirect_stdout(io.TextIOWrapper(io.BytesIO(), encoding="utf-8")):
                return rg.main(), [call.args[1] for call in at.call_args_list]
        self.assertEqual(self.word(then=main), (0, [probe.PLAN["harness"]]))

    def test_a_silent_process_anywhere_keeps_the_look_a_diagnostic(self):
        """W4: before the first block, in one pass, or in the first of three pooled processes."""
        spoke, silent = {"settings": probe.SETTINGS, "time_digits": 6}, {"settings": None, "time_digits": 6}

        def one_pass(ps):
            ps[3]["report"]["records"][0]["observations"][0].pop("settings")

        def pooled(*processes):
            def edit(ps):
                for p in ps:
                    p["report"]["records"][0]["observations"][0]["processes"] = list(processes)
            return edit
        for name, kw in (("preflight", {"before": self.edited("settings.json", lambda s: s["base"].update({"ctl-a": [None]}))}),
                         ("no preflight", {"before": lambda out: (out / "settings.json").unlink()}),
                         ("one pass", {"edit": one_pass}), ("the first of three", {"edit": pooled(silent, spoke, spoke)})):
            with self.subTest(name):
                self.assertEqual(self.word(**kw), ("not cleared", 3))
        self.assertEqual(self.word(edit=pooled(spoke, spoke, spoke)), ("cleared", 0))
        for name, other in (("settings", {**spoke, "settings": "support_sets: 99"}), ("precision", {**spoke, "time_digits": 3})):
            with self.subTest(f"another {name}"):
                self.assertEqual(self.word(edit=pooled(other, spoke, spoke)), ("no verdict", 3))

    def test_a_declaration_off_the_rule_gives_no_verdict(self):
        """W5: five orders at rank 2 clear a row that one order shows slow; the reader holds the rule itself."""
        def order(n):
            return 1.05 if n == 103 else 0.999
        self.assertEqual(self.word(order), ("undecided", 6))
        for name, ratio_of, change in (("rank 2 of five", order, {"rank": 2}), ("another version", order, {"version": 2}),
                                       ("four orders, which have no rank", FLAT, {"orders": ORDERS[:4], "rank": 0}),
                                       ("a third look", FLAT, {"look": 3, "rank": 0}),
                                       ("a second look after none", order, {"look": 2, "rank": 2, "orders": [*range(101, 111)]})):
            with self.subTest(name):
                self.assertEqual(self.word(ratio_of, declared={**probe.declaration(ORDERS), **change}),
                                 ("no verdict", 3))

    def test_results_the_gate_did_not_qualify_give_no_verdict(self):
        """W5: the declaration, the passes and the attempt are those of the report beside them."""
        def substituted(out):  # a pass of another job, under the same name
            path = next((out / "passes").glob("pass-3-*.json"))
            self.save(out, f"passes/{path.name}", {**json.loads(path.read_text(encoding="utf-8")), "finished_ns": 1})

        def later(out):  # its settings are the later attempt's too: the report alone is the earlier one's
            self.attempt(out, 2, probe.declaration(ORDERS))
        for name, kw in (("a row left out", {"after": self.edited("paired.json", lambda d: d["controls"][0]["rows"].pop())}),
                         ("another pass", {"after": substituted}),
                         ("a later attempt", {"before": self.edited("settings.json", lambda s: s.update(attempt="2" * 32)), "after": later}),
                         ("another host", {"after": self.edited("release-gate.json", lambda r: r["context"].update(host="other"))})):
            with self.subTest(name):
                self.assertEqual(self.word(**kw), ("no verdict", 3))

    def test_another_attempt_s_settings_speak_for_no_silent_one(self):
        """W5: the settings read before the first block are one attempt's; a successful reading of another replaced a silent
        one, and the diagnostic cleared."""
        def silent(settings):
            settings["base"]["ctl-a"] = [None]
        silent = self.edited("settings.json", silent)
        self.assertEqual(self.word(before=silent), ("not cleared", 3))
        other = self.edited("settings.json", lambda s: s.update(attempt="2" * 32))
        self.assertEqual(self.word(before=other), ("no verdict", 3))

        # Fix check 2: nor does this attempt's own, read again once its timing has begun, by the command or put in its place.
        def begun(out):
            (out / "passes" / "block-1.state").write_text("attempt=1\nstage=accepted\n", encoding="utf-8")
            with contextlib.suppress(SystemExit):
                self.read_settings(out)
        spoken = {"attempt": "1" * 32, **{side: {"ctl-a": [probe.SETTINGS]} for side in ("base", "cand")}}
        for name, after in (("read again", begun), ("put in its place", lambda out: self.save(out, "settings.json", spoken))):
            with self.subTest(name):
                self.assertEqual(self.word(before=silent, after=after), ("not cleared", 3))
        kept = self.word(before=silent, after=begun, then=lambda out, _: json.loads((out / "settings.json").read_text(encoding="utf-8")))
        self.assertEqual(kept["base"], {"ctl-a": [None]}, "SPEC the command writes over no timed look's settings")

    def test_a_side_named_attempt_is_refused_before_anything_is_asked_of_it(self):
        """Fix check 2: it is a legal side's name and the settings file's own key: the command crashed on it."""
        with tempfile.TemporaryDirectory() as tmp:
            try:
                self.read_settings(Path(tmp), sides=("attempt", "cand"))
            except SystemExit as refused:
                self.assertIn("--side attempt", str(refused))
            except TypeError as crash:
                self.fail(f"SPEC a refusal, not a crash: {crash}")
            else:
                self.fail("SPEC refused")

    def test_a_look_that_never_came_to_its_report_is_held_to_what_it_started_with(self):
        """W5: a job stopped after its first reading has no report, but its attempt's record. Its second look may be planned,
        on the declaration it started with and on no shorter one."""
        def stopped(change):
            def after(out):
                (out / "release-gate.json").unlink()
                next((out / "passes").glob("pass-9-*.json")).unlink()
                self.edited("paired.json", change)(out)
            return after

        def again(out, catalog):
            declared, found = rg.paired_read(out, catalog)
            try:
                return paired.decide(declared, found)[0], paired.declare_again(declared, found)["look"]
            except paired.Refused:
                return paired.decide(declared, found)[0], None
        self.assertEqual(self.word(after=stopped(lambda d: None), then=again), ("no verdict", 2))
        self.assertEqual(self.word(after=stopped(lambda d: d["controls"][0]["rows"].pop()), then=again), ("no verdict", None))

    def test_the_job_s_own_steps_bind_what_the_reader_asks_for(self):
        """W5: `begin` records the declaration with the attempt before anything is timed, and the settings are the attempt's."""
        declared = probe.declaration(ORDERS)
        with tempfile.TemporaryDirectory() as tmp, patch.dict(fast.os.environ, {"GATE_PAIRED": json.dumps(declared)}), \
                patch.object(rg, "git_line", return_value="t"):
            out = Path(tmp)
            self.save(out, "paired.json", declared)
            rg.attempt_record("timed", out)
            self.assertEqual(rg.newest_attempt(out, "timed")[0].get("paired"), paired.digest(declared))
            self.read_settings(out)
            self.assertEqual(rg.paired_ready(out), ([], []))
            rg.attempt_record("timed", out)
            self.assertNotEqual(rg.paired_ready(out)[0], [], "SPEC a later attempt reads its own")
            self.read_settings(out)
            self.assertEqual(rg.paired_ready(out), ([], []), "SPEC and may, while nothing is timed")

    def test_a_second_look_is_held_to_what_the_first_was(self):
        """W5: its rows or its host changed, in a declaration its own report agrees with."""
        declared, found = look(SLOWER)
        again = paired.declare_again(declared, found, below=random.Random(7).randrange)
        self.assertEqual(self.word(declared=again, start=10 ** 9), ("cleared", 0))
        fewer = copy.deepcopy(again)
        fewer["controls"][0]["rows"].pop()
        for name, changed in (("fewer rows", fewer), ("another host", {**again, "host": "other"})):
            with self.subTest(name):
                self.assertEqual(self.word(declared=changed, start=10 ** 9), ("no verdict", 3))

    def test_the_step_ends_well_only_on_a_word_this_run_wrote(self):
        """F3: a traceback's exit is a loss's (1), and a killed reader leaves the earlier run's word."""
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        with patch.object(rg, "harness_tables", lambda checkout, harness: rg.local_tables()):
            job = Planner.job(self, Planner.plan(self))
        command = next(s for s in job["steps"] if s[-1] == "bounded")[2]
        word = '{\n "exit": 1,\n}\n'
        for name, reader, fails in (("a loss", f"printf '%s' '{word}' > \"$FLEET_OUT/paired-verdict.json\"; exit 1", False),
                                    ("a traceback", "exit 1", True), ("killed", "exit 137", True)):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                Path(tmp, "paired-verdict.json").write_text(word, encoding="utf-8")
                script = f"python3() ( {reader} )\nFLEET_OUT='{Path(tmp).as_posix()}'\n{command}\n"
                done = subprocess.run([bash, "-c", script], capture_output=True, text=True, timeout=60)
                self.assertEqual(done.returncode != 0, fails, done.stderr)


class Attempt(unittest.TestCase):
    """Spec §3: a look has one attempt, spent by its first timed reading; the only free repeat is before it."""

    def dirs(self, tmp):
        gate, out = Path(tmp, "gate"), Path(tmp, "out")
        for d in (gate, out / "passes"):
            d.mkdir(parents=True)
        return gate, out

    def state(self, out, block, stage):
        (out / "passes" / f"block-{block}.state").write_text(f"attempt=1\nstage={stage}\n", encoding="utf-8")

    def test_an_interruption_before_the_first_reading_is_free_and_any_after_it_is_not(self):
        with tempfile.TemporaryDirectory() as tmp:
            gate, out = self.dirs(tmp)
            self.assertIsNone(paired.spend(gate, out, 0), "SPEC the builds were interrupted: started again")
            self.assertIsNone(paired.spend(gate, out, 0))
            self.assertIsNone(paired.spend(gate, out, 1), "block 1 starts")
            self.state(out, 1, "running")
            self.assertIn("spent", paired.spend(gate, out, 1) or "", "SPEC block 1 was killed: not resumed")
            fresh = Path(tmp, "out-2")
            (fresh / "passes").mkdir(parents=True)
            for block in (0, 1):
                self.assertIn("spent", paired.spend(gate, fresh, block) or "", "SPEC nor by a new attempt of the job")

    def test_blocks_follow_one_another_in_one_attempt(self):
        with tempfile.TemporaryDirectory() as tmp:
            gate, out = self.dirs(tmp)
            self.assertIsNone(paired.spend(gate, out, 1))
            self.state(out, 1, "accepted")
            self.assertIsNone(paired.spend(gate, out, 2))
            self.state(out, 2, "ran")
            self.assertIsNotNone(paired.spend(gate, out, 3), "block 2 was never accepted")
            self.assertIsNotNone(paired.spend(gate, out, 2), "SPEC block 2 was killed after it ran: not resumed")


SETTINGS = """StoreConfig {{
    mode: InMemory,
    data_dir: "/tmp/{dir}",
    support_sets: {sets},
    federation: FederationConfig {{
        allow: [],
        timeout_ms: 1000,
    }},
    shacl_reject_results: Some(
        10,
    ),{more}
}}
threads: None"""


class Measured(unittest.TestCase):
    """Spec §4: an older tree prints its settings through its measurement commit, which is that tree plus what the
    perf lab and the two DL tools print, shown by git's list of the difference."""

    PRINT = ["crates/nrese-store/examples/perf_lab/main.rs", "crates/nrese-dl/examples/tableau_consistency.rs",
             "crates/nrese-dl/examples/context_classify.rs"]

    def look(self, paths):
        change = {"tree": "e" * 40, "commit": "d" * 40, "paths": paths, "stat": "\n".join(f" {p} | 2 +-" for p in paths)}
        return look(FLAT, measured={"reference": change})

    def test_a_commit_that_changes_only_the_print_is_the_tree_s_own_and_its_list_is_shown(self):
        declared, found = self.look(self.PRINT)
        self.assertEqual(word(declared, found), "cleared")
        for path in self.PRINT:
            self.assertIn(path, paired.render(declared, found))

    def test_a_commit_that_changes_any_other_file_gives_no_verdict(self):
        """A product file, another example, a look-alike beside an allowed one."""
        for path in ("crates/nrese-dl/src/tableau/mod.rs", "crates/nrese-dl/examples/dl_classify.rs", "Cargo.lock",
                     "crates/nrese-dl/examples/tableau_consistency.rs.bak", "crates/nrese-store/examples/perf_lab.rs"):
            with self.subTest(path):
                declared, found = self.look([*self.PRINT, path])
                self.assertEqual(word(declared, found), "no verdict")
                self.assertIn(path, paired.render(declared, found))

    def test_a_tree_built_at_another_commit_than_declared_is_refused(self):
        ref, cand, print_ = "b" * 40, "c" * 40, "d" * 40
        at = lambda commit: {"reference": {"commit": commit, "paths": [], "tree": "e" * 40, "stat": ""}}  # noqa: E731
        for name, measured, record, good in (("as declared", at(print_), print_, True), ("another", at(print_), "f" * 40, False),
                                             ("the tree itself", at(print_), None, False), ("undeclared", {}, print_, False),
                                             ("none", {}, None, True)):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                line = f"measurement commit {record} (its parent: {ref})\n" if record else ""
                Path(tmp, f"build-{ref[:8]}.txt").write_text(f"revision {ref}\n{line}rustc 1\n", encoding="utf-8")
                Path(tmp, f"build-{cand[:8]}.txt").write_text(f"revision {cand}\nrustc 1\n", encoding="utf-8")
                errors = rg.built_errors(Path(tmp), {"reference": ref, "candidate": cand, "measured": measured})
                self.assertEqual(errors == [], good, errors)


class Settings(unittest.TestCase):
    """Spec §4: both trees print the settings they run with; a difference refuses the pair unless named."""

    OLD = SETTINGS.format(dir="a", sets=8, more="")
    NEW = SETTINGS.format(dir="b", sets=16, more="\n    ql_hub_degree: 256,")

    def test_the_refusal_names_each_setting_and_both_values(self):
        said = paired.settings_problems("ctl-a", self.OLD, self.NEW, [])
        text = "\n".join(said)
        self.assertRegex(text, r"support_sets: reference 8, candidate 16")
        self.assertRegex(text, r"ql_hub_degree: reference has no such setting, candidate 256")
        self.assertNotIn("data_dir", text, "SPEC a path is no setting")

    def test_a_setting_named_as_the_change_is_let_through_and_no_other(self):
        self.assertEqual(paired.settings_problems("ctl-a", self.OLD, self.NEW, ["support_sets", "ql_hub_degree"]), [])
        left = "\n".join(paired.settings_problems("ctl-a", self.OLD, self.NEW, ["ql_hub_degree"]))
        self.assertIn("support_sets", left)
        self.assertNotIn("ql_hub_degree", left)

    def test_equal_settings_pass(self):
        self.assertEqual(paired.settings_problems("ctl-a", self.OLD, self.OLD.replace("/tmp/a", "/tmp/c"), []), [])

    def test_before_the_first_block_only_two_lines_that_differ_refuse_the_pair(self):
        for old, new, refused, silent in ((self.OLD, self.NEW, True, []), (None, self.NEW, False, ["ctl-a"]),
                                          (None, None, False, ["ctl-a"]), (self.OLD, self.OLD, False, [])):
            with self.subTest(silent=silent, refused=refused), tempfile.TemporaryDirectory() as tmp:
                Path(tmp, "paired.json").write_text(json.dumps(probe.declaration(ORDERS)), encoding="utf-8")
                Saved().attempt(Path(tmp), 1, probe.declaration(ORDERS))
                Path(tmp, "settings.json").write_text(json.dumps({"attempt": "1" * 32, "base": {"ctl-a": [old]}, "cand": {"ctl-a": [new]}}),
                                                      encoding="utf-8")
                problems, unchecked = rg.paired_ready(Path(tmp))
                self.assertEqual((bool(problems), unchecked), (refused, silent))

    def test_a_nested_and_an_optional_value_differ_too(self):
        for old, new in (("timeout_ms: 1000", "timeout_ms: 2000"), ("Some(\n        10,\n    )", "None")):
            with self.subTest(new):
                self.assertTrue(paired.settings_problems("ctl-a", self.OLD, self.OLD.replace(old, new), []))

    def test_a_timed_pass_whose_settings_differ_gives_no_verdict(self):
        for name, differs in (("the whole tree's", lambda p: p["side"] == "cand"), ("one pass's", lambda p: p["n"] == 8)):
            def edit(ps):
                for p in filter(differs, ps):
                    p["report"]["records"][0]["observations"][0]["settings"] = "support_sets: 99"
            with self.subTest(name):
                self.assertEqual(word(*look(FLAT, edit)), "no verdict")


class Planner(unittest.TestCase):
    """Spec §6 and §7: what a paired job is made of, and what the planner refuses."""

    def setUp(self):
        patched = patch.object(rg, "harness_tables", lambda checkout, harness: rg.local_tables())
        patched.start()
        self.addCleanup(patched.stop)

    def plan(self, **kw):
        plan = {**probe.PLAN, "controls": [{"case": "rl-clique", "rows": None, "skips": "nothing", "changes": []}], **kw}
        return paired.declare(plan, 5, below=random.Random(3).randrange)

    def job(self, declared, **kw):
        kw.setdefault("est_min", 131)
        return rg.paired_job(declared, "C:/repo", {}, rg.cases_registry.load(), **kw)

    def test_the_job_times_each_order_twice_in_a_row_on_the_named_host(self):
        declared = self.plan()
        job = self.job(declared)
        blocks = [s for s in job["steps"] if len(s) > 2 and s[2] == "block"]
        self.assertEqual([int(s[5]) for s in blocks], paired.schedule(declared["orders"]))
        self.assertEqual((job["requires"]["hosts"], job["est_min"]), (["timed-host"], 131),
                         "SPEC a job carries the estimate it is given")
        self.assertEqual(json.loads(job["env"]["GATE_PAIRED"])["orders"], declared["orders"])
        self.assertEqual(job["env"]["GATE_ORDERS"].split(), [str(o) for o in declared["orders"]])
        self.assertEqual(sum("git" in i["source"] for i in job["inputs"]), 1)

    def test_a_look_has_its_host_alone_only_from_its_first_block(self):
        """benches/PROTOCOL.md §5, "One host": it builds and reads the settings beside other work, on the host that times."""
        for case, contained in (("rl-clique", False), ("rl-single-thread", True)):  # its data's maker runs in a container
            with self.subTest(case):
                job = self.job(self.plan(controls=[{"case": case, "rows": None, "skips": "nothing", "changes": []}]))
                alone = [s for k, s in enumerate(job["steps"]) if k not in job.get("untimed_steps", [])]
                self.assertEqual((job["class"], alone[0][2:4]), ("exclusive", ["block", "1"]))
                self.assertEqual([s[2] for s in job["steps"] if s not in alone][1:], ["paired-ready"])
                self.assertIn("release-gate.sh build", job["steps"][0][2])
                # The fleet takes the declared containers out of every step's ask; the builds need 4.2 GB beside them.
                boxes = job.get("containers", [])
                self.assertEqual(bool(boxes), contained)
                for needs in (job["step_needs"][k] for k in job["untimed_steps"]):
                    self.assertGreater(needs["ram_gb"] - sum(b["memory_gb"] for b in boxes), 4.2)
                    self.assertLessEqual(sum(b["cpus"] for b in boxes), needs["cores"])
                    self.assertLess(needs["cores"], job["requires"]["cores"], "SPEC beside other work")

    def test_the_same_comparison_meets_its_own_mark_however_it_is_asked_again(self):
        """Spec §3: a look's mark lies in its job's directory on the host, so asking again with other orders, another
        count of them or other words must name the same job; another precision or another row is another question."""
        product = {"reference": "r", "candidate": "c"}
        name = lambda declared: self.job(declared, product=product)["id"]  # noqa: E731
        first = name(self.plan())
        control = {"case": "rl-clique", "rows": None, "skips": "the other half", "changes": []}
        again = paired.declare({**probe.PLAN, "controls": [control]}, 8, below=random.Random(4).randrange)
        self.assertEqual(name(again), first)
        self.assertNotEqual(name(self.plan(within=0.02)), first)
        self.assertNotEqual(name(self.plan(controls=[{**control, "rows": ["time/_"]}])), first)

    def test_requests_that_mean_the_same_meet_the_same_spent_mark(self):
        """Review W1: a lost look asked again in other words had a fresh one: two first looks alone clear a 5 % loss on 51 %
        of orders in 1 - (1 - 0.49^5)^2 = 5.6 % of runs. Another row or precision is another question."""
        rows = ["time/_", "memory/anon_kernel"]

        def control(case, rows=rows, **kw):
            return {"case": case, "rows": rows, "skips": "x", "changes": [], **kw}
        both = [control("rl-clique"), control("rl-single-thread")]
        with tempfile.TemporaryDirectory() as tmp:
            def ask(block, **kw):
                gate = Path(tmp, self.job(self.plan(**{"controls": both, **kw}), product={"reference": "r", "candidate": "c"})["env"]["GATE_NAME"])
                gate.mkdir(exist_ok=True)
                return paired.spend(gate, Path(tmp), block)
            self.assertIsNone(ask(1))
            for name, kw in (("controls in another order", {"controls": both[::-1]}),
                             ("rows in another order", {"controls": [control("rl-clique", rows[::-1]), both[1]]}),
                             ("a row twice", {"controls": [control("rl-clique", [*rows, rows[0]]), both[1]]}),
                             ("a setting named", {"controls": [control("rl-clique", changes=["b", "a"]), both[1]]}),
                             ("a failing input beside them", {"failing": ["rl-hierarchy-small"]})):
                with self.subTest(name):
                    self.assertIn("spent", ask(0, **kw) or "")
            for name, kw in (("one row less", {"controls": [control("rl-clique", rows[:1]), both[1]]}), ("2 %", {"within": 0.02})):
                with self.subTest(name):
                    self.assertIsNone(ask(0, **kw))

    def test_what_the_planner_refuses(self):
        for name, change in (("no control", {"controls": []}),
                             ("a watdiv control", {"controls": [{"case": "watdiv-10m", "rows": None, "skips": "x", "changes": []}]}),
                             ("a server case", {"controls": [{"case": "el-classify-endpoint", "rows": None, "skips": "x", "changes": []}]}),
                             ("a summed phase", {"controls": [{"case": "dl-datatypes", "rows": ["time/saturate"], "skips": "x", "changes": []}]}),
                             ("a row the case hasn't", {"controls": [{"case": "rl-clique", "rows": ["time/nope"], "skips": "x", "changes": []}]}),
                             ("a control that doesn't say what it skips", {"controls": [{"case": "rl-clique", "rows": None, "skips": "", "changes": []}]})):
            with self.subTest(name), self.assertRaises(paired.Refused):
                self.job(self.plan(**change))

    def test_every_question_asked_of_the_server_is_refused_and_read_by_curl_s_microsecond(self):
        """The server prints no settings and no precision, whichever of its questions a case times."""
        asked = [c for c in rg.cases_registry.load() if c.get("tool", "").startswith("endpoint-")]
        self.assertEqual({c["tool"] for c in asked}, set(fast.ENDPOINT_TOOLS))
        for case in asked:
            with self.subTest(case["name"]):
                self.assertAlmostEqual(paired.step_of(case, "time/request", None, False, 1).unit, 1e-3)
                with self.assertRaisesRegex(paired.Refused, "times the server"):
                    self.job(self.plan(controls=[{"case": case["name"], "rows": None, "skips": "x", "changes": []}]))

    def test_what_is_said_of_the_release_gate_s_base_is_not_said_of_another_reference(self):
        """Spec (benches/release-tradeoffs.toml): v1.5's measurement build doesn't parse --memory-mib, so its tableau cases
        aren't run on `base`, a control or a failing input. A paired job calls its reference `base` too, and v1.5.0 parses
        it: planned, and timed."""
        control = {"case": "dl-datatypes", "rows": ["time/compile"], "skips": "x", "changes": []}
        beside = {"controls": [{**control, "case": "rl-clique", "rows": None}], "failing": ["dl-datatypes"]}
        for reference, absent, kw in ((rg.BASE, True, {"controls": [control]}), (probe.PLAN["reference"], False, {"controls": [control]}),
                                      (rg.BASE, True, beside), (probe.PLAN["reference"], False, beside)):
            with self.subTest(absent=absent, failing=bool(kw.get("failing"))):
                declared = self.plan(reference=reference, **kw)
                with patch.dict(fast.os.environ, {"GATE_PAIRED": json.dumps(declared)}):
                    sides = [{"name": "base", "revision": reference}, {"name": "cand", "revision": "c" * 40}]
                    self.assertEqual(("dl-datatypes", "base") in fast.absent_sides(rg.cases_registry.load(), sides), absent)
                try:
                    planned = bool(self.job(declared))
                except paired.Refused:
                    planned = False
                self.assertEqual(planned, not absent)

    def test_an_uncalibrated_case_needs_its_allowance_or_an_estimate(self):
        """Spec §7: the planner's silent 60 s put one night's runs over their window."""
        with self.assertRaises(paired.Refused):
            self.job(self.plan(), est_min=None)
        job = self.job(self.plan(), est_min=None, seconds={"rl-clique": 10.0})
        # Two trees' builds and data (25 each, 10 and 3), five shuffled orders at 10, 12 blocks of 4 passes of 50 s.
        self.assertEqual(job["est_min"], 2 * 25 + 13 + 5 * 10 + 40)


class Rule(unittest.TestCase):
    """The whole rule, driven through the real reader and planner (benches/probes/paired-rule.py, whose rates are a
    fleet job's): here each word is what its own draw of link orders demands."""

    def test_every_look_says_what_its_link_orders_demand(self):
        """Half the orders read 5 % slower, half 1 % faster. By the binomial's own count: a look clears with fewer
        slow orders than its rank. Where a slow order's passes lack a metric, a look with any slow one has no
        verdict, and none is asked a third time."""
        for missing in (False, True):
            rng, cleared = random.Random(5), 0
            for trial in range(60):
                seen = probe.compare(rng, probe.lopsided(rng, 0.35), 8, missing=missing)
                self.assertLessEqual(len(seen), 2)
                for rank, readings, said in seen:
                    slow = sum(r > 0 for r in readings)
                    with self.subTest(missing=missing, trial=trial, slow=slow, orders=len(readings)):
                        self.assertEqual(said == "cleared", slow == 0 if missing else slow < rank)
                        if missing and slow:
                            self.assertEqual(said, "no verdict")
                    cleared += said == "cleared"
            self.assertTrue(0 < cleared < 60, "the draws tell nothing")


if __name__ == "__main__":
    unittest.main()
