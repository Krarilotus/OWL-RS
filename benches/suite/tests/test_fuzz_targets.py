"""The one list of seeded tests (scripts/lib/fuzz-targets.txt), which the push tier's seeds step, the
fuzz campaign and the seed sweep read.

Spec (the seeds-list package, form accepted 2 Dec 2026): the list is the one list of every test that
draws its cases from NRESE_FUZZ_SEED; the seed sweep reads it; a suite contract checks that every file
reading the variable has an entry for its crate and target, a test it reads it in but doesn't run
named with its reason (`# not run: crate:target:path - reason`). A line names its test by its whole
path: a line whose test is gone selects nothing, and one whose filter also matches a test the list
doesn't name runs that test on every seed. What this reads is the test's name in its target, not its
module path: a test moved to another module or file under its old name is not seen here.

Run: python benches/suite/tests/isolation.py discover -s benches/suite/tests -p test_fuzz_targets.py
An assertion tagged `SPEC <tag>` states the behaviour its test is for.
"""
import re
import tomllib
import unittest
from functools import lru_cache
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
READS = ("scripts/lib/fuzz-targets.txt", "crates/**/*.rs", "crates/**/Cargo.toml")

NOT_RUN = re.compile(r"^# not run: (\S+) - (\S.*)$")
READ = re.compile(r'"NRESE_FUZZ_SEED"')


def listed() -> tuple[list[tuple[str, str, str]], dict[tuple[str, str, str], str]]:
    """The list's lines (crate, target, path) and its tests not run, with their reasons."""
    run, not_run = [], {}
    for line in (ROOT / "scripts" / "lib" / "fuzz-targets.txt").read_text(encoding="utf-8").splitlines():
        if m := NOT_RUN.match(line):
            not_run[tuple(m[1].split(":", 2))] = m[2]
        elif line.strip() and not line.startswith("#"):
            run.append(tuple(line.split()[0].split(":", 2)))
    return run, not_run


@lru_cache(maxsize=None)
def package(crate_dir: Path) -> str | None:
    manifest = tomllib.loads((crate_dir / "Cargo.toml").read_text(encoding="utf-8"))
    return manifest.get("package", {}).get("name")


def place(path: Path) -> tuple[str, str] | None:
    """A Rust source's crate (its Cargo.toml's package) and test target: `lib` under src/, the
    integration test under tests/ (tests/<t>.rs or tests/<t>/...); None elsewhere."""
    crate_dir = next((d for d in path.parents if (d / "Cargo.toml").is_file()), None)
    if crate_dir is None or not (name := package(crate_dir)):
        return None
    parts = path.relative_to(crate_dir).parts
    if len(parts) > 1 and parts[0] == "src":
        return name, "lib"
    if len(parts) > 1 and parts[0] == "tests":
        return name, Path(parts[1]).stem
    return None


@lru_cache(maxsize=None)
def placed() -> dict[Path, tuple[str, str] | None]:
    """Every Rust source under crates/ with its crate and target."""
    return {p: place(p) for p in sorted(ROOT.glob("crates/**/*.rs"))}


def sources(crate: str, target: str) -> list[Path]:
    """The Rust sources of a crate's target (`lib` or an integration test)."""
    return [p for p, where in placed().items() if where == (crate, target)]


class FuzzTargets(unittest.TestCase):
    def test_every_file_that_reads_the_seed_has_a_line_for_its_target(self):
        run, not_run = listed()
        targets = {(c, t) for c, t, _ in run} | {(c, t) for c, t, _ in not_run}
        missing = []
        for path, where in placed().items():
            if READ.search(path.read_text(encoding="utf-8")) and where not in targets:
                missing.append(f"{path.relative_to(ROOT).as_posix()} ({where and ':'.join(where)})")
        self.assertEqual(missing, [], "SPEC every file reading NRESE_FUZZ_SEED has a line for its crate and target")

    def test_every_line_names_one_test_of_its_target(self):
        run, not_run = listed()
        by_target: dict[tuple[str, str], set[str]] = {}
        for crate, target, path in run:
            by_target.setdefault((crate, target), set()).add(path.rsplit("::", 1)[-1])
        functions: dict[tuple[str, str], set[str]] = {}
        for crate, target, path in [*run, *not_run]:
            with self.subTest(f"{crate}:{target}:{path}"):
                names = functions.setdefault((crate, target), {
                    n for p in sources(crate, target) for n in re.findall(r"\bfn (\w+)", p.read_text(encoding="utf-8"))})
                name = path.rsplit("::", 1)[-1]
                self.assertIn(name, names, "SPEC a line names a test of its target")
                # libtest and nextest match a substring of the test's path: another test whose name holds
                # this one (begins with it, behind the line's module path) is run too, which is right
                # only when the list names it as well.
                also = [n for n in names if n != name and (n.startswith(name) if "::" in path else name in n)]
                self.assertEqual(sorted(set(also) - by_target.get((crate, target), set())), [],
                                 "SPEC a line selects only tests the list names")


if __name__ == "__main__":
    unittest.main()
