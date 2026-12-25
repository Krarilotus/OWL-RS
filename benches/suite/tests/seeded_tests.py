"""The tests of a crate's target and which of them draw from NRESE_FUZZ_SEED, read from the Rust sources
(for test_fuzz_targets.py, the one list's contract).

A target's tests are its #[test] functions, each by its libtest path: the module tree from the target's
root (src/lib.rs, or tests/<t>.rs, tests/<t>/main.rs), through `mod x;`, `#[path]` and inline modules. A
test draws from the seed when its body reads the variable ("NRESE_FUZZ_SEED" in code, not in a comment)
or calls a function of its target that does, at any depth (a shared helper such as a test's rng). A call
is a function's name followed by `(`, unless a `.` comes before it: names are matched, not types, so a
same-named function elsewhere in the target counts too, which errs toward a test being seeded.

Not seen: tests in an include!d file, tests a macro writes, a binary's or an example's tests, and a draw
reached only through a method call, a function pointer or a renaming `use`. The contract refuses a file that
reads the variable and that no target's walk places, so a direct read in any of these fails it.
"""
from __future__ import annotations

import re
import tomllib
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path

SEED = '"NRESE_FUZZ_SEED"'
MARK = "\x00SEED\x00"  # the variable's name in code, kept through stripping strings and comments


@dataclass(frozen=True)
class Test:
    path: str      # the libtest path: modules::name
    file: Path
    ignored: bool
    seeded: bool


# Comments, then literals: raw strings (r#"..."#), strings, chars (a lifetime has no closing quote).
TOKEN = re.compile(r'//[^\n]*|/\*.*?\*/|(?<![\w])b?r(#*)"(.*?)"\1|b?"((?:\\.|[^"\\])*)"'
                   r"|b?'(?:\\u\{[0-9a-fA-F]+\}|\\.|[^\\'])'", re.S)


def strip(text: str) -> str:
    """The code without comments; every string and char literal emptied, the variable's name kept as MARK.
    (A block comment nested in another ends at the inner end: the rest is read as code.)"""
    def token(m: re.Match) -> str:
        if m[0].startswith("/"):
            return " "
        if m[0].endswith("'"):
            return "' '"
        return MARK if (m[2] if m[2] is not None else m[3]) == SEED[1:-1] else '""'
    return TOKEN.sub(token, text)


@lru_cache(maxsize=None)
def code_of(file: Path) -> tuple[str, str]:
    """A source file's text and its stripped code."""
    raw = file.read_text(encoding="utf-8")
    return raw, strip(raw)


def block_end(code: str, start: int) -> int:
    """The index just past the block whose `{` is at start."""
    depth, i = 0, start
    while i < len(code):
        depth += {"{": 1, "}": -1}.get(code[i], 0)
        i += 1
        if depth == 0:
            return i
    return len(code)


ITEM = re.compile(r"\bmod\s+(\w+)\s*([;{])|\bfn\s+(\w+)")
TEST_ATTR = re.compile(r"#\[(?:tokio::)?test\b")


def path_attr(raw: str, name: str) -> str | None:
    """The `#[path = "..."]` of `mod name;` in the raw source (strip() empties the attribute's string)."""
    m = re.search(r'#\[path\s*=\s*"([^"]+)"\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+' + name + r'\s*;',
                  raw)
    return m[1] if m else None


def items(file: Path, prefix: list[str], base: Path, functions: dict, tests: list, seen: set,
          code: str | None = None, raw: str | None = None) -> None:
    """Walk a module's code: its functions (into `functions`, name -> bodies), its tests and its modules."""
    if code is None:
        if file in seen or not file.is_file():
            return
        seen.add(file)
        raw, code = code_of(file)
    pos = 0
    while m := ITEM.search(code, pos):
        head = code[max(0, m.start() - 400):m.start()]
        head = head[max(head.rfind("}"), head.rfind(";")) + 1:]
        if m[1]:
            name = m[1]
            if m[2] == "{":
                end = block_end(code, m.end() - 1)
                items(file, prefix + [name], base / name, functions, tests, seen, code[m.end():end - 1], raw)
                pos = end
                continue
            pos = m.end()
            if "#[path" in head and (given := path_attr(raw, name)):
                child = file.parent / given
                sub = child.parent if child.name == "mod.rs" else child.parent / child.stem
            else:
                child = next((c for c in (base / f"{name}.rs", base / name / "mod.rs") if c.is_file()), None)
                sub = base / name
            if child:
                items(child, prefix + [name], sub, functions, tests, seen)
            continue
        name = m[3]
        brace, semi = code.find("{", m.end()), code.find(";", m.end())
        if brace < 0 or 0 <= semi < brace:  # a declaration without a body (a trait's, an extern's)
            pos = m.end() if brace < 0 else semi + 1
            continue
        end = block_end(code, brace)
        body = code[brace:end]
        functions.setdefault(name, []).append(body)
        if TEST_ATTR.search(head):
            tests.append(("::".join(prefix + [name]), file, "#[ignore" in head, body))
        pos = end


@lru_cache(maxsize=None)
def package(crate_dir: Path) -> str | None:
    return tomllib.loads((crate_dir / "Cargo.toml").read_text(encoding="utf-8")).get("package", {}).get("name")


def crate_dirs(root: Path) -> dict[str, Path]:
    return {name: p.parent for p in root.glob("crates/**/Cargo.toml") if (name := package(p.parent))}


def target_root(crate_dir: Path, target: str) -> Path | None:
    if target == "lib":
        return crate_dir / "src" / "lib.rs"
    return next((c for c in (crate_dir / "tests" / f"{target}.rs", crate_dir / "tests" / target / "main.rs")
                 if c.is_file()), None)


def targets(crate_dir: Path) -> list[str]:
    """A crate's test targets: `lib` and each integration test."""
    out = ["lib"] if (crate_dir / "src" / "lib.rs").is_file() else []
    tests = crate_dir / "tests"
    if tests.is_dir():
        out += sorted({p.stem for p in tests.glob("*.rs")}
                      | {p.name for p in tests.iterdir() if (p / "main.rs").is_file()})
    return out


def tests_of(crate_dir: Path, target: str, placed: set | None = None) -> list[Test]:
    """A target's tests, each with whether it draws from the seed; the files it walked go into `placed`."""
    root = target_root(crate_dir, target)
    if root is None or not root.is_file():
        return []
    functions: dict[str, list[str]] = {}
    found: list = []
    seen: set = set()
    items(root, [], root.parent, functions, found, seen)
    if placed is not None:
        placed |= {p.resolve() for p in seen}
    seeded = {name for name, bodies in functions.items() if any(MARK in b for b in bodies)}
    calls = None
    while seeded:  # every function that calls one that draws, at any depth
        calls = re.compile(r"(?<![.\w])(?:" + "|".join(map(re.escape, sorted(seeded)))
                           + r")\s*(?:::<[^>]*>\s*)?\(")
        more = {name for name, bodies in functions.items()
                if name not in seeded and any(calls.search(b) for b in bodies)}
        if not more:
            break
        seeded |= more
    return [Test(path, file, ignored, MARK in body or bool(calls and calls.search(body)))
            for path, file, ignored, body in found]
