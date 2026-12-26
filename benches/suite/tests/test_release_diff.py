"""The comparison with the last release (benches/release-diff): what counts as a difference, which way it goes, and what
the list of known ones may cover. Spec: benches/release-diff/README.md.

    python benches/suite/tests/isolation.py test_release_diff
"""
import gzip
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

READS = ("benches/release-diff/", "crates/nrese-owl/src/vocab.rs", "crates/rdf/nrese-rdf/src/vocab.rs")
ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/release-diff"))
import cases  # noqa: E402
import verdict  # noqa: E402

TWO = {"word": "complete", "rows": [["<a>"], ["<b>"]]}
DOCS = {"docs/limits.md": "Such a read\nis sound-only."}
HERE = "owl2-dl/grid"

def said(word, *rows, **size):
    return {"word": word, "rows": [[r] for r in rows], **size}


def judged(old, *new, again=None, ordered=False):
    return verdict.judge({"id": "owl2-dl/grid/x#q", "ordered": ordered, "answers": [old, again or old, new[0], new[-1]]})


class Judge(unittest.TestCase):
    def test_the_direction_is_what_a_user_loses_or_gains(self):
        for direction, old, new in [
                ("LESS", TWO, said("complete", "<a>")), ("LESS", TWO, said("sound-only", "<a>", "<b>")), ("LESS", TWO, said("refused 400 bad-request")),
                ("LESS", TWO, said("the server ended")), ("LESS", said("refused 400 bad-request"), said("the server ended")),
                ("LESS", said("explained", size=4), said("explained", size=8)), ("LESS", said("does not hold"), said("refused 422 incomplete-answer")),
                ("LESS", TWO, said("sound-only", "<a>", "<b>", "<c>")), ("LESS", TWO, said("a word nobody knows", "<a>", "<b>")),
                ("OTHER", TWO, said("complete", "<a>", "<c>")), ("OTHER", said("consistent"), said("inconsistent")),
                ("MORE", TWO, said("complete", "<a>", "<b>", "<b>")), ("MORE", said("refused 400 bad-request"), TWO)]:
            with self.subTest(old=old, new=new):
                self.assertEqual(judged(old, new)["direction"], direction)

    def test_an_order_counts_only_where_the_query_asks_for_one(self):
        self.assertIsNone(judged(TWO, said("complete", "<b>", "<a>")))
        self.assertEqual(judged(TWO, said("complete", "<b>", "<a>"), ordered=True)["direction"], "OTHER")

    def test_only_the_last_release_may_disagree_with_itself(self):
        self.assertEqual(judged(TWO, TWO, again=said("complete", "<a>")), "unstable")
        self.assertEqual(judged(TWO, TWO, said("complete", "<a>"))["direction"], "LESS")


class Entries(unittest.TestCase):
    def left(self, differences, **entry):
        entry = {"says": "Reads are sound-only.", "ground": "docs/limits.md: read is sound-only.", **entry}
        return tuple(map(len, verdict.unlisted(differences, [entry], {HERE}, lambda path: DOCS.get(path, ""))))

    def test_an_entry_covers_its_case_with_this_answer_and_no_other(self):
        found = judged(TWO, said("complete", "<a>"))
        listed = {found["id"]: found["new"]}
        self.assertEqual(self.left([found], cases=listed), (0, 0))
        self.assertEqual(self.left([judged(TWO, said("complete", "<b>"))], cases=listed), (1, 1))
        self.assertEqual(self.left([], cases=listed), (0, 1), "a difference that is gone")
        for lacks in ({"says": ""}, {"ground": "docs/limits.md: read is complete."}, {"ground": "docs/limits.md"}):
            self.assertEqual(self.left([found], cases=listed, **lacks), (1, 1), lacks)

    def test_a_group_holds_the_same_rows_under_one_word_for_another(self):
        weaker = judged(TWO, said("sound-only", "<a>", "<b>"))
        group = {"input": HERE, "word": weaker["what"], "number": 1, "checksum": verdict.checksum([weaker])}
        self.assertEqual(self.left([weaker], **group), (0, 0))
        self.assertEqual(self.left([weaker, {**weaker, "id": "owl2-dl/grid/y#q"}], **group), (2, 1), "one more")
        for lost in (said("sound-only", "<a>"), said("refused 400 bad-request"), said("the server ended")):
            found = judged(TWO, lost)
            self.assertEqual(self.left([found], **group | {"word": found["what"], "checksum": verdict.checksum([found])}), (1, 1), lost)


class Premises(unittest.TestCase):
    def test_no_verdict_without_the_questions_the_rows_and_every_control(self):
        asked = {"questions": 2, "checksum": "c"}
        known = {"limit": {"unstable": 1}, "input": {HERE: {**asked, "with_rows": 1}},
                 "control": {"c": {"wants": "LESS"}, "p": {"planted": "q", "wants": "LESS"}}}
        good = {"known": known, "counts": {HERE: {"with rows": 1, "unstable": 1}}, "asked": {HERE: asked}, "controls": {"c": "LESS", "p": "LESS"}, "release": "1"}
        self.assertEqual(verdict.premises(**good), [])
        for broken in ({"counts": {HERE: {"with rows": 0, "unstable": 0}}}, {"counts": {HERE: {"with rows": 1, "unstable": 2}}},
                       {"asked": {HERE: {"questions": 1, "checksum": "c"}}}, {"controls": {"c": "MORE", "p": "LESS"}}, {"known": known | {"control": {"p": known["control"]["p"]}}}):
            self.assertEqual(len(verdict.premises(**good | broken)), 1, broken)

    def test_a_run_ends_with_0_1_or_75(self):
        known = {"limit": {"unstable": 0}, "input": {}, "control": {n: {"against": [v], "wants": "LESS"} for n, v in (("here", "1"), ("other", "2"))}}
        for here, other, end in ((said("complete"), TWO, 0), (said("complete"), said("complete"), 1), (TWO, TWO, 75)):
            with tempfile.TemporaryDirectory() as out, mock.patch("builtins.print"), mock.patch.object(verdict.tomllib, "loads", return_value=known):
                records = [{"versions": ["1", "3"]}] + [{"id": f"plain/control/{n}#q", "ordered": False, "answers": [TWO, TWO, a, a]} for n, a in (("here", here), ("other", other))]
                Path(out, "a.gz").write_bytes(gzip.compress("\n".join(map(json.dumps, records)).encode()))
                Path(out, "asked").write_text('{"plain/control": {"questions": 2}}')
                self.assertEqual(verdict.main(Path(out, "a.gz"), Path(out, "asked"), "HEAD"), end)

    def test_the_grid_holds_every_datatype_the_product_names(self):
        owl, rdf = (Path(ROOT, read).read_text(encoding="utf-8") for read in READS[1:])
        named = {f"{ns.lower()}:{n}" for ns, some in re.findall(r"^    (OWL|XSD|RDFS?) => ([^;]+);", owl, re.M) for n in re.findall(r'"(\w+)"', some)}
        named |= {f"xsd:{n}" for n in re.findall(r'"(\w+)"', re.search(r"\{\} datatypes \{(.*?)\}", rdf, re.S)[1])}
        self.assertGreater(len(named), 40)
        self.assertLessEqual(named, set(cases.TYPES))
