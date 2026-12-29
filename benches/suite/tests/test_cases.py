"""The case registry (benches/cases/, suitekit/cases.py): the repository's cases validate, and
each kind of mistake a group's author can make is caught.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

import isolation  # noqa: E402
from suitekit import cases, workloads  # noqa: E402

READS = ("benches/CATALOG.md", "benches/cases/core.toml", "benches/cases/sparql.toml", "benches/datasets.toml",
         "benches/fast/fast.py", "benches/hosts.toml", "benches/suite/suitekit/*",
         "benches/suite/systems.toml", "benches/suite/workloads.toml")

SUITE = HERE.parent


def registry(name):
    with open(SUITE / name, "rb") as f:
        return tomllib.load(f)


class Repository(unittest.TestCase):
    def test_every_case_of_every_group_validates(self):
        frozen = {d["file"] for d in registry("../datasets.toml")["dataset"]}
        found = cases.load()
        self.assertGreater(len(found), 90)
        self.assertEqual(cases.problems(found, registry("systems.toml"), registry("workloads.toml"), frozen), [])
        self.assertEqual({c["group"] for c in found} >= {"core"}, True)

    def test_the_catalogue_table_is_the_generators_output(self):
        # CATALOG.md's case table is generated from the registry (fast.py table --write): a case
        # added or changed without regenerating it leaves the one catalogue wrong. The repository's
        # table: no caller's NRESE_FAMILY (cases.load would add that family's cases).
        made = subprocess.run([sys.executable, "-B", str(SUITE.parent / "fast" / "fast.py"), "table"],
                              capture_output=True, encoding="utf-8", check=True, timeout=120,
                              env=isolation.environment(PYTHONIOENCODING="utf-8")).stdout
        catalog = (SUITE.parent / "CATALOG.md").read_text(encoding="utf-8")
        start, end = "<!-- fast-cases:start (fast.py table --write) -->", "<!-- fast-cases:end -->"
        committed = catalog[catalog.index(start) + len(start):catalog.index(end)]
        self.assertEqual(committed.strip(), made.strip(), "run: python benches/fast/fast.py table --write")

    def test_a_generated_file_s_ending_is_its_format_s(self):
        """Spec: a bulk load takes a file's format from its ending, so a generated file has its own."""
        for kind, ending in (("entities", ".nt"), ("turtle", ".ttl"), ("entities-turtle", ".ttl"), ("social4", ".nq")):
            self.assertEqual(Path(workloads.fast_data_name(f"{kind} entities=1")).suffix, ending, kind)


class Mistakes(unittest.TestCase):
    SYSTEMS = {"nrese": {}, "jena": {}, "oxigraph": {}, "virtuoso": {}}
    GOOD = {"name": "c", "area": "query", "what": "w", "semantics": "none", "data": "volume:x.nt",
            "metric": "sum_p50_ms", "cap_gb": 4, "systems": ["jena:plain", "oxigraph:plain"], "check": {"q.a.rows": 1},
            "pinned": "the generator writes one",
            "expect": {"answers": ["jena", "oxigraph"]}, "home_turf": "jena", "levels": ["full"]}

    def problems(self, **changes):
        case = {**self.GOOD, **changes}
        return cases.problems([{k: v for k, v in case.items() if v is not None}], self.SYSTEMS,
                              {"bsbm": {}}, {"x.nt"})

    def test_a_good_case_has_no_problem(self):
        self.assertEqual(self.problems(), [])
        self.assertEqual(self.problems(absent={"main": "supported inference"}), [])
        self.assertEqual(self.problems(tool="classify-el", phases=["read", "normalise", "wall"]), [])
        self.assertEqual(self.problems(tool="classify-horn", phases=["read", "owl", "write"]), [])
        self.assertEqual(self.problems(fresh_scratch=True), [])

    def test_an_emptied_page_cache_needs_a_warm_first_process(self):
        """A case's first process runs its setup, so it meets the cache warm: a page_cache with
        cold or store-cold starts with warm, or a warm process would carry an emptied mode's name."""
        self.assertEqual(self.problems(page_cache=["warm", "cold", "store-cold"]), [])
        for modes in (["store-cold"], ["cold", "warm"], ["store-cold", "warm"]):
            self.assertTrue(any("starts with warm" in p for p in self.problems(page_cache=modes)), modes)

    def test_no_time_stands_without_a_checked_answer_or_the_words(self):
        """README.md, "Answers before time": a case checks its answer, or says `timed_only` and why, or ends as a known
        issue and has no time."""
        why = "it parses and runs nothing"
        for changes in ({"check": None, "timed_only": why}, {"check": {}, "timed_only": why},
                        {"check": None, "outcome": "memory-limit", "known": "it doesn't spill"}):
            with self.subTest(changes=changes):
                self.assertEqual(self.problems(**changes), [])
        for changes, words in (({"check": None}, "no `check` of its answer"), ({"check": {}}, "no `check` of its answer"),
                               # The suite's run compares with the references; a run of NRESE alone compares with nobody.
                               ({"check": None, "expect": {"answers": ["jena"]}}, "no `check` of its answer"),
                               ({"check": None, "route": {"q.a.operators": "has Scan"}}, "no `check` of its answer"),
                               ({"check": None, "timed_only": " "}, "timed_only: why"),
                               ({"timed_only": why}, "timed_only beside a `check`")):
            with self.subTest(changes=changes):
                found = self.problems(**changes)
                self.assertTrue(any(words in p for p in found), found)

    def test_a_bare_number_says_where_it_comes_from(self):
        """README.md `pinned`: a number or digest typed into the catalogue names its source; the generator's own answer,
        a bound and a word need none."""
        for check in ({"q.a.rows": 4}, {"q.a.value": "4"}, {"q.a.rows": 0}, {"log.answers": "c3e2c661d1f71079"},
                      {"q.a.rows": "expect.a", "q.b.rows": 4}):
            for pinned in (None, " "):
                with self.subTest(check=check, pinned=pinned):
                    found = self.problems(check=check, pinned=pinned)
                    self.assertTrue(any("pinned: where the number" in p for p in found), found)
        for check in ({"q.a.rows": "expect.a"}, {"recall": ">= 0.9"}, {"answer": "consistent"}, {"closure.equal": "true"}):
            with self.subTest(check=check):
                self.assertEqual(self.problems(check=check, pinned=None), [])

    def test_each_mistake_is_named(self):
        for changes, words in [
            ({"cap_gb": None}, "missing cap_gb"),
            ({"colour": "red"}, "unknown key 'colour'"),
            ({"area": "misc"}, "area 'misc'"),
            ({"systems": ["stardust:plain"]}, "comparator 'stardust'"),
            ({"systems": ["jena:magic"]}, "semantics 'magic'"),
            ({"expect": {"answers": ["nrese"]}}, "never NRESE"),
            ({"expect": {"answers": ["virtuoso"]}}, "one of the case's comparators"),
            ({"data": "volume:y.nt"}, "frozen dataset"),
            ({"outcome": "memory-limit"}, "names its issue in `known`"),
            ({"workload": "watdiv"}, "workload 'watdiv'"),
            ({"home_turf": "rdfox"}, "home_turf 'rdfox'"),
            ({"levels": ["nightly"]}, "levels"),
            # Decided on 11 Nov (IB1347, 1a): a baseline (base or main) and the capability it lacks.
            ({"absent": {"cand": "supported inference"}}, "absent: a baseline (base, main) and the capability"),
            ({"absent": {"main": ""}}, "absent: a baseline (base, main) and the capability"),
            # A case declares only phases its classifier tool prints (README.md, what the tool can resolve).
            ({"phases": ["read"]}, "phases: only a classifier tool's case"),
            ({"tool": "classify-el", "phases": ["read", "parse"]}, "phases: a non-empty list of what classify-el prints"),
            ({"tool": "classify-el", "phases": []}, "phases: a non-empty list of what classify-el prints"),
            # A phase left out still counts in the whole process (nothing
            # unobserved after the drop).
            ({"tool": "classify-el", "phases": ["read", "normalise", "saturate", "assemble", "write"]},
             "phases: leaving out prepare, it declares wall"),
            # README.md `fresh_scratch`: true or left out; a setup's store would be gone for every
            # process after the first.
            ({"fresh_scratch": "yes"}, "fresh_scratch is true or left out"),
            ({"fresh_scratch": True, "setup": ["--store", "{scratch}/store"]}, "never beside a setup"),
        ]:
            with self.subTest(changes=changes):
                found = self.problems(**changes)
                self.assertTrue(any(words in p for p in found), found)

    def test_names_are_unique_across_the_group_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            for group in ("a", "b"):
                (Path(tmp) / f"{group}.toml").write_text('[[case]]\nname = "same"\n', encoding="utf-8")
            with self.assertRaises(ValueError):
                cases.load(Path(tmp))


if __name__ == "__main__":
    unittest.main()
