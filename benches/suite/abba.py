#!/usr/bin/env python3
"""A targeted A-B-B-A: one change (B) against its base (A), on the release gate's machinery, with
an interleaved A-A' arm. A family is built from the case registry by `run`, or declared in a file;
this checks it, writes its fleet job and gives the verdict. Nothing here re-implements timing or
statistics: the blocks are release-gate.sh's (a palindrome A A' B B A' A per case, every side a
fresh copy of its build, seeded orientation, the quiet watcher, at most one repeat of a disturbed
block), the tests release_gate.py's (gate(), Holm, rounds by decide(), the floor).

    abba.py run --a REV --b REV (--cases A,B | --areas X,Y) [--blocks N] [--round K] [--plan]
                                             one command: the family from benches/cases, its plan
                                             (estimate, the hosts that can take it, what waits there),
                                             then one fleet set (fleet wait set:ID); nothing to commit
    abba.py check FAMILY                     the family, valid or not (exit 2); in a job, its manifest
    abba.py jobs FAMILY [--host H] [--round K] [--harness REV] [--out DIR]
                                             the fleet set of a family file: one timed job that
                                             builds on the host it lands on, then times there
    abba.py report FAMILY RESULTS...          the verdict from each round's results (in round order)

FAMILY is a file, or env:ABBA_FAMILY (the family's text in that variable: how a job carries a
family of registry cases). A family of registry cases runs from any file, committed or not; one
with cases of its own lives in the repository (benches/abba/), since the harness's fast suite
reads them there (NRESE_FAMILY).

A family file (benches/abba/NAME.toml, or what `run` writes):

    name = "lcp"                  # the jobs' names: abba-lcp-...
    host = "timed-a"              # optional: pin every block to this host (--host overrides); without
                                  # it the fleet picks a timing host by capability
    blocks = 3                    # a round's blocks: at least 3 (one whole square), in whole squares
    [sides]
    a = "REV"                     # the base: a commit id, resolved to its full id (a short one too)
    b = "REV"                     # the change; A' is A's build again, a copy of its own
    [[case]]
    catalog = "op-group"          # a case of benches/cases/, by name
    dimensions = ["time/tag-counts"]   # optional: the hypotheses, else all the case's
    min_samples = 20              # optional: samples every series needs on every pass (default 1)
    [[case]]
    name = "..."                  # or a case of its own, in the catalogue's schema (any perf_lab mode)

Every case needs a content check (`check`): a run whose check fails, on any side, has no verdict.

Exit codes of report: 0 no loss above 3 % shown, every row bounded or gone below the step on b; 1 a loss
shown, a confirmation round due (jobs --round 2); 2 the family is invalid; 3 no verdict (evidence
missing, incomplete or failed, or the A-A' arm itself differs); 4 a confirmed loss (Holm over the
family, the rounds combined); 5 not compared: the round ran and is complete, but some hypotheses
have no test, each for a stated reason (A's answer differs from the pinned one, a metric A doesn't
report) and no loss is confirmed on the rest. Not a pass, and not 3: running it again gives the
same, the reason needs a decision; 6 undecided: no loss confirmed, a row not bounded below 3 %
(release_gate.statistical_word: one layout bounds nothing, so A-B-B-A's one-layout rounds end here).
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import tomllib
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
from suitekit import cases as cases_registry, gatestats  # noqa: E402

spec = importlib.util.spec_from_file_location("release_gate", ROOT / "benches" / "fast" / "release_gate.py")
rg = importlib.util.module_from_spec(spec)
sys.path.insert(0, str(ROOT / "benches" / "fast"))
spec.loader.exec_module(rg)

SIDES = ("a", "a2", "b")  # A, A' (A's build, another copy), B: the palindrome's order
MIN_BLOCKS = 3  # one whole Latin square of A, A' and B; a family may ask for more
NO_LOSS, LOSS_SHOWN, INVALID, NO_VERDICT, CONFIRMED, NOT_COMPARED, UNDECIDED = 0, 1, 2, 3, 4, 5, 6
NAME = re.compile(r"^[a-z0-9][a-z0-9-]*$")
REV = re.compile(r"^[0-9a-f]{7,40}$")
# A family carried in a job's environment (`run`, and `jobs` of a family of registry cases): its
# text in ABBA_FAMILY, read by the job's check and report as this name.
ENV_FAMILY = "env:ABBA_FAMILY"


class Invalid(Exception):
    """A family that can't be run: its problems, one line each."""


def family_path(path: str | Path, repo: Path) -> str:
    """The family's path as the jobs and NRESE_FAMILY name it: relative to the checkout `repo`."""
    resolved = Path(path).resolve()
    try:
        return resolved.relative_to(Path(repo).resolve()).as_posix()
    except ValueError:
        raise Invalid([f"{path}: a family with cases of its own lives in the repository (benches/abba/), "
                       "where the harness's fast suite reads them; a family of registry cases runs from anywhere"])


def read_family(path: str | Path, repo: Path) -> tuple[str, bytes, bool]:
    """The family's name as the jobs give it, its bytes, and whether it lies in the checkout `repo`:
    env:ABBA_FAMILY (its text in that variable), a file of the repository (its relative path), or
    a file elsewhere (its own path)."""
    if str(path) == ENV_FAMILY:
        text = os.environ.get("ABBA_FAMILY")
        if not text:
            raise Invalid([f"{ENV_FAMILY}: ABBA_FAMILY is empty or not set"])
        return ENV_FAMILY, text.encode("utf-8"), False
    resolved = Path(path).resolve()
    try:
        return resolved.relative_to(Path(repo).resolve()).as_posix(), resolved.read_bytes(), True
    except ValueError:
        return resolved.as_posix(), resolved.read_bytes(), False


def full_ids(sides: dict[str, str], repo: Path) -> tuple[dict[str, str], list[str]]:
    """The sides as full commit ids, resolved against the checkout `repo` (the harness's). A pass
    records its binary's full revision and the gate compares it exactly, so a short id gave every
    pass of a complete run "no verdict" (lcp-passes, 21 Oct 2026). A short id that names no commit
    there, or more than one, is refused; a full one is taken as it is (its build checks it)."""
    out, problems = {}, []
    for side, rev in sides.items():
        if len(rev) == 40:
            out[side] = rev
            continue
        found = subprocess.run(["git", "rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}"], cwd=repo,
                               capture_output=True, text=True)
        if found.returncode == 0 and REV.match(found.stdout.strip()):
            out[side] = found.stdout.strip()
        else:
            problems.append(f"side {side}: {rev} names no single commit of this checkout: give its full id")
    return out, problems


def load_family(path: str | Path, repo: Path, catalog: list[dict] | None = None, harness: str | None = None) -> dict:
    """The family, resolved and validated: a file (read_family(); one with cases of its own must
    be a file of the checkout `repo`, main's is ROOT), its sides as full ids of that checkout
    (full_ids()), its cases (its own, or the catalogue's: the one beside this module, benches/cases
    of the tree under test, whatever `repo` is; each with a content check), its hypotheses (b vs a,
    per case and declared dimension; `catalog`: the registry to take them from, by default this
    tree's). Raises Invalid."""
    rel, raw, inside = read_family(path, repo)
    data = tomllib.loads(raw.decode("utf-8"))
    own = [e for e in data.get("case", []) if "catalog" not in e]
    if own and not inside:
        raise Invalid([f"{path}: a family with cases of its own lives in the repository (benches/abba/), where the "
                       "harness's fast suite reads them; a family of registry cases runs from anywhere"])
    problems = []
    name, host, blocks = data.get("name", ""), data.get("host", ""), data.get("blocks", MIN_BLOCKS)
    sides = data.get("sides", {})
    if not NAME.match(str(name)):
        problems.append(f"name {name!r}: lower-case letters, digits and -")
    if not isinstance(blocks, int) or blocks < MIN_BLOCKS:
        problems.append(f"blocks {blocks!r}: at least {MIN_BLOCKS}")
    else:
        # Whole Latin squares of the three sides (release_gate.whole_squares(): 8 blocks
        # left A, A' or B opening one block fewer).
        blocks = rg.whole_squares(blocks, len(SIDES))
    if set(sides) != {"a", "b"} or not all(isinstance(v, str) and REV.match(v) for v in sides.values()):
        problems.append("sides: exactly a and b, each a commit id (7 to 40 hex digits)")
    else:
        sides, unresolved = full_ids(sides, repo)
        problems += unresolved
    entries = data.get("case", [])
    if not entries:
        problems.append("no [[case]]")
    if catalog is None:
        # The registry the job runs, the declared harness's, wherever this runs from (a check in B's checkout read B's registry for an older harness);
        # this tree's without one.
        catalog = cases_registry.load_at(repo, harness) if harness else cases_registry.load()
    if own and harness:
        # The harness's fast suite times the family's own cases from its own copy of this file
        # (NRESE_FAMILY, read in the harness's tree): the file must be there as it is here, or the
        # plan and the manifest describe cases other than those timed.
        # The same bytes, CRLF read as LF on both sides: line endings, stored, converted or not, are no
        # change to what the suite times. Every other byte is: not
        # compared parsed, as values equal in Python reach the suite as different text (268435456.0 is no buffer
        # limit).
        at = subprocess.run(["git", "-C", str(repo), "show", f"{harness}:{rel}"], capture_output=True)
        if at.returncode != 0:
            raise Invalid([f"{rel} isn't at the harness {harness[:12]}, whose fast suite would time its own cases"])
        if at.stdout.replace(b"\r\n", b"\n") != raw.replace(b"\r\n", b"\n"):
            raise Invalid([f"{rel} differs at the harness {harness[:12]}: its own cases would be timed as the "
                           "harness has them, not as declared here"])
    if own:
        catalog = [*catalog, *({**c, "group": "family"} for c in cases_registry.family_cases(Path(repo).resolve() / rel))]
        names = [c["name"] for c in catalog]
        if clash := sorted({n for n in names if names.count(n) > 1}):
            problems_own = [f"the family's own case {n} is also a registry case" for n in clash]
            raise Invalid(problems_own)
    by_name = {c["name"]: c for c in catalog}
    cases, hypotheses = [], []
    for i, entry in enumerate(entries):
        case = by_name.get(entry.get("catalog") or entry.get("name", ""))
        where = f"case {i + 1} ({entry.get('catalog') or entry.get('name', '?')})"
        if case is None:
            problems.append(f"{where}: no such case in benches/cases/, and not one of its own")
            continue
        if case.get("group") == "family":
            problems += [f"{where}: {p}" for p in cases_registry.problems([case], {})]
        if not case.get("check"):
            problems.append(f"{where}: no content check (`check`): its times would count whatever it answered")
        if case.get("outcome", "ok") != "ok":
            problems.append(f"{where}: a case with a declared outcome ({case['outcome']}) isn't timed")
        offered = [h.split("|", 2)[2] for h in rg.family_of(catalog, [case["name"]], baselines=("a",))]
        wanted = entry.get("dimensions") or offered
        unknown = sorted(set(wanted) - set(offered))
        if unknown:
            problems.append(f"{where}: dimensions {unknown} aren't the case's ({', '.join(offered)})")
        cases.append({"name": case["name"], "cap_gb": case.get("cap_gb", 4), "min_samples": int(entry.get("min_samples", 1)),
                      "checks": sorted(case.get("check") or {}), "tool": case.get("tool", "perf_lab")})
        hypotheses += [rg.hypothesis("a", case["name"], d) for d in wanted if d in offered]
    if len({c["name"] for c in cases}) != len(cases):
        problems.append("a case is declared twice")
    if problems:
        raise Invalid(problems)
    return {"path": rel, "sha256": hashlib.sha256(raw).hexdigest(), "name": name, "host": host, "blocks": blocks,
            "sides": dict(sides), "cases": cases, "hypotheses": hypotheses, "catalog": catalog,
            "text": raw.decode("utf-8"), "own": bool(own)}


# --- a family from the registry (`run`) ---------------------------------------------------------

def select(catalog: list[dict], cases: list[str], areas: list[str]) -> list[str]:
    """The registry's cases a run names: `cases` by name, then every case of `areas` that can be
    timed (a content check, no declared outcome), in registry order, each once. Raises Invalid on
    an unknown name or area, a named case that can't be timed, or an empty selection."""
    by_name = {c["name"]: c for c in catalog}
    problems = [f"no case {n!r} in benches/cases/" for n in cases if n not in by_name]
    known = {c["area"] for c in catalog}
    problems += [f"no area {a!r} (areas: {', '.join(sorted(known))})" for a in areas if a not in known]
    timeable = lambda c: bool(c.get("check")) and c.get("outcome", "ok") == "ok"  # noqa: E731
    for n in cases:
        if n in by_name and not timeable(by_name[n]):
            why = "no content check" if not by_name[n].get("check") else f"a declared outcome ({by_name[n]['outcome']})"
            problems.append(f"{n}: {why}: not timed")
    for a in areas:
        if a in known and not any(timeable(c) for c in catalog if c["area"] == a):
            problems.append(f"area {a}: no case with a content check and no declared outcome")
    chosen = list(dict.fromkeys([n for n in cases if n in by_name]
                                + [c["name"] for c in catalog if c["area"] in areas and timeable(c)]))
    if not chosen and not problems:
        problems.append("no case: name --cases or --areas")
    if problems:
        raise Invalid(problems)
    return chosen


def family_text(name: str, sides: dict[str, str], cases: list[str], blocks: int, min_samples: int = 1) -> str:
    """A family of registry cases as a family file's text (LF only: its SHA-256 is the family's
    identity, on every host)."""
    lines = [f'# A-B-B-A of b against a over registry cases (benches/suite/abba.py run)',
             f'name = "{name}"', f"blocks = {blocks}", "[sides]", f'a = "{sides["a"]}"', f'b = "{sides["b"]}"']
    for case in cases:
        lines += ["[[case]]", f'catalog = "{case}"'] + ([f"min_samples = {min_samples}"] if min_samples > 1 else [])
    return "\n".join(lines) + "\n"


def run_name(name: str | None, sides: dict[str, str], harness: str, cases: list[str], blocks: int,
             min_samples: int) -> str:
    """A run's family name, and so its set's id: the request's own (another A, case list,
    block count or sample floor gave the same id, and the fleet refused the new set as the old one)."""
    request = f"{sides['a']} {sides['b']} {harness} {','.join(cases)} {blocks} {min_samples}"
    return f"{name or 'run'}-{hashlib.sha256(request.encode()).hexdigest()[:8]}"


def suggested_blocks(cases: list[str], measure: dict) -> int:
    """A first round's blocks from the cases' calibration (measure.toml: a round's `blocks`, or in
    the older form a side's `passes`, two to a block), at least one square: effort follows spread
    (benches/abba/README.md)."""
    def need(entry: dict) -> int:
        return int(entry["blocks"]) if "blocks" in entry else (int(entry.get("passes", 0)) + 1) // 2
    return rg.whole_squares(max([need(measure.get(c, {})) for c in cases] + [MIN_BLOCKS]), len(SIDES))


def estimate(family: dict, measure: dict, builds: int) -> dict:
    """The job's minutes (release_gate.plan_minutes(): the gate's model, the same for both tools):
    its builds and data, shareable, then its blocks alone, every block all its cases on A, A' and B."""
    est = rg.plan_minutes(builds, len(SIDES), [[c["name"] for c in family["cases"]]] * family["blocks"], measure)
    return est | {"block_min": round(est["timed_min"] / family["blocks"], 1), "total_min": round(est["total_min"])}


def manifest_of(family: dict, harness: str, round_: int, host: str, job: str = "") -> dict:
    """What a round is held to; `host` is the one its blocks ran on (jobs --host may override the
    family's), whose floor the report takes. `session`: drawn anew by every check, and `job` the
    fleet job that ran it, so that a round is told from any other (rounds_errors())."""
    return {k: family[k] for k in ("path", "sha256", "name", "blocks", "sides", "cases", "hypotheses")} | {
        "harness": harness, "round": round_, "host": host, "session": uuid.uuid4().hex, "job": job,
        "timing_inputs": rg.round_inputs(host)}


def git(repo: Path, *args: str) -> str:
    """git in the checkout `repo`, named by every caller (a test's own repository, never this one's
    history by default)."""
    return subprocess.run(["git", *args], cwd=repo, capture_output=True, text=True, check=True).stdout.strip()


# --- jobs --------------------------------------------------------------------------------------

def jobs(family: dict, harness: str, checkout: str, host: str = "", round_: int = 1,
         priority: int = 790, reason: str = "") -> dict[str, dict]:
    """The family's fleet job, one: on the timing host the fleet picks by capability (TIMING_ROLES,
    Linux, the cases' needs and caps; `host` pins it, with its reason), its check (the manifest the
    report holds the results to, naming that host), the builds of A, B and the harness and the
    data's preparation, all in its first step; then its blocks, its report (the verdict in
    abba-verdict.json; the step fails only for an invalid family) and clean-up. Every step is
    exclusive: the fleet keeps an exclusive job's host only before an exclusive step (planner
    held_between_steps) and only while the host's policy takes exclusive work, so an
    untimed first step could build where timing is closed and the blocks then go elsewhere,
    without its builds (2 Nov 2026: built on the shared host by day, outside its timing window). The job
    starts only where it can time, and builds and blocks share that host."""
    a, b = family["sides"]["a"], family["sides"]["b"]
    prefix = f"abba-{family['name']}-{b[:8]}" + (f"-r{round_}" if round_ > 1 else "")
    gate_ = ["bash", "scripts/release-gate.sh"]
    abba = ["python3", "-B", "benches/suite/abba.py"]
    cap = max(c["cap_gb"] for c in family["cases"])
    # Its gate state is its family's own (the family's SHA-256: sides, cases, blocks), its rounds'
    # deliberately shared; another request never meets it on a host.
    env = {"GATE_NAME": f"abba-{family['name']}-{b[:8]}-{family['sha256'][:8]}",
           "GATE_CASES": ",".join(c["name"] for c in family["cases"]), "GATE_BASELINES": "a",
           "GATE_MAX_GB": str(cap), "NRESE_QUIET_SLOT": "0", "GATE_LAYOUT_SEEDS": "1",
           "GATE_MIN_BLOCKS": str(family["blocks"]), "GATE_ROUND": str(round_ - 1),
           "GATE_PREFIX": prefix, "ABBA_HARNESS": harness, "ABBA_ROUND": str(round_)}
    if family["own"]:
        env["NRESE_FAMILY"] = family["path"]  # the harness's fast suite reads its own cases there
        named = family["path"]
    else:
        env["ABBA_FAMILY"] = family["text"]  # the family itself: nothing to commit
        named = ENV_FAMILY
    if host:
        env["GATE_HOST"] = host
    source = [{"name": "checkout", "source": {"git": checkout, "rev": rg.checkout_rev(checkout, b, harness)}}]
    revisions = list(dict.fromkeys([a, b, harness]))
    prepare = [["bash", "-c", 'set -e; family=$1; shift; python3 -B benches/suite/abba.py check "$family"; '
                'for rev in "$@"; do bash scripts/release-gate.sh build "$rev"; done; '
                'bash scripts/release-gate.sh prepare "$ABBA_HARNESS"', "prepare", named, *revisions]]
    blocks = [[*gate_, "block", str(k), harness, "1", "-", f"a={a}", f"a2={a}", f"b={b}"]
              for k in range(1, family["blocks"] + 1)]
    after = [["bash", "-c", 'python3 -B benches/suite/abba.py report "$1" "$FLEET_OUT" --json "$FLEET_OUT/abba-verdict.json" '
              '--out "$FLEET_OUT/abba-verdict.md"; code=$?; echo "$code" > "$FLEET_OUT/abba-exit"; [ "$code" != 2 ]',
              "abba", named], [*gate_, "clean"]]
    steps = prepare + blocks + after
    by_name = {c["name"]: c for c in family["catalog"]}
    mine = [by_name[c["name"]] for c in family["cases"] if c["name"] in by_name]
    # What its data takes where the host lacks it: the makers' needs, their disk (7 Nov 2026) and the
    # containers they start, declared (8 Nov 2026), all by the harness whose prepare makes it, refused where
    # that harness can't (8 Nov 2026, abba-run-055fe886-f3da61f9):
    # release_gate.data_job().
    try:
        requires, data_fields, data_env = rg.data_job(
            mine, {"roles": rg.TIMING_ROLES, "os": "linux", "cores": 16, "ram_gb": max(12, cap)},
            harness=(checkout, harness))
    except rg.HarnessRefused as refused:
        raise Invalid([str(refused)]) from None
    env.update(data_env)
    fetched = rg.bench_inputs(mine)
    if fetched:  # the commit data_state() takes WatDiv's pinned query sets from
        env["BENCH_INPUTS_REV"] = fetched[0]["source"]["rev"]
    job = {"id": prefix, "group": "abba", "kind": "owlrs.timed", "class": "exclusive", **data_fields,
           "priority": priority, "priority_reason": reason or f"A-B-B-A: {b[:8]} against {a[:8]}, "
           f"{len(family['cases'])} cases", "notify": False,
           "env": env, "est_min": 0, "stall_after_min": 60, "steps": steps,
           # The first step asks the job's whole memory too: placed on a host too small for the blocks,
           # its hold would end there and the blocks run elsewhere, without its builds.
           "step_deadline_min": rg.BUILD_MIN * len(revisions) + 120,
           "requires": requires, "inputs": source + rg.side_inputs(checkout, source[0]["source"]["rev"], revisions) + fetched}
    # Its host's entry, from the private overlay.
    job = rg.overlay_job(job)
    if host:
        requires["hosts"] = [host]
        job["pin_reason"] = "the family names its timing host (its floor, or a run to reproduce there)"
    measure = measure_at(checkout, harness)
    job["est_min"] = estimate(family, measure, len(revisions))["total_min"]
    return {prefix: job}


def measure_at(checkout: str, rev: str) -> dict:
    """The harness's calibration (benches/fast/measure.toml at `rev`), {} where it has none."""
    shown = subprocess.run(["git", "-C", checkout, "show", f"{rev}:benches/fast/measure.toml"],
                           capture_output=True, text=True, encoding="utf-8")
    return tomllib.loads(shown.stdout).get("case", {}) if shown.returncode == 0 else {}


def set_file(set_id: str, members: list[dict]) -> str:
    """One fleet set of `members`: one wait, one cancel, one result; a member that fails stops
    the rest."""
    return rg.toml_set({"id": set_id, "fail": "stop-rest"}, members)


# --- the verdict ---------------------------------------------------------------------------------

def missing_checks(record: dict, paths: list[str], per_invocation: bool = True) -> list[str]:
    """The declared content checks (`paths`) a run has no passing result for.
    A run with no check results counted as checked; then an invocation whose check list was
    empty or absent borrowed a sibling's results. With `per_invocation` (perf_lab: fast.py
    checks every invocation's answer, its observation's `checks`, and the record's own are only
    the last invocation's), every observation must prove every path itself, and only a record
    without observations is proved by its own results. Otherwise (the other tools: one
    observation, the record's checks) the record's results, and each observation that reports
    checks must cover them too."""
    observations = record.get("observations") or []
    if per_invocation and observations:
        units = [o.get("checks") or [] for o in observations]
    else:
        units = [list(record.get("checks") or []), *[o["checks"] for o in observations if o.get("checks")]]
    return sorted({p for unit in units for p in paths
                   if not any(c.get("path") == p and c.get("ok") is True for c in unit)})


def record_problems(record: dict, series: list[str], floor: int, checks: list[str],
                    per_invocation: bool = True) -> tuple[list[str], list[str]]:
    """One record's content and samples: the declared content checks (`checks`) it has no passing
    result for (missing_checks()), and each declared series (`series`) with fewer samples than
    `floor`, in words. completeness() checks every record of a round by it, record_check() one
    record of a smoke."""
    short = [f"{n} samples of {s}, {floor} required" for s in series
             if (n := len((record.get("samples") or {}).get(s) or [])) < floor]
    return missing_checks(record, checks, per_invocation), short


def record_check(catalog: list[dict], record: dict, floor: int = 1, off_route_ok: bool = False) -> list[str]:
    """One run's record of a case (a smoke's: `fast.py run --reps 1`) checked as a round checks
    each of its records, from the catalogue: its state (an answer or route that failed, rg.state()),
    every content check its case declares (`check`), and every time series the release family
    declares for it (rg.family_of()) with at least `floor` samples. A run that ends at its case's
    declared outcome (`outcome`) counts as the release gate counts it, a known issue: checked, not
    timed, nothing more to prove. Empty: it would count."""
    name = record.get("case")
    case = next((c for c in catalog if c["name"] == name), None)
    if case is None:
        return [f"{name}: no such case in the catalogue"]
    e = rg.evidence([{"n": 1, "report": {"records": [record]}}], name)
    problems = []
    state = rg.state(e, off_route_ok=off_route_ok)
    if state == "known" and not e["unchecked"]:
        return []
    if state != "ok" or e["unchecked"]:
        why = e["refused"][:1] + e["failed_checks"][:2] + e["failed_routes"][:1] + e["notes"][-1:]
        problems.append(f"{name}: {', '.join(map(str, sorted(set(map(str, e['status'])))))}"
                        + (f" ({'; '.join(map(str, why))})" if why else "")
                        + (f", {e['unchecked']} checks unchecked" if e["unchecked"] else ""))
    series = [d[len("time/"):] for d in (h.split("|", 2)[2] for h in rg.family_of(catalog, [name], baselines=("a",)))
              if d.startswith("time/")]
    unchecked, short = record_problems(record, series, floor, sorted(case.get("check") or {}),
                                       case.get("tool", "perf_lab") == "perf_lab")
    problems += [f"{name}: no passing result for its content check {path}" for path in unchecked]
    return problems + [f"{name}: {s}" for s in short]


def completeness(family: dict, manifest: dict | None, passes: list[dict]) -> list[str]:
    """Why a round's evidence can't be judged (empty: it can): its manifest, every block and slot,
    every process and content check on every side, every declared series' samples."""
    if manifest is None:
        return ["no manifest (abba-manifest.json): the round wasn't run from this family's check"]
    problems = [f"the manifest's {k} isn't the family's" for k in ("sha256", "sides", "blocks", "hypotheses")
                if manifest.get(k) != family[k]]
    problems += rg.schedule_errors(passes, list(SIDES), family["blocks"])
    blocks = {p["report"].get("block") for p in passes}
    missing = sorted(set(range(1, family["blocks"] + 1)) - blocks)
    if missing:
        problems.append(f"blocks {missing} have no reports")
    planned = [c["name"] for c in family["cases"]]
    revs = {"a": family["sides"]["a"], "a2": family["sides"]["a"], "b": family["sides"]["b"]}
    problems += rg.provenance_errors(passes, revs, manifest.get("harness", ""), planned)
    series = {}
    for h in family["hypotheses"]:
        _, case, dim = h.split("|", 2)
        if dim.startswith("time/"):
            series.setdefault(case, []).append(dim[len("time/"):])
    floors = {c["name"]: c["min_samples"] for c in family["cases"]}
    declared = {c["name"]: c["checks"] for c in family["cases"]}
    per_invocation = {c["name"]: c.get("tool", "perf_lab") == "perf_lab" for c in family["cases"]}
    for side in SIDES:
        mine = [p for p in passes if p["side"] == side]
        if not mine:
            problems.append(f"no passes of {side}")
            continue
        for case in planned:
            e = rg.evidence(mine, case)
            if rg.state(e, off_route_ok=side != "b") != "ok" or e["unchecked"]:
                why = e["refused"][:1] + e["failed_checks"][:2] + e["failed_routes"][:1] + e["notes"][-1:]
                problems.append(f"{case} on {side}: {', '.join(map(str, sorted(set(e['status']))))}"
                                + (f" ({'; '.join(why)})" if why else "")
                                + (f", {e['unchecked']} checks unchecked" if e["unchecked"] else ""))
            unproven = {}
            for p in mine:
                for r in p["report"].get("records", []):
                    if r.get("case") != case:
                        continue
                    unchecked, short = record_problems(r, series.get(case, []), floors[case], declared[case],
                                                       per_invocation[case])
                    for path in unchecked:
                        unproven.setdefault(path, []).append(p["n"])
                    problems += [f"{case} on {side}, pass {p['n']}: {s}" for s in short]
            if unproven:
                problems.append(f"{case} on {side}: no passing result for its content checks "
                                + "; ".join(f"{path} (passes {', '.join(map(str, ns))})"
                                            for path, ns in sorted(unproven.items())[:3])
                                + (f", and {len(unproven) - 3} more" if len(unproven) > 3 else ""))
    return problems


def judge(family: dict, results: Path) -> tuple[list[str], dict | None, dict | None, str]:
    """One round: its problems (no verdict), the A-A' arm's summary, the B vs A summary, its host."""
    path = results / "abba-manifest.json"
    manifest = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else None
    passes = rg.load_passes(results / "passes") if (results / "passes").is_dir() else []
    problems = completeness(family, manifest, passes)
    host = (manifest or {}).get("host", "")
    if not problems and not host:
        problems = ["the manifest names no host"]
    if problems:
        return problems, None, None, host
    timing = manifest.get("timing_inputs")
    if not rg.valid_round_inputs(timing):
        return ["the manifest does not record a recoverable timing floor and overlay"], None, None, host
    timing, problems = rg.pass_inputs(passes, timing)
    if problems:
        return problems, None, None, host
    a = family["sides"]["a"]
    harness = manifest["harness"]
    context = {"host": host, "round": manifest.get("round", 1) - 1}
    of = lambda *names: [p for p in passes if p["side"] in names]  # noqa: E731
    catalog = family["catalog"]
    # The A-A' arm: A' against A and A against A', each over the family's dimensions; any
    # difference Holm finds there is the instrument's, and the round says nothing.
    aa = rg.gate(of("a", "a2"), {"a2": a, "a": a}, "a2", ["a"], harness, family["blocks"], catalog=catalog,
                 context=context, family=family["hypotheses"], baseline_candidate=True)
    back = rg.gate(of("a", "a2"), {"a": a, "a2": a}, "a", ["a2"], harness, family["blocks"], catalog=catalog,
                   context=context, family=[h.replace("a|", "a2|", 1) for h in family["hypotheses"]],
                   baseline_candidate=True)
    problems += [f"A-A' arm: {e}" for e in aa["errors"] + back["errors"]]
    rejected = gatestats.holm({**{("aa", h): p for h, p in aa["pvalues"].items()},
                               **{("back", h): p for h, p in back["pvalues"].items()}})
    problems += [f"the A-A' arm itself differs: {h} ({'A slower' if d == 'aa' else 'A faster'} than its copy)"
                 for d, h in sorted(rejected)]
    # A cost appearing from below the counter's step between two copies of one build (the gate's
    # `emerged`, decided by the readings, never by Holm): the instrument's, as above.
    problems += [f"the A-A' arm itself differs: {e['case']} {e['dimension']}: emerged from below the counter's "
                 f"step ({'A' if arm is back else 'A′'} {rg.fmt(e['new'])} {e['unit']})"
                 for arm in (aa, back) for e in arm.get("emerged", [])]
    if problems:
        return problems, aa, None, host
    # B against A: its spread at least the run's own A-A' floor, or its host's where larger.
    own = rg.noise_floor(aa)["cases"]
    hosts = (timing["floor"] or {}).get("cases", {})
    floor = {"source": f"this round's A-A' arm ({family['blocks']} blocks)"
             + (f", or {host}'s where larger" if hosts else ""),
             "cases": {case: {d: max(sd, hosts.get(case, {}).get(d, 0.0)) for d, sd in dims.items()}
                       for case, dims in own.items()}}
    ab = rg.gate(of("a", "b"), {"b": family["sides"]["b"], "a": a}, "b", ["a"], harness, family["blocks"],
                 catalog=catalog, context=context, family=family["hypotheses"], floor=floor)
    ab.update(timing_inputs=timing, applied_floor=floor)
    problems += ab["errors"] + ab["blocking"]
    # B's own numbers where a hypothesis wasn't compared: what was measured, though nothing was tested.
    ab["b_numbers"] = {h: b_number(of("b"), h) for h in ab.get("not_compared") or {}}
    return problems, aa, ab, host


def b_number(passes: list[dict], hypothesis: str) -> str:
    """A side's median (time, qps) or peak (memory) of one hypothesis's dimension over its passes."""
    import statistics
    _, case, d = hypothesis.split("|", 2)
    e = rg.evidence(passes, case)
    kind, _, sub = d.partition("/")
    if kind == "time":
        key = "process" if "process-p50" in e["estimator"] else "samples"
        values, unit = [v for rep in e[key] for v in rep.get(sub) or []], "ms"
    elif kind == "qps":
        values, unit = [v for rep in e["qps"] for v in rep.get(sub) or []], "qps"
    elif d in ("memory/anon_kernel", "memory/live"):
        values, unit = [v for v in e[sub] if v is not None], "bytes"
        return f"B {rg.fmt(max(values))} {unit} peak" if values else "B: none"
    else:
        return "B: -"
    return f"B {rg.fmt(statistics.median(values))} {unit}" if values else "B: none"


def rounds_errors(rounds: list[Path]) -> list[str]:
    """Why the rounds given aren't rounds 1, 2, ... of their own (empty: they are). On 20 Oct 2026
    the same round given twice confirmed its own loss. Each must be a distinct run with
    fresh copies: its own directory, manifest round k at place k, its own check's session and
    fleet job, no pass file that another round has too, its blocks after the round before."""
    errors, seen, sessions, jobs_, spans = [], {}, {}, {}, []
    for k, results in enumerate(rounds, 1):
        where = Path(results).resolve()
        if where in seen:
            errors.append(f"round {k} is round {seen[where]}'s directory again ({results})")
            continue
        seen[where] = k
        path = where / "abba-manifest.json"
        manifest = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}
        if manifest and manifest.get("round") != k:
            errors.append(f"round {k} ({results}): its manifest says round {manifest.get('round')}")
        for key, owners, what in (("session", sessions, "check's session"), ("job", jobs_, "fleet job")):
            value = manifest.get(key)
            if value and value in owners:
                errors.append(f"round {k} has round {owners[value]}'s {what} ({value})")
            elif value:
                owners[value] = k
        starts, ends = [], []
        for p in sorted((where / "passes").glob("pass-*.json")) if (where / "passes").is_dir() else []:
            digest = hashlib.sha256(p.read_bytes()).hexdigest()
            if digest in seen:
                errors.append(f"round {k}'s {p.name} is round {seen[digest]}'s evidence again")
            seen.setdefault(digest, k)
            report_ = json.loads(p.read_text(encoding="utf-8"))
            starts.append(report_.get("started_ns") or 0)
            ends.append(report_.get("finished_ns") or 0)
        if starts:
            spans.append((k, min(starts), max(ends)))
    for (j, _, end), (k, start, _) in zip(spans, spans[1:]):
        if start <= end:
            errors.append(f"round {k} didn't start after round {j} ended: not a confirmation of it")
    return errors


def report(family: dict, rounds: list[Path]) -> tuple[int, str, dict]:
    """The verdict over the rounds given (round 1 first) and its exit code."""
    if errors := rounds_errors(rounds):
        text = "\n".join([f"# A-B-B-A {family['name']}: no verdict", "",
                          "**No verdict** (exit 3): the results given aren't distinct rounds in order.", ""]
                         + [f"- {e}" for e in errors])
        return NO_VERDICT, text, {"family": family["path"], "exit": NO_VERDICT, "rounds_errors": errors}
    judged = [judge(family, r) for r in rounds]
    lines = [f"# A-B-B-A {family['name']}: b {family['sides']['b']} against a {family['sides']['a']}", "",
             f"{len(family['hypotheses'])} hypotheses on {', '.join(dict.fromkeys(h for *_, h in judged if h)) or '-'}, "
             f"{family['blocks']} blocks a round, "
             f"{len(rounds)} rounds; family {family['path']} (sha256 {family['sha256'][:12]}).", ""]
    out = {"family": family["path"], "sha256": family["sha256"], "rounds": []}
    for k, (problems, aa, ab, host) in enumerate(judged, 1):
        out["rounds"].append({"problems": problems, "host": host, "pvalues": (ab or {}).get("pvalues"),
                              "aa_pvalues": (aa or {}).get("pvalues"), "timing_inputs": (ab or {}).get("timing_inputs"),
                              "applied_floor": (ab or {}).get("applied_floor")})
        if problems:
            lines += [f"## Round {k}: no verdict", ""] + [f"- {p}" for p in problems] + [""]
    if any(problems for problems, *_ in judged):
        out["exit"] = NO_VERDICT
        lines.insert(4, "**No verdict** (exit 3): the evidence is missing, incomplete or failed, or the A-A' arm itself "
                        "differs. A failed experiment, not a pass.\n")
        return NO_VERDICT, "\n".join(lines), out
    parts = [[ab for _, _, ab, _ in judged]]
    if errors := rg.round_input_errors(parts):
        out.update(exit=NO_VERDICT, rounds_errors=errors)
        return NO_VERDICT, "\n".join([*lines, "**No verdict** (exit 3).", *errors]), out
    # About these two builds (GATE_LAYOUT_SEEDS 1): its rounds re-time them, so a round needs no layouts of its own.
    decided = rg.decide(parts, fresh_layouts=False)
    out["decided"] = {k: decided[k] for k in ("losses", "pending", "m")}
    # A hypothesis the gate didn't test in some round, for its stated reason: no part of a pass
    # (every hypothesis untested, decided over none, read "no loss"); the
    # decision's own, as the release verdict reads it (release_gate.decide).
    untested = decided["not_compared"]
    out["not_compared"] = untested
    m = len(family["hypotheses"])
    # A cost appearing from below the counter's step in any round (the gate's `emerged`): decided
    # by the readings, no round to wait for; A-B-B-A has no owner's policy to accept it.
    emerged = [(k, e) for k, (_, _, ab, _) in enumerate(judged, 1) for e in ab.get("emerged", [])]
    out["emerged"] = [{"round": k, **e} for k, e in emerged]
    if decided["losses"] or emerged:
        code, word = CONFIRMED, ("**Confirmed loss** (exit 4): " + "; ".join(
            (["Holm over the family rejects, the rounds combined"] if decided["losses"] else [])
            + [f"round {k}: {e['case']} {e['dimension']} emerged from below the counter's step "
               f"({rg.fmt(e['base'])} -> {rg.fmt(e['new'])} {e['unit']})" for k, e in emerged]))
    elif rg.statistical_word(decided) == "pending":
        code, word = LOSS_SHOWN, "**Loss shown** (exit 1): a confirmation round is due (abba.py jobs --round 2)"
    elif untested:
        code, word = NOT_COMPARED, (f"**Not compared** (exit 5): {len(untested)} of {m} hypotheses not compared "
                                    "(below, with why), " + ("none tested" if len(untested) == m else
                                                             f"no loss confirmed on the other {m - len(untested)}")
                                    + ": not a pass")
    elif rg.statistical_word(decided) == "undecided":
        # The release gate's word (release_gate.statistical_word): one layout bounds nothing, so a row neither
        # confirmed nor bounded is undecided, never "no loss".
        code, word = UNDECIDED, (f"**Undecided** (exit 6): no loss confirmed; {len(decided['undecided'])} of {m} "
                                 "rows not bounded below 3 % from layouts as units (one layout: an interval is about "
                                 "these two builds)")
    else:
        code, word = NO_LOSS, ("**No loss above 3 % shown** (exit 0): every row bounded below 3 % from layouts as "
                               "units, or gone below the counter's step on b")
    out["exit"] = code
    lines.insert(4, word + ".\n")
    for k, (_, _, ab, _) in enumerate(judged, 1):
        lines += [f"## Round {k}", "", "| hypothesis | ratio | p | status |", "|---|---|---|---|"]
        for h in family["hypotheses"]:
            _, case, d = h.split("|", 2)
            if h in (ab.get("not_compared") or {}):
                lines.append(f"| {case} / {d} | - | - | not compared: {ab['not_compared'][h]}; "
                             f"{ab['b_numbers'].get(h, 'B: -')} |")
                continue
            r = ab["comparisons"]["a"][case]["dimensions"].get(d, {})
            lines.append(f"| {case} / {d} | {rg.fmt(r.get('ratio'))} | {r.get('p', 1.0):.3g} | {r.get('status', '-')} |")
        lines += ["", f"Floor: {ab['policy'].get('floor')}.", ""]
    return code, "\n".join(lines), out


def plan_text(family: dict, job: dict, harness: str, measure: dict, set_id: str) -> str:
    """What a run will do and cost, before anything is queued (intent.bench-by-purpose: "I could
    see estimated time value for those to run to see how much it would block")."""
    est = estimate(family, measure, len(dict.fromkeys([*family["sides"].values(), harness])))
    by_name = {c["name"]: c for c in family["catalog"]}
    lines = [f"{set_id}: b {family['sides']['b'][:12]} against a {family['sides']['a'][:12]}, "
             f"harness {harness[:12]}, round {job['env']['ABBA_ROUND']}",
             f"  cases ({len(family['cases'])}): " + ", ".join(
                 f"{c['name']} ({by_name.get(c['name'], {}).get('area', '?')}, cap {c['cap_gb']} GB, "
                 + (f"{measure[c['name']]['seconds']} s a pass" if measure.get(c["name"], {}).get("seconds")
                    else "uncalibrated") + ")" for c in family["cases"]),
             f"  hypotheses: {len(family['hypotheses'])} (Holm over the family); blocks: {family['blocks']} "
             f"(whole squares of A, A' and B), {est['block_min']} min each",
             f"  estimate: one timing host held alone {est['total_min']} min ({est['total_min'] / 60:.2f} "
             f"host-hours): builds and data up to {est['build_min']} min (a build of the same identity is "
             f"reused), then {est['timed_min']} min of blocks"]
    if est["guessed"]:
        lines.append(f"  not calibrated (benches/fast/measure.toml): {', '.join(est['guessed'])}: a minute a pass assumed")
    asks = job["requires"]
    lines.append(f"  asks: {job['kind']}, roles {'+'.join(asks['roles'])}, {asks['os']}, {asks['cores']} cores, "
                 f"{asks['ram_gb']} GB" + (f", has {'+'.join(asks['has'])}" if asks.get("has") else "")
                 + (f", pinned to {asks['hosts'][0]} ({job['pin_reason']})" if asks.get("hosts") else "")
                 + f"; priority {job['priority']}")
    return "\n".join(lines)


def run(args) -> int:
    """`run`: the family from the registry, its plan, its set; submitted unless --plan."""
    checkout = Path(args.checkout)
    sides, problems = full_ids({"a": args.a, "b": args.b}, checkout)
    harness = git(checkout, "rev-parse", args.harness or sides.get("b", args.b)) if not problems else ""
    if problems:
        print("\n".join(problems), file=sys.stderr)
        return INVALID
    catalog = cases_registry.load_at(checkout, harness)  # the registry the job will run
    try:
        chosen = select(catalog, [c for c in (args.cases or "").split(",") if c],
                        [a for a in (args.areas or "").split(",") if a])
    except Invalid as error:
        print("\n".join(error.args[0]), file=sys.stderr)
        return INVALID
    measure = measure_at(checkout.as_posix(), harness)
    blocks = args.blocks or suggested_blocks(chosen, measure)
    name = run_name(args.name, sides, harness, chosen, blocks, args.min_samples)
    text = family_text(name, sides, chosen, blocks, args.min_samples)
    out = args.out or rg.hosts_registry.jobs_dir() / f"{name}-{sides['b'][:8]}"
    out = rg.hosts_registry.private_output(out, checkout)
    path = rg.hosts_registry.private_output(out / "family.toml", checkout)
    out.mkdir(parents=True, exist_ok=True)
    rg.hosts_registry.evidence_path(path, True, checkout).write_bytes(text.encode("utf-8"))
    try:
        family = load_family(path, checkout, catalog)
    except Invalid as error:
        print("\n".join(f"invalid family: {p}" for p in error.args[0]), file=sys.stderr)
        return INVALID
    try:
        found = jobs(family, harness, checkout.as_posix(), args.host or "", args.round, args.priority, args.reason or "")
    except Invalid as error:  # the harness can't make, or wouldn't declare, its data (data_job())
        print("\n".join(error.args[0]), file=sys.stderr)
        return INVALID
    set_id = next(iter(found))
    set_path = rg.hosts_registry.write_job(out / f"{set_id}.set.toml", set_file(set_id, list(found.values())),
                                          checkout, found.values())
    print(plan_text(family, found[set_id], harness, measure, f"set:{set_id}"))
    print(f"  family: {path} (sha256 {family['sha256'][:12]}); set file: {set_path}")
    code, said = rg.fleet_call("check", str(set_path))
    print("  fleet check" + (f" (exit {code})" if code else "") + ":\n    " + "\n    ".join(said.splitlines() or ["-"]))
    if args.plan:
        # A plan the fleet refuses isn't one to read as taken (exit 0 with
        # "(exit 1)" in its text): it exits as an unsubmitted run does.
        print("plan only: nothing queued" + ("; fleet check refuses it (above)" if code else ""))
        return 1 if code else 0
    if code != 0:
        print("not submitted: fleet check didn't take it (above)", file=sys.stderr)
        return 1
    code, said = rg.fleet_call("submit", str(set_path))
    print(said)
    if code != 0:
        return 1
    print(f"wait: fleet wait set:{set_id}   verdict: fleet results set:{set_id}, then its member's "
          f"abba-verdict.md; a combined report: abba.py report {path} R1 R2")
    return 0


def declared_harness(args) -> str | None:
    """The harness whose registry a command resolves the family's cases at: in a
    job's check, ABBA_HARNESS (a job without it is refused); `jobs`, --harness, else the family's b;
    `report`, the one its rounds' manifests name (they must name one). None: this tree's (a local
    check)."""
    if args.command == "check":
        harness = os.environ.get("ABBA_HARNESS")
        if os.environ.get("FLEET_OUT") and not harness:
            raise Invalid(["a job's check needs ABBA_HARNESS, the harness whose registry it times"])
        return harness or None
    if args.command == "jobs":
        rel, raw, _ = read_family(args.family, ROOT)
        b = tomllib.loads(raw.decode("utf-8")).get("sides", {}).get("b", "")
        return git(Path(args.checkout), "rev-parse", args.harness or b)
    named = set()
    for results in args.results:
        path = Path(results) / "abba-manifest.json"
        if path.is_file():
            named.add(json.loads(path.read_text(encoding="utf-8")).get("harness") or "")
    if len(named) > 1:
        raise Invalid([f"the rounds' manifests name different harnesses: {', '.join(sorted(named))}"])
    return next(iter(named), None) or None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    s = sub.add_parser("run", help="time b against a over registry cases: plan, then one fleet set")
    s.add_argument("--a", required=True, help="the base, a commit")
    s.add_argument("--b", required=True, help="the change, a commit (A = B: an A/A run)")
    s.add_argument("--cases", help="registry cases, comma-separated")
    s.add_argument("--areas", help="registry areas: every case of each that can be timed")
    s.add_argument("--blocks", type=int, help="a round's blocks (default: from the cases' calibrated spread, at least 3)")
    s.add_argument("--min-samples", type=int, default=1)
    s.add_argument("--round", type=int, default=1)
    s.add_argument("--name", help="the family's name (default: from its cases); a new name is a new set")
    s.add_argument("--host", help="pin to this timing host (default: the fleet picks one by capability)")
    s.add_argument("--harness", help="the revision whose harness runs it (default b)")
    s.add_argument("--priority", type=int, default=790)
    s.add_argument("--reason", help="the priority's reason (default: what is timed)")
    s.add_argument("--checkout", default=ROOT.as_posix())
    s.add_argument("--out", type=Path, help="private directory for the family and set files (default: overlay/jobs)")
    s.add_argument("--plan", action="store_true", help="the plan and fleet's check only: nothing queued")
    s = sub.add_parser("check")
    s.add_argument("family")
    s = sub.add_parser("jobs")
    s.add_argument("family")
    s.add_argument("--host", help="pin to this timing host (overrides the family's)")
    s.add_argument("--round", type=int, default=1)
    s.add_argument("--harness", help="the revision whose harness runs it (default b)")
    s.add_argument("--priority", type=int, default=790)
    s.add_argument("--reason")
    s.add_argument("--checkout", default=ROOT.as_posix())
    s.add_argument("--out", type=Path, help="private plan directory (default: overlay/jobs)")
    s = sub.add_parser("report")
    s.add_argument("family")
    s.add_argument("results", type=Path, nargs="+", help="each round's results (FLEET_OUT), round 1 first")
    s.add_argument("--json", type=Path)
    s.add_argument("--out", type=Path)
    s = sub.add_parser("record-check", help="a run's records (fast.py run --out) checked as a round checks "
                                            "each record, by this checkout's catalogue: exit 1 if any fails")
    s.add_argument("results", type=Path, help="a fast.py run report: its `records`")
    s.add_argument("--floor", type=int, default=1, help="samples every declared series needs (default 1)")
    s.add_argument("--off-route-ok", action="store_true", help="a baseline's record: another route is no failure")
    args = ap.parse_args()
    if args.command == "run":
        return run(args)
    if args.command == "record-check":
        catalog = cases_registry.load()
        records = json.loads(args.results.read_text(encoding="utf-8"))["records"]
        problems = [p for r in records for p in record_check(catalog, r, args.floor, args.off_route_ok)]
        print("\n".join(problems) or (f"{len(records)} records: every check passed, every declared series "
                                     f"at {args.floor} samples or more" if records else "no records in the report"))
        return 1 if problems or not records else 0
    try:
        family = load_family(args.family, ROOT, harness=declared_harness(args))
    except (Invalid, OSError, tomllib.TOMLDecodeError, subprocess.CalledProcessError) as error:
        problems = (error.args[0] if isinstance(error, Invalid) else
                    [f"git {' '.join(error.cmd[3:])}: {(error.stderr or '').strip() or 'failed'}"]
                    if isinstance(error, subprocess.CalledProcessError) else [str(error)])
        print("\n".join(f"invalid family {args.family}: {p}" for p in problems), file=sys.stderr)
        return INVALID
    if args.command == "check":
        # In a job, the host it runs on: a pinned family's (GATE_HOST), else the one the fleet chose.
        host = os.environ.get("GATE_HOST") or os.environ.get("FLEET_HOST") or family["host"]
        print(f"{family['name']}: {len(family['hypotheses'])} hypotheses, {len(family['cases'])} cases, "
              f"{family['blocks']} blocks (whole squares of A, A' and B) on {host or 'a host the fleet picks'}")
        if os.environ.get("FLEET_OUT"):  # in a job: the manifest its report holds the results to
            harness = os.environ.get("ABBA_HARNESS") or git(ROOT, "rev-parse", "HEAD")
            manifest = manifest_of(family, harness, int(os.environ.get("ABBA_ROUND", "1")), host,
                                   os.environ.get("FLEET_JOB", ""))
            path = rg.hosts_registry.private_output(Path(os.environ["FLEET_OUT"]) / "abba-manifest.json", ROOT)
            rg.hosts_registry.evidence_path(path, True, ROOT).write_text(json.dumps(manifest, indent=1), encoding="utf-8")
        return 0
    if args.command == "jobs":
        harness = git(Path(args.checkout), "rev-parse", args.harness or family["sides"]["b"])
        try:
            found = jobs(family, harness, args.checkout, args.host or family["host"], args.round, args.priority,
                         args.reason or "")
        except Invalid as error:  # the harness can't make, or wouldn't declare, its data (data_job())
            print("\n".join(error.args[0]), file=sys.stderr)
            return INVALID
        set_id = next(iter(found))
        out = args.out or rg.hosts_registry.jobs_dir()
        path = rg.hosts_registry.write_job(out / f"{set_id}.set.toml", set_file(set_id, list(found.values())),
                                         args.checkout, found.values())
        print(plan_text(family, found[set_id], harness, measure_at(args.checkout, harness), f"set:{set_id}"))
        print(f"  submit: fleet submit {path}   wait: fleet wait set:{set_id}")
        return 0
    code, text, out = report(family, args.results)
    output = rg.hosts_registry.private_output(args.out, ROOT) if args.out else None
    data = rg.hosts_registry.private_output(args.json, ROOT) if args.json else None
    print(text)
    if output:
        rg.hosts_registry.evidence_path(output, True, ROOT).write_text(text, encoding="utf-8")
    if data:
        rg.hosts_registry.evidence_path(data, True, ROOT).write_text(json.dumps(out, indent=1, default=str), encoding="utf-8")
    return code


if __name__ == "__main__":
    sys.exit(main())
