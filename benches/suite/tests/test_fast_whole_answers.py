"""What a case can check beyond a query's row count: a replayed log's answers in one digest
(`log.answers`), a query's whole answer (`answers.NAME`), and its rows in any order (`bag.NAME`),
benches/cases/README.md "Paths"; and the recall of a vector case, read from the same written answers.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import hashlib
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/fast"))

import fast  # noqa: E402
from suitekit import cases  # noqa: E402

READS = ("benches/cases/core.toml", "benches/cases/sparql.toml", "benches/competitors/queries/",
         "benches/datasets.toml", "benches/fast/compete.py", "benches/fast/fast.py", "benches/fast/queries/",
         "benches/fast/release_gate.py", "benches/fast/updates/", "benches/hosts.toml", "benches/reasoning/queries/lubm/",
         "benches/reasoning/queries/owl2bench/", "benches/suite/suitekit/*")


def digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()[:16]


def measured(case: dict, queries: list[dict], files: dict[str, str] | None = None, stale: dict[str, str] | None = None,
             routes: bool = True, expect: dict | None = None) -> tuple[dict, list[str]]:
    """The case measured by a perf lab that reports `queries` and, where it is asked for whole
    answers (`--results`), writes `files`; `stale`: answers an earlier run left there. The record,
    and the commands it was run with."""
    commands = []
    with tempfile.TemporaryDirectory() as directory:
        scratch = Path(directory)
        answers = scratch / "results" / case["name"]
        answers.mkdir(parents=True)
        for name, text in (stale or {}).items():
            (answers / f"{name}.out").write_bytes(text.encode())

        def container(name, cap_gb, command, *args, **kwargs):
            commands.append(command[-1])
            if "--results" in command[-1]:
                for query, text in (files or {}).items():
                    (answers / f"{query}.out").write_bytes(text.encode())
            (scratch / f"{case['name']}.json").write_text(json.dumps({"sum_p50_ms": 1.0, "queries": queries}))
            return 0, "", "", 1

        with patch.object(fast, "SCRATCH", scratch), patch.object(fast, "container", container), \
                patch.dict(fast.OPTIONS, routes=routes):
            return fast.measure(case, case["name"], 1, expect or {}, {}, "none"), commands


REFUSAL = "SPARQL evaluation error: query memory budget exceeded: 2990 MiB in use, 128 MiB more requested, limit 3072 MiB"
CASE = {"name": "whole", "data": "none", "args": [], "metric": "sum_p50_ms", "cap_gb": 4, "semantics": "none"}


class ReplayedLog(unittest.TestCase):
    """Spec: a replayed log is right when every entry has its rows and, where it answers one row,
    its value: one entry wrong or failed makes the run fail, and checking it runs nothing more."""

    LOG = [{"name": "00000", "rows": 2, "p50_ms": 1.0, "samples_ms": [1.0]},
           {"name": "00001", "rows": 1, "p50_ms": 1.0, "samples_ms": [1.0], "value": "7"}]
    RIGHT = digest("00000\t2\t\n00001\t1\t7\n")

    def status(self, queries, **options):
        case = {**CASE, "queries": "@cache-log", "check": {"log.answers": self.RIGHT}}
        return measured(case, queries, **options)

    def test_every_entry_s_rows_and_value_count(self):
        self.assertEqual(self.status(self.LOG)[0]["status"], "ok")
        for what, entry in (("rows", {**self.LOG[0], "rows": 3}), ("value", {**self.LOG[1], "value": "8"})):
            with self.subTest(what):
                log = [entry if q["name"] == entry["name"] else q for q in self.LOG]
                self.assertEqual(self.status(log)[0]["status"], "wrong")
        self.assertEqual(self.status(self.LOG[:1])[0]["status"], "wrong")  # an entry that never ran

    def test_a_failed_entry_is_no_right_answer(self):
        self.assertEqual(self.status([self.LOG[0], {"name": "00001", "error": "timeout after 120 s"}])[0]["status"],
                         "wrong")

    def test_an_entry_refused_at_its_memory_limit_is_no_wrong_answer(self):
        # As for any query (fast.py QUERY_MEMORY_LIMIT): no answer to judge, and the run still fails.
        record = self.status([self.LOG[0], {"name": "00001", "error": REFUSAL}])[0]
        self.assertEqual(record["status"], "query-memory-limit")
        self.assertEqual([c["ok"] for c in record["checks"]], [None])

    def test_it_asks_the_perf_lab_for_nothing_more(self):
        self.assertNotIn("--results", self.status(self.LOG)[1][0])

    def test_without_routes_it_is_unchecked_not_wrong(self):
        # A perf lab without --routes reports no values (README.md, `check`).
        record, _ = self.status([{k: v for k, v in q.items() if k != "value"} for q in self.LOG], routes=False)
        self.assertEqual([c["ok"] for c in record["checks"]], [None])


class WholeAnswer(unittest.TestCase):
    """Spec: `answers.NAME` is the query's whole serialised answer, in its order."""

    ANSWER = "?s\n100\n99\n"
    QUERIES = [{"name": "top", "rows": 2, "p50_ms": 1.0, "samples_ms": [1.0]}]

    def status(self, **options):
        case = {**CASE, "queries": "q-topk", "check": {"answers.top": digest(self.ANSWER)}}
        return measured(case, self.QUERIES, **options)[0]["status"]

    def test_the_rows_their_order_and_their_values_count(self):
        self.assertEqual(self.status(files={"top": self.ANSWER}), "ok")
        for what, text in (("order", "?s\n99\n100\n"), ("value", "?s\n100\n98\n"), ("rows", "?s\n100\n")):
            with self.subTest(what):
                self.assertEqual(self.status(files={"top": text}), "wrong")

    def test_a_query_refused_at_its_memory_limit_is_no_wrong_answer_and_hides_none(self):
        case = {**CASE, "queries": "q-topk", "check": {"answers.first": "0" * 16, "answers.top": digest(self.ANSWER)}}
        queries = [{"name": "first", "error": REFUSAL}, *self.QUERIES]
        for text, status in ((self.ANSWER, "query-memory-limit"), ("?s\n1\n", "wrong")):
            with self.subTest(status):
                self.assertEqual(measured(case, queries, files={"top": text})[0]["status"], status)

    def test_an_answer_an_earlier_run_left_is_not_this_run_s(self):
        self.assertEqual(self.status(files={}, stale={"top": self.ANSWER}), "wrong")

    def test_only_a_case_that_checks_whole_answers_has_them_written(self):
        # Writing an answer executes the query once more: never in a case that didn't ask for it.
        _, commands = measured({**CASE, "queries": "q-topk", "check": {"q.top.rows": 2}}, self.QUERIES)
        self.assertNotIn("--results", commands[0])

    def test_the_catalogue_s_whole_answers_are_of_queries_that_state_their_order(self):
        # Without ORDER BY any sequence of the rows is right, and a digest would call all but one wrong.
        checked = [(c["queries"], path.removeprefix("answers.")) for c in cases.load()
                   for path in c.get("check", {}) if path.startswith("answers.")]
        self.assertTrue(checked)
        for folder, name in checked:
            text = (ROOT / "benches/fast/queries" / folder / f"{name}.rq").read_text(encoding="utf-8")
            self.assertRegex(text, r"\bORDER BY\b", f"{folder}/{name}")


class RowsInAnyOrder(unittest.TestCase):
    """Spec: `bag.NAME` is the query's whole answer whatever the order of its rows: what a query
    without ORDER BY leaves open is never wrong, and any other difference is."""

    ANSWER = "?s\t?n\n<a>\t1\n<b>\t2\n<b>\t2\n"
    QUERIES = [{"name": "pairs@one", "rows": 3, "p50_ms": 1.0, "samples_ms": [1.0]}]
    CASE = {**CASE, "queries": "q-star",
            "check": {"bag.pairs@one": digest("?s\t?n\n" + "".join(sorted(ANSWER.splitlines(True)[1:])))}}

    def status(self, text: str) -> str:
        return measured(self.CASE, self.QUERIES, files={"pairs@one": text})[0]["status"]

    def test_only_the_order_of_the_rows_is_free(self):
        self.assertEqual(self.status(self.ANSWER), "ok")
        self.assertEqual(self.status("?s\t?n\n<b>\t2\n<a>\t1\n<b>\t2\n"), "ok")
        for what, text in (("a value", "?s\t?n\n<a>\t1\n<b>\t2\n<b>\t3\n"), ("how often", "?s\t?n\n<a>\t1\n<a>\t1\n<b>\t2\n"),
                           ("a row", "?s\t?n\n<a>\t1\n<b>\t2\n"), ("the variables", self.ANSWER.replace("?n", "?m")),
                           ("which row is the header", "<a>\t1\n?s\t?n\n<b>\t2\n<b>\t2\n")):
            with self.subTest(what):
                self.assertEqual(self.status(text), "wrong")

    def test_a_graph_has_no_header_whose_place_is_fixed(self):
        graph = ["<b> <p> <c> .\n", "<a> <p> <b> .\n", "<c> <p> <a> .\n"]
        case = {**self.CASE, "check": {"bag.pairs@one": digest("".join(sorted(graph)))}}
        for what, lines, status in (("as written", graph, "ok"), ("another first", graph[::-1], "ok"),
                                    ("one missing", graph[1:], "wrong"), ("one twice", graph + graph[:1], "wrong")):
            with self.subTest(what):
                files = {"pairs@one": "".join(lines)}
                self.assertEqual(measured(case, self.QUERIES, files=files)[0]["status"], status)

    def test_a_query_refused_at_its_memory_limit_is_no_wrong_answer(self):
        record = measured(self.CASE, [{"name": "pairs@one", "error": REFUSAL}])[0]
        self.assertEqual((record["status"], [c["ok"] for c in record["checks"]]), ("query-memory-limit", [None]))


class SeriesAfterCommits(unittest.TestCase):
    """Spec: a case that measures its queries again after commits (`--then-commits`) plans a series for
    every query in every state, as the perf lab names them: one that goes missing is missed."""

    def test_every_query_has_a_series_in_every_state(self):
        case = {**CASE, "queries": "q-star", "args": ["--then-commits", "/src/a/one.ru", "--runs", "3",
                                                      "--then-commits", "/src/a/edited.ru"]}
        self.assertEqual(fast.case_manifest([case])["series"]["whole"],
                         ["star-city", "star-count", "star-city@one", "star-count@one",
                          "star-city@edited", "star-count@edited"])


class TouchedPredicates(unittest.TestCase):
    """Spec: q-after-commits' groups are what their names say: a query named untouched reads no
    predicate its commits write, and one named touched reads at least one."""

    # What names no predicate in the plain way `predicates` reads: a full IRI or a path, and a variable
    # where a predicate stands (beside another variable, after `;`, or between two names).
    UNREADABLE = re.compile(r"[<>/|^!]|(?:\be:[a-z]+|\ba|\))[*+?]|\?\w+\s+\?\w|;\s*\?|\w\s+\?\w+\s+e:")
    # A predicate is followed by its object: a name, a variable or a literal.
    NAMED = re.compile(r"(?<![?\w])(?:e:([a-z]+)|(a))\s+(?=[?\"\d]|e:\w)")

    @classmethod
    def predicates(cls, text: str) -> set[str]:
        """The predicates of a query's or a commit's patterns; an error for one it can't read."""
        patterns = text.replace("PREFIX e: <http://example.org/fast/>", "").partition("{")[2]
        patterns = re.sub(r'"[^"]*"(\^\^<[^>]*>)?', '""', patterns)
        if form := cls.UNREADABLE.search(patterns):
            raise ValueError(f"{form.group()!r} in {text}")
        return {name or a for name, a in cls.NAMED.findall(patterns)}

    def test_the_groups_hold_by_predicate(self):
        case = next(c for c in cases.load() if c["name"] == "q-after-commits")
        files = [ROOT / a.removeprefix("/src/") for a in case["args"] if a.endswith(".ru")]
        read = lambda path: self.predicates(path.read_text(encoding="utf-8"))
        written = set().union(*map(read, files))
        self.assertEqual(written, {"author", "created", "score", "tag", "title"})
        groups = {"untouched": 0, "touched": 0}
        for path in sorted((ROOT / "benches/fast/queries/q-after-commits").glob("*.rq")):
            group = path.stem.split("-")[0]
            groups[group] += 1
            with self.subTest(path.stem):
                self.assertTrue(read(path))
                self.assertEqual(bool(read(path) & written), group == "touched")
        self.assertGreaterEqual(min(groups.values()), 2)

    def test_a_predicate_that_can_t_be_read_is_refused(self):
        for form in ("?u ?p ?o", "e:u7 ?p e:c7", "?u e:city ?c ; ?p ?o", "?p e:author/e:city ?c", "?p e:title|e:name ?x",
                     "?u ^e:author ?p", "?t e:broader+ ?b", "?t (e:broader)* ?b", "?p !e:title ?x",
                     "?p <http://example.org/fast/title> ?x"):
            with self.subTest(form), self.assertRaises(ValueError):
                self.predicates(f"SELECT * WHERE {{ ?u e:city ?c .\n{form} }}")


class VectorRecall(unittest.TestCase):
    """Spec: a vector case's recall is the share of the true nearest its own five queries found. A query
    without an answer leaves it unjudged: failed, the run is failed; refused at its memory limit, it
    is refused, never wrong; and an answer another run left is never taken for its own."""

    CASE = {**CASE, "name": "knn", "queries": "@vectors-exact", "check": {"recall": ">= 1.0"}}
    EXPECT = {f"nearest_{q}": [f"item{10 * q + i}" for i in range(10)] for q in range(5)}
    FILES = {f"knn-{q}": "?item\n" + "".join(f"<http://example.org/fast/item{10 * q + i}>\n" for i in range(10))
             for q in range(5)}

    def record(self, error: str | None = None, files: dict | None = None, stale: dict | None = None) -> dict:
        """The run whose fourth query gives `error` (None: all answer) and so writes nothing."""
        queries = [{"name": f"knn-{q}", "rows": 10, "p50_ms": 1.0, "samples_ms": [1.0]} for q in range(5)]
        written = dict(files or self.FILES)
        if error:
            queries[3] = {"name": "knn-3", "error": error}
            del written["knn-3"]
        return measured(self.CASE, queries, files=written, stale=stale, expect=self.EXPECT)[0]

    def test_the_recall_of_answered_queries_is_judged(self):
        record = self.record()
        self.assertEqual((record["status"], record["result"]["recall"]), ("ok", 1.0))
        missed = {**self.FILES, "knn-3": self.FILES["knn-3"].replace("item30>", "item99>")}
        record = self.record(files=missed)
        self.assertEqual((record["status"], record["result"]["recall"]), ("wrong", 0.98))

    def test_a_query_without_an_answer_leaves_the_recall_unjudged(self):
        for error, status in (("timeout after 120 s", "failed"), (REFUSAL, "query-memory-limit")):
            for stale in ({}, self.FILES):
                with self.subTest(status=status, old_answers=bool(stale)):
                    record = self.record(error=error, stale=stale)
                    self.assertEqual(record["status"], status)
                    self.assertEqual([c["ok"] for c in record["checks"]], [None])
                    self.assertTrue(any("knn-3" in note for note in record["notes"]), record["notes"])


class FirstReads(unittest.TestCase):
    """Spec: the first read after a commit answers from that commit. The commits add new people one by
    one and then remove them in the same order, so reads that lag by a commit throughout find fewer
    rows in the first half and as many more in the second: the case's check must see that."""

    @staticmethod
    def rows(lag: int, changes: int = 1000) -> tuple[int, int]:
        """The rows of all reads after the adding and after the removing commits, each answered from
        the state `lag` commits before its own (the generator's club 7: a founder, and new person i
        where i mod 50 is 7)."""
        joined = [i % 50 == 7 for i in range(changes)]
        held = [1]
        for change in [*(int(j) for j in joined), *(-int(j) for j in joined)]:
            held.append(held[-1] + change)
        seen = [held[max(0, n - lag)] for n in range(1, 2 * changes + 1)]
        return sum(seen[:changes]), sum(seen[changes:])

    def test_reads_that_lag_behind_their_commit_fail_the_case(self):
        catalog = {c["name"]: c for c in cases.load()}
        right = self.rows(0)
        expect = {"club7_read_after_adding": right[0], "club7_read_after_removing": right[1]}
        for name in ("commits-first-read-rdfs", "commits-first-read-rl", "dlmode-commits-first-read"):
            checks = {p: w for p, w in catalog[name]["check"].items() if p.startswith("first_reads.")}
            for lag in (0, 1, 2, 43, 100):
                adding, removing = self.rows(lag)
                result = {"first_reads": {"rows_after_adding": adding, "rows_after_removing": removing}}
                ok = [fast.check(p, w, result, expect, {})["ok"] for p, w in checks.items()]
                with self.subTest(case=name, lag=lag):
                    self.assertTrue(ok)
                    self.assertEqual(all(ok), lag == 0)


if __name__ == "__main__":
    unittest.main()
