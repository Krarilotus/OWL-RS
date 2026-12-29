"""What a case can check beyond a query's row count: a replayed log's answers in one digest
(`log.answers`), a query's whole answer (`answers.NAME`), and its rows in any order (`bag.NAME`),
benches/cases/README.md "Paths"; and the recall of a vector case, read from the same written answers.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/fast"))

import fast  # noqa: E402
from suitekit import cases, compare  # noqa: E402

READS = ("benches/breadth/vectors/knn_filtered.py", "benches/cases/core.toml", "benches/cases/sparql.toml", "benches/competitors/queries/",
         "benches/datasets.toml", "benches/fast/compete.py", "benches/fast/fast.py", "benches/fast/queries/",
         "benches/fast/release_gate.py", "benches/fast/updates/", "benches/hosts.toml", "benches/reasoning/queries/lubm/",
         "benches/reasoning/queries/owl2bench/", "benches/suite/suitekit/*")


def digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()[:16]


def measured(case: dict, queries: list[dict], files: dict[str, str] | None = None, stale: dict[str, str] | None = None,
             routes: bool = True, expect: dict | None = None, clears: bool = True) -> tuple[dict, list[str]]:
    """The case measured by a perf lab that reports `queries` and, where it is asked for whole
    answers (`--results`), writes `files`; `stale`: answers an earlier run left there. The files are the
    container's user's, as under Docker: the host's can't remove them, the container can unless `clears` is
    False. The record, and the commands it was run with."""
    commands = []
    unlink = Path.unlink
    with tempfile.TemporaryDirectory() as directory:
        scratch = Path(directory)
        answers = scratch / "results" / case["name"]
        answers.mkdir(parents=True)
        for name, text in (stale or {}).items():
            (answers / f"{name}.out").write_bytes(text.encode())

        def container(name, cap_gb, command, *args, **kwargs):
            commands.append(command[-1])
            if command[-1].startswith(f"rm -rf '/out/results/{case['name']}' && "):
                if not clears:
                    return 1, "", "rm: cannot remove", 1
                shutil.rmtree(answers)
                answers.mkdir()
            if "--results" in command[-1]:
                for query, text in (files or {}).items():
                    (answers / f"{query}.out").write_bytes(text.encode())
            (scratch / f"{case['name']}.json").write_text(json.dumps({"sum_p50_ms": 1.0, "queries": queries}))
            return 0, "", "", 1

        def owned(path, *args, **kwargs):
            if answers in path.parents:
                raise PermissionError(13, "Permission denied", str(path))
            return unlink(path, *args, **kwargs)

        with patch.object(fast, "SCRATCH", scratch), patch.object(fast, "container", container), \
                patch.dict(fast.OPTIONS, routes=routes), patch.object(Path, "unlink", owned):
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

    def test_a_second_run_reads_its_own_answers_and_one_that_can_t_clear_the_old_fails(self):
        for clears, status in ((True, "ok"), (False, "failed")):
            with self.subTest(clears=clears):
                self.assertEqual(self.status(files={"top": self.ANSWER}, stale={"top": self.ANSWER}, clears=clears), status)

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
    every query in every state, as the perf lab names them: one that goes missing is missed. With `--after-only` the
    perf lab leaves out the first measurement, so the plan does too: one it never prints would fail every gate."""

    def test_every_query_has_a_series_in_every_state(self):
        case = {**CASE, "queries": "q-star", "args": ["--then-commits", "/src/a/one.ru", "--runs", "3",
                                                      "--then-commits", "/src/a/edited.ru"]}
        self.assertEqual(fast.case_manifest([case])["series"]["whole"],
                         ["star-city", "star-count", "star-city@one", "star-count@one",
                          "star-city@edited", "star-count@edited"])
        case["args"].append("--after-only")
        self.assertEqual(fast.case_manifest([case])["series"]["whole"],
                         ["star-city@one", "star-count@one", "star-city@edited", "star-count@edited"])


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


@unittest.skipUnless(os.name == "posix", "the native runtime's shell")
class SpacesInNativePaths(unittest.TestCase):
    """Spec: natively a container path is the checkout's or the data folder's, and either can hold a space. The harness
    clears its own folders and files there, never what the first half of a split path names."""

    PERF_LAB = """#!/bin/sh
[ "$1" = generate ] && { echo data > "$3"; echo more > "$3.commits.ru"; echo '{"expect": {"n": 1}}'; exit 0; }
while [ $# -gt 0 ]; do case $1 in --json) json=$2;; --results) results=$2;; --store) store=$2;; esac; shift; done
[ -z "$results" ] && exit 0  # the setup's
[ ! -e "${store%/*}/old" ] || exit 4
mkdir -p "$results" && printf '?s\\n100\\n99\\n' > "$results/top.out"
echo '{"sum_p50_ms": 1.0, "queries": [{"name": "top", "rows": 2, "p50_ms": 1.0, "samples_ms": [1.0]}]}' > "$json"
"""

    @contextlib.contextmanager
    def host(self):
        """A native host whose checkout and data lie under `ROOT/my work`: its container paths. The commands run as they
        are, in a shell, from ROOT, all of it this test's own: split, a path is `ROOT/my`, a file that must stay, and
        one relative to ROOT."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            self.assertNotRegex(str(root), r"\s")  # else a split path could leave this test's folder
            dirs = {"/target": root / "target", "/out": root / "my work/out", "/fast": root / "my work/fast", "/src": ROOT}
            lab, beside = root / "target/release/examples/perf_lab", root / "my"
            for folder in (lab.parent, dirs["/out"], dirs["/fast"]):
                folder.mkdir(parents=True)
            lab.write_text(self.PERF_LAB)
            lab.chmod(0o755)
            beside.write_text("kept")

            def container(name, cap_gb, command, *args, **kwargs):
                done = subprocess.run([fast.native(c) for c in command], capture_output=True, text=True)
                return done.returncode, done.stdout, done.stderr, 1

            try:
                with contextlib.chdir(root), contextlib.redirect_stdout(io.StringIO()), \
                        patch.multiple(fast, SCRATCH=dirs["/out"], FAST_DATA=dirs["/fast"], FAST_LOCK=root / "lock", RUNTIME="native",
                                       container=container, native_dirs=lambda: dirs, fast_inputs=lambda: None):
                    yield dirs
            finally:
                self.assertTrue(beside.exists(), "a file beside the folders is gone")

    def test_a_case_s_answers_and_scratch(self):
        store = ["--store", "{scratch}/store"]
        for own in ({}, {"args": store, "fresh_scratch": True}, {"args": store, "setup": store}):
            with self.subTest(own=own), self.host() as dirs:
                old = dirs["/out"] / "results/whole/gone.out", Path(fast.native(f"{fast.VOLUME_SCRATCH}/whole/old"))
                for path in old:
                    path.parent.mkdir(parents=True)
                    path.write_text("old")
                case = {**CASE, "queries": "q-topk", "check": {"answers.top": digest(WholeAnswer.ANSWER)}, **own}
                record = fast.measure(case, "whole", 1, {}, {}, "none")
                self.assertEqual((record["status"], old[0].exists()), ("ok", False), record["notes"])

    def test_generated_data(self):
        with self.host() as dirs:
            self.assertEqual(fast.ensure_data("made x=1"), {"n": 1})
            name = Path(fast.data_file("made x=1")).name
            self.assertEqual(sorted(p.name for p in dirs["/fast"].iterdir()), [name, f"{name}.commits.ru", f"{name}.expect.json"])

    def test_files_joined_into_one(self):
        with self.host() as dirs:
            for n in "12":
                Path(fast.native(fast.data_file(f"made x={n}"))).write_text(f"{n}\n")
            spec = "concat:made x=1+made x=2"
            fast.ensure_data(spec)
            self.assertEqual(Path(fast.native(fast.data_file(spec))).read_text(), "1\n2\n")
            self.assertEqual(len(list(dirs["/fast"].iterdir())), 4)  # the two, theirs in one, and its sums

    def test_the_checkout_s_scratch(self):
        with self.host() as dirs:
            scratch = Path(fast.native(fast.VOLUME_SCRATCH))
            scratch.mkdir(parents=True)
            self.assertEqual(fast.clean(SimpleNamespace(build=False, data=False)), 0)
            self.assertEqual((scratch.exists(), dirs["/fast"].exists()), (False, True))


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

    def test_one_query_that_loses_its_answers_shows_beside_the_four_that_keep_theirs(self):
        # 46 of 50 pass the catalogue's share for all five; the one query found 6 of its 10.
        filtered = next(c for c in cases.load() if c["name"] == "vector-knn-filtered")
        case = {**self.CASE, "check": filtered["check"]}
        lines = self.FILES["knn-3"].splitlines(keepends=True)
        for lost, status in ((3, "ok"), (4, "wrong")):
            with self.subTest(lost=lost), patch.object(self, "CASE", case):
                record = self.record(files={**self.FILES, "knn-3": "".join(lines[:-lost])})
                self.assertEqual((record["status"], record["result"]["recall_worst"]), (status, (10 - lost) / 10))

    def test_a_query_without_an_answer_leaves_the_recall_unjudged(self):
        for error, status in (("timeout after 120 s", "failed"), (REFUSAL, "query-memory-limit")):
            for stale in ({}, self.FILES):
                with self.subTest(status=status, old_answers=bool(stale)):
                    record = self.record(error=error, stale=stale)
                    self.assertEqual(record["status"], status)
                    self.assertEqual([c["ok"] for c in record["checks"]], [None])
                    self.assertTrue(any("knn-3" in note for note in record["notes"]), record["notes"])


class RecallByHand(unittest.TestCase):
    """Spec: benches/breadth/vectors/knn_filtered.py gives the recall of this run's answers. The perf lab goes on
    past a query that failed and writes nothing for it, so an answer an earlier run left there is no answer."""

    def test_an_answer_an_earlier_run_left_is_not_read(self):
        spec = importlib.util.spec_from_file_location("knn_filtered", ROOT / "benches/breadth/vectors/knn_filtered.py")
        knn = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(knn)
        answered = 5

        def perf_lab(command, **kwargs):
            results, report = (Path(command[command.index(flag) + 1]) for flag in ("--results", "--json"))
            for q in range(answered):
                (results / f"knn-{q}.out").write_text(f"?item\n<http://example.org/fast/item{q}>\n")
            report.write_text(json.dumps({"queries": []}))

        with tempfile.TemporaryDirectory() as tmp, patch.object(knn.subprocess, "run", perf_lab), \
                contextlib.redirect_stdout(io.StringIO()):
            expect = Path(tmp) / "expect.json"
            expect.write_text(json.dumps({f"{k}_{q}": v for q in range(5) for k, v in (("query", "[1]"), ("nearest", [f"item{q}"]))}))
            with patch.object(sys, "argv", ["knn_filtered.py", "perf_lab", "data.nt", str(expect), str(Path(tmp) / "out")]):
                self.assertEqual(knn.main(), 0)
                answered = 4
                with self.assertRaises(FileNotFoundError):
                    knn.main()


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


class TimedOnly(unittest.TestCase):
    """Spec: a time whose answer nobody checks never stands without the words (benches/cases/README.md, "Answers before
    time"): the run's record says them, and why."""

    def test_the_record_of_a_case_without_a_check_says_so(self):
        case = next(c for c in cases.load() if c.get("queries") == "@parse")
        asked = {k: v for k, v in case.items() if k not in ("check", "timed_only")}
        for more, words in (({"timed_only": "it runs nothing"}, ["it runs nothing"]), ({}, ["it gives no reason"]),
                            ({"check": {"q.a.rows": 1}}, [])):
            with self.subTest(more=more):
                record, _ = measured({**asked, **more}, [{"name": "a", "rows": 1}])
                self.assertEqual(self.said(record), words)

    def said(self, record):
        return [n.partition("timed only, no check judges its answer: ")[2] for n in record["notes"] if n.startswith("timed only")]

    def test_a_check_that_went_unread_leaves_the_time_unjudged(self):
        # A perf lab run without --routes prints no query's value: a case that checks nothing else ends `ok` all the same.
        case = next(c for c in cases.load() if c["name"] == "index-join-keys")
        answers = {p.split(".")[1]: w for p, w in case["check"].items()}
        for routes, words in ((True, 0), (False, 1)):
            with self.subTest(routes=routes):
                record, _ = measured(case, [{"name": q, "rows": 1, **({"value": v} if routes else {})} for q, v in answers.items()],
                                     routes=routes)
                self.assertEqual((record["status"], len(self.said(record))), ("ok", words), record["notes"])
                self.assertTrue(all("unread" in w for w in self.said(record)))

    def test_a_comparison_of_two_such_runs_says_so_beside_the_ratio(self):
        for check, said in (({}, True), ({"q.a.rows": 1}, False)):
            with self.subTest(check=check):
                case = {**next(c for c in cases.load() if c.get("queries") == "@parse"), "check": check}
                record, _ = measured(case, [{"name": "a", "rows": 1, "samples_ms": [1.0]}])
                out = compare.Out()
                pooled = compare.pooled({"records": [record], "reps": 1})
                compare.compare_cases(pooled, pooled, 2.0, out)
                lines = "\n".join(line for section in out.lines.values() for line in section)
                self.assertIn(case["name"], lines)
                self.assertEqual("timed only" in lines, said, lines)

    def test_the_suite_s_row_of_such_a_run_keeps_the_words(self):
        case = next(c for c in cases.load() if c.get("queries") == "@parse")
        record, _ = measured(case, [{"name": "a", "rows": 1}])
        report = {"started": "2026-01-01T00:00", "machine": {}, "runtime": "native", "git": {}, "records": [record]}
        for row in fast.suite_rows(report, [case]):
            self.assertIn("timed only, no check judges its answer: " + case["timed_only"], row.note)


if __name__ == "__main__":
    unittest.main()
