"""The answer recorder (suitekit/answers.py) on the cases of the answer replay of 10 October
2026: a COUNT typed xsd:int by one system, one deviating system among agreeing ones, an
unordered LIMIT, ordered and unordered answers, blank nodes, missing captures and an
adjudicated count; and the host registry (suitekit/hosts.py).

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import contextlib
import hashlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import isolation

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from suitekit import answers, hosts  # noqa: E402

READS = ("benches/hosts.toml", "benches/oracle/compare.py", "benches/sparql/same_answers.py",
         "benches/suite/fixtures/answer-levels.json", "benches/suite/suitekit/*")

XSD = "http://www.w3.org/2001/XMLSchema#"


def lit(value, datatype=None) -> dict:
    return {"type": "literal", "value": str(value)} | ({"datatype": XSD + datatype} if datatype else {})


def iri(name) -> dict:
    return {"type": "uri", "value": f"http://example.org/{name}"}


def select(variables, *rows) -> str:
    return json.dumps({"head": {"vars": variables},
                       "results": {"bindings": [dict(zip(variables, row)) for row in rows]}})


def parse(*args) -> answers.Answer:
    return answers.parse(select(*args))


FIXTURES = Path(__file__).resolve().parent.parent / "fixtures" / "answer-levels.json"


class Levels(unittest.TestCase):
    """The answer contract's shared cases (fixtures/answer-levels.json, the one set every
    comparator passes): R16 check-a2's q02/q13 witnesses and its 1/3 counterexample, the COUNT
    datatype, decimal division with and without its exact oracle, the known-value route."""

    def test_every_case_of_the_contract(self):
        cases = json.loads(FIXTURES.read_text(encoding="utf-8"))
        wrong = []
        for case in cases["compare"]:
            order, limit = answers.order_of(case["query"])
            got = answers.compare(answers.parse(json.dumps(case["answer"])), answers.parse(json.dumps(case["reference"])),
                                  order, limit, ops=answers.operators(case["query"]),
                                  oracle=answers.oracle_of(case["oracle"]) if "oracle" in case else None)
            expected = case["expected"]
            note = expected.get("note")
            if (got["verdict"], got["level"]) != (expected["verdict"], expected["level"]) \
                    or (note is not None and (note not in got["note"] if note else got["note"])):
                wrong.append(f"{case['name']}: {got['verdict']}/{got['level']} ({got['note']!r})")
        for case in cases["known"]:
            got = answers.same_value(case["term"], case["known"])
            if got != case["expected"]:
                wrong.append(f"{case['name']}: {got}")
        self.assertEqual(wrong, [], "SPEC answer contract (rule.owl-rs-answer-comparison)")


class QueryNames(unittest.TestCase):
    def test_a_recorded_query_file_is_its_results_item(self):
        """answers.json records a query by its file, the results by the file's stem (the driver's
        item): answers.query_id turns the one into the other, without a directory, one `.rq`
        and nothing else (PR #56: geographica2's `…_1_1.0` lost its `.0`;
        `q1.rq.rq` lost both)."""
        dotted = "00-Synthetic_Selection_Intersects_1_1.0"
        self.assertEqual([answers.query_id(n) for n in (f"queries/{dotted}.rq", "queries\\q1.rq.rq", "q1.rq")],
                         [dotted, "q1.rq", "q1"], "SPEC the item is the query file's stem")


class OracleCompare(unittest.TestCase):
    """benches/oracle/compare.py (NRESE against Jena on the differential tests' queries) compares
    terms through the contract: its own integer folding and 18-digit decimal truncation agreed
    where the contract says cross-type and decimal division without an oracle."""

    def test_the_differential_comparison_classifies_as_the_contract_does(self):
        spec_ = importlib.util.spec_from_file_location(
            "oracle_compare", Path(__file__).resolve().parents[2] / "oracle" / "compare.py")
        oracle_compare = importlib.util.module_from_spec(spec_)
        spec_.loader.exec_module(oracle_compare)
        x = "http://www.w3.org/2001/XMLSchema#"
        cases = {  # name: (query, NRESE's rows, Jena's rows)
            "q1": ("SELECT ?n WHERE { ?s <http://e/p> ?n }", f'"7"^^<{x}int>', f'"7"^^<{x}integer>'),
            "q2": ("SELECT ?g (AVG(?a) AS ?m) WHERE { ?s <http://e/g> ?g ; <http://e/a> ?a } GROUP BY ?g",
                   f'<http://e/1896>\t"26.186885245901639344"^^<{x}decimal>',
                   f'<http://e/1896>\t"26.186885245901639344262295"^^<{x}decimal>'),
            "q3": ("SELECT ?n WHERE { ?s <http://e/p> ?n }", f'"7"^^<{x}integer>', f'"8"^^<{x}integer>'),
            # An AVG over doubles is compared by value; two decimal AVGs that can't
            # both be one quotient at their own digits are no division to leave to an oracle.
            "q4": ("SELECT ?g (AVG(?w) AS ?m) WHERE { ?s <http://e/g> ?g ; <http://e/w> ?w } GROUP BY ?g",
                   f'<http://e/1896>\t"3.25E0"^^<{x}double>', f'<http://e/1896>\t"2.25E0"^^<{x}double>'),
            "q5": ("SELECT ?g (AVG(?a) AS ?m) WHERE { ?s <http://e/g> ?g ; <http://e/a> ?a } GROUP BY ?g",
                   f'<http://e/1896>\t"3.25"^^<{x}decimal>', f'<http://e/1896>\t"2.25"^^<{x}decimal>'),
        }
        with tempfile.TemporaryDirectory() as tmp:
            where = Path(tmp) / "dump" / "suite" / "case"
            where.mkdir(parents=True)
            for name, (query, nrese, jena) in cases.items():
                header = "?g\t?m" if "\t" in nrese else "?n"
                (where / f"{name}.rq").write_text(query + "\n", encoding="utf-8")
                (where / f"{name}.nrese").write_text(f"{header}\n{nrese}\n", encoding="utf-8")
                (where / f"{name}.jena").write_text(f"{header}\n{jena}\n", encoding="utf-8")
            report = Path(tmp) / "report.md"
            with patch("sys.stdout"):
                code = oracle_compare.main([str(Path(tmp) / "dump"), "--report", str(report)])
            text = report.read_text(encoding="utf-8")
        self.assertEqual(code, 1, "q3's different value stays unexplained")
        self.assertIn("**cross-type** (1)", text, "SPEC answer contract: an xsd:int for an xsd:integer isn't agreement")
        self.assertIn("**division** (1)", text, "SPEC answer contract: no 18-digit truncation qualifies a division")
        unexplained = text.split("## Unexplained")[1]
        self.assertEqual([q for q in ("q3", "q4", "q5") if f"suite/case/{q}" not in unexplained], [],
                         "SPEC answer contract: a different value is unexplained, a division's result too")

    def test_every_shared_case_an_oracle_doesnt_decide(self):
        """PR #56: equal rows counted as an agreement before the contract saw them, so a COUNT
        in xsd:int agreed. Every shared case without an exact oracle (which this comparison has
        none of) goes through it: its agreements, deviations, divisions and differences are the
        contract's."""
        spec_ = importlib.util.spec_from_file_location(
            "oracle_compare", Path(__file__).resolve().parents[2] / "oracle" / "compare.py")
        oracle_compare = importlib.util.module_from_spec(spec_)
        spec_.loader.exec_module(oracle_compare)

        def nt(term: dict) -> str:
            if term["type"] == "uri":
                return f"<{term['value']}>"
            if term["type"] == "bnode":
                return f"_:{term['value']}"
            if "xml:lang" in term:
                return f'"{term["value"]}"@{term["xml:lang"]}'
            return f'"{term["value"]}"^^<{term["datatype"]}>' if term.get("datatype") else f'"{term["value"]}"'

        bucket = {"ok": "agree", "deviates": "cross-type", "integer-type": "cross-type", "unqualified": "division", "wrong": "a difference"}
        wrong = []
        for case in json.loads(FIXTURES.read_text(encoding="utf-8"))["compare"]:
            if "oracle" in case:
                continue
            names = case["answer"]["head"]["vars"]
            rows = lambda answer: "\n".join("\t".join(nt(b[v]) for v in names) for b in answer["results"]["bindings"])
            with tempfile.TemporaryDirectory() as tmp:
                where = Path(tmp) / "dump" / "suite" / "case"
                where.mkdir(parents=True)
                header = "\t".join(f"?{v}" for v in names)
                (where / "q1.rq").write_text(case["query"] + "\n", encoding="utf-8")
                (where / "q1.nrese").write_text(f"{header}\n{rows(case['answer'])}\n", encoding="utf-8")
                (where / "q1.jena").write_text(f"{header}\n{rows(case['reference'])}\n", encoding="utf-8")
                report = Path(tmp) / "report.md"
                with patch("sys.stdout"):
                    oracle_compare.main([str(Path(tmp) / "dump"), "--report", str(report)])
                text = report.read_text(encoding="utf-8")
            got = next((b for b in ("cross-type", "division", "blank-nodes") if f"**{b}** (1)" in text), None) \
                or ("agree" if "1 agree" in text.split("## Explained")[0] else "a difference")
            if got != bucket[case["expected"]["verdict"]]:
                wrong.append(f"{case['name']}: {got}")
        self.assertEqual(wrong, [], "SPEC answer contract: the oracle's verdicts are the contract's")


class SameAnswers(unittest.TestCase):
    """benches/sparql/same_answers.py (two runs' answers, system by system) compares through the
    contract with each query's operators: without them two conformant lengths of
    one AVG read as a wrong answer. Operators a run didn't record (answers.json from before T8)
    are unknown, not absent: such a difference stays undecided."""

    def test_two_runs_compare_with_the_querys_operators(self):
        spec_ = importlib.util.spec_from_file_location(
            "same_answers", Path(__file__).resolve().parents[2] / "sparql" / "same_answers.py")
        same_answers = importlib.util.module_from_spec(spec_)
        spec_.loader.exec_module(same_answers)
        item = ["w", "t", "none", "q13.rq"]
        records = {"recorded": ({"items": [{"item": item, "operators": {"avg": "division"}}]}, "unqualified"),
                   "not recorded": ({"items": [{"item": item}]}, "unqualified"),
                   "no items": ({}, "unqualified"),
                   "recorded as none": ({"items": [{"item": item, "operators": {}}]}, "wrong")}
        got = {}
        for name, (record, _) in records.items():
            with tempfile.TemporaryDirectory() as tmp:
                runs = []
                for side, avg in (("a", "26.186885245901639344"), ("b", "26.186885245901639344262295")):
                    run = Path(tmp) / side
                    run.mkdir()
                    body = select(["games", "avg"], [iri("1896"), lit(avg, "decimal")])
                    (run / "q13.json").write_text(body, encoding="utf-8")
                    (run / "answers.json").write_text(json.dumps(record | {
                        "captures": [{"item": item, "system": "nrese", "cache": "off", "run": 1, "path": "q13.json",
                                      "sha256": hashlib.sha256(body.encode()).hexdigest()}]}), encoding="utf-8")
                    runs.append(str(run))
                with patch("sys.stdout", new_callable=io.StringIO) as out:
                    same_answers.main(["same_answers.py", *runs])
            line = next(l for l in out.getvalue().splitlines() if "q13.rq" in l)
            got[name] = line.split("q13.rq: ")[1].split()[0]
        self.assertEqual(got, {name: verdict for name, (_, verdict) in records.items()},
                         "SPEC answer contract: an AVG without its oracle is undecided, also where the operators "
                         "are unknown; known to have none, the decimals are data and differ")


class Compare(unittest.TestCase):
    def test_an_int_count_is_timed_names_its_type_and_is_no_reference(self):
        reference = parse(["n"], [lit(300, "integer")])
        qlever = parse(["n"], [lit(300, "int")])
        verdict = answers.compare(qlever, reference, ops=answers.operators("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }"))
        self.assertEqual((verdict["verdict"], verdict["strict_match"], verdict["note"]), ("integer-type", False, "xsd:int for xsd:integer"))
        self.assertEqual([answers.timed(v) for v in ("integer-type", "deviates")], [True, False])
        # Its COUNT makes it no reference; two references that differ only in an integer's type agree.
        for asked, expected in (("(COUNT(*) AS ?n)", {"qlever": "integer-type", "jena": "reference", "nrese": "ok"}),
                                ("?n", {"qlever": "integer-type", "jena": "ok", "nrese": "ok"})):
            with self.subTest(asked), tempfile.TemporaryDirectory() as tmp:
                query, recorder = Path(tmp) / "q.rq", answers.Recorder(Path(tmp), "jena,qlever")
                query.write_text(f"SELECT {asked} {{ ?s ?p ?n }}", encoding="utf-8")
                for system, kind in (("qlever", "int"), ("jena", "integer"), ("nrese", "integer")):
                    recorder.capture(lambda url, data, timeout, kind=kind: (200, select(["n"], [lit(300, kind)])), "http://x",
                                     ("w", "t", "none", "q.rq"), system, "off", 1, query, Path(tmp), 10)
                self.assertEqual({v["system"]: v["verdict"] for v in recorder.verdicts()}, expected)

    def test_only_an_answer_s_int_or_long_is_converted_canonical_and_in_range(self):
        """The reference stands as it is written, and nothing else is the same integer."""
        for mine, theirs, verdict in (
                ([("7", "int")], [("7", "integer")], "integer-type"), ([("0", "long")], [("0", "integer")], "integer-type"),
                ([("-2147483648", "int")], [("-2147483648", "integer")], "integer-type"),
                ([("9223372036854775807", "long")], [("9223372036854775807", "integer")], "integer-type"),
                ([("7", "int"), ("8", "int")], [("8", "integer"), ("+7", "integer")], "integer-type"),
                ([("7", "int"), ("7", "int")], [("7", "int"), ("7", "integer")], "deviates"),  # one of two distinct rows, twice
                ([("7", "int"), ("8", "long")], [("7", "long"), ("8", "int")], "deviates"),
                ([("7", "integer")], [("7", "int")], "deviates"), ([("7", "int")], [("7.0", "integer")], "deviates"),
                ([("300", "unsignedByte")], [("300", "integer")], "deviates"), ([("-1", "nonNegativeInteger")], [("-1", "integer")], "deviates"),
                ([("3000000000", "int")], [("3000000000", "integer")], "deviates"), ([("2147483648", "int")], [("2147483648", "integer")], "deviates"),
                ([("9223372036854775808", "long")], [("9223372036854775808", "integer")], "deviates"),
                ([("+7", "int")], [("7", "integer")], "deviates"), ([("007", "int")], [("7", "integer")], "deviates"),
                ([("-0", "int")], [("0", "integer")], "deviates"), ([("7.0", "int")], [("7", "integer")], "deviates"),
                ([("7", "short")], [("7", "integer")], "deviates"), ([("7", "int")], [("8", "integer")], "wrong")):
            answer, reference = (parse(["n"], *([lit(*term)] for term in side)) for side in (mine, theirs))
            for order in ("bag", "sequence", "limit") if len(mine) == 1 else ("bag", "limit"):
                with self.subTest(mine=mine, theirs=theirs, order=order):
                    got = answers.compare(answer, reference, order, len(theirs), reference, {})
                    self.assertEqual(got["verdict"], verdict)
                    self.assertEqual(got["note"] == f"xsd:{mine[0][1]} for xsd:integer", verdict == "integer-type")
            if len(mine) == 1 and theirs[0][1] == "integer" and theirs[0][0] != "7.0":  # the same against a known value
                with self.subTest(mine=mine, known=theirs[0][0]):
                    self.assertEqual(answers.same_value(lit(*mine[0]), theirs[0][0]),
                                     {"integer-type": "integer-type", "deviates": "cross-type", "wrong": None}[verdict])

    def recorded(self, query, references, known=None, **captures):
        """The verdicts of a query of which each system gave these answers, one a run: `(answer, its unlimited answer)`."""
        with tempfile.TemporaryDirectory() as tmp:
            path, recorder, item = Path(tmp) / "q.rq", answers.Recorder(Path(tmp), references), ("w", "t", "none", "q.rq")
            path.write_text(query, encoding="utf-8")
            recorder.check(item, known)
            for system, runs in captures.items():
                for n, (limited, whole) in enumerate(runs, start=1):
                    recorder.capture(lambda url, data, timeout, limited=limited, whole=whole: (200, limited if "LIMIT" in data["query"] else whole),
                                     "http://x", item, system, "off", n, path, Path(tmp), 10)
            return {v["system"]: v for v in recorder.verdicts()}

    def test_one_wrong_capture_is_never_hidden_by_a_good_one(self):
        one = lambda value, kind: (None, select(["n"], [lit(value, kind)]))
        ask = (None, json.dumps({"head": {}, "boolean": True}))
        for known in (None, {"value": 7}):
            for mine, verdict in (([one(7, "int"), ask], "wrong"), ([ask, one(7, "int")], "wrong"), ([one(7, "int"), one(8, "integer")], "wrong"),
                                  ([one(7, "int"), one("7.0", "decimal")], "deviates"), ([one(7, "integer"), one(7, "int")], "integer-type")):
                with self.subTest(known=known, mine=mine):
                    found = self.recorded("SELECT (COUNT(*) AS ?n) { ?s ?p ?o }", "jena", known, qlever=mine, jena=[one(7, "integer")])
                    self.assertEqual(found["qlever"]["verdict"], verdict)

    def test_a_count_of_another_type_in_the_unlimited_pool_makes_no_reference(self):
        rows = lambda *kinds: select(["n", "s"], *([lit(n, kind), iri(n)] for n, kind in enumerate(kinds, start=1)))
        good = (rows("integer"), rows("integer", "integer"))
        found = self.recorded("SELECT ?s (COUNT(*) AS ?n) { ?s ?p ?o } GROUP BY ?s LIMIT 1", "qlever,jena",
                              qlever=[(rows("integer"), rows("integer", "int"))], jena=[good], nrese=[good])
        self.assertEqual({v["reference"] for v in found.values()}, {"jena"})

    def test_values_compare_within_one_datatype(self):
        integer = parse(["n"], [lit(1, "integer")])
        self.assertEqual(answers.compare(parse(["n"], [lit("01", "integer")]), integer)["level"], "value")
        self.assertEqual(answers.compare(parse(["n"], [lit("1.0", "decimal")]), integer)["verdict"], "deviates")
        self.assertEqual(answers.compare(parse(["n"], [lit("1.0E0", "double")]), integer)["verdict"], "deviates")
        self.assertEqual(answers.compare(parse(["n"], [lit(2, "int")]), integer)["verdict"], "wrong")
        self.assertTrue(answers.compare(parse(["s"], [lit("a", "string")]), parse(["s"], [lit("a")]))["value_match"])

    def test_the_operators_of_a_query(self):
        query = ('SELECT ?g (COUNT(DISTINCT ?a) AS ?n) (AVG(?age) AS ?avg) (?x / 2 AS ?half) (STR(<http://a/b>) AS ?s)'
                 ' WHERE { ?a <http://e/g> ?g }')
        self.assertEqual(answers.operators(query), {"n": "count", "avg": "division", "half": "division"})
        # Only a COUNT's own result must be xsd:integer.
        self.assertEqual(answers.operators("SELECT (COUNT(*) / 2 AS ?half) (COUNT(?x) + 1 AS ?m) WHERE { }"),
                         {"half": "division"}, "SPEC answer contract: a COUNT divided is a division")

    def test_a_bag_ignores_order_a_sequence_does_not(self):
        a, b = [iri("a")], [iri("b")]
        self.assertTrue(answers.compare(parse(["x"], b, a), parse(["x"], a, b))["strict_match"])
        verdict = answers.compare(parse(["x"], b, a), parse(["x"], a, b), "sequence")
        self.assertEqual(verdict["verdict"], "wrong")
        self.assertIn("another order", verdict["note"])

    def test_an_unordered_limit_accepts_any_legal_subset(self):
        full = parse(["x"], [iri("a")], [iri("b")], [iri("c")])
        reference = parse(["x"], [iri("a")], [iri("b")])
        legal = answers.compare(parse(["x"], [iri("b")], [iri("c")]), reference, "limit", 2, full)
        self.assertEqual(legal["verdict"], "ok")
        foreign = answers.compare(parse(["x"], [iri("a")], [iri("d")]), reference, "limit", 2, full)
        self.assertEqual(foreign["verdict"], "wrong")
        short = answers.compare(parse(["x"], [iri("a")]), reference, "limit", 2, full)
        self.assertEqual(short["verdict"], "wrong")
        self.assertEqual(answers.compare(reference, reference, "limit", 2, None)["verdict"], "incomplete")

    def test_blank_nodes_are_left_to_adjudication(self):
        blank = parse(["x"], [{"type": "bnode", "value": "b0"}])
        self.assertEqual(answers.compare(blank, blank)["verdict"], "unqualified")

    def test_ask(self):
        yes, no = answers.parse('{"boolean": true}'), answers.parse('{"boolean": false}')
        self.assertTrue(answers.compare(yes, yes)["strict_match"])
        self.assertEqual(answers.compare(no, yes)["verdict"], "wrong")
        with self.assertRaises(ValueError):
            answers.parse('{"boolean": "true"}')

    def test_the_order_of_a_query(self):
        self.assertEqual(answers.order_of("SELECT * { ?s ?p ?o } ORDER BY ?s LIMIT 5"), ("sequence", None))
        self.assertEqual(answers.order_of("SELECT * { ?s ?p ?o }\nLIMIT 1000\n"), ("limit", 1000))
        self.assertEqual(answers.order_of("SELECT * { ?s ?p ?o } OFFSET 10 LIMIT 5"), ("limit", 5))
        self.assertEqual(answers.order_of("SELECT * { { SELECT ?s { ?s ?p ?o } LIMIT 5 } ?s ?q ?r }"), ("bag", None))
        self.assertEqual(answers.without_limit("SELECT * { ?s ?p ?o } LIMIT 5"), "SELECT * { ?s ?p ?o }\n")


class Recording(unittest.TestCase):
    def test_failed_measurement_is_retained_without_recapturing_or_expanding_limit(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            query = directory / "q.rq"
            text = "SELECT ?x { ?x ?p ?o } LIMIT 1"
            query.write_text(text, encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            item = ("w", "t", "none", query.name)
            post = Mock(return_value=(200, select(["x"], [iri("a")])))
            recorder.capture(post, "http://fixture", item, "jena", "off", 1, query, directory, 600,
                             prior_error="timeout after 600 s")
            post.assert_not_called()
            self.assertEqual(recorder.queries[item], hashlib.sha256(text.encode()).hexdigest())
            self.assertEqual(recorder.orders[item], ("limit", 1))
            self.assertEqual(len(recorder.captures), 1)
            self.assertEqual(recorder.captures[0].run, 1)
            self.assertFalse(recorder.captures[0].unlimited)
            self.assertIsNone(recorder.captures[0].sha256)
            again = answers.Recorder.load([recorder.write()])
            self.assertEqual(again.verdicts(), recorder.verdicts())
            verdict = again.verdicts()[0]
            self.assertEqual(verdict["verdict"], "incomplete")
            self.assertIn("timeout after 600 s", verdict["note"])

    def test_old_success_does_not_hide_a_failed_later_invocation(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            query = directory / "q.rq"
            query.write_text("SELECT ?x { ?x ?p ?o }", encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            item = ("w", "t", "none", query.name)
            post = Mock(return_value=(200, select(["x"], [iri("a")])))
            recorder.capture(post, "http://fixture", item, "jena", "off", 1, query, directory, 600)
            recorder.capture(post, "http://fixture", item, "jena", "off", 2, query, directory, 600,
                             prior_error="timeout")
            self.assertEqual(post.call_count, 1)
            self.assertEqual([c.run for c in recorder.captures], [1, 2])
            self.assertEqual(recorder.verdicts()[0]["verdict"], "incomplete")

    def test_driver_captures_successes_but_does_not_reexecute_failed_queries(self):
        from suitekit import driver
        from suitekit.workloads import Plan
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            queries = directory / "queries"
            queries.mkdir()
            for name in ("failed", "good", "good-too"):  # by file name `good-too.rq` comes first, by id `good`
                (queries / f"{name}.rq").write_text("SELECT ?x { ?x ?p ?o }", encoding="utf-8")
            suite = driver.Suite.__new__(driver.Suite)
            suite.args = SimpleNamespace(dry_run=False, query_runs=1, query_timeout_s=600, order="fixed")
            suite.answers = answers.Recorder(directory, "jena")
            suite.harness = lambda: "fixture-harness"
            suite.emit = Mock()
            mix = {"queries": [{"id": "failed", "error": "timeout after 600 s"},
                               *({"id": name, "rows": 1, "first_ms": 1, "latencies_ms": [1]} for name in ("good-too", "good"))]}
            suite.host_command = Mock(side_effect=lambda command, log:
                                      (directory / "queries-cache-off.json").write_text(json.dumps(mix)))
            post = Mock(return_value=(200, select(["x"], [iri("a")])))
            with patch.object(driver, "capped_post", post):
                suite.queries(SimpleNamespace(logs=directory), Plan("w", "t", queries=queries), "jena",
                              SimpleNamespace(answers_only=False), SimpleNamespace(query="http://fixture"),
                              {"regime": "none", "cache": "off"}, 1)
            self.assertEqual(post.call_count, 2)
            self.assertEqual(len(suite.answers.captures), 3)
            verdicts = {v["query"]: v for v in suite.answers.verdicts()}
            self.assertEqual(verdicts["failed.rq"]["verdict"], "incomplete")
            self.assertEqual((verdicts["good.rq"]["verdict"], verdicts["good-too.rq"]["verdict"]), ("reference", "reference"))
            self.assertTrue(any(call.kwargs.get("status") == "timeout" for call in suite.emit.call_args_list))

    def test_invalid_reports_are_preserved_and_never_launch_answer_recapture(self):
        from suitekit import driver
        from suitekit.workloads import Plan
        good = {"id": "q", "rows": 1, "first_ms": 1, "latencies_ms": [1]}
        for case, records in (("stale", [good]), ("missing", []), ("duplicate", [good, good]),
                              ("unfinished", [{**good, "latencies_ms": []}]), ("wrong-count", [good])):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                query_dir = directory / "queries"
                query_dir.mkdir()
                (query_dir / "q.rq").write_text("SELECT ?x { ?x ?p ?o }", encoding="utf-8")
                report = directory / "queries-cache-off.json"
                encoded = json.dumps({"queries": records})
                if case == "stale":
                    report.write_text(encoded, encoding="utf-8")
                suite = driver.Suite.__new__(driver.Suite)
                suite.args = SimpleNamespace(dry_run=False, query_runs=1, query_timeout_s=600, order="fixed")
                suite.answers = answers.Recorder(directory, "jena")
                suite.harness = lambda: "fixture-harness"
                suite.emit = Mock()
                suite.host_command = Mock(side_effect=lambda command, log: report.write_text(encoded, encoding="utf-8"))
                post = Mock(return_value=(200, select(["x"], [iri("a")])))
                with patch.object(driver, "capped_post", post):
                    suite.queries(SimpleNamespace(logs=directory),
                                  Plan("w", "t", queries=query_dir, expected={"q": 2},
                                       clients=(4,) if case != "wrong-count" else ()), "jena",
                                  SimpleNamespace(answers_only=False), SimpleNamespace(query="http://fixture"),
                                  {"regime": "none", "cache": "off"}, 1)
                self.assertEqual(post.call_count, int(case == "wrong-count"))
                self.assertEqual(suite.host_command.call_count, int(case != "stale"))
                self.assertEqual(report.read_text(encoding="utf-8"), encoded)
                self.assertEqual(len(suite.answers.captures), 1)
                if case == "wrong-count":
                    self.assertTrue(any(c.kwargs.get("status") == "wrong" for c in suite.emit.call_args_list))
                else:
                    self.assertEqual(suite.answers.verdicts()[0]["verdict"], "incomplete")

    def run_capture(self, bodies: dict[str, dict[str, str]], query: str, reference="jena", adjudicated=None,
                    expected=()) -> dict[str, dict]:
        """bodies: system -> query text -> response body; the verdict per system."""
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            path = directory / "q1.rq"
            path.write_text(query, encoding="utf-8")
            recorder = answers.Recorder(directory, reference, adjudicated)
            item = ("w", "t", "none", "q1.rq")
            for system in expected:
                recorder.expect(item, system)
            for system, by_text in bodies.items():
                def post(url, data, timeout, by_text=by_text):
                    body = by_text.get(data["query"].strip())
                    return (200, body) if body is not None else (500, "error")
                recorder.capture(post, "http://x", item, system, "off", 1, path, directory, 10)
            written = json.loads(recorder.write().read_text(encoding="utf-8"))
            return {v["system"]: v for v in written["verdicts"]}

    def test_one_deviating_system_does_not_disqualify_the_others(self):
        q = "SELECT ?n { ?s ?p ?n }"
        good, other = select(["n"], [lit(1, "integer")]), select(["n"], [lit(2, "integer")])
        verdicts = self.run_capture({"jena": {q: good}, "nrese": {q: good}, "qlever": {q: other}}, q)
        self.assertEqual(verdicts["nrese"]["verdict"], "ok")
        self.assertTrue(verdicts["nrese"]["strict_match"])
        self.assertEqual(verdicts["qlever"]["verdict"], "wrong")

    def test_the_reference_answers_the_query_without_its_limit_too(self):
        q, full = "SELECT ?x { ?x ?p ?o } LIMIT 2", "SELECT ?x { ?x ?p ?o }"
        rows = [[iri("a")], [iri("b")], [iri("c")]]
        bodies = {"jena": {q: select(["x"], *rows[:2]), full: select(["x"], *rows)},
                  "nrese": {q: select(["x"], *rows[1:])}}
        verdicts = self.run_capture(bodies, q)
        self.assertEqual(verdicts["nrese"]["verdict"], "ok")
        self.assertEqual(verdicts["nrese"]["order"], "limit")

    def test_missing_captures_and_a_failed_reference_are_incomplete(self):
        q = "SELECT ?x { ?x ?p ?o }"
        verdicts = self.run_capture({"jena": {}, "nrese": {q: select(["x"], [iri("a")])}}, q,
                                    expected=["jena", "nrese", "oxigraph"])
        self.assertEqual(verdicts["nrese"]["verdict"], "incomplete")
        self.assertEqual(verdicts["oxigraph"]["note"], "not captured")

    def test_a_reference_against_an_adjudicated_count_is_no_reference(self):
        q = "SELECT ?x { ?x ?p ?o }"
        one, two = select(["x"], [iri("a")]), select(["x"], [iri("a")], [iri("b")])
        verdicts = self.run_capture({"jena": {q: one}, "nrese": {q: one}, "qlever": {q: two}}, q,
                                    adjudicated={("w", "t", "q1"): "2"})
        # The count alone decides a differing count; an equal one leaves the bindings unchecked.
        self.assertEqual(verdicts["nrese"]["verdict"], "wrong")
        self.assertIn("known 2", verdicts["nrese"]["note"])
        self.assertEqual(verdicts["qlever"]["verdict"], "unqualified")

    def test_a_known_value_decides_where_no_reference_answered(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            query = directory / "count.rq"
            query.write_text("SELECT (COUNT(*) AS ?n) { ?a <http://example.org/follows>+ ?b }", encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            item = ("fast", "q-paths~plain", "none", "count.rq")
            recorder.check(item, {"value": "90000000000"})
            replies = {"jena": (0, ""), "nrese": (200, select(["n"], [lit(90000000000, "integer")])),
                       "qlever": (200, select(["n"], [lit(89999999999, "int")]))}
            for system, reply in replies.items():
                recorder.capture(lambda url, data, timeout, reply=reply: reply, "http://x", item, system, "off", 1,
                                 query, directory, 0)
            verdicts = {v["system"]: v for v in recorder.verdicts()}
            self.assertEqual(verdicts["nrese"]["verdict"], "ok")
            self.assertEqual(verdicts["qlever"]["verdict"], "wrong")
            group = recorder.groups()[0]
            self.assertEqual((group["verdict"], group["wrong"], group["incomplete"]), ("wrong", ["qlever"], ["jena"]))
            self.assertEqual(group["reference"], "known answer")

    def test_the_next_reference_stands_in_and_confirms(self):
        q = "SELECT ?x { ?x ?p ?o }"
        good, bad = select(["x"], [iri("a")]), select(["x"], [iri("b")])
        # Jena timed out: Oxigraph is the reference, Virtuoso confirms it.
        verdicts = self.run_capture({"jena": {}, "oxigraph": {q: good}, "virtuoso": {q: good},
                                     "nrese": {q: good}, "qlever": {q: bad}}, q, reference="jena,oxigraph,virtuoso")
        self.assertEqual(verdicts["nrese"]["reference"], "oxigraph")
        self.assertEqual(verdicts["nrese"]["verdict"], "ok")
        self.assertEqual(verdicts["oxigraph"]["verdict"], "ok")
        self.assertIn("virtuoso", verdicts["oxigraph"]["note"])
        self.assertEqual(verdicts["qlever"]["verdict"], "wrong")
        self.assertEqual(verdicts["jena"]["verdict"], "incomplete")

    def test_disagreeing_references_leave_the_group_to_adjudication(self):
        q = "SELECT ?x { ?x ?p ?o }"
        a, b = select(["x"], [iri("a")]), select(["x"], [iri("b")])
        verdicts = self.run_capture({"jena": {q: a}, "oxigraph": {q: b}, "nrese": {q: a}}, q, reference="jena,oxigraph")
        self.assertEqual(verdicts["nrese"]["verdict"], "unqualified")
        self.assertIn("disagree", verdicts["nrese"]["note"])

    def test_an_unconfirmed_reference_is_only_the_reference(self):
        q = "SELECT ?x { ?x ?p ?o }"
        a = select(["x"], [iri("a")])
        verdicts = self.run_capture({"jena": {q: a}, "nrese": {q: a}}, q)
        self.assertEqual(verdicts["jena"]["verdict"], "reference")
        self.assertEqual(verdicts["nrese"]["verdict"], "ok")

    def test_the_recorder_holds_no_parsed_answer(self):
        """The answers stay on disk: none is held parsed after its capture, nor after the run's
        classification (an LUBM 100 run held each one, about 0.9 GiB a system, cache mode and
        repetition for one query, and was killed)."""
        import gc

        def alive() -> int:
            return sum(isinstance(o, answers.Answer) for o in gc.get_objects())
        q = "SELECT ?x { ?x ?p ?o }"
        good, other = select(["x"], [iri("a")]), select(["x"], [iri("b")])
        before = alive()
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            path = directory / "q1.rq"
            path.write_text(q, encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            item = ("w", "t", "none", "q1.rq")
            for run in (1, 2):
                for system, body in (("jena", good), ("nrese", good), ("qlever", other)):
                    recorder.capture(lambda url, data, timeout, body=body: (200, body), "http://x", item, system,
                                     "off", run, path, directory, 10)
            self.assertEqual(alive(), before)
            verdicts = {v["system"]: v["verdict"] for v in recorder.verdicts()}
            self.assertEqual(alive(), before)
        self.assertEqual(verdicts, {"jena": "reference", "nrese": "ok", "qlever": "wrong"})

    def test_an_answer_past_the_cap_is_unchecked_and_never_counts_as_checked(self):
        """An answer past NRESE_ANSWER_CAP_MB was given but not compared: `unchecked`, not
        `incomplete` (no answer). Like `incomplete` it never lets a time count as checked: not
        timed, named in its group, the group's verdict (the receipts: test_receipts)."""
        q = "SELECT ?x { ?x ?p ?o }"
        over = "an answer past the recorder's cap of 64 MiB (NRESE_ANSWER_CAP_MB): not compared"
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            path = directory / "q1.rq"
            path.write_text(q, encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            item = ("w", "t", "none", "q1.rq")
            for system, reply in (("jena", (200, select(["x"], [iri("a")]))), ("nrese", (-1, over))):
                recorder.capture(lambda url, data, timeout, reply=reply: reply, "http://x", item, system, "off", 1,
                                 path, directory, 10)
            verdicts = recorder.verdicts()
            again = answers.Recorder.load([recorder.write()]).verdicts()
        self.assertEqual(again, verdicts)
        nrese = next(v for v in verdicts if v["system"] == "nrese")
        self.assertEqual(nrese["verdict"], "unchecked")
        self.assertIn("64 MiB", nrese["note"])
        read = answers.TimingVerdicts(verdicts).of("w", "t", "none", "q1", "nrese")
        self.assertEqual(read, "unchecked")
        self.assertFalse(answers.timed(read))
        group = recorder.groups(verdicts)[0]
        self.assertEqual((group["verdict"], group["unchecked"]), ("unchecked", ["nrese"]))
        self.assertIn("unchecked: nrese", answers.table([group]))

    def record(self, directory: Path, query: str, replies: dict, reference="jena") -> answers.Recorder:
        """replies: (system, run) -> {query text: (code, body)}; captured in that order."""
        path = directory / "q1.rq"
        path.write_text(query, encoding="utf-8")
        recorder = answers.Recorder(directory, reference)
        for (system, run), by_text in replies.items():
            def post(url, data, timeout, by_text=by_text):
                return by_text.get(data["query"].strip(), (500, "error"))
            recorder.capture(post, "http://x", ("w", "t", "none", "q1.rq"), system, "off", run, path, directory, 10)
        return recorder

    def test_a_replayed_capture_whose_file_is_gone_fails_even_if_an_equal_one_was_compared(self):
        """A capture is an answer only while its file can be read as one: a byte-identical
        capture compared before doesn't stand in for it."""
        q = "SELECT ?x { ?x ?p ?o }"
        one = (200, select(["x"], [iri("a")]))
        for gone, expected in ((("nrese", 2), {"jena": "reference", "nrese": "incomplete"}),
                               (("jena", 2), {"jena": "incomplete", "nrese": "incomplete"})):
            with self.subTest(gone=gone), tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                recorder = self.record(directory, q, {(s, r): {q: one} for s in ("jena", "nrese") for r in (1, 2)})
                written = recorder.write()
                capture = next(c for c in recorder.captures if (c.system, c.run) == gone)
                Path(capture.path).unlink()
                verdicts = {v["system"]: v["verdict"] for v in answers.Recorder.load([written]).verdicts()}
                self.assertEqual(verdicts, expected)

    def test_a_reference_whose_first_limit_capture_failed_is_no_reference(self):
        """A reference's unordered LIMIT query timed out in its first repetition, its pool and
        its second answered: no reference, not a crash."""
        q, full = "SELECT ?x { ?x ?p ?o } LIMIT 1", "SELECT ?x { ?x ?p ?o }"
        with tempfile.TemporaryDirectory() as tmp:
            recorder = self.record(Path(tmp), q, {
                ("jena", 1): {q: (0, ""), full: (200, select(["x"], [iri("a")]))},
                ("jena", 2): {q: (200, select(["x"], [iri("a")]))}})
            self.assertEqual(recorder.verdicts()[0]["verdict"], "incomplete")

    def test_equal_limit_captures_are_each_checked_against_the_pool(self):
        """Two byte-identical captures of a LIMIT query are still each a legal subset of the
        reference's pool: equal to each other proves nothing about the
        pool."""
        q, full = "SELECT ?x { ?x ?p ?o } LIMIT 1", "SELECT ?x { ?x ?p ?o }"
        limited = (200, select(["x"], [iri("z")]))
        with tempfile.TemporaryDirectory() as tmp:
            recorder = self.record(Path(tmp), q, {("jena", 1): {q: limited, full: (200, select(["x"], [iri("a")]))},
                                                  ("jena", 2): {q: limited}})
            verdict = recorder.verdicts()[0]
        self.assertEqual(verdict["verdict"], "incomplete")
        self.assertIn("differ", verdict["note"])

    def test_a_comparison_reused_for_an_equal_answer_carries_nothing_of_its_capture(self):
        """Byte-identical answers (equal SHA-256) compare alike, so one comparison may serve
        both; each system's verdict is still the one it gets alone, never another capture's
        system, cache mode or repetition."""
        q = "SELECT ?x { ?x ?p ?o }"
        good, theirs = select(["x"], [iri("a")]), select(["x"], [iri("a")], [iri("b")])
        together = self.run_capture({"jena": {q: good}, "nrese": {q: theirs}, "qlever": {q: theirs}}, q)
        alone = self.run_capture({"jena": {q: good}, "qlever": {q: theirs}}, q)
        self.assertEqual(together["qlever"], alone["qlever"])
        self.assertEqual(together["nrese"], {**alone["qlever"], "system": "nrese"})


class Groups(unittest.TestCase):
    def test_a_query_repeated_on_the_same_data_is_one_group_whose_verdict_names_whose(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            query = directory / "person.rq"
            query.write_text("SELECT ?a { ?p <http://example.org/age> ?a }", encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            rows = {"jena": [lit(30, "integer")], "nrese": [lit(30, "integer")], "qlever": [lit(30, "int")],
                    "virtuoso": [lit(31, "integer")]}
            for tier in ("clients-lookups~plain", "clients-sweep~plain"):
                item = ("fast", tier, "none", "person.rq")
                for system, row in rows.items():
                    recorder.expect(item, system, ("/data/social.nt",))
                    recorder.capture(lambda url, data, timeout, row=row: (200, select(["a"], row)), "http://x",
                                     item, system, "off", 1, query, directory, 10)
                recorder.skip(item, "rdfox", "needs RDFox.lic", data=("/data/social.nt",))
            groups = recorder.groups()
            self.assertEqual(len(groups), 1)
            group = groups[0]
            self.assertEqual(len(group["items"]), 2)
            self.assertEqual(group["verdict"], "wrong")
            self.assertEqual(group["wrong"], ["virtuoso"])
            self.assertEqual(group["unsupported"], ["rdfox"])
            # The same integer in another integer type: named, timed, no fault (the answer contract).
            self.assertEqual((group["deviates"], group["systems"]["qlever"]["verdict"]), ([], "integer-type"))
            self.assertIn("qlever: xsd:int for xsd:integer", answers.table(groups))

    def test_captures_read_back_classify_the_same(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            query = directory / "q.rq"
            query.write_text("SELECT ?x { ?x ?p ?o } LIMIT 1", encoding="utf-8")
            recorder = answers.Recorder(directory, "jena,oxigraph")
            item = ("w", "t", "none", "q.rq")
            pool = select(["x"], [iri("a")], [iri("b")])
            bodies = {"jena": [select(["x"], [iri("a")]), pool], "oxigraph": [select(["x"], [iri("b")]), pool],
                      "nrese": [select(["x"], [iri("b")])]}
            for system, replies in bodies.items():
                logs = directory / system
                logs.mkdir()
                queue = list(replies)
                recorder.capture(lambda url, data, timeout, queue=queue: (200, queue.pop(0)), "http://x",
                                 item, system, "off", 1, query, logs, 10)
            written = recorder.write()
            again = answers.Recorder.load([written])
            self.assertEqual(again.verdicts(), recorder.verdicts())
            self.assertEqual({v["system"]: v["verdict"] for v in again.verdicts()},
                             {"jena": "ok", "oxigraph": "ok", "nrese": "ok"})

    def test_a_timeout_is_incomplete_an_unsupported_feature_unsupported(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            query = directory / "q.rq"
            query.write_text("SELECT ?x { ?x ?p ?o }", encoding="utf-8")
            recorder = answers.Recorder(directory, "jena")
            item = ("w", "t", "none", "q.rq")
            replies = {"jena": (200, select(["x"], [iri("a")])), "oxigraph": (0, ""),
                       "qlever": (400, "Feature not supported: SERVICE")}
            for system, reply in replies.items():
                recorder.capture(lambda url, data, timeout, reply=reply: reply, "http://x", item, system, "off", 1,
                                 query, directory, 0)
            verdicts = {v["system"]: v for v in recorder.verdicts()}
            self.assertEqual(verdicts["oxigraph"]["verdict"], "incomplete")
            self.assertIn("timeout", verdicts["oxigraph"]["note"])
            self.assertEqual(verdicts["qlever"]["verdict"], "unsupported")


class FastAnswers(unittest.TestCase):
    def test_a_cases_checks_are_known_answers_under_its_own_semantics(self):
        from suitekit.workloads import fast_answers
        case = {"semantics": "none", "check": {"q.count.value": "90000000000", "q.reach.value": "expect.people",
                                               "q.names.rows": 4, "recall": ">= 0.9", "q.x.operators": "has wcoj"}}
        with tempfile.TemporaryDirectory() as tmp:
            expect = Path(tmp) / "expect.json"
            expect.write_text('{"people": 300000}', encoding="utf-8")
            known = fast_answers(case, "plain", {"FAST_EXPECT": str(expect)})
        self.assertEqual(known, {"count": {"value": "90000000000"}, "reach": {"value": 300000}, "names": {"rows": 4}})
        self.assertNotIn("reach", fast_answers(case, "plain", {}))
        self.assertEqual(fast_answers({**case, "semantics": "owl2-rl"}, "plain", {}), {})
        self.assertIn("count", fast_answers({**case, "semantics": "owl2-rl"}, "closure", {}))

    def test_what_nrese_s_rules_reach_is_no_known_answer_for_a_system_with_rules_of_its_own(self):
        """OWL-Horst and OWL 2 QL are names under which systems read different axioms: LUBM's students are 99,566, NRESE's
        rules of either name reach 75,547, and a system that finds more is right. W3C's tables fix OWL 2 RL's answers."""
        from suitekit.workloads import fast_answers
        case = {"check": {"q.q06.rows": 75547}}
        for semantics, known in (("owl-horst", {}), ("owl2-ql", {}), ("owl2-rl", {"q06": {"rows": 75547}})):
            with self.subTest(semantics):
                self.assertEqual(fast_answers({**case, "semantics": semantics}, semantics, {}), known)
                # NRESE's own closure holds what NRESE derived: there the counts are the answer.
                self.assertEqual(fast_answers({**case, "semantics": semantics}, "closure", {}), {"q06": {"rows": 75547}})


class Hosts(unittest.TestCase):
    REGISTRY = {
        "assets": {"root": "/assets"},
        "inputs": {"ore": {"path": "ore/files", "env": "NRESE_ORE_DIR"}},
        "host": {"shared-a": {"hostname": "box-7", "ssh": "Shared-A", "has": ["docker", "java"], "assets": True},
                 "timed-a": {"hostname": "Timed-A", "has": [], "assets": True},
                 "dev-a": {"has": [], "assets": False}},
    }

    def test_a_host_is_found_by_its_name(self):
        self.assertEqual(hosts.current(self.REGISTRY, "box-7")[0], "shared-a")
        self.assertEqual(hosts.current(self.REGISTRY, "timed-a.local")[0], "timed-a")
        self.assertIsNone(hosts.current(self.REGISTRY, "laptop"))

    def test_inputs_come_from_the_variable_else_the_assets(self):
        self.assertEqual(hosts.input_path("ore", self.REGISTRY, "box-7", {}), Path("/assets/ore/files"))
        self.assertEqual(hosts.input_path("ore", self.REGISTRY, "box-7", {"NRESE_ORE_DIR": "/x"}), Path("/x"))
        self.assertIsNone(hosts.input_path("ore", self.REGISTRY, "dev-a", {}))
        self.assertIsNone(hosts.input_path("ore", self.REGISTRY, "laptop", {}))

    def test_a_host_without_docker_is_refused_an_unknown_one_is_not(self):
        self.assertEqual(hosts.lacking(["docker"], self.REGISTRY, "Timed-A"), ["docker"])
        self.assertEqual(hosts.lacking(["docker"], self.REGISTRY, "box-7"), [])
        self.assertEqual(hosts.lacking(["docker"], self.REGISTRY, "laptop"), [])

    def test_a_missing_image_resolves_to_its_verified_preserved_alias(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "images.json").write_text(json.dumps({"images": [
                {"original_tags": ["nrese-bench/dl-reference:latest"], "loaded_id": "sha256:aa",
                 "preserved_tag": "nrese-preserved/dl-reference:win-aa"}]}), encoding="utf-8")
            registry = {**self.REGISTRY, "assets": {"root": tmp, "images": "images.json"}}
            local = {"nrese-preserved/dl-reference:win-aa": "sha256:aa"}
            self.assertEqual(hosts.image("nrese-bench/dl-reference", registry, "box-7", local.get),
                             "nrese-preserved/dl-reference:win-aa")
            # The tag itself when Docker has it; the tag when the alias's ID isn't the verified one.
            self.assertEqual(hosts.image("nrese-bench/dl-reference", registry, "box-7",
                                         {"nrese-bench/dl-reference": "sha256:bb"}.get), "nrese-bench/dl-reference")
            self.assertEqual(hosts.image("nrese-bench/dl-reference", registry, "box-7",
                                         {"nrese-preserved/dl-reference:win-aa": "sha256:cc"}.get),
                             "nrese-bench/dl-reference")
            self.assertEqual(hosts.image("nrese-bench/dl-reference", registry, "dev-a", local.get),
                             "nrese-bench/dl-reference")

    def test_volumes_come_from_the_registry_or_their_variable(self):
        registry = {"volumes": {"fast": {"name": "nrese-fast-data", "env": "NRESE_FAST_VOLUME"}}}
        self.assertEqual(hosts.volume("fast", registry, {}), "nrese-fast-data")
        self.assertEqual(hosts.volume("fast", registry, {"NRESE_FAST_VOLUME": "mine"}), "mine")
        self.assertEqual(hosts.volume("data", environ={}), "nrese-bench-data")

    def test_a_hosts_configuration_is_the_one_in_force_when_a_run_started(self):
        registry = {"host": {"timed-a": {"hostname": "Timed-A", "config": [
            {"since": "2026-10-12T13:00", "governor": "performance"}, {"since": "2026-10-09", "governor": "powersave"}]}}}
        self.assertEqual(hosts.configuration("timed-a", "2026-10-12T12:14:30", registry)["governor"], "powersave")
        self.assertEqual(hosts.configuration("timed-a", "2026-10-12T13:00:00+02:00", registry)["governor"], "performance")
        self.assertIsNone(hosts.configuration("timed-a", "2026-10-01", registry))
        self.assertEqual(hosts.run_identity({"host": "Timed-A"}, "2026-10-12T10:51:30", registry),
                         {"host": "timed-a", "config": "2026-10-09", "governor": None})
        self.assertEqual(hosts.run_identity({"host": "laptop"}, "2026-10-12", registry)["config"], "-")

    # The private overlay (benches/hosts.toml's header): NRESE_BENCH_PRIVATE names a folder whose
    # hosts.toml is merged over the public one, table by table, a key in both taking the overlay's value.
    PUBLIC = ('[inputs]\nore = { env = "NRESE_ORE_DIR", what = "ORE 2015" }\n'
              '[volumes]\nfast = { name = "nrese-fast-data", env = "NRESE_FAST_VOLUME", what = "the fast data" }\n'
              'data = { name = "nrese-bench-data", env = "NRESE_BENCH_VOLUME" }\n')
    OVERLAY = ('[assets]\nroot = "/assets"\n[inputs]\nore = { path = "ore/files" }\n'
               '[volumes]\nfast = { name = "private-fast" }\n'
               '[host.timed-a]\nhostname = "Timed-A"\nassets = true\nhas = []\n'
               '[[host.timed-a.config]]\nsince = "2026-10-12T13:00"\ngovernor = "performance"\n')

    def fixture(self) -> tuple[Path, Path]:
        """A public hosts.toml and an overlay folder holding its own, each the test's own."""
        tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (tmp / "overlay").mkdir()
        (tmp / "hosts.toml").write_text(self.PUBLIC, encoding="utf-8")
        (tmp / "overlay" / "hosts.toml").write_text(self.OVERLAY, encoding="utf-8")
        return tmp / "hosts.toml", tmp / "overlay"

    def test_without_an_overlay_the_repository_registry_registers_no_host(self):
        # Spec: benches/hosts.toml holds what holds on any machine; without the overlay
        # current() is None, configuration() None, input_path() the variable or None.
        with patch.dict("os.environ", {"NRESE_BENCH_PRIVATE": ""}):
            registry = hosts.load()
        self.assertNotIn("host", registry)
        self.assertNotIn("assets", registry)
        for kind, entry in registry["inputs"].items():
            self.assertNotIn("path", entry, f"inputs.{kind}: a path belongs to the overlay")
        self.assertIsNone(hosts.current(registry, "Timed-A"))
        self.assertIsNone(hosts.configuration("timed-a", "2026-10-12", registry))
        self.assertIsNone(hosts.input_path("ore", registry, "Timed-A", {}))
        self.assertEqual(hosts.input_path("ore", registry, "Timed-A", {"NRESE_ORE_DIR": "/x"}), Path("/x"))

    def test_the_overlay_named_by_its_variable_registers_its_hosts(self):
        public, overlay = self.fixture()
        with patch.dict("os.environ", {"NRESE_BENCH_PRIVATE": str(overlay)}):
            registry = hosts.load(public)
        found = hosts.current(registry, "Timed-A")
        self.assertEqual(found and found[0], "timed-a")
        self.assertEqual(hosts.configuration("timed-a", "2026-10-12T14:00", registry)["governor"], "performance")
        self.assertEqual(hosts.input_path("ore", registry, "Timed-A", {}), Path("/assets/ore/files"))
        self.assertEqual(hosts.input_path("ore", registry, "Timed-A", {"NRESE_ORE_DIR": "/x"}), Path("/x"))
        with patch.dict("os.environ", {"NRESE_BENCH_PRIVATE": ""}):
            self.assertIsNone(hosts.current(hosts.load(public), "Timed-A"), "unset, the overlay isn't read")

    def test_a_key_in_both_takes_the_overlays_value_and_the_rest_of_its_table_stays(self):
        public, overlay = self.fixture()
        with patch.dict("os.environ", {"NRESE_BENCH_PRIVATE": str(overlay)}):
            registry = hosts.load(public)
        self.assertEqual(hosts.volume("fast", registry, {}), "private-fast")
        self.assertEqual(hosts.volume("fast", registry, {"NRESE_FAST_VOLUME": "mine"}), "mine")
        self.assertEqual(registry["volumes"]["fast"]["what"], "the fast data")
        self.assertEqual(hosts.volume("data", registry, {}), "nrese-bench-data")

    def test_a_variable_naming_no_overlay_is_an_error(self):
        public, overlay = self.fixture()
        with patch.dict("os.environ", {"NRESE_BENCH_PRIVATE": str(overlay / "missing")}), \
                self.assertRaises(FileNotFoundError):
            hosts.load(public)


def git(where: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(where), *args], capture_output=True, text=True, check=True,
                          timeout=60).stdout.strip()


class Overlay(unittest.TestCase):
    """A fleet job reads the private overlay on its host (benches/hosts.toml's header; the lead's
    decision of 21 Nov 2026: the fleet stages one git input, so the job carries the overlay's
    hosts.toml and its commit in its environment, written on the machine that has the overlay; a
    run's identity records which overlay it read, so compare never sets side by side runs whose
    hosts came from two overlays)."""

    def setUp(self):
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.repo = self.tmp / "inputs"
        isolation.overlay_repo(self.repo, "# the private hosts\n" + isolation.OVERLAY_HOSTS)

    def test_on_its_host_a_job_reads_the_hosts_of_the_overlay_its_writer_had(self):
        # Spec: the writer, with the overlay folder, puts its committed hosts.toml (no comment
        # lines) and commit into the job's environment; on the host, with that environment and
        # nothing else of the overlay, the registry registers the overlay's host.
        overlay = hosts.overlay_env({"NRESE_BENCH_PRIVATE": str(self.repo / "overlay")})
        job = hosts.overlay_job({"env": {"A": "1"}, "inputs": [{"name": "checkout"}]}, overlay)
        self.assertEqual(job["inputs"], [{"name": "checkout"}], "the checkout alone, as it was")
        self.assertEqual(job["env"]["A"], "1")
        self.assertEqual(job["env"]["NRESE_BENCH_HOSTS"], isolation.OVERLAY_HOSTS)
        self.assertEqual(job["env"]["NRESE_BENCH_FLOORS"], "")
        found = hosts.current(hosts.load(hosts.HOSTS, job["env"]), "timed-host")
        self.assertEqual(found and found[0], "timed-host")
        self.assertEqual(hosts.overlay_identity(job["env"]),
                         hosts.overlay_identity({"NRESE_BENCH_PRIVATE": str(self.repo / "overlay")}))
        with self.assertRaises(ValueError):  # one overlay at a time
            hosts.load(hosts.HOSTS, {**job["env"], "NRESE_BENCH_PRIVATE": str(self.repo / "overlay")})
        with self.assertRaises(SystemExit):  # no overlay on the writing machine: no job
            hosts.overlay_env({"BENCH_INPUTS_GIT": str(self.tmp / "missing")})

    def test_a_run_records_the_overlays_tree_and_two_overlays_dont_compare(self):
        from suitekit import compare, manifest
        with patch.dict("os.environ", {"NRESE_BENCH_PRIVATE": str(self.repo / "overlay")}, clear=True):
            recorded = manifest.machine("process").get("overlay")
        self.assertRegex(recorded, r"^sha256:[0-9a-f]{64}$")
        a = hosts.run_identity({"host": "h", "overlay": recorded}, "2026-11-21", {})
        b = hosts.run_identity({"host": "h", "overlay": "sha256:" + "1" * 64}, "2026-11-21", {})
        with contextlib.redirect_stdout(io.StringIO()) as said:
            self.assertEqual(compare.host_check([a], [b], allow=False), 2, "refused")
            self.assertIsNone(compare.host_check([a], [dict(a)], allow=False), "one overlay compares")
        self.assertIn("different private overlays", said.getvalue())


if __name__ == "__main__":
    unittest.main()
