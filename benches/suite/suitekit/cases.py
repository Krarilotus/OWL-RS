"""The case registry (benches/cases/README.md, the schema's one owner): every case of every
group, read from benches/cases/*.toml, and its validation.

    load()                       every case, each with `group` (its file's stem), names unique; with
                                 `family` or NRESE_FAMILY (an A-B-B-A family, benches/suite/abba.py)
                                 its own cases too, group "family"
    problems(cases, ...)         what is wrong with them, one line each (empty: valid)

`suite.py --check` and the gate's suite contracts run the validation over the repository.
"""
from __future__ import annotations

import os
import re
import tomllib
from pathlib import Path

CASES = Path(__file__).resolve().parents[2] / "cases"
ROOT = Path(__file__).resolve().parents[3]


def family_cases(path: str | Path) -> list[dict]:
    """A family file's own cases (its [[case]] entries that aren't `catalog = NAME`), in the
    catalogue's schema; a relative path is the repository's."""
    path = Path(path)
    path = path if path.is_absolute() else ROOT / path
    entries = tomllib.loads(path.read_text(encoding="utf-8")).get("case", [])
    return [{k: v for k, v in e.items() if k not in ("dimensions", "min_samples")}
            for e in entries if "catalog" not in e]

# The vocabulary (benches/cases/README.md explains each).
AREAS = {"access", "cache", "concurrency", "dl", "kernel", "layout", "load", "maintenance", "memory", "operator",
         "parse", "plan", "query", "reasoning", "rules", "service", "shacl", "geo", "text", "vector", "federation",
         "rdf12"}
SEMANTICS = {"none", "rdfs", "rdfs-full", "rdfs-plus", "owl-horst", "owl2-ql", "owl2-rl", "owl2-el", "owl2-dl",
             "custom", "el", "dl", "canonical"}
# What a comparator computes: the same data without reasoning (plain), NRESE's closure, NRESE's
# rewritten queries, or its own reasoner or service under that name.
COMPARATOR_SEMANTICS = {"plain", "closure", "rewritten", "rdfs", "rdfs-plus", "owl-horst", "owl2-rl", "owl2-ql",
                        "custom", "el", "dl", "shacl", "text", "geosparql", "federation", "vector"}
TOOLS = {"perf_lab", "tableau", "classify-el", "classify-horn", "endpoint-classify", "endpoint-consistency"}
OUTCOMES = {"ok", "memory-limit", "gave-up", "timeout", "unsupported", "wrong"}

# A run held at its memory cap until its time limit stopped at that cap: with no swap the kernel can
# postpone the OOM kill for many minutes while it reclaims and faults back the binary's own pages
# (D16-563, sparqloscope-dblp at 28 GiB: one binary killed at 46 s once and at 1,237 s once; held
# 1 to 3 MiB under the cap, all tasks stalled on memory 54 to 86 % of the time, no user code running).
# Held, read when the time limit came (fast.py scope_at_timeout): the scope's anon + kernel memory
# within AT_THE_CAP of its cap, so nothing but a few file pages fits beside it, and its tasks all
# stalled on memory at least AT_THE_CAP_STALL % of the last 10 s (PSI `full avg10`), so the cap
# is what holds it, not a slow run that happens to sit near it.
AT_THE_CAP = 0.01
AT_THE_CAP_STALL = 10.0


def held_at_cap(record: dict) -> bool:
    """The run's scope was held at its memory cap when its time limit came. No reading (a Docker or
    Windows run, a scope that couldn't be read then, an older record) is not held."""
    end = record.get("at_timeout") or {}
    used, cap, stall = end.get("anon_kernel_bytes"), end.get("max_bytes"), end.get("memory_full_avg10")
    return (bool(used and cap) and stall is not None and cap - used <= AT_THE_CAP * cap
            and stall >= AT_THE_CAP_STALL)


def as_declared(record: dict) -> bool:
    """The run ended as its case declares (`outcome`): that status; or, for a declared memory limit,
    its time limit with its scope held at the cap (held_at_cap()). The one match of a run against its
    declaration (fast.py, release_gate.py, compare.py); the record keeps its own status."""
    status, wanted = record.get("status"), record.get("expected_outcome", "ok")
    return status == wanted or (wanted == "memory-limit" and status == "timeout" and held_at_cap(record))
LEVELS = {"focused", "full"}
NEEDS = {"docker", "java", "apptainer"}
SCENARIOS = {"native", "matched", "frontier"}
REWRITES = {"expressible", "per-query", "not-expressible"}
PAGE_CACHE = {"warm", "cold", "store-cold"}
# The modes that empty the page cache before a fresh process (benches/fast/fast.py). A case's first
# process runs its setup and meets the cache warm, so a list with one of them starts with warm.
EMPTIED_CACHE = ("cold", "store-cold")
DATA = re.compile(r"^(none|volume:\S+|ore:\S+|concat:\S+|[a-z][a-z0-9-]*( \S+=\S+)*)$")
KEYS = {
    # identity and what it measures
    "name", "area", "what", "group", "workload", "tier", "levels", "est_min", "needs", "scenario",
    # what NRESE computes and on what
    "semantics", "data", "data_alt", "extra", "setup", "queries", "tool", "args", "env", "repeat", "sweep",
    "tool_loads", "fresh_scratch", "page_cache", "timeout_s", "cap_gb", "metric", "counters",
    # what a right answer and the right route are
    "check", "timed_only", "older", "pinned", "route", "expect", "reference", "outcome", "known", "frontier",
    # the comparators
    "systems", "home_turf", "rewrite", "hangs", "not_run", "settings", "tracks", "guards",
    # a release-gate baseline whose product lacks what the case needs (release_gate.py family_of)
    "absent",
    # a classifier tool's phases the case is compared by, where the tool can't resolve the others
    "phases",
}
# The phases each classifier tool prints in its profile (fast.py samples(): its series). A case
# declares fewer (`phases`) where the tool can't resolve one on the baseline (README.md), and then
# `wall`, the harness's time of the whole process (fast.py PROCESS_WALL), in which it still counts.
TOOL_PHASES = {"classify-el": ("read", "normalise", "prepare", "saturate", "assemble", "write"),
               "classify-horn": ("read", "owl", "write"),
               # The server's one timed request (fast.py ENDPOINT_TOOLS).
               "endpoint-classify": ("request",), "endpoint-consistency": ("request",)}
WHOLE_RUN = "wall"


def seconds_step_ms(metric: str) -> float:
    """What a time the perf lab prints in seconds (fast.py ms_scale()) moves in, in ms: six decimals of a second, but
    three for the commits' whole time."""
    return 1.0 if metric == "commits.whole_s" else 1e-3


REQUIRED = ("name", "area", "what", "semantics", "data", "metric", "cap_gb", "systems")


def load(directory: Path = CASES, family: str | Path | None = None) -> list[dict]:
    """Every case of every group file, in file and then entry order; each gets its `group`."""
    out = []
    for path in sorted(directory.glob("*.toml")):
        for case in tomllib.loads(path.read_text(encoding="utf-8")).get("case", []):
            out.append({**case, "group": path.stem})
    family = family or os.environ.get("NRESE_FAMILY")
    if family:
        out += [{**case, "group": "family"} for case in family_cases(family)]
    names = [c["name"] for c in out]
    duplicate = sorted({n for n in names if names.count(n) > 1})
    if duplicate:
        raise ValueError(f"case names must be unique across benches/cases/: {', '.join(duplicate)}")
    return out


def load_at(repo: str | Path, rev: str) -> list[dict]:
    """Every case as the commit `rev` of the checkout `repo` holds them (benches/cases/*.toml there,
    read by git): the registry a job at that revision runs, whatever this tree holds."""
    import subprocess
    git = lambda *a: subprocess.run(["git", "-C", str(repo), *a], capture_output=True, text=True,  # noqa: E731
                                    encoding="utf-8", check=True).stdout
    out = []
    for name in sorted(git("ls-tree", "--name-only", rev, "benches/cases/").split()):
        if name.endswith(".toml"):
            for case in tomllib.loads(git("show", f"{rev}:{name}")).get("case", []):
                out.append({**case, "group": Path(name).stem})
    names = [c["name"] for c in out]
    duplicate = sorted({n for n in names if names.count(n) > 1})
    if duplicate:
        raise ValueError(f"case names must be unique across benches/cases/ at {rev}: {', '.join(duplicate)}")
    return out


def judged(case: dict) -> bool:
    """Whether a check judges the case's answer. Without one its time counts for nothing: two trees that agree may both
    be wrong."""
    return bool(case.get("check"))


def timed_only(case: dict, unread: str = "") -> str:
    """The words beside a time whose answer no check judged, and why; `unread`: its checks couldn't be read in this run."""
    return f"timed only, no check judges its answer: {unread or case.get('timed_only') or 'it gives no reason'}"


# A number or a digest typed into a check, not the generator's answer (`expect.KEY`), a bound or a word.
NUMBER = re.compile(r"-?\d+(\.\d+)?|[0-9a-f]{16}")


def problems(cases: list[dict], systems: dict, workloads: dict | None = None,
             datasets: set[str] | None = None) -> list[str]:
    """One line per problem: unknown keys or values, a comparator that isn't a system, a
    reference that isn't one of the case's systems, a full-level dataset that isn't frozen."""
    out = []
    for c in cases:
        where = f"{c.get('group', '?')}.toml [{c.get('name', '?')}]"
        missing = [k for k in REQUIRED if k not in c]
        if missing:
            out.append(f"{where}: missing {', '.join(missing)}")
            continue
        out += [f"{where}: unknown key {k!r}" for k in sorted(set(c) - KEYS)]
        for key, allowed in (("area", AREAS), ("semantics", SEMANTICS), ("tool", TOOLS), ("outcome", OUTCOMES),
                             ("scenario", SCENARIOS), ("rewrite", REWRITES)):
            if key in c and c[key] not in allowed:
                out.append(f"{where}: {key} {c[key]!r} is not one of {', '.join(sorted(allowed))}")
        for key, allowed in (("levels", LEVELS), ("needs", NEEDS), ("page_cache", PAGE_CACHE)):
            if key in c and not set(c[key]) <= allowed:
                out.append(f"{where}: {key} {sorted(set(c[key]) - allowed)} not in {', '.join(sorted(allowed))}")
        if (modes := c.get("page_cache", [])) and any(m in EMPTIED_CACHE for m in modes) and modes[0] != "warm":
            out.append(f"{where}: page_cache {modes}: a list with an emptied mode starts with warm "
                       "(the first process runs the setup and meets the cache warm)")
        if not DATA.match(c["data"]):
            out.append(f"{where}: data {c['data']!r} is none, volume:FILE, ore:ID, concat:A+B or a generator spec")
        if datasets is not None and "full" in c.get("levels", []) and c["data"].startswith("volume:"):
            if c["data"][len("volume:"):] not in datasets:
                out.append(f"{where}: a full-level case reads a frozen dataset: {c['data']} isn't in "
                           "benches/datasets.toml")
        if "fresh_scratch" in c and (c["fresh_scratch"] is not True or "setup" in c):
            out.append(f"{where}: fresh_scratch is true or left out, and never beside a setup (which every "
                       "process after the first would find removed)")
        if c.get("outcome", "ok") != "ok" and not c.get("known"):
            out.append(f"{where}: an expected outcome ({c['outcome']}) names its issue in `known`")
        why = c.get("timed_only")
        if why is None and not judged(c) and c.get("outcome", "ok") == "ok":
            out.append(f"{where}: no `check` of its answer: give it one from another source than NRESE, or say in "
                       "`timed_only` why it has none (README.md, Answers before time)")
        elif why is not None and not (isinstance(why, str) and why.strip()):
            out.append(f"{where}: timed_only: why no check judges its answer")
        elif why is not None and judged(c):
            out.append(f"{where}: timed_only beside a `check`: one or the other")
        if any(NUMBER.fullmatch(str(w)) for w in (c.get("check") or {}).values()) and not str(c.get("pinned") or "").strip():
            out.append(f"{where}: pinned: where the number in its `check` comes from (NRESE's own is said as that)")
        compared = set()
        for entry in c["systems"]:
            system, _, semantics = entry.partition(":")
            if system not in systems:
                out.append(f"{where}: comparator {system!r} is not in suite/systems.toml")
            elif systems[system].get("refused"):
                out.append(f"{where}: comparator {system!r} is never measured ({systems[system]['refused']})")
            if semantics not in COMPARATOR_SEMANTICS:
                out.append(f"{where}: comparator {entry!r}: semantics {semantics!r} is not one of "
                           f"{', '.join(sorted(COMPARATOR_SEMANTICS))}")
            compared.add(system)
        for field in ("hangs", "not_run"):
            for entry in c.get(field) or {}:
                if entry not in c["systems"]:
                    out.append(f"{where}: {field} names {entry!r}, which isn't among its systems")
        if not all(isinstance(v, str) for v in (c.get("settings") or {}).values()):
            out.append(f"{where}: settings: the suite's environment, NAME = \"VALUE\"")
        turf = c.get("home_turf")
        if turf and turf not in systems and turf not in OTHER_TURF:
            out.append(f"{where}: home_turf {turf!r} is not in suite/systems.toml")
        references = (c.get("expect") or {}).get("answers", [])
        for system in references if isinstance(references, list) else [references]:
            if system == "nrese" or system not in compared:
                out.append(f"{where}: expect.answers {system!r} must be one of the case's comparators (never NRESE)")
        if workloads is not None and c.get("workload") and c["workload"] not in workloads:
            out.append(f"{where}: workload {c['workload']!r} is not in suite/workloads.toml")
        absent = c.get("absent", {})
        if not (isinstance(absent, dict) and set(absent) <= BASELINES
                and all(isinstance(v, str) and v.strip() for v in absent.values())):
            out.append(f"{where}: absent: a baseline (base, main) and the capability its product lacks, or a release "
                       f"({', '.join(RELEASES)}) in the baseline's place")
        older = c.get("older", {})
        for release, own in older.items() if isinstance(older, dict) else [("", None)]:
            pinned = c.get("check") or {}
            if not (release in RELEASES and isinstance(own, dict) and set(own) == {"check", "why"}
                    and isinstance(own["why"], str) and own["why"].strip() and isinstance(own["check"], dict) and own["check"]
                    and all(type(pinned.get(p)) is type(n) is int and n != pinned[p] and not p.endswith(".rows")
                            for p, n in own["check"].items())):
                out.append(f"{where}: older: a release ({', '.join(RELEASES)}), `why`, and its other count (`check`) of a "
                           "number the case's own `check` pins; never a query's rows, whose times would be of other work")
        if "phases" in c:
            printed = TOOL_PHASES.get(c.get("tool", "perf_lab"))
            if printed is None:
                out.append(f"{where}: phases: only a classifier tool's case declares them ({', '.join(sorted(TOOL_PHASES))})")
            elif not (isinstance(c["phases"], list) and c["phases"] and set(c["phases"]) <= {*printed, WHOLE_RUN}):
                out.append(f"{where}: phases: a non-empty list of what {c['tool']} prints ({', '.join(printed)})"
                           f" and {WHOLE_RUN}")
            elif set(printed) - set(c["phases"]) and WHOLE_RUN not in c["phases"]:
                out.append(f"{where}: phases: leaving out {', '.join(sorted(set(printed) - set(c['phases'])))}, it "
                           f"declares {WHOLE_RUN} (the whole process), where the phase still counts")
    return out


# The releases a gate's baselines can be, each by its tree (two commits can hold one release's tree). A new release
# adds its line.
RELEASES = {"v1.5.0": "c8fee816ad0f78f66e6242a5a367034819983b08",
            "v1.5.1": "c4c12933f9110258179ee8290f67546498357bbe",
            "v1.5.2": "41bb14aabe8798d327201039aa831fee735505df"}
# What an entry naming `base` or `main` speaks of (a case's `absent`, the policy file's `side` and `against`): the build
# it was written for, whatever a later gate calls by that name. A new entry names a release.
ENTRY_BUILDS = {"base": "21f41249892e0b15635b522e52f284157685b4c7", "main": "e7a479a33f0bc7879b7b647e1d3373edfd61c0a9"}
BASELINES = {*ENTRY_BUILDS, *RELEASES}


def by_number(release: str) -> list[int]:
    """A release's place among the others: v1.5.10 comes after v1.5.9."""
    return [int(n) for n in release[1:].split(".")]


def entry_names(revision: str | None, release: str | None = None) -> frozenset[str]:
    """The names by which an entry speaks of this baseline: the one rule for all of them."""
    return frozenset({name for name, build in ENTRY_BUILDS.items() if build == revision} | ({release} & set(RELEASES)))


# A path that not every release's tools report: the first release that does, and why the ones before don't. The case still
# runs on those and its time counts; the value must then be missing (NOT_REPORTED), so that a tool that does report it is
# noticed. A new release needs no line here: its number tells.
REPORTED_FROM = {path: ("v1.5.3", "its perf lab doesn't count the statements")
                 for path in ("commits.statements_after_adding", "commits.statements_after")}
REPORTED_FROM |= {f"commits.read_rows.{query}.{end}": ("v1.5.3", "its perf lab doesn't say what the readers found")
                  for query in ("advised", "linked", "person") for end in ("least", "most")}
REPORTED_FROM["load_spilled"] = ("v1.5.3", "its perf lab doesn't say whether a load spilled")
NOT_REPORTED = "not reported"


def unreported(case: dict, release: str | None) -> dict[str, str]:
    """What the case checks and RELEASE's tools don't report: path -> why. Nothing for a side that is no release."""
    return {p: why for p, (first, why) in REPORTED_FROM.items()
            if release and by_number(release) < by_number(first) and p in (case.get("check") or {})}


def held_to(case: dict, release: str | None) -> dict:
    """The case as a side of RELEASE is checked: against that release's own counts (`older`) where the case gives them,
    NOT_REPORTED where its tools are silent, else as it is. A third count is wrong either way; the candidate has no
    release here, so only `check` holds for it."""
    own = {**((case.get("older") or {}).get(release) or {}).get("check", {}), **dict.fromkeys(unreported(case, release), NOT_REPORTED)}
    return {**case, "check": {**case["check"], **own}} if own else case


def only_tell(releases: dict[str, str]) -> list[str]:
    """The baselines (name: release) that only tell: those of an earlier release, where the newest, by its version
    number, is timed beside them. Without the newest every baseline decides."""
    newest = max(RELEASES, key=by_number)
    return sorted(s for s, r in releases.items() if r != newest) if newest in releases.values() else []


# Home turfs of systems without a runner here, named for the catalog (fast.py TURF).
OTHER_TURF = {"glog-vlog"}
