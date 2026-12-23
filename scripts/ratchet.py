#!/usr/bin/env python3
"""The ratchet: a guarded count of the product code never grows without a reason in the same change.

    python scripts/ratchet.py TIP                  a package: one step, to TIP from the newest commit of origin's
                                                   line that TIP contains
    python scripts/ratchet.py TIP --landing BASE   a landing: every package merged on TIP's first-parent chain from
                                                   BASE is such a step, to its own head, so its place changes
                                                   nothing; so are the plain commits between two merges

Growth is allowed, with its reason in a file of the package's own, scripts/ratchet/<package>.tsv:

    measure<tab>+n<tab>reason

A step's cover is the sum of n over all reason files at its end minus the sum at its start, so an old reason
covers nothing, edited or renamed. Delete old reason files in a change of their own. Large files may grow by
100 lines together without one (FREE); above that the reason covers the whole growth, and above 300 (MUCH) it
says how the package splits the file, or where else the code would go.

One list may only shrink over the whole landing, and no reason helps: GROUNDS_NOT_ASKED, once the code has it.

It reads commits, never the work tree, and TIP's own copy of this file judges. Product code is every .rs file
under crates/ outside tests, benches and examples, without its column-0 `#[cfg(test)] mod x { }` blocks.

Exit: 0 no growth without a reason, or nothing to check; 1 growth without a reason; 2 it could not check.
"""
from __future__ import annotations

import re
import subprocess
import sys
from collections import Counter, defaultdict
from functools import cache
from types import SimpleNamespace

LINE = "refs/remotes/origin/refactor/engine-v2"
SELF, REASONS = "scripts/ratchet.py", "scripts/ratchet/"
STEP = 600  # a product file with more lines is large
GUARDED = {
    "large-file-lines": f"product lines above the {STEP}th of their file",
    "repeated-texts": "text constants defined again",
    "unused-public": "public items named nowhere else",
    "lint-exceptions": "allow and expect attributes",
    "unsafe-sites": "uses of unsafe",
    "crates-without-forbid": "crate roots without forbid(unsafe_code)",
    "charged": 'functions with "charged" in the name',
    "opt-outs": "work that opts out of a stop or a charge",
}
FREE = {"large-file-lines": 100}
WHY = {"large-file-lines": "<why this file is the owning place, or what the change does to split it>"}
MUCH, SPLIT = 300, "<what the package does to split the file, or the name of the module the code would go to instead>"
GONE = {"file-steps"}  # measures of before: their reasons stay until the old files are deleted
LIST, LIST_AT = "GROUNDS_NOT_ASKED", "crates/nrese-store/src/read_claim.rs"
WORD = re.compile(r"\b[A-Za-z_]\w*\b")
ITEM = re.compile(r"^[ \t]*pub(?:\([^)]*\))? (?:const |async |unsafe |extern \"C\" )*"
                  r"(?:fn|struct|enum|trait|type|const|static|union) (\w+)", re.M)
USED = re.compile(r"#\[used\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*pub(?:\([^)]*\))? static (\w+)")
TEXT = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))? )?const \w+: [^=;]+? =\s*((?:\"(?:[^\"\\]|\\.)*\"|[^;\"])+);", re.M | re.S)
LINT = re.compile(r"#!?\[\s*(?:cfg_attr\([^\]]*?\b)?(?:allow|expect)\s*\(")
FORBID = re.compile(r"#!\[forbid\([^)]*\bunsafe_code\b")
CHARGED = re.compile(r"\bfn (\w*charged\w*)\s*[<(]")
OPT_OUT = re.compile(r"\b(?:Poll::unstopped|Poller::never|StopSource::none|StopSignal::never)\("
                     r"|\b(?:NEVER(?:_CANCELLED)?|Unmetered)\b|\|\| ?false\b")
# What names an opt-out and is none: an import, the opt-out's own definition.
NO_OPT_OUT = re.compile(r"\buse [^;]*;|\b(?:const|static|struct|for) (?:NEVER(?:_CANCELLED)?|Unmetered)\b[^;{]*"
                        r"|\bfn (?:never|unstopped)\([^)]*\)[^;{]*\{[^{}]*\}")
# Comments (a block one may hold others), then raw strings, strings and characters (a lifetime has no closing quote).
TOKEN = re.compile(r"""//[^\n]*|/\*(?:/\*.*?\*/|.)*?\*/|\bb?r(#*)".*?"\1|"(?:\\.|[^"\\])*\""""
                   r"""|'(?:\\u\{\w+\}|\\x\w\w|\\.|[^\\'])'""", re.S)
DECLARED = re.compile(rf"\b(?:const|static) {LIST}\b")
ENTRIES = re.compile(rf'const {LIST}: [^=]*=\s*&?\[((?:\s*"[^"\\]*",?)*)\s*\];')
REASON = re.compile(r"(\S+)\t\+(\d+)\t\s*[^\s<].*")


def git(*args: str, feed: bytes | None = None) -> bytes:
    return subprocess.run(["git", "--no-replace-objects", *args], input=feed, capture_output=True, check=True).stdout


def blobs(names: dict[str, str]) -> dict[str, str]:
    """The text of each blob there is of NAMES: an id or COMMIT:PATH -> the path to name it by."""
    raw, at, texts = git("cat-file", "--batch", feed="".join(f"{name}\n" for name in names).encode()), 0, {}
    for name in names:
        end = raw.index(b"\n", at)
        header, at = raw[at:end].split(), end + 1
        if header[-1] != b"missing":
            try:
                texts[name] = raw[at:at + int(header[2])].decode("utf-8-sig")  # PowerShell 5.1 writes the mark
            except UnicodeDecodeError as error:
                raise ValueError(f"{names[name]} isn't UTF-8 text") from error
            at += int(header[2]) + 1
    return texts


@cache
def named(commit: str) -> str:
    return git("show", "-s", "--format=%h (%cs)", commit).decode().strip()


def is_product(path: str) -> bool:
    *folders, name = path.split("/")
    return (folders[:1] == ["crates"] and not {"tests", "benches", "examples"} & set(folders)
            and name != "tests.rs" and not name.endswith(("_tests.rs", "_test.rs"))
            and "nrese-fuzz" not in path and "nrese-sparql-reference" not in path)


def split_tests(text: str) -> tuple[list[str], list[str]]:
    """The lines outside and inside the column-0 `#[cfg(test)] mod x { }` blocks."""
    lines, product, tests, i = text.splitlines(), [], [], 0
    while i < len(lines):
        end = i
        if lines[i].startswith("#[cfg(test)]"):
            j = i + 1
            while j < len(lines) and lines[j].startswith("#["):
                j += 1
            if j < len(lines) and re.match(r"(pub(\(.*\))? )?mod \w+ \{", lines[j]):
                end = next((k for k in range(j, len(lines)) if lines[k].startswith("}")), len(lines)) + 1
        if end > i:
            tests += lines[i:end]
            i = end
        else:
            product.append(lines[i])
            i += 1
    return product, tests


def words(text: str) -> list[str]:
    return WORD.findall(re.sub(r"//.*", "", text))


def blank(text: str, literals: bool = True) -> str:
    """TEXT with its comments, and unless told not to its literals, as spaces: everything else keeps its place."""
    return TOKEN.sub(lambda m: " " * len(m[0]) if literals or m[0][0] == "/" else m[0], text)


def read(text: str, product: bool) -> SimpleNamespace:
    """What one file gives the counts. `again`: the words that keep an item of that name from being unused."""
    if not product:
        every = set(words(text))
        return SimpleNamespace(words=every, again=every)
    lines, tests = split_tests(text)
    text = "\n".join(lines)
    code = re.sub(r"//.*", "", text)
    counted, tested = Counter(WORD.findall(code)), set(words("\n".join(tests)))
    return SimpleNamespace(
        lines=lines, words=tested | counted.keys(), again=tested | {w for w, n in counted.items() if n > 1},
        items=set(ITEM.findall(code)) - set(USED.findall(code)), charged=CHARGED.findall(code),
        texts=[value.strip() for value in TEXT.findall(text) if '"' in value],
        lints=len(LINT.findall(code)), unsafe=counted["unsafe"], forbids=bool(FORBID.search(code)),
        opt_outs=len(OPT_OUT.findall(NO_OPT_OUT.sub("", blank(text)))) if OPT_OUT.search(text) else 0)


def count(files: dict[str, SimpleNamespace]) -> dict[str, Counter]:
    """Each guarded count of a tree, by the file or item it stands at."""
    found = {measure: Counter() for measure in GUARDED}
    once, again, texts = set(), set(), defaultdict(list)
    for file in files.values():
        again |= file.again | (once & file.words)
        once |= file.words
    for path, file in files.items():
        if not is_product(path):
            continue
        found["large-file-lines"][path] = max(len(file.lines) - STEP, 0)
        found["lint-exceptions"][path] = file.lints
        found["unsafe-sites"][path] = file.unsafe
        found["opt-outs"][path] = file.opt_outs
        found["crates-without-forbid"][path] = path.endswith(("/src/lib.rs", "/src/main.rs")) and not file.forbids
        found["charged"].update(f"{name} in {path}" for name in file.charged)
        found["unused-public"].update(f"{name} in {path}" for name in file.items - again)
        for text in file.texts:
            texts[text].append(path)
    for text, paths in texts.items():
        found["repeated-texts"][f"{text[:80]} in {', '.join(sorted(set(paths)))}"] += len(paths) - 1
    return found


def reasons(files: dict[str, str]) -> tuple[Counter, set[str]]:
    """The sum of n per measure over the reason FILES, and the lines that give no reason, each with why not."""
    cover, bad = Counter(), set()
    for path, text in files.items():
        for line in filter(str.strip, text.splitlines()):
            row = REASON.fullmatch(line)
            if row and row[1] in GUARDED:
                cover[row[1]] += int(row[2])
            else:
                why = "no longer counted" if line.split("\t")[0] in GONE else \
                    "covers nothing (not a measure, +n and a reason, one tab between them)"
                bad.add(f"{why}: {path}: {line}")
    return cover, bad


def entries(text: str) -> set[str] | None:
    """The list's entries in TEXT, or None where its code doesn't declare the list."""
    places = [m.start() for m in DECLARED.finditer(blank(text))]
    if not places:
        return None
    found = ENTRIES.match(blank(text, literals=False), places[0])
    if len(places) > 1 or not found:
        raise ValueError(f"{LIST} in {LIST_AT} isn't one array of plain texts")
    return set(re.findall(r'"[^"]*"', found[1]))


def left_at(line: str, head: str) -> str:
    """The newest commit of LINE that HEAD contains, on LINE's first-parent chain. Not `git merge-base`: a package that
    landed in part has several, and the one git names can lack what others have landed."""
    rows = git("rev-list", "--first-parent", "--parents", line, f"^{head}").decode().splitlines()
    return rows[-1].split()[1] if rows else line


def landing_steps(base: str, tip: str) -> list[tuple[str, str]] | None:
    """The steps from BASE to TIP, a package's to its own head, or None where BASE isn't on TIP's first-parent chain."""
    rows = git("rev-list", "--first-parent", "--parents", "--reverse", f"{base}..{tip}").decode().splitlines()
    if (rows[0].split()[1:2] if rows else [tip]) != [base]:
        return None
    steps, start = [], base
    for commit, first, *others in map(str.split, rows):
        if others:
            steps += [(start, first)] * (start != first) + [(left_at(base, head), head) for head in others]
            start = commit
    return steps + [(start, tip)] * (start != tip)


def show_lines(old: dict[str, SimpleNamespace], new: dict[str, SimpleNamespace]) -> None:
    """The printed part. A line moved within its crate counts as neither added nor removed."""
    before, after = ({p: f for p, f in side.items() if is_product(p)} for side in (old, new))
    crates = defaultdict(lambda: (Counter(), Counter()))
    for side, files, other in ((0, before, after), (1, after, before)):
        for path, file in files.items():
            if other.get(path) is not file:
                crates[path.split("/src/")[0]][side].update(file.lines)
    changed = {crate: ((b - a).total(), (a - b).total()) for crate, (a, b) in sorted(crates.items())}
    totals = [sum(len(f.lines) for f in side.values()) for side in (before, after)]
    large = [sum(len(f.lines) > STEP for f in side.values()) for side in (before, after)]
    print(f"  product lines {totals[0]} -> {totals[1]}, added {sum(a for a, _ in changed.values())}, "
          f"removed {sum(r for _, r in changed.values())}")
    for crate, (added, removed) in changed.items():
        print(f"    {crate} +{added} -{removed}")
    print(f"  product files over {STEP} lines {large[0]} -> {large[1]}")
    for path in sorted(before.keys() - after.keys()):
        print(f"  no longer a product file: {path}")


def judge(tip: str, base: str, landing: bool) -> int:
    steps = landing_steps(base, tip) if landing else [(base, tip)]
    if steps is None:
        print(f"ratchet: {named(base)} isn't on the first-parent chain of {named(tip)}: rebuild on the line")
        return 2
    trees, whole = {}, (base, tip)
    for commit in dict.fromkeys(c for step in [*steps, whole] for c in step):
        rows = (row.split("\t", 1) for row in git("ls-tree", "-r", "-z", commit).decode().split("\0") if row)
        trees[commit] = {path: entry.split()[2] for entry, path in rows
                         if path.endswith(".rs") or path == SELF or path.startswith(REASONS)}
    changed = [step for step in [*steps, whole] if trees[step[0]] != trees[step[1]]]
    needed = {c for step in [*changed, whole] for c in step} if changed else set()
    texts = blobs({blob: path for c in needed for path, blob in trees[c].items()})
    seen, files, counts, code, grew = {}, {}, {}, 0, {}
    for commit in needed:
        files[commit] = {}
        for path, blob in trees[commit].items():
            if path.endswith(".rs"):
                key = blob, is_product(path)
                if key not in seen:
                    seen[key] = read(texts[blob], key[1])
                files[commit][path] = seen[key]
        counts[commit] = count(files[commit])
    for start, end in steps:
        print(f"ratchet: {named(start)} to {named(end)}")
        if (start, end) not in changed:
            print("  no Rust file or reason changed")
            continue
        show_lines(files[start], files[end])
        sides = [reasons({p: texts[b] for p, b in trees[c].items() if p.startswith(REASONS)}) for c in (start, end)]
        for row in sorted(sides[1][1] - sides[0][1]):
            print(f"  {row}")
        asked = []
        for measure, meaning in GUARDED.items():
            old, new = counts[start][measure], counts[end][measure]
            growth, cover = new.total() - old.total(), sides[1][0][measure] - sides[0][0][measure]
            print(f"  {measure} {old.total()} -> {new.total()}" + (f", reasons for {cover}" if cover else ""))
            grew[end, measure] = growth
            if growth > max(cover, FREE.get(measure, 0)):
                large = measure == "large-file-lines"  # every file is named, with its new length
                why = SPLIT if large and growth > MUCH else WHY.get(measure, "<why>")
                asked.append(f"{measure}\t+{growth - cover}\t{why}")
                moved = sorted((new[k] - old[k], k) for k in new.keys() | old.keys() if new[k] != old[k])[::-1]
                print(f"    {meaning}: {growth} more, and no reason for {growth - cover}")
                now = {p: f", now {len(files[end][p].lines)} lines" for _, p in moved if large and p in files[end]}
                shown = moved if large else moved[:10]
                print("".join(f"      {n:+} {key}{now.get(key, '')}\n" for n, key in shown)
                      + (f"      and {len(moved) - 10} more\n" if len(moved) > len(shown) else ""), end="")
        if asked:
            code = 1
            print(f"  Undo the growth, or give its reason in a file of the package's own, {REASONS}<package>.tsv"
                  + (",\n  in the package, before its merge" if landing else "")
                  + "\n  (old reasons are deleted in a change of their own):")
            print("\n".join(asked))
    if landing:  # for information; what a package has from another one of the landing is counted once
        chain = git("rev-list", "--first-parent", f"{base}..{tip}").decode().split()
        heads = {end for _, end in steps} - {*chain}
        apart = {*chain, *(git("merge-base", "--independent", *heads).decode().split() if heads else ())}
        more = {m: counts[tip][m].total() - counts[base][m].total() - sum(grew.get((end, m), 0) for end in apart)
                for m in GUARDED} if changed else {}
        said = ", ".join(f"{measure} {n:+}" for measure, n in more.items() if n)
        print(f"ratchet: the whole landing adds {'' if said else 'nothing '}beyond its steps{said and ': ' + said}"
              " (asked of nobody)")
    if changed:
        old, new = (entries("\n".join(files[c][LIST_AT].lines) if LIST_AT in files[c] else "") for c in whole)
        if new is None and old is not None:
            raise ValueError(f"{LIST} is gone from {LIST_AT}; an empty one stays")
        if old is None and new is not None:
            print(f"  {LIST} is new, starts with {len(new)} distinct entries")
        elif new is not None:
            print(f"  {LIST} {len(old)} -> {len(new)} distinct entries")
            if added := new - old:
                code = 1
                print(f"    it may only shrink, no reason helps; new in {LIST_AT}:")
                print("\n".join(f"      + {entry}" for entry in sorted(added)))
    return code


def main(args: list[str]) -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    if len(args) not in (1, 3) or args[1:2] not in ([], ["--landing"]):
        print("usage: ratchet.py TIP [--landing BASE]", file=sys.stderr)
        return 2
    failed = "no base to judge from (fetch origin)"
    try:
        tip = git("rev-parse", "--verify", f"{args[0]}^{{commit}}").decode().strip()
        base = git("rev-parse", "--verify", f"{args[2] if args[1:] else LINE}^{{commit}}").decode().strip()
        base = base if args[1:] else left_at(base, tip)
        failed = "could not check"
        print(f"ratchet: a {'landing' if args[1:] else 'package'}, from {named(base)}")
        judges = blobs(dict.fromkeys((f"{base}:{SELF}", f"{tip}:{SELF}"), SELF))
        if f"{tip}:{SELF}" not in judges:
            print(f"ratchet: {named(tip)} has no {SELF}" + (", its base has" if judges else ": not checked"))
            return 2 if judges else 0
        own = {"__name__": "ratchet_of_the_tip"}
        exec(compile(judges[f"{tip}:{SELF}"], f"{SELF} of the tip", "exec"), own)
        return int(own["judge"](tip, base, bool(args[1:])))
    except (Exception, SystemExit) as error:  # whatever it is: a refusal, and never growth's exit
        said = (getattr(error, "stderr", None) or b"").decode("utf-8", "replace").strip()
        print(f"ratchet: {failed}: {type(error).__name__}: {error} {said}")
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
