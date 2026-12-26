"""Refuses publishing a private bench host's names: at commit (the staged change) and at push (the commits the
push publishes), each called by scripts/check.sh private_terms, the one rule both read.

The terms come only from the private overlay NRESE_BENCH_PRIVATE names (benches/hosts.toml's header):
- derived from its hosts.toml's [host.NAME] tables, each field by its verdict in HOST_FIELDS; a value in a field
  not listed there is derived whole, so a new field is checked before anyone has looked at it;
- and the patterns of the optional publish-deny.txt beside it (one extended regular expression per line, matched
  ignoring case by `grep -E -i` itself, the push guard's matcher, so a pattern means here what it means there),
  which may stay git-ignored there, so a private name need be committed nowhere.
- and, in the optional publish-deny-added.txt, the marks (a Python regular expression per line, ignoring case) of records
  that aren't public. Older published lines hold some, so only a change that brings more of one than it takes away is
  refused, in lines and in the names of files: at commit the staged change, at push all the commits as one change since
  they left BASE (and SHOWN). So is any message with one, and a branch's name. A mark names nobody: it is printed, with
  the files that add it, but for a name a term matches.
A derived term matches as a whole word. One shorter than SHORTEST can't be matched safely that way: it is counted
and named by its field, never matched alone (a pattern in the list can cover it). Every term is matched line by
line: a pattern's ^ and $ are a line's ends.

It prints where a term was found, never the term or the line. Exit 0: none found; 1: found; 2: could not check
(an overlay that is set and can't be read, a list that can't be used, a failed git read: never "clean"). It counts the
terms and the kinds of marks it has. An overlay with none of either is told in a line of its own; a push is refused then.

    python scripts/lib/private_terms.py commit
    python scripts/lib/private_terms.py quick BASE HEAD [REF]
        as push, for the quick check, which goes on where the overlay lacks a list
    python scripts/lib/private_terms.py push BASE HEAD [REF [SHOWN]]
        the commits in HEAD that BASE doesn't hold (the hook's BASE: the remote's own head for a branch it has):
        each commit's message, and what it adds to its parent; a merge's, what none of its parents holds
        (merged), so a merge of the published line brings nothing of the line's into the push. SHOWN: the commit the
        remote the push goes to shows on its refactor/engine-v2 now; what that holds is left out too. Where it isn't
        a commit here by its full id, or can't be read, nothing is, and the output says so
"""
from __future__ import annotations

import os
import re
import signal
import subprocess
import sys
import tempfile
import tomllib
from collections import Counter, defaultdict
from pathlib import Path

PRIVATE = "NRESE_BENCH_PRIVATE"
LIST = "publish-deny.txt"
MARKS = "publish-deny-added.txt"
SHORTEST = 3

WHOLE, SSH, HOMES, NOT = "whole", "the user and host of user@host[:port]", "home-directory user names", "none"
# Each [host.NAME] field (a subfield as table.field; a list's items share its name) and what of it is a term.
HOST_FIELDS = {
    "hostname": WHOLE,
    "ssh": SSH,  # the user can be a person's name
    "assets": NOT, "cpus": NOT, "has": NOT, "roles": NOT, "runtime": NOT,  # flags, counts, capability names
    # A configuration's description: what changes timings, no names.
    "config.since": NOT, "config.toolchain": NOT, "config.governor": NOT, "config.cold_cache": NOT,
    "config.cpus": NOT, "config.perf_event_paranoid": NOT, "config.background": NOT,  # process names a host keeps
    "config.note": HOMES,  # free text: its home directories; anything else in it only through the list
    # The host's queue: paths and commands (their home directories) and its numbers and windows.
    "queue.dir": HOMES, "queue.repo": HOMES, "queue.results": HOMES, "queue.path": HOMES,
    "queue.receive_pack": HOMES, "queue.python": HOMES, "queue.free": HOMES, "queue.keep": HOMES,
    "queue.retreat": HOMES,
    "queue.chunk_min": NOT, "queue.max_job_min": NOT, "queue.timing": NOT, "queue.windows": NOT,
    "queue.weekend_windows": NOT,
}
UNKNOWN = "a field the check doesn't know"  # its name may itself be private: never printed
HOME = re.compile(r"(?:/home/|/Users/|[A-Za-z]:[/\\](?i:users)[/\\])([^/\\\s'\"]+)")
# Literal pathspecs whatever the caller's environment sets (a conflicting mode makes git fail: could not check),
# and the objects as stored: no replace ref or graft stands in for what a push sends (suitekit/checkout.py's
# STORED_OBJECTS).
GIT_ENV = {**os.environ, "GIT_LITERAL_PATHSPECS": "1", "GIT_NO_REPLACE_OBJECTS": "1", "GIT_GRAFT_FILE": os.devnull}
DIFF = ("--no-color", "--no-ext-diff", "--no-textconv", "--text", "--no-renames", "--src-prefix=a/", "--dst-prefix=b/")


class Unreadable(Exception):
    pass


# A stop by SIGTERM unwinds as an exit (128 + 15, a refusal to check.sh) through the cleanup; while a pattern file
# exists it waits until close() has removed it, so no stop leaves one behind (grep starts only then too).
STOP = {"files": 0, "asked": False}


def stop(*_):
    if STOP["files"]:
        STOP["asked"] = True
    else:
        sys.exit(128 + signal.SIGTERM)


class Terms:
    """The overlay's terms, matched against each line (Git's records end at LF only): the derived words here, the
    list's patterns by grep, from a file of its own that close() removes."""

    def __init__(self, words: re.Pattern | None, patterns: list[str]):
        self.words, self.listed, self.held = words, None, bool(patterns)
        if patterns:
            STOP["files"] += 1  # before the file exists: a stop from here on waits for close()
            try:
                handle, self.listed = tempfile.mkstemp(prefix="nrese-private-terms-", suffix=".txt")
                with os.fdopen(handle, "w", encoding="utf-8", newline="\n") as out:
                    out.write("\n".join(patterns) + "\n")
                grep(self.listed, [""])  # a pattern grep can't use refuses here, before anything is read
            except BaseException:
                self.close()
                raise

    def close(self):
        if not self.held:
            return
        self.held = False
        removed = True
        try:
            if self.listed:
                os.remove(self.listed)
        except OSError:
            removed = False
        finally:
            STOP["files"] -= 1
        why = "removing its own pattern file"  # never the path: it names the user
        if STOP["asked"] and not STOP["files"]:
            if not removed:  # the stop's exit, with what it couldn't do
                print(f"private terms: could not check: {why}: refused")
            sys.exit(128 + signal.SIGTERM)
        if not removed:
            raise Unreadable(why)

    def hits(self, values: list[str]) -> set[int]:
        """The indexes of the values a term matches, line by line."""
        rows = [(i, line) for i, value in enumerate(values) for line in value.split("\n")]
        found = {i for i, line in rows if self.words and self.words.search(line)}
        if self.listed and rows:
            found |= {rows[n][0] for n in grep(self.listed, [line for _, line in rows])}
        return found

    def search(self, value: str) -> bool:
        return bool(self.hits([value]))


def grep(patterns: str, lines: list[str]) -> list[int]:
    """The indexes of the lines one of the file's patterns matches, as `grep -E -i` reads them."""
    try:
        done = subprocess.run(["grep", "-a", "-n", "-E", "-i", "-f", patterns],
                              input=("\n".join(lines) + "\n").encode("utf-8"), capture_output=True, timeout=300)
    except (OSError, subprocess.SubprocessError) as error:
        raise Unreadable(f"grep with the overlay's {LIST}") from error
    if done.returncode not in (0, 1):  # 1 is no match; an error or a signal is never "no match"
        raise Unreadable(f"grep with the overlay's {LIST}")
    # 0 is a match, so records, each ending at LF (a matched line may hold a CR) and numbered within the input;
    # 1 is none, so none. Anything else is no answer, and never the line itself in a message.
    records = done.stdout.split(b"\n")
    if records.pop() or (done.returncode == 0) != bool(records):
        raise Unreadable(f"grep's output with the overlay's {LIST}")
    found = []
    for line in records:
        number = re.match(rb"([1-9][0-9]*):", line)
        # its digits counted before it is read: a number past Python's int limit would raise, path and all
        if not number or len(number.group(1)) > len(str(len(lines))) or int(number.group(1)) > len(lines):
            raise Unreadable(f"grep's output with the overlay's {LIST}")
        found.append(int(number.group(1)) - 1)
    return found


def git(*args: str) -> bytes:
    try:
        done = subprocess.run(["git", *args], capture_output=True, env=GIT_ENV, timeout=300)
    except (OSError, subprocess.SubprocessError) as error:
        raise Unreadable(f"git {args[0]}") from error
    if done.returncode:
        raise Unreadable(f"git {args[0]}")
    return done.stdout


def text(data: bytes) -> str:
    return data.decode("utf-8", "replace")


def derive(hosts: dict) -> tuple[set[str], list[str]]:
    """The host table's terms, and the fields of the terms too short to match as a word."""
    terms, short = set(), []

    def add(value: str, field: str):
        for term in value.split("\n"):  # matched line by line: a value over several lines is a term per line
            term = term.strip()
            if term:
                (terms.add(term.lower()) if len(term) >= SHORTEST else short.append(field))

    def walk(value, field: str):
        verdict = HOST_FIELDS.get(field, WHOLE)
        label = field if field in HOST_FIELDS else UNKNOWN
        if isinstance(value, dict):
            for key, item in value.items():
                walk(item, f"{field}.{key}" if field else key)
        elif isinstance(value, list):
            for item in value:
                walk(item, field)
        elif verdict == NOT:
            return
        elif verdict == WHOLE:  # a number, a date or a text: as it is written; a flag names nothing
            if not isinstance(value, bool):
                add(str(value), label)
        elif not isinstance(value, str):
            raise Unreadable(f"the overlay's {label}: not text")
        elif verdict == SSH:
            user, _, machine = value.rpartition("@")
            add(user, field + " (user)")
            if machine.startswith("["):  # [an IPv6 address]:port
                machine = machine[1:].partition("]")[0]
            elif machine.count(":") == 1:  # host:port
                machine = machine.partition(":")[0]
            add(machine, field + " (host)")
        else:
            for found in HOME.finditer(value):
                add(found.group(1), label)

    for key, entry in hosts.items():
        add(key, "the host's key")
        walk(entry, "")
    return terms, short


def matcher(folder: str) -> tuple[Terms, str]:
    """Every term of the overlay, and what it holds, by count."""
    try:
        overlay = Path(folder)
        hosts = tomllib.loads((overlay / "hosts.toml").read_text(encoding="utf-8")).get("host", {})
    except (OSError, ValueError) as error:
        raise Unreadable(f"the overlay's hosts.toml ({type(error).__name__})") from error
    if not isinstance(hosts, dict):
        raise Unreadable("the overlay's [host] table")
    terms, short = derive(hosts)
    words = "|".join(rf"(?<![a-z0-9]){re.escape(t)}(?![a-z0-9])" for t in sorted(terms, key=len, reverse=True))
    listed, patterns = overlay / LIST, []
    if listed.exists() or listed.is_symlink():  # a link to nothing is a list that can't be read, not no list
        try:
            lines = listed.read_text(encoding="utf-8").splitlines()
        except (OSError, ValueError) as error:
            raise Unreadable(f"the overlay's {LIST}") from error
        patterns = [line for line in lines if line]  # an empty line is no pattern (to grep, one matching all)
    held = f"{len(terms)} derived terms, {len(patterns)} patterns from {LIST}"
    if short:
        by_field = ", ".join(sorted(set(short)))
        held += (f"; {len(short)} derived terms too short to match as a word, not checked alone (fields: "
                 f"{by_field}): give each a pattern in {LIST}")
    return Terms(re.compile(words, re.IGNORECASE) if words else None, patterns), held


def added(patch: str) -> str:
    """A patch's added lines. Only a hunk's lines are content: a file's headers come before its first hunk."""
    lines, in_hunk = [], False
    for line in patch.split("\n"):
        if line.startswith("diff "):
            in_hunk = False
        elif line.startswith("@@"):
            in_hunk = True
        elif in_hunk and line.startswith("+"):
            lines.append(line[1:])
    return "\n".join(lines)


def numbered(patch: str) -> dict[int, str]:
    """One file's patch's added lines by their line numbers in the new file (of a type change, both its halves: only
    the new one adds). Only a hunk's lines are content: a file's headers come before its first hunk. A blank context
    line may come without its space (diff.suppressBlankEmpty)."""
    lines, at, in_hunk = {}, 0, False
    for line in patch.split("\n"):
        if line.startswith("diff "):
            in_hunk = False
        elif line.startswith("@@"):
            in_hunk = True
            at = int(re.match(r"@@ -\d+(?:,\d+)? \+(\d+)", line).group(1))
        elif in_hunk and line.startswith("+"):
            lines[at] = line[1:]
            at += 1
        elif in_hunk and (line.startswith(" ") or not line):
            at += 1
    return lines


def by_file(patch: str) -> list[tuple[str, str, str]]:
    """Each file of a patch without renames: its path, what it gains and what it loses, the name of a new or deleted
    file among them. Its header names the path twice, alike but for the prefix (DIFF)."""
    files, in_hunk = [], False
    for line in patch.split("\n"):
        if line.startswith("diff --git "):
            both = line[len("diff --git "):]
            files.append((both[:len(both) // 2].strip('"')[2:], [], []))
            in_hunk = False
        elif files and line.startswith("@@"):
            in_hunk = True
        elif files and (in_hunk and line[:1] in ("+", "-") or line.startswith(("new file mode", "deleted file mode"))):
            path, gains, losses = files[-1]
            (gains if line[0] in "+n" else losses).append(line[1:] if in_hunk else path)
    return [(path, "\n".join(gains), "\n".join(losses)) for path, gains, losses in files]


class Marks:
    """The overlay's marks, and those said in messages."""

    def __init__(self, folder: str):
        listed, lines = Path(folder) / MARKS, []
        try:
            if listed.exists() or listed.is_symlink():
                lines = [line for line in listed.read_text(encoding="utf-8-sig").splitlines() if line]
            self.kinds = [re.compile(line, re.IGNORECASE | re.MULTILINE) for line in lines]  # alone: one can't open the next
        except (OSError, ValueError, re.error) as error:
            raise Unreadable(f"the overlay's {MARKS}") from error
        self.said = []

    def found(self, value: str) -> list[str]:
        return [m[0].upper() for kind in self.kinds for m in kind.finditer(value)]

    def more(self, *patches: str) -> dict[str, set[str]]:
        """The marks each of PATCHES, one change seen from several commits, brings more of than it takes away, with the
        files that add them."""
        new = []
        for patch in patches:
            net, files = Counter(), defaultdict(set)
            for path, gains, losses in by_file(patch) if self.kinds else []:
                for mark in self.found(gains):
                    net[mark] += 1
                    files[mark].add(path)
                net.subtract(self.found(losses))
            new.append({mark: files[mark] for mark, n in net.items() if n > 0})
        return {mark: files for mark, files in new[0].items() if all(mark in other for other in new[1:])}

    def message(self, commit: str, message: str):
        if marks := sorted(set(self.found(message))):
            self.said.append(f"commit {commit[:9]}: message has the mark {', '.join(marks)}")

    def told(self, terms: Terms, more: dict[str, set[str]]) -> list[str]:
        def shown(path: str) -> str:  # one git writes with a backslash isn't the name a term would match
            hidden = "\\" in path or terms.hits([path, path.rpartition("/")[0]])
            return "a file whose name is not shown" if hidden else path

        return [f"the change adds the mark {mark}, in {', '.join(sorted(set(map(shown, files))))}"
                for mark, files in sorted(more.items())] + self.said


def scan(label: str, paths: list[str], everything: str, of, terms: Terms, fresh: set[str] | None = None) -> list[str]:
    """What matches of what a commit publishes: PATHS, the changed files (of those, FRESH the ones whose names it
    publishes: all if None), and EVERYTHING, the lines it adds (OF: one path's, to locate them)."""
    directories = [path.rpartition("/")[0] for path in paths]
    hit = terms.hits(paths + directories)  # one read for every path and directory

    def where(i: int) -> str:
        """A changed path's directory, unless the path or the directory matches."""
        if not directories[i]:
            return "."
        hidden = i in hit or len(paths) + i in hit
        return "a directory whose name matches (not shown)" if hidden else directories[i]

    found = [f"{label}path matches: a file under {where(i)}" for i in range(len(paths))
             if i in hit and (fresh is None or paths[i] in fresh)]
    if terms.search(everything):
        located = [f"{label}added lines match in a file under {where(i)}"
                   for i, path in enumerate(paths) if terms.search(of(path))]
        found += located or [f"{label}added lines match in a file that could not be located"]
    return found


def staged(terms: Terms, marks: Marks) -> tuple[list[str], int, list[str]]:
    paths = [p for p in text(git("diff", "--cached", "--name-only", "-z", "--no-renames", "--diff-filter=d"))
             .split("\0") if p]
    patch = text(git("diff", "--cached", *DIFF))
    # A merge brings only what is new to every side. Git names the others to the hook by its environment where it commits
    # the merge itself, else in MERGE_HEAD.
    others = [name[8:].lower() for name in os.environ
              if re.fullmatch(r"GITHEAD_([0-9a-f]{40}|[0-9a-f]{64})", name, re.IGNORECASE)]
    merging = Path(text(git("rev-parse", "--git-path", "MERGE_HEAD")).strip())
    others += merging.read_text(encoding="utf-8").split() if merging.exists() else []
    more = marks.more(patch)
    if more and others:
        more = marks.more(patch, *(text(git("diff", "--cached", *DIFF, other)) for other in others))
    return (scan("", paths, added(patch), lambda p: added(text(git("diff", "--cached", *DIFF, "--", p))), terms), 0,
            marks.told(terms, more))


def is_commit(shown: str) -> bool:
    """Whether SHOWN is a commit here by its full id: any other name could be a ref's here."""
    try:
        return (re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", shown) is not None
                and bool(git("rev-parse", "-q", "--verify", f"{shown}^{{commit}}")))
    except Unreadable:
        return False


def unshown(base: str, head: str, shown: str) -> list[list[str]]:
    """The commits in HEAD that neither BASE nor SHOWN (if given) holds, each with its parents."""
    def without(*held: str) -> list[list[str]]:
        rows = text(git("rev-list", "--reverse", "--parents", head, *(f"^{commit}" for commit in held), "--"))
        return [row.split() for row in rows.splitlines()]

    commits = without(base)
    if not shown:
        return commits
    try:
        if not is_commit(shown):
            raise Unreadable("no commit here")
        new = without(base, shown)
    except Unreadable:
        print("private terms: the remote isn't the project's own repository, or what its refactor/engine-v2 shows "
              "can't be told: every commit is read")
        return commits
    print(f"private terms: {len(commits) - len(new)} commits left out: the remote's refactor/engine-v2 shows them")
    return new


def pushed(terms: Terms, marks: Marks, base: str, head: str, ref: str, shown: str) -> tuple[list[str], int, list[str]]:
    found = []
    if ref and terms.search(ref.removeprefix("refs/heads/")):
        found.append("the branch name matches")
    if named := sorted(set(marks.found(ref))):
        marks.said.append(f"the branch's name has the mark {', '.join(named)}: rename the branch")
    commits = unshown(base, head, shown)
    for commit, *parents in commits:
        short = commit[:9]
        message = text(git("show", "-s", "--format=%B", commit))
        marks.message(commit, message)
        if terms.search(message):
            found.append(f"commit {short}: message matches")
        if len(parents) > 1:
            found += merged(f"commit {short}: ", commit, parents, terms)
            continue
        # What the commit brings to its branch: against its parent (or all of it, a root).
        trees = (parents[0], commit) if parents else ("--root", commit)
        paths = [p for p in text(git("diff-tree", "-r", "-z", "--name-only", "--no-commit-id", "--no-renames",
                                     "--diff-filter=d", *trees)).split("\0") if p]
        patch = text(git("diff-tree", "-r", "-p", "--no-commit-id", *DIFF, *trees))
        found += scan(f"commit {short}: ", paths, added(patch),
                      lambda p: added(text(git("diff-tree", "-r", "-p", "--no-commit-id", *DIFF, *trees, "--", p))),
                      terms)
    left = [text(git("merge-base", held, head)).strip() for held in [base, *[shown] * is_commit(shown)]]
    more = marks.more(*(text(git("diff", *DIFF, commit, head)) for commit in left)) if marks.kinds else {}
    return found, len(commits), marks.told(terms, more)


def merged(label: str, commit: str, parents: list[str], terms: Terms) -> list[str]:
    """What a merge publishes itself: the lines it adds against every one of its PARENTS (each the same line of the
    merge's file, by its number there, in an ordinary diff against each parent) and the paths new to every parent.
    A line or path it takes from a parent is that parent's, so it is published already when the push's base (or
    SHOWN) holds the parent, and read at the commit that brought it when that commit is in the range (every commit
    neither holds is: rev-list's own rule). Ordinary diffs, not git's combined diff, which can leave a binary file's
    lines out and loses hunks past a word's bits of parents."""
    changed = []  # per parent: {path: status}
    for parent in parents:
        entries = git("diff-tree", "-r", "-z", "--name-status", "--no-commit-id", "--no-renames", parent,
                      commit).decode("utf-8", "surrogateescape").split("\0")  # every byte kept
        changed.append(dict(zip(entries[1::2], entries[0::2])))  # status, then path; the last field is empty
    # Only a file changed against every parent can hold a line new to all of them; a file the merge deleted holds none.
    paths = [p for p, status in changed[0].items() if status != "D" and all(p in c for c in changed[1:])]
    try:  # a path is read by its name: one that isn't UTF-8 can't be named back to git
        "".join(paths).encode("utf-8")
    except UnicodeEncodeError:
        raise Unreadable("a merged path that isn't UTF-8") from None
    fresh = {p for p in paths if all(c[p] == "A" for c in changed)}
    own = {}
    for path in paths:
        common = None
        for parent in parents:
            lines = numbered(text(git("diff-tree", "-r", "-p", "--no-commit-id", *DIFF, parent, commit, "--", path)))
            common = lines if common is None else {n: line for n, line in common.items() if n in lines}
        if common:
            own[path] = "\n".join(common[n] for n in sorted(common))
    return scan(label, paths, "\n".join(own.values()), lambda p: own.get(p, ""), terms, fresh)


def main(argv: list[str]) -> int:
    folder = os.environ.get(PRIVATE, "")
    if not folder:
        print(f"private terms: no overlay configured ({PRIVATE}), nothing to check")
        return 0
    if len(argv) not in {"commit": range(1, 99), "quick": (3, 4), "push": (3, 4, 5)}.get(argv[0] if argv else "", ()):
        print("usage: private_terms.py commit | quick BASE HEAD [REF] | push BASE HEAD [REF [SHOWN]]", file=sys.stderr)
        return 2
    try:
        marks = Marks(folder)
        terms, held = matcher(folder)
        lacks = [f"private names: the overlay's hosts.toml and {LIST} give none"] * (not terms.words and not terms.listed)
        lacks += [f"marks of internal records: the overlay's {MARKS} is missing or empty"] * (not marks.kinds)
        try:
            found, commits, marked = (staged(terms, marks) if argv[0] == "commit"
                                      else pushed(terms, marks, *(argv[1:] + ["", ""])[:4]))
        finally:
            terms.close()
    except Unreadable as error:
        print(f"private terms: could not check: {error}: refused")
        return 2
    print(f"private terms: {held}; {len(marks.kinds)} kinds of marks from {MARKS}"
          + (f"; {commits} commits" if argv[0] != "commit" else ""))
    for line in [f"NOT CHECKED: {what}" for what in lacks] + found + marked:
        print(f"private terms: {line}")
    if found:
        print("private terms: refused: a private bench name would be published")
        return 1
    if marked:
        print("private terms: refused: a mark of an internal record would be published: say what it stands for")
        return 1
    if lacks and argv[0] == "push":
        print("private terms: could not check everything: refused: what lands is read for both")
        return 2
    print("private terms: none found" + (" of what was checked" if lacks else ""))
    return 0


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, stop)
    unexpected = False
    try:
        code = main(sys.argv[1:])
    except Exception:  # never a traceback: one can show a path, or a line that holds a term
        unexpected = True
    if unexpected:  # said outside the handler, so a failing write chains nothing to the error
        code = 2
        try:
            print("private terms: could not check: an unexpected error: refused", flush=True)
        except Exception:  # no stdout to say it on: the exit alone refuses
            pass
    sys.exit(code)
