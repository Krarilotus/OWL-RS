#!/usr/bin/env python3
"""A target list's grammar (scripts/lib/fuzz-targets.txt, scripts/lib/explorer-targets.txt,
scripts/lib/source-scans.txt): the one parser,
with one set of refusals, that every reader uses: the suite's contract, scripts/check.sh (push, quick and nightly),
scripts/fuzz-campaign.sh and scripts/seed-sweep.py. A list it refuses, or can't read, runs nothing anywhere.
Every reader assumes a checkout nothing else edits while it runs, and an output directory of its own; it reads
the list once and checks and runs that one read.

A run line is `crate:target:filter`, then at most ` memory_mib=N` (N > 0: a seed sweep's cap for the target).
The crate is a package's name; the target `lib` (the unit tests) or an integration test's name; the filter a
test's path (letters, digits, `_` and `::`), which libtest and nextest match as a substring. A line starting
with `#` is a comment; `# not run: crate:target:path - reason` names a test the list doesn't run, and why.
Refused: any other line, a line with whitespace at its start or end, and a test named twice. A line may end
in CRLF.

    python scripts/lib/target_list.py lines LIST [CRATE...]
        the run lines of the given crates (of every crate without one), one a line, tab-separated:
        crate, target, filter, memory_mib (`-` without one).
    python scripts/lib/target_list.py runnable LIST (--nextest JSON | --libtest DIR) [CRATE...]
        whether each of those lines selects a test its binary runs, by the compiled inventory: nextest's
        (`cargo nextest list --message-format json`) or libtest's (DIR/<crate>@<target>.all and .ignored,
        the harness's `--list` and `--list --ignored`). An ignored test doesn't run; neither does one a
        `cfg` left out of the build, one nextest's default filter leaves out, nor a target Cargo no longer
        builds. Each line that selects none is named.

Exit 2: a list refused or unreadable (each refusal named, with its file and line). Exit 1: a line selecting
no test its binary runs.
"""
from __future__ import annotations

import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

NAME = r"[A-Za-z0-9][A-Za-z0-9_-]*"
PATH = r"[A-Za-z0-9_][A-Za-z0-9_:]*"
RUN = re.compile(rf"({NAME}):({NAME}):({PATH})(?: memory_mib=([1-9][0-9]*))?")
NOT_RUN = re.compile(rf"# not run: ({NAME}):({NAME}):({PATH}) - (\S.*)")


class Refused(Exception):
    """A list no reader may run: each refusal on its own line, with its file and line."""


@dataclass(frozen=True)
class Line:
    crate: str
    target: str
    filter: str
    memory_mib: int | None
    number: int

    @property
    def key(self) -> tuple[str, str, str]:
        return self.crate, self.target, self.filter

    @property
    def binary(self) -> str:
        """nextest's binary id of the line's target."""
        return self.crate if self.target == "lib" else f"{self.crate}::{self.target}"

    def __str__(self) -> str:
        return ":".join(self.key)


def parse(text: str, source: str) -> tuple[list[Line], dict[tuple[str, str, str], str]]:
    """A list's run lines, in order, and the tests it names as not run, with their reasons."""
    run: list[Line] = []
    not_run: dict[tuple[str, str, str], str] = {}
    first: dict[tuple[str, str, str], int] = {}
    errors = []
    for number, line in enumerate(text.split("\n"), 1):
        line = line[:-1] if line.endswith("\r") else line
        if not line:
            continue
        if line != line.strip():
            errors.append(f"{source}:{number}: whitespace at the start or end of the line")
            continue
        if line.startswith("#") and not line.startswith("# not run"):
            continue
        if line.startswith("#"):
            m = NOT_RUN.fullmatch(line)
            if not m:
                errors.append(f"{source}:{number}: a not-run line is `# not run: crate:target:path - reason`")
                continue
            key = (m[1], m[2], m[3])
            not_run[key] = m[4]
        else:
            m = RUN.fullmatch(line)
            if not m:
                errors.append(f"{source}:{number}: a line is crate:target:filter, then at most ` memory_mib=N`"
                              " (N > 0)")
                continue
            key = (m[1], m[2], m[3])
            run.append(Line(*key, int(m[4]) if m[4] else None, number))
        if key in first:
            errors.append(f"{source}:{number}: {':'.join(key)} again (line {first[key]})")
        first.setdefault(key, number)
    if errors:
        raise Refused("\n".join(errors))
    return run, not_run


def read(path: Path) -> tuple[list[Line], dict[tuple[str, str, str], str]]:
    try:
        text = Path(path).read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise Refused(f"{path}: can't read it: {error}") from error
    return parse(text, str(path))


def runnable(lines: list[Line], inventory: dict[str, set[str]]) -> list[str]:
    """The lines that select no test their binary runs: INVENTORY maps each binary id to the tests it runs
    (listed, not ignored); a line selects the tests whose path holds its filter."""
    return [f"{line}: selects no test {line.binary} runs (none listed, or each ignored or left out of the build)"
            for line in lines if not any(line.filter in test for test in inventory.get(line.binary, ()))]


def nextest_inventory(text: str) -> dict[str, set[str]]:
    """Each binary's tests that run, from `cargo nextest list --message-format json` under the run's profile: not
    ignored, and matched by its filters (`filter-match` `matches`; a profile's default filter leaves a test listed,
    not ignored, with `mismatch`, and the run skips it)."""
    suites = json.loads(text).get("rust-suites") or {}
    return {binary: {name for name, case in (suite.get("testcases") or {}).items()
                     if not case.get("ignored") and (case.get("filter-match") or {}).get("status") == "matches"}
            for binary, suite in suites.items()}


def libtest_tests(text: str) -> set[str]:
    """The tests a harness's `--list` names (`path: test`; benchmarks aren't tests)."""
    return {line[:-len(": test")] for line in text.splitlines() if line.endswith(": test")}


def libtest_inventory(directory: Path, lines: list[Line]) -> dict[str, set[str]]:
    """Each line's binary's tests that run, from DIRECTORY/<crate>@<target>.all and .ignored; a binary
    without both files runs none."""
    out = {}
    for line in lines:
        base = Path(directory) / f"{line.crate}@{line.target}"
        try:
            listed = libtest_tests((base.parent / (base.name + ".all")).read_text(encoding="utf-8"))
            ignored = libtest_tests((base.parent / (base.name + ".ignored")).read_text(encoding="utf-8"))
        except OSError:
            listed, ignored = set(), set()
        out[line.binary] = listed - ignored
    return out


def main(argv: list[str]) -> int:
    if len(argv) < 2 or argv[0] not in ("lines", "runnable"):
        print(__doc__, file=sys.stderr)
        return 2
    command, path, rest = argv[0], Path(argv[1]), argv[2:]
    source = None
    if command == "runnable":
        if len(rest) < 2 or rest[0] not in ("--nextest", "--libtest"):
            print("runnable needs --nextest JSON or --libtest DIR", file=sys.stderr)
            return 2
        source, rest = rest[:2], rest[2:]
    try:
        run, _ = read(path)
    except Refused as refused:
        print(refused, file=sys.stderr)
        return 2
    lines = [line for line in run if not rest or line.crate in rest]
    if command == "lines":
        for line in lines:
            print(f"{line.crate}\t{line.target}\t{line.filter}\t{line.memory_mib or '-'}")
        return 0
    kind, where = source
    try:
        inventory = (nextest_inventory(Path(where).read_text(encoding="utf-8")) if kind == "--nextest"
                     else libtest_inventory(Path(where), lines))
    except (OSError, ValueError) as error:
        print(f"{path}: can't read the inventory {where}: {error}", file=sys.stderr)
        return 2
    bad = runnable(lines, inventory)
    for message in bad:
        print(f"{path}: {message}", file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
