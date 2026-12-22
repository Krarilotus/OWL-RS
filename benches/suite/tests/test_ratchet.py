"""The ratchet (scripts/ratchet.py): growth of a guarded count is never silent and never refused. A step of the
history that grows one needs its reason in the same step, in a file of the package's own under scripts/ratchet/.
Exit 1 is growth without a reason, 2 is "could not check"; both refuse.

Each test makes a small repository. Most count `allow` attributes: a file grown(n) holds n of them.

Run: python benches/suite/tests/isolation.py test_ratchet
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import isolation

READS = ("scripts/ratchet.py",)

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "scripts/ratchet.py"
LINE = "refs/remotes/origin/refactor/engine-v2"
SRC = "crates/a/src/"
FORBID = "#![forbid(unsafe_code)]\n"
WHY = "lint-exceptions\t+1\tthe reader needs it\n"
LIST = "crates/nrese-store/src/read_claim.rs"


def grown(n):
    return "#[allow(dead_code)]\nfn f() {}\n" * n


def listed(*entries):
    return f"const GROUNDS_NOT_ASKED: [&str; {len(entries)}] = [\n" + "".join(f'    "{e}",\n' for e in entries) + "];\n"


def reasons(package):
    return f"scripts/ratchet/{package}.tsv"


@unittest.skipUnless(shutil.which("git"), "needs git")
class Ratchet(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory(prefix="nrese-ratchet-")
        cls.addClassCleanup(temp.cleanup)
        cls.repo, cls.last = Path(temp.name), None
        cls.git("init", "-q", "-b", "line")
        script = {"scripts/ratchet.py": SCRIPT.read_text(encoding="utf-8")} if SCRIPT.exists() else {}
        cls.base = cls.commit({**script, SRC + "lib.rs": FORBID, SRC + "old.rs": grown(1)})

    def setUp(self):
        self.on_line(self.base)

    @classmethod
    def git(cls, *args, feed=""):
        # Bytes: a text-mode pipe on Windows would add CR to the feed.
        return subprocess.run(["git", "-C", str(cls.repo), *args], input=feed.encode("utf-8", "surrogateescape"),
                              check=True, capture_output=True, env=isolation.inherit(),
                              timeout=60).stdout.decode().strip()

    @classmethod
    def commit(cls, files, start=None):
        """A commit of FILES (None: deleted) on START, else on the last one made here. No work tree: one call."""
        said = ["commit refs/heads/made", "mark :1", "committer t <t@t> 1700000000 +0000", "data 0"]
        said += [f"from {start or cls.last}"] if start or cls.last else []
        for rel, text in files.items():
            said += [f"D {rel}"] if text is None else [f"M 100644 inline {rel}", f"data <<END\n{text}END"]
        cls.last = cls.git("fast-import", "--quiet", "--force", feed="\n".join([*said, "", "get-mark :1", ""]))
        return cls.last

    def merge(self, onto, *tips):
        """TIPS merged into ONTO one after the other, each a merge commit; the last."""
        self.git("checkout", "-q", "--detach", onto)
        for tip in tips:
            self.git("merge", "-q", "--no-ff", "-m", "merge", tip)
        type(self).last = self.git("rev-parse", "HEAD")
        return self.last

    def on_line(self, commit):
        self.git("update-ref", LINE, commit)

    def ratchet(self, tip, landing=None):
        done = subprocess.run([sys.executable, str(SCRIPT), tip, *(["--landing", landing] if landing else [])],
                              cwd=self.repo, capture_output=True, text=True, encoding="utf-8",
                              env=isolation.inherit(), timeout=60)
        return done.returncode, done.stdout + done.stderr

    def passes(self, tag, tip, landing=None):
        code, out = self.ratchet(tip, landing)
        self.assertEqual(code, 0, f"SPEC {tag}\n{out}")
        return out

    def asks(self, tag, tip, *wanted, landing=None):
        """It fails, and asks for exactly the lines that start as WANTED."""
        code, out = self.ratchet(tip, landing)
        self.assertEqual((code, re.findall(r"(?m)^(\S+\t\+\d+)\t", out)), (1, list(wanted)), f"SPEC {tag}\n{out}")
        return out

    def test_each_guarded_count_asks_for_its_reason_and_takes_it(self):
        # Each count grows by a number of its own, so none can stand for another.
        files = {SRC + "long.rs": "// x\n" * 4801,  # one file, eight steps
                 SRC + "texts.rs": "".join(f'const T{n}: &str = "one text \\\n over two lines";\n' for n in range(3)),
                 SRC + "items.rs": "pub fn lonely() {}\npub(crate) struct Alone;\npub const SINGLE: u8 = 1;\n",
                 SRC + "lints.rs": grown(2) + "#![expect(\n    dead_code)]\n#[cfg_attr(not(test), allow(x))]\n",
                 SRC + "unsafes.rs": "fn f() { unsafe { g() } }\n" * 5,
                 **{f"crates/c{n}/src/lib.rs": "// no forbid\n" for n in range(6)},
                 SRC + "charges.rs": "".join(f"fn read_charged_{n}() {{}}\n" for n in range(7)),
                 SRC + "optouts.rs": "".join(f"fn f() {{ g({form}) }}\n" for form in (
                     "&mut Poll::unstopped()", '"https://example.org", NEVER', "crate::eval::NEVER", "&Poller::never()",
                     "&StopSource::none()", 'StopSignal::never("one row")', "'\"', Unmetered, '\"'",
                     "/* once */ NEVER_CANCELLED", "&|| false"))}
        wanted = ["file-steps\t+8", "repeated-texts\t+2", "unused-public\t+3", "lint-exceptions\t+4",
                  "unsafe-sites\t+5", "crates-without-forbid\t+6", "charged\t+7", "opt-outs\t+9"]
        out = self.asks("asks", self.commit(files, self.base), *wanted)
        for named in (SRC + "long.rs", "one text", "lonely", "Alone", "SINGLE", SRC + "lints.rs", SRC + "unsafes.rs",
                      "crates/c5/src/lib.rs", "read_charged_6", SRC + "optouts.rs"):
            self.assertIn(named, out, "SPEC asks: it names what grew")
        lines = re.findall(r"(?m)^\S+\t\+\d+\t.*$", out)
        unwritten = self.commit({reasons("x"): "\n".join(lines) + "\n"})
        self.asks("the lines as printed, no reason written", unwritten, *wanted)
        written = "".join(f"{line}\ta reason\n" for line in wanted)
        self.passes("takes", self.commit({reasons("x"): written}))
        self.passes("takes, behind a byte-order mark", self.commit({reasons("x"): "\ufeff" + written}))

    def test_it_says_how_many_more_there_are_than_it_names(self):
        out = self.asks("ten named", self.commit({f"{SRC}x{n}.rs": grown(1) for n in range(12)}, self.base),
                        "lint-exceptions\t+12")
        self.assertEqual((out.count("+1 " + SRC), "and 2 more" in out), (10, True), f"SPEC the rest is counted\n{out}")

    def test_what_does_not_grow_a_count_asks_nothing(self):
        self.passes("a fall", self.commit({SRC + "old.rs": None}, self.base))
        self.passes("none of these grows a count", self.commit({
            SRC + "full.rs": "// x\n" * 600,  # a step is what passes 600 lines
            SRC + "used.rs": "#[used]\npub static LONELY: u8 = 1;\n",  # exists to be found in a binary
            "crates/a/src/x_tests.rs": grown(3), "crates/a/tests/t.rs": grown(3),
            SRC + "inline.rs": "#[cfg(test)]\nmod tests {\n" + grown(3) + "}\n",
            SRC + "comment.rs": "// unsafe { #[allow(x)] }\n",
            SRC + "shared.rs": "pub fn shared() {}\n",  # used in the next file, whose repeated value is no text
            SRC + "numbers.rs": "const M: u8 = 7;\nconst N: u8 = 7;\nfn g() { shared() }\n",
            SRC + "old.rs": None, SRC + "moved.rs": grown(1),
            # An opt-out's import and its definition, and its name in a comment or a string, are none.
            SRC + "imports.rs": "use crate::eval::{NEVER, Poller};\npub(crate) use held::{\n    Unmetered,\n};\n"
                                "#[cfg(unix)] use x::NEVER;\n",
            SRC + "defines.rs": "struct Unmetered;\nimpl Meter for Unmetered {}\nconst NEVER: Stop = &never;\n"
                                "const NEVER_CANCELLED: &(dyn Fn() -> bool + Sync) = &|| false;\n"
                                "fn unstopped() -> Poll {\n    static NEVER: fn() -> bool = || false;\n"
                                "    Poll::new(&NEVER).expect(\"never stops\")\n}\n",
            SRC + "names.rs": "// NEVER, || false\nfn f() { unreachable!(\"NEVER doesn't stop\") }\n"
                              'fn g() { h("NEVER https://example.org", "two\nlines, NEVER", r#"a "raw" NEVER"#) }\n'
                              "/* NEVER /* nested */ and\n   Unmetered */\n"}, self.base))

    def test_the_list_of_grounds_not_asked_may_only_shrink(self):
        held = self.commit({LIST: listed("raw: consistency", "raw: input")}, self.base)
        self.assertIn("starts with 2 distinct entries", self.passes("list: new", held), "SPEC list: new, it says how many")
        self.on_line(held)
        more, other = ("raw: consistency", "raw: input", "count: input"), ("raw: consistency", "raw: closure")
        unknown = {reasons("x"): "GROUNDS_NOT_ASKED\t+1\tthe route needs it\n"}
        for name, entries, refused, reason in (
                ("added", more, "count: input", {}),
                ("added, with a reason for it", more, "count: input", unknown),
                ("swapped, with a reason for a count", other, "raw: closure", {reasons("x"): WHY})):
            with self.subTest(name):
                code, out = self.ratchet(self.commit({LIST: listed(*entries), **reason}, held))
                self.assertEqual((code, f'+ "{refused}"' in out), (1, True), f"SPEC list {name}: a reason helps\n{out}")
                self.assertNotIn('+ "raw: consistency"', out, "SPEC list: only the new entry is named")
        beside = listed("raw: consistency", "raw: input").replace(",\n", ", /* the raw store */ // \"x\",\n")
        self.passes("list: comments beside its entries", self.commit({LIST: beside}, held))
        self.passes("list: an entry leaves", self.commit({LIST: listed("raw: input")}, held))
        self.passes("list: the last entry leaves", self.commit({LIST: listed()}, held))

    def test_a_list_gone_or_unreadable_could_not_be_checked(self):
        held = self.commit({LIST: listed("raw: input")}, self.base)
        plain, built = listed("raw: input"), 'const GROUNDS_NOT_ASKED: [&str; 1] = [concat!("raw", ": input")];\n'
        for name, start, text in (("gone", held, "// GROUNDS_NOT_ASKED was here\n"), ("its file gone", held, None),
                                  ("commented out", held, f"/*\n{plain}*/\n"),
                                  ("only in a string", held, f"fn f() {{ g(r#\"{plain}\"#) }}\n"),
                                  ("only in a test module", held, f"#[cfg(test)]\nmod tests {{\n{plain}}}\n"),
                                  ("unreadable", held, built), ("new and unreadable", self.base, built),
                                  ("declared twice", held, f"#[cfg(unix)]\n{plain}#[cfg(windows)]\n{built}"),
                                  ("two plain ones", held, plain + plain)):
            with self.subTest(name):
                self.on_line(start)
                code, out = self.ratchet(self.commit({LIST: text}, start))
                self.assertEqual((code, "GROUNDS_NOT_ASKED" in out), (2, True), f"SPEC list {name}\n{out}")
        self.on_line(self.base)
        named = '// GROUNDS_NOT_ASKED comes later\nfn f() { g("GROUNDS_NOT_ASKED") }\n'
        out = self.passes("list in neither", self.commit({LIST: named}, self.base))
        self.assertNotIn("GROUNDS_NOT_ASKED", out, "SPEC list in neither: nothing is asked or said")

    def test_in_a_train_one_packages_saving_does_not_cover_anothers_growth(self):
        saves = self.commit({SRC + "old.rs": None}, self.base)
        grows = self.commit({SRC + "x.rs": grown(1)}, self.base)
        first = self.merge(self.base, saves)
        self.passes("train: the saving", first, landing=self.base)
        out = self.asks("train", self.merge(first, grows), "lint-exceptions\t+1", landing=self.base)
        self.assertIn(SRC + "x.rs", out)
        self.assertIn("in the package, before its merge", out, "SPEC train: a reason on top would be another step's")

    def test_in_a_landing_the_plain_commits_between_two_merges_are_one_step(self):
        side = self.commit({"side.txt": "side\n"}, self.base)
        self.commit({SRC + "x.rs": grown(1)}, self.merge(self.base, side))
        plain = self.commit({reasons("x"): WHY})
        self.passes("plain commits", self.merge(plain, self.commit({"b.txt": "b\n"}, side)), landing=self.base)

    def test_a_landing_whose_base_is_not_on_its_chain_is_to_be_rebuilt(self):
        train = self.merge(self.base, self.commit({"a.txt": "a\n"}, self.base))
        moved = self.commit({"line.txt": "moved\n"}, self.base)
        code, out = self.ratchet(self.merge(train, moved), landing=moved)
        self.assertEqual((code, "rebuild on the line" in out), (2, True), f"SPEC off the chain\n{out}")

    def test_a_package_that_merged_a_sibling_gives_its_reason_at_the_tip(self):
        sibling = self.commit({"s.txt": "s\n"}, self.base)
        merged = self.merge(self.commit({SRC + "x.rs": grown(1)}, self.base), sibling)
        self.asks("sibling: no reason yet", merged, "lint-exceptions\t+1")
        self.passes("sibling", self.commit({reasons("x"): WHY}))

    def test_a_package_that_merged_the_line_is_judged_on_its_own_growth(self):
        # Without --landing it is a package, whatever its history looks like; scripts/check.sh says which it is.
        package = self.commit({SRC + "x.rs": grown(1)}, self.base)
        moved = self.commit({SRC + "l.rs": grown(2)}, self.base)
        self.on_line(moved)
        self.asks("merged line", self.merge(package, moved), "lint-exceptions\t+1")
        self.passes("merged line", self.commit({reasons("x"): WHY}))

    def test_a_package_is_judged_from_where_it_left_the_line(self):
        self.on_line(self.commit({SRC + "old.rs": None}, self.base))
        self.passes("behind the line", self.commit({"a.txt": "a\n"}, self.base))
        self.on_line(self.base)
        self.commit({SRC + "old.rs": None}, self.base)  # its first push; the second brings the file back
        out = self.passes("pushed twice", self.commit({SRC + "old.rs": grown(1)}))
        self.assertIn(self.base[:7], out, "SPEC the base is named")
        self.assertIn(self.git("show", "-s", "--format=%cs", self.base), out, "SPEC with its date")

    def test_two_packages_with_one_reason_text_both_count(self):
        one = self.commit({SRC + "x.rs": grown(1), reasons("x"): WHY}, self.base)
        two = self.commit({SRC + "y.rs": grown(1), reasons("y"): WHY}, self.base)
        self.passes("one text", self.merge(self.base, one, two), landing=self.base)

    def test_a_reverted_packages_reason_covers_nothing(self):
        one = self.commit({SRC + "x.rs": grown(1), reasons("x"): WHY}, self.base)
        landed = self.merge(self.base, one)
        two = self.commit({SRC + "y.rs": grown(2), reasons("y"): WHY}, landed)
        reverted = self.commit({SRC + "x.rs": None, reasons("x"): None}, landed)
        self.asks("reverted", self.merge(reverted, two), "lint-exceptions\t+1", landing=reverted)

    def test_an_old_reason_edited_renamed_or_deleted_covers_nothing(self):
        landed = self.commit({SRC + "x.rs": grown(1), reasons("x"): WHY}, self.base)
        self.on_line(landed)
        growth = {SRC + "y.rs": grown(1)}
        for name, files in {"edited": {reasons("x"): WHY.replace("needs", "wants")},
                            "renamed": {reasons("x"): None, reasons("z"): WHY},
                            "deleted beside a new one": {reasons("x"): None, reasons("y"): WHY}}.items():
            with self.subTest(name):
                self.asks(name, self.commit({**growth, **files}, landed), "lint-exceptions\t+1")
        self.passes("deleted in a change of its own", self.commit({reasons("x"): None}, landed))

    def test_a_release_push_is_not_asked_for_the_lines_old_growth(self):
        line = self.commit({SRC + "x.rs": grown(3)}, self.base)
        self.on_line(line)
        self.passes("release", self.merge(self.commit({"m.txt": "main\n"}, self.base), line))

    def test_what_it_cannot_check_it_refuses_with_an_exit_of_its_own(self):
        unreadable = self.commit({SRC + "x.rs": "// \udcff\n"}, self.base)
        broken, silent, ends = (self.commit({"scripts/ratchet.py": own}, self.base) for own in (
            "def judge(\n", "def judge(tip, base, landing):\n    pass\n", "raise SystemExit(0)\n"))
        for name, tip, landing, said in (("a file that isn't text", unreadable, None, SRC + "x.rs"),
                                         ("the tip's own copy is broken", broken, None, "SyntaxError"),
                                         ("the tip's own copy gives no answer", silent, None, "TypeError"),
                                         ("the tip's own copy ends itself", ends, None, "SystemExit"),
                                         ("git fails: no such base", self.base, "f" * 40, "no base")):
            with self.subTest(name):
                code, out = self.ratchet(tip, landing)
                self.assertEqual((code, said in out), (2, True), f"SPEC could not check\n{out}")
        self.git("update-ref", "-d", LINE)
        code, out = self.ratchet(self.base)
        self.assertEqual((code, "no base" in out, LINE in out), (2, True, True), f"SPEC no base\n{out}")

    def test_a_tip_without_the_script_fails_only_where_its_base_has_it(self):
        gone = self.commit({"scripts/ratchet.py": None, SRC + "x.rs": grown(1)}, self.base)
        code, out = self.ratchet(gone)
        self.assertEqual((code, "scripts/ratchet.py" in out), (2, True), f"SPEC script gone\n{out}")
        self.on_line(gone)
        out = self.passes("script in neither", self.commit({SRC + "y.rs": grown(1)}, gone))
        self.assertIn("not checked", out)

    def test_the_tips_own_copy_judges(self):
        own = "def judge(tip, base, landing):\n    print('the tip judges')\n    return 0\n"
        out = self.passes("own copy", self.commit({"scripts/ratchet.py": own, SRC + "x.rs": grown(1)}, self.base))
        self.assertIn("the tip judges", out)


if __name__ == "__main__":
    unittest.main()
