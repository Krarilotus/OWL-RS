"""The one list of seeded tests (scripts/lib/fuzz-targets.txt), which the seeds steps of push, quick and the nightly, the
fuzz campaign and the seed sweep read.

Spec (the seeds list, the master's form of 2 Dec 2026 and his ruling of 11:47): the list and the code
cannot drift. Every test that draws from NRESE_FUZZ_SEED, directly or through a function of its target,
has a line, or a `# not run: crate:target:path - reason` line saying why it isn't run. Every line names
a test of its target by its libtest path, so a line whose test moved, was renamed or is ignored fails
here instead of running nothing; and no line's filter (a substring, to libtest and nextest) selects a test the
list doesn't name. A file reading the variable is one the contract places in a target, so a read it can't
see (an include!d file, a binary, an example) fails here too. Which tests draw from the seed, and what the
walk doesn't see: seeded_tests.py.

Interim: this reads the sources, so a seeded test reached only through a method, a function pointer, a
renaming `use`, a macro that writes the test, a doc test or a bench target goes unseen; whether a line's test
runs is checked by the compiled inventory where the list is read (scripts/lib/target_list.py runnable). The
next package records which tests read the variable as they run and deletes this source walk.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_fuzz_targets.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

import seeded_tests

ROOT = Path(__file__).resolve().parents[3]
READS = ("scripts/lib/fuzz-targets.txt", "scripts/lib/target_list.py", "crates/**/*.rs", "crates/**/Cargo.toml",
         "benches/suite/tests/seeded_tests.py")
sys.path.insert(0, str(ROOT / "scripts" / "lib"))
import target_list  # noqa: E402  (the list's one parser, as every reader reads it)


def listed(text: str) -> tuple[list[tuple[str, str, str]], dict[tuple[str, str, str], str]]:
    """A list's lines (crate, target, path) and its tests not run, with their reasons, as the one parser
    reads them (a list it refuses fails here as it fails every reader)."""
    run, not_run = target_list.parse(text, "the list")
    return [line.key for line in run], not_run


def problems(root: Path, text: str) -> dict[str, list[str]]:
    """What the contract refuses in a tree and a list, each as crate:target:path: `missing`, a test drawing
    from the seed with neither a line nor a reason; `dead`, a line naming no test of its target (a run line, no
    test that runs: the runners skip an ignored test unless asked); `also`, a
    test a line's filter selects that the list doesn't name; `unplaced`, a file (its path) reading the seed
    that no target's walk places, whose tests the contract can't see."""
    run, not_run = listed(text)
    seeded_tests.code_of.cache_clear()  # the sources as they are now
    placed: set = set()
    tests = {(crate, target): seeded_tests.tests_of(d, target, placed)
             for crate, d in seeded_tests.crate_dirs(root).items() for target in seeded_tests.targets(d)}
    named = set(run) | set(not_run)
    out = {"missing": [], "dead": [], "also": [], "unplaced": sorted(
        f.resolve().relative_to(root.resolve()).as_posix() for f in root.glob("crates/**/*.rs")
        if seeded_tests.SEED[1:-1] in f.read_text(encoding="utf-8")
        and seeded_tests.MARK in seeded_tests.code_of(f)[1] and f.resolve() not in placed)}
    for (crate, target), found in sorted(tests.items()):
        out["missing"] += [f"{crate}:{target}:{t.path}" for t in found
                           if t.seeded and (crate, target, t.path) not in named]
    for crate, target, path in [*run, *not_run]:
        found = tests.get((crate, target), [])
        ran = (crate, target, path) in set(run)
        if path not in {t.path for t in found if not (ran and t.ignored)}:
            out["dead"].append(f"{crate}:{target}:{path}")
        elif ran:
            out["also"] += [f"{crate}:{target}:{t.path} (by {path})" for t in found
                            if path in t.path and t.path != path and (crate, target, t.path) not in set(run)]
    return out


class FuzzTargets(unittest.TestCase):
    """The list at this tree."""

    @classmethod
    def setUpClass(cls):
        cls.found = problems(ROOT, (ROOT / "scripts" / "lib" / "fuzz-targets.txt").read_text(encoding="utf-8"))

    def test_every_test_that_draws_from_the_seed_has_a_line_or_a_reason(self):
        self.assertEqual(self.found["missing"], [], "SPEC every seeded test has a line or a not-run reason")

    def test_every_line_names_a_test_of_its_target(self):
        self.assertEqual(self.found["dead"], [], "SPEC a line names a test, by its libtest path")

    def test_a_line_selects_only_tests_the_list_names(self):
        self.assertEqual(self.found["also"], [], "SPEC a line's filter selects only tests the list names")

    def test_every_file_reading_the_seed_is_placed_in_a_target(self):
        self.assertEqual(self.found["unplaced"], [], "SPEC a file reading the seed is one the contract places in a target")


PLANTED = '''

#[test]
fn a_planted_test_drawing_through_the_generator() {
    let mut next = rng(7);
    assert!(next(3) < 3);
}

#[test]
fn a_planted_test_reading_the_seed() {
    let seed = std::env::var("NRESE_FUZZ_SEED").unwrap_or_default();
    assert!(seed.len() < 100);
}

#[test]
fn a_planted_test_with_fixed_cases() {
    // NRESE_FUZZ_SEED is not read here: "NRESE_FUZZ_SEED" in a comment.
    let cases = ["NRESE_FUZZ_SEED_NOT"];
    assert_eq!(cases.len(), 1);
}
'''


class Planted(unittest.TestCase):
    """The contract over a copy of nrese-reasoner (its fifteen lines) changed as a commit could change it."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="fuzz-targets-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        crate = self.root / "crates" / "nrese-reasoner"
        shutil.copytree(ROOT / "crates" / "nrese-reasoner" / "src", crate / "src")
        shutil.copyfile(ROOT / "crates" / "nrese-reasoner" / "Cargo.toml", crate / "Cargo.toml")
        self.crate = crate
        self.list = "\n".join(line for line in (ROOT / "scripts" / "lib" / "fuzz-targets.txt")
                              .read_text(encoding="utf-8").splitlines()
                              if line.removeprefix("# not run: ").startswith("nrese-reasoner:"))

    def test_a_new_seeded_test_in_a_listed_target_is_refused_until_it_has_a_line(self):
        """The list's gap of 2 Dec: a target with lines took any new seeded test as covered."""
        self.assertEqual(problems(self.root, self.list), {"missing": [], "dead": [], "also": [], "unplaced": []})
        with open(self.crate / "src" / "tests" / "mod.rs", "a", encoding="utf-8") as f:
            f.write(PLANTED)
        found = problems(self.root, self.list)
        self.assertEqual(found["missing"], ["nrese-reasoner:lib:tests::a_planted_test_drawing_through_the_generator",
                                            "nrese-reasoner:lib:tests::a_planted_test_reading_the_seed"],
                         "SPEC a new test drawing from the seed, directly or through a helper, needs its line")
        with_lines = self.list + "\n" + "\n".join(f"nrese-reasoner:lib:tests::a_planted_test_{n}" for n in
                                                 ("drawing_through_the_generator", "reading_the_seed"))
        self.assertEqual(problems(self.root, with_lines)["missing"], [])

    def test_a_line_whose_test_moved_is_refused(self):
        """A test moved to another module keeps its name: its old line would select nothing."""
        source = self.crate / "src" / "graph_sets.rs"
        text = source.read_text(encoding="utf-8")
        self.assertEqual(text.count("\nmod tests {"), 1)
        source.write_text(text.replace("\nmod tests {", "\nmod moved {"), encoding="utf-8")
        found = problems(self.root, self.list)
        self.assertEqual(found["dead"], ["nrese-reasoner:lib:graph_sets::tests::support_sets_give_the_closure_of_each_set_of_graphs",
                                         "nrese-reasoner:lib:graph_sets::tests::updates_equal_recomputation"],
                         "SPEC a line naming no test of its target is refused")
        self.assertIn("nrese-reasoner:lib:graph_sets::moved::updates_equal_recomputation", found["missing"])

    def test_a_line_whose_test_is_ignored_is_refused(self):
        """The test runners skip an ignored test unless asked, so its line would run nothing on every seed; the
        list names such a test as not run, with its reason."""
        source = self.crate / "src" / "graph_sets.rs"
        text = source.read_text(encoding="utf-8")
        old = "    #[test]\n    fn updates_equal_recomputation() {"
        self.assertEqual(text.count(old), 1)
        source.write_text(text.replace(old, "    #[test]\n    #[ignore]\n    fn updates_equal_recomputation() {"),
                          encoding="utf-8")
        self.assertEqual(problems(self.root, self.list)["dead"],
                         ["nrese-reasoner:lib:graph_sets::tests::updates_equal_recomputation"],
                         "SPEC a line naming an ignored test is refused: it would run nothing")

    def test_an_unlisted_test_a_line_also_selects_is_refused(self):
        """libtest and nextest match a filter as a substring: a fixed test whose path holds a line's filter
        runs on every seed of that line, unnamed by the list."""
        source = self.crate / "src" / "graph_sets.rs"
        text = source.read_text(encoding="utf-8")
        old = "    #[test]\n    fn updates_equal_recomputation() {"
        self.assertEqual(text.count(old), 1)
        sibling = "    #[test]\n    fn updates_equal_recomputation_of_nothing() {}\n\n"
        source.write_text(text.replace(old, sibling + old), encoding="utf-8")
        self.assertEqual(problems(self.root, self.list)["also"],
                         ["nrese-reasoner:lib:graph_sets::tests::updates_equal_recomputation_of_nothing"
                          " (by graph_sets::tests::updates_equal_recomputation)"],
                         "SPEC a line's filter selects only tests the list names")

    def test_a_file_reading_the_seed_that_no_target_places_is_refused(self):
        """The walk doesn't follow include!, macros, binaries or examples: a seed read there would go unseen."""
        tests = self.crate / "src" / "tests"
        (tests / "planted_include.rs").write_text(PLANTED, encoding="utf-8")
        with open(tests / "mod.rs", "a", encoding="utf-8") as f:
            f.write('\ninclude!("planted_include.rs");\n')
        self.assertEqual(problems(self.root, self.list)["unplaced"], ["crates/nrese-reasoner/src/tests/planted_include.rs"],
                         "SPEC a file reading the seed is one the contract places in a target")


if __name__ == "__main__":
    unittest.main()
