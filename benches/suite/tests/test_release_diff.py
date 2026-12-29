"""The comparison with the last release (benches/release-diff): what is asked, what of an answer is written down, what counts
as a difference and which way it goes, and what the list of known ones may cover. Spec: benches/release-diff/README.md.

    python benches/suite/tests/isolation.py test_release_diff
"""
import gzip
import json
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

READS = ("benches/release-diff/", "crates/rdf/nrese-xsd/src/owl/datatype.rs", "crates/rdf/nrese-rdf/src/vocab.rs", "scripts/verify/verifykit/",
         "benches/suite/suitekit/", "benches/count/", "benches/kept/", "scripts/lib/fleet-job.sh")
ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/release-diff"))
import ask  # noqa: E402
import cases  # noqa: E402
import isolation  # noqa: E402
import verdict  # noqa: E402

DOCS = {"docs/limits.md": "Such a read\nis sound-only, never complete."}
HERE = "owl2-dl/grid"


def said(word, *rows, **size):
    return {"word": word, "rows": [[r] for r in rows], **size}


TWO, ONE, NO, END = said("complete", "<a>", "<b>"), said("complete", "<a>"), said("refused 400 bad-request"), said("the server ended")


def judged(old, *new, again=None, ordered=False):
    return verdict.judge({"id": "owl2-dl/grid/x#q", "ordered": ordered, "answers": [old, again or old, new[0], new[-1]]})


class Asking(unittest.TestCase):
    def test_every_source_asks_with_its_settings(self):
        seen = set()
        with tempfile.TemporaryDirectory() as out:
            Path(out, "dump/t/d0").mkdir(parents=True)
            for name, text in {
                    "dump/t/d0/data.nq": "<a:a> <a:p> <a:b> .\n", "dump/t/d0/q0.rq": "ASK {}", "ontologies": "# 1\n<e:#C0> <e:#p0> <e:#a0> .\n" * 300,
                    "all": f'<r xmlns:t="{cases.TEST[1:-1]}"><t:x><t:identifier>w</t:identifier><t:rdfXmlPremiseOntology>x</t:rdfXmlPremiseOntology></t:x></r>'}.items():
                Path(out, name).write_text(text)
            release = tomllib.loads((ROOT / "benches/count/night.toml").read_text(encoding="utf-8"))["release"]["name"]
            cases.main(*(Path(out, name) for name in ("dump", "all", "ontologies", "")), release=release)
            for case in map(json.loads, Path(out, "cases.jsonl").read_text(encoding="utf-8").splitlines()):
                mode, source = case["id"].split("/")[:2]
                self.assertTrue(case["asks"], case["id"])
                self.assertEqual([d[0] for d in case["data"]], ["graph=urn:g:1", "graph=urn:g:2"] if mode == "union" else ["default"] + ["update"] * 3 * (source == "replayed"))
                self.assertEqual(case["settings"], {"reasoning": mode if mode in cases.STORES else "disabled", "graph": "union" if mode == "union" else "default"} | ({"shipped": True} if source == "shipped" else {}))
                if source == "replayed":  # beside literals its facts have no place in a store, so writes and a load may differ (docs/limits.md)
                    self.assertNotIn("inverseOf", json.dumps(case))
                seen.add(verdict.source(case["id"]))
        known = verdict.tomllib.loads((ROOT / "benches/release-diff/known.toml").read_text(encoding="utf-8"))
        self.assertEqual(seen, {*known["input"], verdict.CONTROLS})

    def test_a_single_question_can_be_a_write_and_a_state_and_says_a_repeated_text_once(self):
        """README.md, "What is asked": what a write answers, then a query, then the store's consistency; `@3*(@` stands for three brackets."""
        listed = {"control": {}, "witness": {"a": {"mode": "owl2-dl", "data": ":a :p '@3*(@1@3*)@' .", "write": "INSERT DATA { :b :p 2 }", "query": "ASK { :b :p '@2*ab@' }", "consistency": True},
                                             "b": {"mode": "plain", "since": "v1.10.0", "data": "", "query": "ASK {}"},
                                             "c": {"mode": "plain", "times": 3, "data": "", "query": "ASK {}"}}}
        with mock.patch.object(cases.tomllib, "loads", return_value=listed), mock.patch.object(cases, "dump", return_value=()):
            asked = {release: [*cases.every("", "", "", "plain/witness", release)] for release in ("v1.10.0", "v1.9.2", "")}
        (source, _, data, asks), (later, *_), *often = asked["v1.10.0"]
        self.assertTrue(data[0][2].endswith(":a :p '(((1)))' .") and "@prefix" in data[0][2])
        self.assertEqual([[*a] for a in asks], [["id", "update"], ["id", "query"], ["id", "get", "field"]])
        self.assertTrue(asks[1]["query"].endswith("ASK { :b :p 'abab' }"))
        self.assertEqual((source, later, asks[2]["field"]), ("owl2-dl/witness", "plain/witness-since-v1.10.0", "dl.consistency"))
        self.assertEqual([[c[0] for c in asked[release]] for release in ("v1.9.2", "")], [["owl2-dl/witness"] + ["plain/witness"] * 3] * 2, "a release from before the repair isn't asked for it")
        self.assertEqual(len({name for _, name, *_ in often}), 3, "each time a store of its own")

    def test_the_writes_of_a_replay_end_at_the_same_data(self):
        """README.md: "some loaded, the rest inserted, other statements put in and taken out again"."""
        text = "".join(f"<e:s{i}> <e:p{i % 3}> <e:o{i % 5}> .\n" for i in range(20))
        (_, _, loaded), *updates = cases.writes(text)
        store, seen = set(loaded.splitlines()), set()
        self.assertLess(store, set(text.splitlines()))
        for target, kind, update in updates:
            self.assertEqual((target, kind), ("update", "application/sparql-update"))
            some = set(re.search(r"\{\n(.*)\}", update, re.S)[1].splitlines())
            self.assertTrue(some <= store if update.startswith("DELETE DATA") else some.isdisjoint(store), update)
            store = store - some if update.startswith("DELETE DATA") else store | some
            seen |= store
        self.assertEqual(store, set(text.splitlines()))
        self.assertGreater(seen, store, "statements that aren't the data's were there for a while")

    def test_the_grid_holds_every_datatype_the_product_names(self):
        xsd, rdf = (Path(ROOT, read).read_text(encoding="utf-8") for read in READS[1:3])
        lists = (re.search(r"^    Datatype \{\n(.*?)^    \}", xsd, re.S | re.M)[1], re.search(r"^pub const VALUED_DATATYPES: (.*?)^\];", xsd, re.S | re.M)[1])
        named = {f"{ns.lower()}:{n}" for some in lists for ns, n in re.findall(r'(OWL|XSD|RDFS?)\)?,? "(\w+)"', some)}
        named |= {f"xsd:{n}" for n in re.findall(r'"(\w+)"', re.search(r"\{\} datatypes \{(.*?)\}", rdf, re.S)[1])}
        self.assertGreater(len(named), 40)
        self.assertLessEqual(named, set(cases.TYPES))


class Written(unittest.TestCase):
    def test_a_run_on_some_inputs_needs_only_what_they_are_made_of(self):
        """README.md: "asked whole, or by the inputs named"."""
        for named, made in (("plain/witness", {"plain/control", "plain/witness"}), ("owl2-ql/grid", {"plain/control", "owl2-ql/grid"})):
            with self.subTest(named), tempfile.TemporaryDirectory() as out:
                cases.main(Path(out, "no dump"), Path(out, "no.rdf"), Path(out, "no ontologies"), out, named)
                self.assertEqual(set(json.loads(Path(out, "asked.json").read_text())), made)


class Stand(ask.Server):
    """A server without a process: `says` has the answer to a question, by a part of its text; after one of `ends` it has ended."""

    def __init__(self, arm, says, ends=()):
        self.says, self.ends, self.asked = says, ends, []
        super().__init__(arm, "nrese-server", Path("."), {"reasoning": "owl2-dl", "graph": "union"})

    def start(self):
        self.attempts.append({})
        self.code = None

    def stop(self):
        self.code = 0

    def exited(self):
        return self.code

    def send(self, method, path, body="", headers={}):
        self.asked.append(path + body)
        if self.code is not None:
            return ask.ENDED, {}, b""
        part = next((p for p in self.says if p in path + body), None)
        self.code = 134 if part in self.ends else None
        status, answer = self.says.get(part, (201, {}))
        return status, {"NRESE-Completeness": "sound-only; regime=x"}, answer if isinstance(answer, bytes) else json.dumps(answer).encode()


class Answers(unittest.TestCase):
    def told(self, says, *asks, arm="candidate", ends=()):
        ask.ENDS.clear()
        server = Stand(arm, says, ends)
        with mock.patch("builtins.print") as self.said:
            told = server.tell({"id": "a/b/c", "settings": {"reasoning": "owl2-dl"}, "data": [["default", "text/turtle", "data"]], "asks": [{"id": str(i), **a} for i, a in enumerate(asks)]})
        return server, [(a["word"], a["rows"], *([a["size"]] if "size" in a else [])) for a in told.values()][1:]

    def test_what_of_an_answer_is_written_down(self):
        x, y = {"type": "bnode", "value": "x"}, {"type": "bnode", "value": "y"}
        table = {"head": {"vars": ["b", "a"]}, "results": {"bindings": [{"a": x, "b": y}, {"a": y, "b": y}, {"a": {"type": "uri", "value": "e:a"}}]}}
        tree = {"subsumptions": [["A", "B"]], "unsatisfiable": ["C"], "equivalent_to_thing": ["D"], "types": {"a": ["A"]}}
        step = {"origin": "asserted"}
        for get, says, want in [
                (None, (200, table), ("sound-only", [["_:0", "_:1"], ["_:0", "_:0"], ["<e:a>", None]])), (None, (200, {"boolean": True}), ("sound-only", [["yes"]])),
                (None, (400, {"type": "https://e/problems/bad-request"}), ("refused 400 bad-request", [])), (None, (200, b"{"), ("unreadable", [])),
                ("tree", (200, tree), ("sound-only", [["A", "subClassOf", "B"], ["C", "unsatisfiable"], ["D", "equivalent_to_thing"], ["a", "a", "A"]])),
                ("explain", (200, {"justifications": [[step, {"s": 1}], [step]]}), ("sound-only", [["an explanation"]] * 2, 1)),
                ("explain", (200, {"steps": [step, {"origin": "a rule"}]}), ("sound-only", [["an explanation"]], 1)),
                ("explain", (200, {"owl2_dl": {"axioms": [1, 2]}}), ("sound-only", [["an explanation"]], 2)),
                ("explain", (200, {"because": [step]}), ("unreadable", [])), ("explain", (404, {}), ("does not hold", []))]:
            with self.subTest(get=get, says=says):
                self.assertEqual(self.told({"ASK": says, "/r1/tree": says, "/r1/explain": says}, {"get": get} if get else {"query": "ASK"})[1], [want])

    def test_the_candidate_is_asked_the_planted_question_and_service_is_held_against_the_direct_answer(self):
        says = {"SERVICE": (200, {"boolean": True}), "DIRECT": (200, {"boolean": False}), "ALIKE": (200, {"boolean": True})}
        asks = {"query": "SERVICE", "direct": "ALIKE"}, {"query": "SERVICE", "direct": "DIRECT"}, {"query": "SERVICE", "planted": "DIRECT"}
        for arm, last in (("candidate again", []), ("last again", [["yes"]])):
            self.assertEqual(self.told(says, *asks, arm=arm)[1], [("sound-only", [["yes"]]), ("not as asked directly", [["yes"]]), ("sound-only", last)])

    def test_a_replayed_store_is_held_against_the_same_data_loaded_at_once(self):
        ask.ENDS.clear()
        for beside, word in (((200, {"boolean": True}), "sound-only"), ((200, {"boolean": False}), "not as loaded at once"), ((408, {}), "no answer in time")):
            with self.subTest(word), mock.patch("builtins.print"):
                server = Stand("candidate", {"/r1/query": beside, "/r2/query": (200, {"boolean": True})})
                told = server.tell({"id": "a/b/c", "settings": {"reasoning": "owl2-dl"}, "data": [["default", "t", "part"], ["update", "u", "rest"]], "once": [["default", "t", "whole"]], "asks": [{"id": "q", "query": "ASK"}]})
                self.assertEqual((told["q"]["word"], told["q"]["rows"]), (word, [] if beside[0] == 408 else [["yes"]]))
                self.assertIn("/api/v1/repositories/r1/data?defaultwhole", server.asked)
                self.assertIn("/api/v1/repositories/r2/updaterest", server.asked)

    def test_what_a_write_answers_is_an_answer(self):
        for says, word in (((200, {}), "accepted"), ((204, b""), "accepted"), ((408, {}), "no answer in time"), ((422, {"type": "https://e/problems/owl2-dl-consistency"}), "refused 422 owl2-dl-consistency")):
            with self.subTest(word):
                server, told = self.told({"/update": says}, {"update": "INSERT DATA { }"}, {"query": "ASK"})
                self.assertEqual(told[0], (word, []))
                self.assertIn("/api/v1/repositories/r1/updateINSERT DATA { }", server.asked)

    def test_a_write_that_only_the_candidate_takes_shows_in_the_question_after_it(self):
        """known.toml: a contradiction once in a while taken for sound. The write alone would read as a gain."""
        for says, rows in (((400, {"type": "https://e/problems/bad-request"}), []), ((204, b""), ["<a>"])):
            table = {"head": {"vars": ["v"]}, "results": {"bindings": [{"v": {"type": "uri", "value": "a"}} for _ in rows]}}
            _, told = self.told({"/update": says, "SELECT": (200, table)}, {"update": "INSERT"}, {"query": "SELECT"})
            self.assertEqual(told[1], ("sound-only", [[r] for r in rows]), "it is asked after a refusal too")
        self.assertEqual(judged(said("complete"), said("complete"), said("complete", "<a>"))["direction"], "OTHER")

    def test_a_question_after_a_write_is_asked_again_only_with_it(self):
        """README.md: "asked there once more", and the report names a case of which only the second try counts."""
        with mock.patch("builtins.print") as told_of:
            ask.ENDS.clear()
            server = Stand("candidate", {"ASK": (408, {})})
            case = {"id": "a/b/c", "settings": {"reasoning": "owl2-dl"}, "data": [["default", "t", "data"]], "asks": [{"id": "write", "update": "INSERT"}, {"id": "q", "query": "ASK"}]}
            told = server.tell(case)
            server.asked.clear()
            server.tell_late(case, told, [{**told, "q": said("sound-only")}])
        self.assertEqual([a.rpartition("/")[2] for a in server.asked if a.endswith(("INSERT", "ASK"))], ["updateINSERT", "queryASK"])
        self.assertEqual([c.args[0].split(":")[0] for c in told_of.call_args_list], ["left out, candidate's first try of a case with a write, as an answer was late"])

    def test_a_last_release_that_ends_on_a_store_has_answered_so_and_runs_on(self):
        """README.md, "What counts as a difference": where the last release ended and the candidate answers, the candidate answers more."""
        for arm in ("last", "last again"):
            server, told = self.told({"deep": (201, {}), "FINE": (200, {"boolean": True})}, {"query": "deep"}, {"query": "FINE"}, arm=arm, ends=("deep",))
            self.assertEqual([word for word, *_ in told], ["the server ended", "sound-only"])
            self.assertEqual(len(server.attempts), 2)
        self.assertEqual(judged(END, TWO)["direction"], "MORE")
        self.assertEqual(judged(TWO, END)["direction"], "LESS")

    def test_a_server_as_shipped_is_given_nothing_but_what_a_test_needs(self):
        with mock.patch.object(ask.Server, "launch"):
            shipped, ours = (ask.Server("last", "b", Path("."), {"reasoning": "owl2-rl", "graph": "default", **more}).settings for more in ({"shipped": True}, {}))
        self.assertEqual(shipped, {"store.mode": "in-memory", "reasoner.mode": "owl2-rl"})
        self.assertGreater(set(ours), set(shipped))

    def test_a_server_that_ends_after_an_answer_has_ended_on_it(self):
        says, one, bad, end = {"GOOD": (200, {"boolean": True}), "BAD": (200, {"boolean": True}), "DELETE": (204, {})}, {"query": "GOOD"}, {"query": "BAD"}, ("the server ended", [])
        server, told = self.told(says, one, bad, one, bad, ends=("BAD",))
        self.assertEqual((told, len(server.attempts)), ([("sound-only", [["yes"]]), end, ("sound-only", [["yes"]]), end], 3))
        self.assertIn("candidate ended with 134 at a/b/c#1;", self.said.call_args_list[0].args[0])
        self.assertEqual(self.told(says, *[bad] * 25, one, ends=("BAD",))[1], [end] * 21, "it isn't started for ever, and a store it can't take is asked nothing")
        self.assertEqual(self.told({**says, "/r2/data": (400, {})}, bad, one, ends=("BAD",))[1], [end, ("refused 400", [])], "the data are taken again, or it says so")
        with self.assertRaises(ask.server.LaunchError):
            self.told(says, *[bad] * 25, arm="last", ends=("BAD",))
        ask.ENDS.clear()
        with mock.patch.object(Stand, "start", side_effect=ask.server.LaunchError("no")) as start, mock.patch("builtins.print"):
            self.assertEqual([Stand("candidate", {}) and start.call_count for _ in range(2)], [1, 1], "no second try, under no other settings either")

    def test_a_server_that_ends_during_a_load_is_asked_all_the_same(self):
        yes = (200, {"boolean": True})
        server, told = self.told({"/r1/data": (201, {}), "GOOD": yes}, {"query": "GOOD"}, ends=("/r1/data",))
        self.assertEqual((told, len(server.attempts)), ([("sound-only", [["yes"]])], 2))
        self.assertIn("ended with 134 at a/b/c#load;", self.said.call_args_list[0].args[0], "the end stays written down")
        _, told = self.told({"BAD": yes, "/r2/data": (400, {}), "explain": (404, {})}, {"query": "BAD"}, {"query": "GOOD"}, {"get": "explain"}, ends=("BAD",))
        self.assertEqual(told, [("the server ended", []), ("refused 400", [])], "an empty store is asked nothing")

    def test_what_is_late_on_some_servers_is_asked_there_once_more(self):
        yes, no, late = (200, {"boolean": True}), (200, {"boolean": False}), (408, {})
        case = {"id": "a/b/c", "settings": {"reasoning": "owl2-dl", "graph": "union"}, "data": [["default", "text/turtle", "data"]],
                "asks": [{"id": "g", "query": "GOOD"}, {"id": "o", "query": "OTHER"}]}
        for slow, times, says, word, load, asked in [
                ("GOOD", 1, yes, "sound-only", "accepted", 1), ("GOOD", 1, no, "sound-only", "accepted", 1), ("GOOD", 9, yes, ask.LATE, "accepted", 1),
                ("/data", 1, yes, "sound-only", "accepted", 1), ("/data", 9, yes, None, ask.LATE, 0)]:
            left, made = {"candidate": times}, []

            class Slow(Stand):
                def __init__(self, arm, binary, work, settings):
                    super().__init__(arm, {"GOOD": says if arm.startswith("candidate") else yes, "OTHER": yes, "/version": (200, {"version": "1"})})
                    made.append(self)

                def send(self, method, path, body="", headers={}):
                    if slow in path + body and left.get(self.arm):
                        left[self.arm] -= 1
                        return *late[:1], {}, b""
                    return super().send(method, path, body, headers)

            with self.subTest(slow=slow, times=times), tempfile.TemporaryDirectory() as out, mock.patch.object(ask, "Server", Slow), mock.patch("builtins.print"):
                ask.ENDS.clear()
                Path(out, "cases").write_text(json.dumps(case) + "\n")
                ask.main(Path(out, "cases"), "", "", out, Path(out, "a.gz"))
                told = {r["id"].split("#")[1]: r.get("answers") or [{"word": r["same"], "rows": [["yes"]] * r["n"]}] * 4
                        for r in map(json.loads, gzip.decompress(Path(out, "a.gz").read_bytes()).splitlines()[1:])}
                self.assertEqual((told["load"][2]["word"], told["g"][2] and told["g"][2]["word"]), (load, word))
                self.assertEqual(sum("OTHER" in a for a in made[2].asked), asked, "only what was late")
                if word == "sound-only":
                    self.assertEqual(len(told["g"][2]["rows"]), says[1]["boolean"], "a lost row still shows")
        for load, ends in ((ask.failed(ask.ENDED), ()), (said("accepted"), ("/r1/data",))):
            with mock.patch("builtins.print"):
                told = Stand("candidate", {"/r1/data": (201, {}), "GOOD": yes}, ends).tell_late(case, {"load": load, "g": ask.failed(408), "o": NO}, [{"g": TWO, "o": TWO}])
            self.assertEqual([told[i]["word"] for i in ("load", "g", "o")], [ask.ENDED, "sound-only", NO["word"]], "an end of either try stays")

    def test_a_server_that_hangs_counts_as_one_that_ends_and_an_ending_one_is_waited_for(self):
        with mock.patch.object(ask.Server, "start"), mock.patch.object(ask.Server, "stop") as stop, mock.patch.object(ask.http.client, "HTTPConnection") as http:
            ask.ENDS.clear()
            server = ask.Server("candidate", "", Path("."), {"reasoning": "owl2-dl", "graph": "union"})
            server.process = mock.Mock(**{"poll.side_effect": lambda: None})
            http.return_value.request.side_effect = TimeoutError
            self.assertEqual([(server.send("GET", "/")[0], stop.called) for _ in range(ask.MOST_ENDS)], [(ask.LATE, False)] * (ask.MOST_ENDS - 1) + [(ask.LATE, True)])
            http.return_value.request.side_effect = ConnectionResetError
            server.process = mock.Mock(**{"poll.side_effect": [None, None, None, None, 134, 134]})
            with mock.patch.object(ask.time, "sleep"):
                self.assertEqual(server.send("GET", "/")[0], ask.ENDED)


class Judge(unittest.TestCase):
    def test_the_direction_is_what_a_user_loses_or_gains(self):
        for direction, old, new in [
                ("LESS", TWO, ONE), ("LESS", TWO, said("sound-only", "<a>", "<b>")), ("LESS", TWO, NO), ("LESS", TWO, END), ("LESS", NO, END), ("LESS", NO, said("no answer in time")),
                ("LESS", said("sound-only"), said("unsound")), ("LESS", said("consistent"), said("unknown")), ("LESS", TWO, said("not as asked directly", "<a>", "<b>")),
                ("LESS", said("explained", size=4), said("explained", size=8)), ("LESS", said("unsound", "e", size=4), said("does not hold")),
                ("LESS", said("does not hold"), said("refused 422 incomplete-answer")), ("LESS", NO, said("unreadable")),
                ("LESS", TWO, said("sound-only", "<a>", "<b>", "<c>")), ("LESS", TWO, said("a word nobody knows", "<a>", "<b>")),
                ("OTHER", TWO, said("complete", "<a>", "<c>")), ("OTHER", said("consistent"), said("inconsistent")),
                ("MORE", said("sound-only", "<a>"), ONE), ("MORE", said("unsound", "<a>"), said("sound-only", "<a>")), ("MORE", NO, TWO),
                # A row more is a gain only where the old answer says that some may be missing; any other one it contradicts.
                ("MORE", said("sound-only", "<a>"), said("sound-only", "<a>", "<b>")), ("OTHER", TWO, said("complete", "<a>", "<b>", "<b>")),
                ("OTHER", said("unsound", "<a>"), said("unsound", "<a>", "<b>")), ("OTHER", said("does not hold"), said("unsound", "e", size=4))]:
            with self.subTest(old=old, new=new):
                self.assertEqual(judged(old, new)["direction"], direction)

    def test_an_order_counts_only_where_the_query_asks_for_one(self):
        self.assertIsNone(judged(TWO, said("complete", "<b>", "<a>")))
        self.assertEqual(judged(TWO, said("complete", "<b>", "<a>"), ordered=True)["direction"], "OTHER")

    def test_a_question_is_left_out_only_where_the_candidate_says_what_the_last_release_said(self):
        self.assertEqual(judged(TWO, ONE, TWO, again=ONE), "unstable")
        for new in ([NO], [END], [TWO, NO], [None]):
            self.assertEqual(judged(TWO, *new, again=ONE)["direction"], "LESS", new)
        for never in (NO, END, said("no answer in time")):
            self.assertEqual(judged(TWO, never, again=never)["direction"], "LESS", "the last release answered once, the candidate never")
        self.assertFalse(judged(TWO, said("sound-only", "<a>", "<b>"), said("unsound", "<a>", "<b>"))["group"])
        self.assertEqual(verdict.judge({"id": "a/b/c#q", "ordered": False, "answers": [TWO, None, NO, NO]})["direction"], "LESS", "a store one server took")
        self.assertEqual(judged(TWO, TWO, ONE)["direction"], "LESS", "the candidate disagrees with itself")


class Entries(unittest.TestCase):
    def left(self, differences, **entry):
        entry = {"says": "Reads are sound-only.", "ground": "docs/limits.md: read is sound-only, never complete.", **entry}
        return tuple(map(len, verdict.unlisted(differences, [entry], {}, {HERE}, lambda path: DOCS.get(path, ""))))

    def test_an_entry_covers_its_case_with_this_answer_and_no_other(self):
        found = judged(TWO, ONE)
        listed = {found["id"]: found["new"]}
        self.assertEqual(self.left([found], cases=listed), (0, 0))
        self.assertEqual(self.left([found], cases=listed, ground="https://www.w3.org/TR/sparql11-query/"), (0, 0))
        self.assertEqual(self.left([judged(TWO, said("complete", "<b>"))], cases=listed), (1, 1))
        self.assertEqual(self.left([], cases=listed), (0, 1), "a difference that is gone")
        for lacks in ({"says": ""}, *({"ground": g} for g in ("docs/limits.md: read is sound-only, never unsound.", "docs/limits.md: read", "docs/limits.md", "https://www.w3.org/"))):
            self.assertEqual(self.left([found], cases=listed, **lacks), (1, 1), lacks)

    def test_a_group_holds_what_lost_no_row_and_changed_alike(self):
        three = said("complete", "<a>", "<b>", "<c>")
        for old, new, may in [
                (TWO, said("sound-only", "<a>", "<b>"), True), (said("consistent"), said("unknown"), True), (TWO, three, True), (said("sound-only"), said("complete", "<a>"), True),
                (said("unsound", "<a>"), said("unsound", "<a>", "<b>"), True), (TWO, said("complete", "<a>", "<c>", "<d>"), False),
                (TWO, said("sound-only", "<a>"), False), (TWO, NO, False), (TWO, END, False), (NO, TWO, False), (TWO, said("sound-only", "<a>", "<b>", "<c>"), False),
                (said("consistent"), said("inconsistent"), False), (said("explained", size=4), said("does not hold"), False), (said("explained", size=4), said("explained", size=8), False),
                (said("complete"), said("not as asked directly"), False)]:
            found = judged(old, new)
            group = {"input": HERE, "word": found["what"], "number": 1, "checksum": verdict.checksum([found])}
            with self.subTest(old=old, new=new):
                self.assertEqual(self.left([found], **group), (0, 0) if may else (1, 1))
                self.assertEqual(self.left([found, {**found, "id": "owl2-dl/grid/y#q"}], **group), (2, 1), "one more")
                self.assertEqual(self.left([found], **group | {"checksum": "another"}), (1, 1), "another answer")
        self.assertNotEqual(judged(TWO, three)["what"], judged(said("sound-only", "<a>"), said("sound-only", "<a>", "<b>"))["what"], "the same words")


# Cargo by what matters here: a crate is compiled again only where one of its files is newer than what the target folder
# holds of it; the program is then made of what it holds.
CARGO = r"""#!/usr/bin/env bash
mkdir -p "$CARGO_TARGET_DIR/release"; cd crates || exit 1
for crate in nrese-*; do
  held=$CARGO_TARGET_DIR/$crate
  [ "$held" -nt "$crate/lib.rs" ] || cp "$crate/lib.rs" "$held"
done
cat "$CARGO_TARGET_DIR"/nrese-* > "$CARGO_TARGET_DIR/release/nrese-server"
"""


@unittest.skipUnless(shutil.which("bash") and shutil.which("git"), "a bash script over git's objects")
class Builds(unittest.TestCase):
    def sides(self, *lines):
        """What the job's own functions print and leave, over a repository of two commits: `one` holds the first, HEAD is the other."""
        job = (ROOT / "benches/release-diff/job.sh").read_text(encoding="utf-8")
        parts = [re.search(rf"^{name}\(\) \{{(?:[^\n]*\}}|.*?^\}})$", job, re.M | re.S)[0] for name in ("no_verdict", "built", "build", "last")]
        with tempfile.TemporaryDirectory() as tmp:
            script = "\n".join([
                "set -uo pipefail; cd repo; work=$PWD/../work out=$PWD/../out; mkdir -p $work/bin $out/logs crates/nrese-a crates/nrese-server",
                "export PATH=$PWD/../bin:$PATH CARGO_TARGET_DIR=$work/target; git init -q; git config user.name t; git config user.email t@t",
                "commit() { echo $1 | tee crates/nrese-a/lib.rs > crates/nrese-server/lib.rs; git add -A; git commit -q -m $1; }",
                "commit one; one=$(git rev-parse HEAD); commit two", *parts,
                *lines, "cat $work/bin/last $work/bin/candidate"])
            Path(tmp, "repo/benches/kept").mkdir(parents=True)
            Path(tmp, "bin").mkdir()
            # The list names what stands in `named`, and the keeper's program says so; `python3` is a stand-in too.
            Path(tmp, "repo/benches/kept/kept.sh").write_text('[ ! -f ../broken ] || { echo "no toolchain" >&2; exit 1; }\necho "the kept $2 of $1" > ../kept; echo ../kept\n', encoding="utf-8", newline="\n")
            Path(tmp, "bin/python3").write_text('#!/usr/bin/env bash\n[ "$2 $3" != "released $(cat ../named 2> /dev/null)" ] || echo "v1 $3 tree"\n', encoding="utf-8", newline="\n")
            Path(tmp, "bin/python3").chmod(0o755)
            Path(tmp, "bin/cargo").write_text(CARGO, encoding="utf-8", newline="\n")
            Path(tmp, "bin/cargo").chmod(0o755)
            Path(tmp, "job.sh").write_text(script, encoding="utf-8", newline="\n")
            return subprocess.run([shutil.which("bash"), "job.sh"], cwd=tmp, capture_output=True, text=True, timeout=60)

    def test_each_side_is_built_from_its_own_source(self):
        """README.md: "One fleet job asks the last release and a candidate". Both sides' files are as old as their commits."""
        done = self.sides("release=$one; last", 'build candidate "$(git rev-parse HEAD)"')
        self.assertEqual((done.returncode, done.stdout.split()), (0, ["one", "one", "two", "two"]), done.stderr)

    def test_a_release_the_list_names_comes_from_the_keeper(self):
        both = ["release=$one; echo $one > ../named", "last", 'build candidate "$one"', "sed -E 's/[0-9a-f]{40}//g' $out/builds.txt | cut -d' ' -f1,6-"]
        done = self.sides(*both)
        said = done.stdout.splitlines()
        self.assertEqual((done.returncode, said[0].endswith(" kept"), said[1].endswith(" kept")), (0, True, False), done.stderr + done.stdout)
        self.assertRegex(said[2], "^the kept nrese-server of [0-9a-f]{40}$")
        self.assertEqual(said[3:], ["one", "one"], "the candidate is built, the release's own commit too")
        done = self.sides("touch ../broken", *both)
        self.assertEqual((done.returncode, "NO VERDICT" in done.stdout), (75, True), done.stderr)

    def test_no_compiler_flags_of_the_hosts_reach_a_side(self):
        # The keeper sets them, empty where the job has none (benches/kept/kept.sh): unset, cargo would take the host's own for the candidate alone.
        job = (ROOT / "benches/release-diff/job.sh").read_text(encoding="utf-8")
        self.assertIsNotNone(re.search(r"^export (?:.* )?RUSTFLAGS=(?: |$)", job, re.M))
        self.assertIsNone(re.search(r"^unset .*(?<!_)RUSTFLAGS", job, re.M))


class Ends(unittest.TestCase):
    def test_a_run_ends_with_1_before_75_before_0(self):
        lost, asked = verdict.show([ONE], False), {"questions": 2, "checksum": "c"}
        known = {"limit": {"unstable": 1, "unanswered": 1}, "input": {HERE: {**asked, "with_rows": 1}, "owl2-rl/grid": {**asked, "with_rows": 0}}, "control": {
            "planted": {"planted": "q", "new": lost}, "here": {"against": ["1"], "new": lost}, "other": {"against": ["2"], "new": lost}}}
        good, unstable = {"plain/control/planted": ONE, "plain/control/here": ONE, "plain/control/other": TWO, HERE + "/x": TWO}, {HERE + "/x": [TWO, ONE, TWO, TWO]}
        for end, change, of_asked in [
                (0, {}, {}), (0, unstable, {}), (75, {**unstable, HERE + "/y": [TWO, ONE, TWO, TWO]}, {}), (75, {"plain/control/planted": TWO}, {}),
                (0, {HERE + "/y": [END] * 4}, {}), (75, {HERE + "/y": [END] * 4, HERE + "/z": [said("no answer in time")] * 4}, {}), (0, {HERE + "/x": [said("complete"), TWO, TWO, TWO]}, {}),
                (75, {HERE + "/x": [said("complete")] * 4}, {}), (75, {}, {HERE: {**asked, "questions": 1}}), (75, {}, {HERE: {**asked, "checksum": "d"}}), (0, {}, {"owl2-rl/grid": None}), (0, {HERE + "/x": [said("sound-only", "<a>")] * 2 + [TWO] * 2}, {}),
                (1, {HERE + "/x": said("complete", "<a>", "<b>", "<c>")}, {}),
                (1, {HERE + "/x": ONE}, {}), (1, {HERE + "/x": NO}, {"owl2-rl/grid": None}), (1, {"plain/control/here": TWO}, {}), (1, {"plain/control/here": END}, {}), (1, {"plain/control/planted": END}, {}),
                (1, {"plain/control/other": ONE}, {}), (1, {HERE + "/x": [TWO, ONE, NO, NO]}, {}), (1, {HERE + "/x": [TWO, None, NO, NO]}, {}), (0, {HERE + "/y": [TWO, TWO, None, None]}, {})]:
            records = [{"id": f"{n}#q", "ordered": False, "answers": a if isinstance(a, list) else [TWO, TWO, a, a]} for n, a in {**good, **change}.items()]
            with self.subTest(change=change, asked=of_asked), tempfile.TemporaryDirectory() as out, mock.patch("builtins.print") as said_, \
                    mock.patch.object(verdict.tomllib, "loads", return_value=known):
                Path(out, "a.gz").write_bytes(gzip.compress("\n".join(map(json.dumps, [{"versions": ["1", "3"]}, *records])).encode()))
                Path(out, "asked").write_text(json.dumps({n: a for n, a in {verdict.CONTROLS: asked, HERE: asked, "owl2-rl/grid": asked, **of_asked}.items() if a}))
                self.assertEqual(verdict.main(Path(out, "a.gz"), Path(out, "asked"), "HEAD", "another"), end)
                report = "\n".join(str(c.args[0]) for c in said_.call_args_list if c.args)
                listed = [line.split("\t")[1] for line in Path(out, "differences.tsv").read_text().splitlines()]
                self.assertEqual("NOT ASKED: owl2-rl/grid" in report, None in of_asked.values())
                self.assertEqual("'not compared': 1" in report, any(a == [TWO, TWO, None, None] for a in change.values()))
                for n, a in change.items():
                    if a == [END] * 4:
                        self.assertIn(f"answered by neither release: {n}#q: the server ended", report)
                    if a in (ONE, NO, END):
                        self.assertIn(f"{n}#q", listed)

    def test_the_release_held_against_itself_shows_no_known_difference_and_is_silent(self):
        same, planted = said("complete", "<a>"), verdict.show([ONE], False)
        known = {"limit": {}, "input": {}, "control": {"planted": {"planted": "q", "new": planted}, "since": {"against": ["1"], "new": verdict.show([TWO], False)}}}
        records = [{"id": "plain/control/planted#q", "ordered": False, "answers": [TWO, TWO, ONE, ONE]}, {"id": "plain/control/since#q", "ordered": False, "answers": [same] * 4}]
        for candidate, end in (("r", 0), ("another", 1)):
            with self.subTest(candidate), tempfile.TemporaryDirectory() as out, mock.patch("builtins.print"), mock.patch.object(verdict.tomllib, "loads", return_value=known):
                Path(out, "a.gz").write_bytes(gzip.compress("\n".join(map(json.dumps, [{"versions": ["1", "1"]}, *records])).encode()))
                Path(out, "asked").write_text(json.dumps({verdict.CONTROLS: {"questions": 2, "checksum": "c"}}))
                self.assertEqual(verdict.main(Path(out, "a.gz"), Path(out, "asked"), "r", candidate), end)


class Page(unittest.TestCase):
    """README.md, "One page": what a head loses against the release, apart from what the line has lost already."""

    def page(self, answers=(), rows=(), line_answers=(), line_rows=(), report="", planted="found", without=(), cut=(), last=None, of="a" * 40, none=()):
        last = last if last is not None else "DIFFERENT\n" if any(d[0] != "MORE" and d[5] == "no entry" for d in answers) else "ALIKE, MORE OR LISTED\n"
        with tempfile.TemporaryDirectory() as tmp, mock.patch("builtins.print") as out:
            for place, some, counted, release, head in (("mine", answers, rows, "a" * 40, "b" * 40), ("line", line_answers, line_rows, of, "c" * 40)):
                Path(tmp, place).mkdir()
                Path(tmp, place, "differences.tsv").write_text("".join("\t".join(d) + "\n" for d in [("of", release, head), *some]), encoding="utf-8")
                Path(tmp, place, "count.json").write_text(json.dumps({"pair": f"{release[:9]} to {head[:9]}", "bound": 0.005, "planted": planted if place == "mine" else "found", "without": list(without), "rows": [
                    {"why": [], "bound": 0.005, "spread": 0, "time": "", **row} for row in counted]}), encoding="utf-8")
            Path(tmp, "mine/report.txt").write_text(report + last, encoding="utf-8")
            for file in none:
                Path(tmp, "mine", file).unlink()
            end = verdict.page(*(Path(tmp, name) for name in ("mine/report.txt", "mine/count.json", "line/differences.tsv", "line/count.json")), *cut)
        return end, "\n".join(str(c.args[0]) if c.args else "" for c in out.call_args_list)

    LOST = ("LESS", "plain/dump/d1#q1", "complete; 1 rows gone, 0 rows new", "complete, 2 rows aa", "complete, 1 rows bb", "no entry")
    DEARER = {"row": "star", "says": "more", "change": 0.02}
    FAILED = {"row": "star", "says": "no count", "why": ["after, 200 calls, run 1: exit 124, 0 instructions"], "failed": ["after"]}
    OTHER = {"row": "star", "says": "not comparable", "why": ["as many rows on both sides, but not the same ones"], "answered": ["rows 7", "d"]}

    def test_a_loss_is_the_heads_own_unless_the_line_has_the_same_one(self):
        other = (*self.LOST[:4], "complete, 0 rows cc", "no entry")
        for word, mine, line, end in (("LESS", {"answers": [self.LOST]}, {"line_answers": [self.LOST]}, 0), ("LESS", {"answers": [self.LOST]}, {"line_answers": [other]}, 1), ("LESS", {"answers": [self.LOST]}, {}, 1),
                                      ("REFUSED", {"answers": [(*self.LOST[:4], "refused 400 bad-request, 0 rows dd", "no entry")]}, {}, 1),
                                      ("SLOWER", {"rows": [self.DEARER]}, {"line_rows": [self.DEARER]}, 0), ("SLOWER", {"rows": [self.DEARER | {"change": 0.03}]}, {"line_rows": [self.DEARER]}, 1),
                                      ("SLOWER", {"rows": [self.DEARER | {"change": 0.03, "spread": 0.004}]}, {"line_rows": [self.DEARER | {"spread": 0.003}]}, 0),
                                      ("SLOWER", {"rows": [self.DEARER | {"says": "gain shrank", "bound": -0.95}]}, {}, 1), ("LESS", {"rows": [self.FAILED]}, {}, 1),
                                      ("LESS", {"rows": [self.FAILED]}, {"line_rows": [self.FAILED]}, 0), ("LESS", {"rows": [self.FAILED]}, {"line_rows": [self.FAILED | {"why": ["after answered rows 5, not 7"]}]}, 1),
                                      # The same loss, whatever figures its sentence has this time.
                                      ("LESS", {"rows": [self.FAILED]}, {"line_rows": [self.FAILED | {"why": ["after, 200 calls, run 3: exit 1, 812345 instructions"], "doubt": ["to be timed"]}]}, 0),
                                      ("LESS", {"rows": [self.OTHER]}, {"line_rows": [self.OTHER | {"doubt": ["to be timed"]}]}, 0), ("LESS", {"rows": [self.OTHER]}, {"line_rows": [self.OTHER | {"answered": ["rows 7", "e"]}]}, 1),
                                      ("SLOWER", {"rows": [self.DEARER]}, {}, 1), ("REFUSED", {"rows": [{"row": "fits", "says": "no longer fits"}]}, {}, 1),
                                      ("LESS", {"rows": [self.FAILED | {"why": ["after answered rows 5, not 7"]}]}, {}, 1)):
            with self.subTest(word=word, line=line):
                ended, text = self.page(**mine, **line)
                self.assertEqual(ended, end, text)
                own, _, has = text.partition("The line has it already")
                self.assertIn(word, has if end == 0 else own)
                self.assertEqual(self.page(**mine, **line, cut=["--cut"])[0], 1, "a release cut takes both lists")

    def test_what_fails_nobody_is_printed_all_the_same(self):
        more = ("MORE", *self.LOST[1:5], "no entry")
        for given, says in (({"answers": [more]}, "MORE"), ({"rows": [{"row": "rebuild", "says": "unsteady"}]}, "rebuild"), ({"answers": [(*self.LOST[:5], "listed")]}, "known.toml"),
                            ({"without": ["nrese-shacl"]}, "nrese-shacl"), ({"rows": [{"row": "fits", "says": "no count", "why": ["after wasn't asked"]}]}, "after wasn't asked"), ({"report": "NOT ASKED: owl2-ql/grid\n"}, "owl2-ql/grid"), ({}, "SHACL"),
                            ({"report": "left out, the last release disagrees with itself: a/b/c#q\n"}, "a/b/c#q"), ({"rows": [{"row": "star", "says": "a word nobody knows"}]}, "a word nobody knows"),
                            ({"rows": [{"row": "star", "says": "no more", "doubt": ["after took another route"]}]}, "after took another route"),
                            ({"rows": [self.FAILED | {"failed": ["before", "after"]}]}, "exit 124")):
            with self.subTest(says):
                ended, text = self.page(**given)
                self.assertEqual(ended, 0, text)
                self.assertIn(says, text)

    def test_a_part_without_a_verdict_leaves_the_page_without_one_but_hides_no_loss(self):
        refused = {"planted": "", "rows": [{"row": "star", "says": "not comparable", "why": ["the sides' tools differ"]}]}
        for broken in ({"report": "NO VERDICT: last doesn't build\n", "last": ""}, {"planted": "not looked for", "rows": [{"row": "star", "says": "no count", "why": ["the job is failed"]}]}, refused, {"last": ""}, {"last": "0 differen"}):
            with self.subTest(broken):
                self.assertEqual(self.page(**broken)[0], 75)
                self.assertEqual(self.page(**broken, answers=[self.LOST])[0], 1)
        for broken in ({"last": "DIFFERENT\n"}, {"last": "DIFFERENT\n", "none": ["differences.tsv"]}, {"none": ["differences.tsv"]}, {"none": ["report.txt"]}):
            with self.subTest(broken):
                self.assertEqual(self.page(**broken)[0], 75)

    def test_the_lines_results_are_of_the_same_release_or_excuse_nothing(self):
        ended, text = self.page(answers=[self.LOST], line_answers=[self.LOST], of="d" * 40)
        self.assertEqual(ended, 1, text)
        self.assertIn("ddddddddd, another release", text)
        self.assertIn("doesn't tell", self.page(of="")[1])
        self.assertIn("ccccccccc", self.page()[1], "the page says what the line's results are of")


# A fleet that takes every job, keeps what it was given, and says of every job what stands in ANSWER.
FLEET = """#!/bin/sh
case $1 in submit) cp "$2" "$KEPT"; echo set:x; echo x-answers ;; *) cat "$KEPT.$1" ;; esac
"""


@unittest.skipUnless(shutil.which("bash") and shutil.which("git"), "a bash script over git's objects")
class Command(unittest.TestCase):
    """README.md: one command sends both parts for a head, and counts what it changes on the line."""

    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.repo, self.kept = Path(self.scratch.name, "repo"), Path(self.scratch.name, "kept")
        for file in ("benches/release-diff/run.sh", "benches/release-diff/known.toml", "benches/count/night.sh", "benches/count/night.py", "benches/count/night.toml", "benches/count/report.py", "scripts/lib/fleet-job.sh"):
            self.repo.joinpath(file).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / file, self.repo / file)
        self.git("init", "-q")
        self.release, self.line = self.commit("crates/nrese-store/src/lib.rs", "one"), self.commit("crates/nrese-store/src/lib.rs", "two")
        self.git("update-ref", "refs/remotes/origin/refactor/engine-v2", self.line)
        fleet = Path(self.scratch.name, "fleet")
        fleet.write_text(FLEET, encoding="utf-8", newline="\n")
        fleet.chmod(0o755)
        self.env = {**isolation.inherit(), "FLEET_OWNER": "t", "NRESE_FLEET_BIN": fleet.as_posix(), "KEPT": self.kept.as_posix()}

    def git(self, *args):
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *args], cwd=self.repo, capture_output=True, text=True, check=True, env=isolation.inherit()).stdout.strip()

    def commit(self, file, text):
        self.repo.joinpath(file).parent.mkdir(parents=True, exist_ok=True)
        self.repo.joinpath(file).write_text(text, encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", text)
        return self.git("rev-parse", "HEAD")

    def run_sh(self, *args):
        return subprocess.run([shutil.which("bash"), "benches/release-diff/run.sh", *args], cwd=self.repo, capture_output=True, text=True, timeout=120, env=self.env, stdin=subprocess.DEVNULL)

    def test_a_head_is_asked_whole_and_counted_by_the_crates_it_changes_on_the_line(self):
        self.commit("crates/rdf/nrese-xsd/src/lib.rs", "three")
        head = self.commit("crates/nrese-shacl/src/lib.rs", "four")
        built = [(self.commit(file, "five"), "all") for file in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml", "rust-toolchain.toml") if self.git("checkout", "-q", head) == ""]
        for asked, crates in ((head, "nrese-shacl,nrese-xsd"), (self.line, "all"), *built):  # a setting of the build can change every row
            with self.subTest(crates):
                done = self.run_sh(asked, self.release)
                self.assertEqual(done.returncode, 0, done.stderr)
                sent = tomllib.loads(self.kept.read_text(encoding="utf-8"))
                self.assertEqual(done.stdout.strip(), sent["set"]["id"])
                answers, count = sent["job"]
                self.assertEqual((answers["id"], count["id"]), (f"{sent['set']['id']}-answers", f"{sent['set']['id']}-count"))
                self.assertEqual(answers["steps"], [["bash", "benches/release-diff/job.sh", self.release, asked, "all"]])
                self.assertEqual(count["steps"], [["bash", "benches/count/night-job.sh", self.release, asked, crates]])
                self.assertEqual({job["purpose"] for job in sent["job"]}, {"builder"})

    def test_a_head_that_changes_no_crate_has_nothing_to_compare(self):
        done = self.run_sh(self.commit("docs/a.md", "three"), self.release)
        self.assertEqual((done.returncode, done.stdout, self.kept.exists()), (0, "", False), done.stderr)

    def test_an_input_that_nobody_knows_sends_nothing(self):
        for named, sent in (("owl2-dl/gird", False), ("owl2-dl/g.*", False), ("owl2-dl/grid,owl2-dl/w3c", True)):
            done = self.run_sh(self.line, self.release, named)
            self.assertEqual((done.returncode, self.kept.exists()), (0, True) if sent else (2, False), done.stderr)
            self.assertIn("" if sent else named, done.stderr)

    def test_a_head_that_the_count_will_refuse_is_told_so(self):
        for file, text, told in (("rust-toolchain.toml", "another", True), ("Cargo.toml", "[profile.release]\nlto = false\n", True), ("Cargo.toml", "[dependencies]\n", False)):
            with self.subTest(file=file, text=text):
                self.git("checkout", "-q", self.line)
                self.assertEqual("no verdict" in self.run_sh(self.commit(file, text), self.release).stderr, told)

    def test_a_release_that_is_not_in_the_heads_history_is_brought_along(self):
        self.git("checkout", "-q", "--orphan", "apart")
        apart = self.commit("crates/nrese-store/src/lib.rs", "apart")
        self.git("checkout", "-q", "-f", self.line)
        self.assertEqual(self.run_sh(self.line, apart).returncode, 0)
        held = tomllib.loads(self.kept.read_text(encoding="utf-8"))["job"][0]["inputs"][0]["source"]["rev"]
        self.git("merge-base", "--is-ancestor", apart, held)
        self.assertEqual(self.git("rev-parse", f"{held}^{{tree}}"), self.git("rev-parse", "HEAD^{tree}"))

    def test_a_page_waits_for_both_parts(self):
        Path(f"{self.kept}.status").write_text('{"state": "running"}', encoding="utf-8")
        done = self.run_sh("report", "set:x")
        self.assertEqual((done.returncode, done.stdout), (3, ""), done.stderr)
        self.assertIn("x-answers hasn't ended", done.stderr)
        done = self.run_sh("report", "set:x", "no-such-file.tsv")
        self.assertEqual((done.returncode, done.stdout), (2, ""), "a missing file isn't a loss")
