"""A replayed query log (`queries = "@cache-log"`) is timed as one series: the planned series
of every case and the samples a perf lab run gives it must be the same.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/fast"))

import fast  # noqa: E402
from suitekit import cases  # noqa: E402

READS = ("benches/cases/core.toml", "benches/cases/sparql.toml", "benches/competitors/queries/",
         "benches/datasets.toml", "benches/fast/compete.py", "benches/fast/fast.py", "benches/fast/queries/",
         "benches/fast/release_gate.py", "benches/hosts.toml", "benches/reasoning/queries/lubm/",
         "benches/reasoning/queries/owl2bench/", "benches/suite/abba.py", "benches/suite/suitekit/*")


class ReplayedLog(unittest.TestCase):
    """Spec: abba.py (`N samples of SERIES, F required`) and the release gate's family
    (release_gate.family_of) need samples of every series fast.case_manifest plans for a case,
    declared before any result. A replayed log's case (cache-replay-cached: "the same query log
    with the result cache on", metric `sum_p50_ms`) is one timing, the log's sum of medians per
    process; its generated queries, one execution each, are no series of their own. The
    huge-pages family of 11 Nov 2026 read "0 samples of _" in each of its 18 passes."""

    def test_the_planned_series_gets_the_replay_s_sum_per_process(self):
        catalog = cases.load()
        replays = [c for c in catalog if c.get("queries") == "@cache-log" and not c.get("sweep")]
        self.assertIn("cache-replay-cached", [c["name"] for c in replays])
        planned = fast.case_manifest(catalog)["series"]
        # A perf lab report of a three-query log, one execution each (`--runs 1`), as the
        # family's pass files hold it: each query's own sample, and the report's sum of p50s.
        result = {"queries": [{"name": f"0000{i}", "p50_ms": v, "samples_ms": [v]}
                              for i, v in enumerate((0.25, 20.5, 0.25))],
                  "sum_p50_ms": 21.0}
        for case in replays:
            got = fast.samples(case, result)
            with self.subTest(case=case["name"]):
                self.assertEqual({s: got.get(s) for s in planned[case["name"]]}, {"_": [21.0]})

    def test_repeated_processes_each_give_their_sum(self):
        # Spec: repeated processes (`repeat`) pool their values per series, one a process
        # (fast.samples' docstring for its other metrics): two replays of 10 and 30 ms are both.
        case = next(c for c in cases.load() if c["name"] == "cache-replay-cached")
        runs = [{"queries": [{"name": "00000", "p50_ms": v, "samples_ms": [v]}], "sum_p50_ms": v} for v in (10.0, 30.0)]
        self.assertEqual(fast.samples(case, {**runs[-1], "_repeats": runs}), {"_": [10.0, 30.0]})


class OneRecord(unittest.TestCase):
    """Spec: a smoke's record is checked as a round checks each of its records (abba.py
    completeness(): every declared content check passing, every declared series at the sample
    floor), by one callable, abba.record_check(), on one record without a family's manifest or
    block schedule (the campaign's smoke contract, 11 Nov 2026: "1,000 unrelated one-sample
    series do not satisfy it")."""

    def record(self, samples: dict) -> dict:
        # cache-replay-cached's record as a pass file of the huge-pages family holds it: every
        # check the catalogue gives it passed in its one invocation, status ok.
        case = next(c for c in cases.load() if c["name"] == "cache-replay-cached")
        passed = [{"path": path, "expected": want, "got": want, "ok": True} for path, want in case["check"].items()]
        return {"case": "cache-replay-cached", "status": "ok", "expected_outcome": "ok", "notes": [],
                "checks": passed, "routes": [], "samples": samples,
                "observations": [{"identity": {"sweep": 0, "repeat": 0, "cache": "warm"}, "checks": passed,
                                  "samples": samples}]}

    def test_a_replay_split_per_query_fails_and_its_one_series_passes(self):
        import abba
        catalog = cases.load()
        split = self.record({f"{i:05d}": [0.02] for i in range(1000)})
        self.assertEqual(abba.record_check(catalog, split), ["cache-replay-cached: 0 samples of _, 1 required"])
        self.assertEqual(abba.record_check(catalog, self.record({"_": [245.6]})), [])

    def test_a_declared_outcome_counts_and_another_fails(self):
        # Spec: a case with a declared outcome is checked, not timed (release_gate.family_of); the
        # gate reads a run that ends at it as a known issue, not a failure (release_gate.gate()).
        import abba
        catalog = cases.load()
        case = next(c for c in catalog if c["name"] == "ctx-ore-9724")
        self.assertEqual(case.get("outcome"), "unsupported")
        record = {"case": "ctx-ore-9724", "status": "unsupported", "expected_outcome": "unsupported", "notes": [],
                  "checks": [], "routes": [], "samples": {}}
        self.assertEqual(abba.record_check(catalog, record), [])
        self.assertEqual(abba.record_check(catalog, {**record, "status": "failed"}), ["ctx-ore-9724: failed"])

    def test_an_unproven_content_check_fails(self):
        import abba
        record = self.record({"_": [245.6]})
        record["observations"][0]["checks"] = [c for c in record["checks"] if c["path"] != "cache.hits"]
        self.assertEqual(abba.record_check(cases.load(), record),
                         ["cache-replay-cached: no passing result for its content check cache.hits"])


if __name__ == "__main__":
    unittest.main()
