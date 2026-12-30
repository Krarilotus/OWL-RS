"""The release gate (benches/fast/release_gate.py, suitekit/gatestats.py) and the block runs of
fast.py it relies on.

Each defect of the audits has a test here. 18 Oct 2026: a gate passed with one baseline and
overlapping timestamps; main's perf lab reports no samples (its side compared by per-process
p50s); the cgroup's peak counts page cache. Research round 8 (19 Oct 2026): a palindrome of
whole passes isn't time-balanced; the layout rotation skipped layouts; layouts weren't the
statistical unit; a loss first seen while confirming another was dropped; a difference within
the counter's step was neutral, untested; the Windows peak was mislabelled; the big host was
native Windows. lks (20 Oct 2026): blocks timing one cached instance of a build share its
offset, so a round's blocks weren't independent; the order was fixed in advance; no test knew the
host's noise between instances.
"""
from __future__ import annotations

import argparse
import contextlib
import copy
import importlib.util
import io
import json
import math
import os
import re
import shlex
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches" / "suite"))
sys.path.insert(0, str(ROOT / "benches" / "fast"))
spec = importlib.util.spec_from_file_location("release_gate", ROOT / "benches/fast/release_gate.py")
gate_module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate_module)
import fast  # noqa: E402
import isolation  # noqa: E402
from suitekit import gatestats  # noqa: E402

READS = (".gitignore", "benches/cases/core.toml", "benches/cases/sparql.toml", "benches/competitors/queries/",
         "benches/datasets.toml", "benches/fast/compete.py", "benches/fast/fast.py",
         "benches/fast/measurement-sides.toml", "benches/fast/queries/", "benches/fast/release_gate.py",
         "benches/fast/w3c-expected.toml", "benches/hosts.toml", "benches/probes/gate-power.py",
         "benches/reasoning/prepare-lubm.sh", "benches/reasoning/prepare-owl2bench.sh",
         "benches/reasoning/queries/lubm/", "benches/reasoning/queries/owl2bench/",
         "benches/sparql/prepare.sh", "benches/sparql/queries.sha256", "benches/suite/suitekit/",
         "crates/nrese-store/examples/perf_lab/generate.rs", "docs/design/performance.md", "scripts/lib/",
         "scripts/release-gate.sh")

OVERLAY_HEAD = ""  # the commit of this module's private bench overlay (setUpModule)


def setUpModule():  # noqa: N802
    """The job writers stop without the private bench overlay: this module's own."""
    global OVERLAY_HEAD
    OVERLAY_HEAD = isolation.writers_overlay()


def LOCAL_TABLES(checkout, harness):  # noqa: N802
    """A fake harness (a test's "c" * 40 in "C:/repo") reads as this tree's dataset metadata."""
    return gate_module.local_tables()


def commit_all(repo: Path) -> str:
    """Everything at `repo` committed in a repository of the test's own; the commit."""
    git = lambda *a: subprocess.run(["git", "-C", str(repo), *a], capture_output=True, text=True,  # noqa: E731
                                    check=True, timeout=60).stdout.strip()
    if not (repo / ".git").exists():
        git("init", "-q")
    git("add", "-A")
    git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "harness")
    return git("rev-parse", "HEAD")


LUBM_MAKER = "bash benches/reasoning/prepare-lubm.sh"


MAKER_SCRIPTS = (*isolation.NS_SH, "benches/reasoning/prepare-lubm.sh", "benches/reasoning/prepare-owl2bench.sh",
                 "benches/sparql/prepare.sh")  # ns.sh with its lock (isolation.NS_SH)


def harness_commit(repo: Path, lubm_size: tuple | None = (4, 8), lubm_made_by: str | None = None,
                   tables: str | None = None, catalogue: bool = True, helper: bool = True,
                   sparql_size: bool = True, drop: tuple = (), legacy: bool = False, after: str = "") -> str:
    """A harness of the test's own whose dataset metadata (its catalogue's [makers], its catalogue,
    its makers' scripts) differs from this tree's as asked: its LUBM maker's container size (None:
    none), the LUBM files made otherwise (`lubm_made_by`), no catalogue, makers without ns_maker_args
    (`helper`), no SPARQL size, catalogue entries dropped, or more release_gate.py source (`after`).
    `legacy` (or `tables`, its text whole; or no catalogue): a harness from before [makers], its
    tables as code in its release_gate.py, its LUBM size as MAKER_CONTAINERS there (as this package's
    commits before [makers] had it)."""
    (repo / "benches/fast").mkdir(parents=True)
    for rel in MAKER_SCRIPTS:
        (repo / rel).parent.mkdir(parents=True, exist_ok=True)
        text = (ROOT / rel).read_text(encoding="utf-8")
        (repo / rel).write_text(text if helper else text.replace("ns_maker_args", "ns_run_args"), encoding="utf-8")
    legacy = legacy or tables is not None or not catalogue
    sizes = {LUBM_MAKER: lubm_size, "bash benches/reasoning/prepare-owl2bench.sh": (4, 8),
             "bash benches/sparql/prepare.sh": (8, 8) if sparql_size else None}
    if legacy:
        table = "{" + ", ".join(f'"{k}": {v!r}' for k, v in sizes.items() if v) + "}"
        code = (f'DATASET_MAKERS = {{"{LUBM_MAKER}": ["docker"], "bash benches/reasoning/prepare-owl2bench.sh": '
                '["docker"], "perf_lab generate support-stress": []}\n'
                'FORM_ONLY = {"bash benches/reasoning/prepare-owl2bench.sh"}\nSPARQL_PREPARE = "benches/sparql/prepare.sh"\n'
                + (f"MAKER_CONTAINERS = {table}\n" if lubm_size else ""))
    else:
        code = "# a harness's release_gate.py: its makers are its catalogue's [makers]\n"
    (repo / "benches/fast/release_gate.py").write_text((tables if tables is not None else code) + after,
                                                       encoding="utf-8")
    if catalogue:
        import tomllib
        entries = tomllib.loads((ROOT / "benches/datasets.toml").read_text(encoding="utf-8"))["dataset"]
        lines = []
        if not legacy:
            makers = {LUBM_MAKER: {"needs": ["docker"]}, "bash benches/reasoning/prepare-owl2bench.sh":
                      {"needs": ["docker"], "form_only": True}, "bash benches/sparql/prepare.sh": {"sparql": True},
                      "perf_lab generate support-stress": {"needs": []}}
            for start, maker in makers.items():
                if sizes.get(start):
                    maker["container"] = list(sizes[start])
                lines += [f"[makers.{gate_module.toml_value(start)}]"] + [
                    f"{k} = {gate_module.toml_value(v)}" for k, v in maker.items()] + [""]
        for entry in entries:
            if entry["file"] in drop:
                continue
            if lubm_made_by and entry.get("made_by", "").startswith(LUBM_MAKER + " "):
                entry = {**entry, "made_by": lubm_made_by}
            lines += ["[[dataset]]"] + [f"{k} = {gate_module.toml_value(v)}" for k, v in entry.items()] + [""]
        (repo / "benches/datasets.toml").write_text("\n".join(lines), encoding="utf-8")
    return commit_all(repo)


HARNESS = "h" * 40
# base and main are the builds the entries for `base` and `main` were written for.
REVS = {"cand": "c" * 40, "base": gate_module.BASE, "main": gate_module.MAIN}
SIDES = ("base", "main", "cand")
MACHINE = {"host": "timed-host", "cpu": "Ryzen", "governor": "performance", "fleet_host": "timed-host"}
# A host state as hygiene.py reads it on a host in its declared state (undeclared(): nothing differs).
DECLARED_HOST = {"frequency": {"governor": ["performance"]}, "undeclared": [], "problems": []}
CONTEXT = {"host": "timed-host", "round": 0, "prefix": "rg-cccccccc", "max_gb": 24.0, "ram_gb": 24.0}


def remove_checkout(tree, repo=ROOT) -> subprocess.CompletedProcess:
    """A checkout a test made, removed by its path alone (never a `prune`). With core.longpaths: a
    job's temp root on a Windows host can put the repository's deepest files past 260 characters,
    where git without it can't delete them (the development machine's Windows tier, 2 Nov 2026: "Filename too long";
    other platforms ignore the setting)."""
    return subprocess.run(["git", "-c", "core.longpaths=true", "worktree", "remove", "--force", Path(tree).as_posix()],
                          cwd=repo, capture_output=True, text=True)


def remove_checkouts_under(root, repo=ROOT) -> list[str]:
    """Every checkout registered under `root`, a test's own temporary directory, removed by its path
    (remove_checkout()); those that stayed, with git's reason. Never a `git worktree prune`: in the
    repository the suite runs in it drops any registration whose directory this process can't see,
    other live checkouts among them (2 Nov 2026)."""
    listed = subprocess.run(["git", "worktree", "list", "--porcelain"], cwd=repo, capture_output=True, text=True)
    base = Path(root).resolve()
    left = []
    for line in listed.stdout.splitlines():
        if not line.startswith("worktree "):
            continue
        tree = Path(line[len("worktree "):]).resolve()
        if tree == base or base in tree.parents:
            removed = remove_checkout(tree, repo)
            if removed.returncode:
                left.append(f"{tree}: {removed.stderr.strip()}")
    return left


class Checkouts(unittest.TestCase):
    def test_a_test_s_checkout_past_the_windows_path_limit_is_removed(self):
        """The development machine's Windows tier, 2 Nov 2026: a test's harness checkout under the job's deep temp
        root stayed registered ("Filename too long"), failing the test that made it."""
        if os.name != "nt":
            self.skipTest("the 260-character limit is Windows'")
        with tempfile.TemporaryDirectory() as tmp:
            git = lambda *a, cwd=tmp: subprocess.run(["git", "-c", "core.longpaths=true", *a], cwd=cwd,  # noqa: E731
                                                       capture_output=True, text=True, check=True)
            repo = Path(tmp, "r")
            repo.mkdir()
            git("init", "-q", cwd=repo)
            deep = Path(*(["d" * 40] * 6), "f.txt")  # 250 characters inside the checkout
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base", cwd=repo)
            tree = Path(tmp, "w" * 30)
            git("worktree", "add", "-q", tree.as_posix(), cwd=repo)
            (tree / deep).parent.mkdir(parents=True)
            (tree / deep).write_text("x", encoding="utf-8")
            git("add", "-A", cwd=tree)
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "deep", cwd=tree)
            self.assertGreater(len(str((tree / deep).resolve())), 260)
            removed = remove_checkout(tree, repo)
            self.assertEqual(removed.returncode, 0, removed.stderr)
            self.assertFalse(tree.exists())

    def test_a_test_removes_only_its_own_checkouts_never_prunes(self):
        """Three tests ran `git worktree
        prune` in the repository the suite runs in, which drops every registration whose directory
        this process can't see, another agent's live checkout among them. A test removes the
        checkouts under its own temporary directory, by path, and nothing else."""
        with tempfile.TemporaryDirectory() as tmp:
            git = lambda *a, cwd=tmp: subprocess.run(["git", *a], cwd=cwd, capture_output=True, text=True,  # noqa: E731
                                                       check=True).stdout
            repo = Path(tmp, "r")
            repo.mkdir()
            git("init", "-q", cwd=repo)
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base", cwd=repo)
            own, other = Path(tmp, "own"), Path(tmp, "elsewhere")
            git("worktree", "add", "-q", "--detach", (own / "gate" / "src-1").as_posix(), cwd=repo)
            git("worktree", "add", "-q", "--detach", (other / "src-2").as_posix(), cwd=repo)
            shutil.rmtree(other)  # another space's checkout: registered, its directory not visible here
            self.assertEqual(remove_checkouts_under(own, repo), [])
            listed = git("worktree", "list", "--porcelain", cwd=repo)
            self.assertNotIn("src-1", listed)
            self.assertIn("src-2", listed, "another's registration was dropped")


def observation(samples, peak=500, cgroup=900, estimator="samples", rows=None, phases=None, anon=None):
    out = {"identity": {"sweep": 0, "repeat": 0, "cache": "warm"}, "exit": 0, "samples": samples,
           "estimator": estimator, "peak_mib": peak, "phase_peaks": phases or {}, "cgroup_peak_mib": cgroup,
           "rows": rows or {q: 5 for q in samples}, "checks": [], "routes": []}
    if anon is not None:
        out["anon_kernel_peak_bytes"] = anon
    return out


def record(case="lab-olympics", samples=None, status="ok", expected="ok", **kw):
    samples = samples if samples is not None else {"q01": [10.0, 10.1, 9.9, 10.0, 10.2], "q06": [4.8, 4.9, 4.8]}
    obs = observation(samples, **kw)
    return {"case": case, "rep": 1, "status": status, "expected_outcome": expected, "checks": [], "routes": [],
            "samples": samples, "observations": [obs], "peak_mib": obs["peak_mib"], "notes": [], "counters": {}}


def report(side, n, records, options=None):
    rev = REVS[side]
    binaries = {"revision": rev, "verified": True, "sha256": {"release/examples/perf_lab": side * 8}}
    return {"label": f"gate-{n}-{side}", "started": "2026-10-20T01:00:00", "finished": "2026-10-20T01:10:00",
            "reps": 1, "planned_cases": sorted({r["case"] for r in records}), "records": records,
            "git": {"commit": HARNESS, "dirty": 0}, "git_finished": {"commit": HARNESS, "dirty": 0},
            "binaries": binaries, "binaries_finished": copy.deepcopy(binaries), "machine": MACHINE,
            "instance": {"built": f"/gate/bin-{side}", "inode": n},
            "runtime": "native", "prepared": {"manifest_sha256": "p" * 64, "files": 3, "changed": []},
            "options": options or {"prepared": True, "routes": True, "empty_queries": False},
            "watch": dict(QUIET), "host_state": copy.deepcopy(DECLARED_HOST),
            "host_state_finished": copy.deepcopy(DECLARED_HOST)}


# A block's watch as fast.py block records it in every pass (benches/fast/README.md, `watch`).
QUIET = {"verdict": "quiet", "watcher": 2, "scope": "block", "samples": 30, "unowned_share": 0.0}


def passes(records_of=None, blocks=2, layouts=None, sides=SIDES, order_of=None):
    """A round as fast.py block writes it: per block one report per side and run, each case's six
    runs back to back as a palindrome (`order_of(block)` another order). records_of(side, n) gives
    a run's records, n its pass number (6 (block - 1) + its place)."""
    records_of = records_of or (lambda side, n: [record()])
    timing = gate_module.round_inputs(MACHINE["fleet_host"])
    out, t = [], 1000
    for b in range(1, blocks + 1):
        layout = layouts[b - 1] if layouts else 1
        order = order_of(b) if order_of else fast.palindrome(list(sides), b)
        runs = {}
        for i, (side, run) in enumerate(order):
            n = len(order) * (b - 1) + i + 1
            runs[(side, run)] = (n, report(side, n, records_of(side, n)))
        for case in dict.fromkeys(r["case"] for n, rep in runs.values() for r in rep["records"]):
            for side, run in order:
                for rec in runs[(side, run)][1]["records"]:
                    if rec["case"] == case:
                        rec.update(started_ns=t, finished_ns=t + 10, block=b, layout=layout, side=side, run=run)
                        t += 10
        for (side, run), (n, rep) in runs.items():
            rep.update(block=b, run=run, layout=layout, side=side, timing_inputs=timing,
                       machine={**rep["machine"], "overlay": timing["overlay"]},
                       started_ns=min(r["started_ns"] for r in rep["records"]),
                       finished_ns=max(r["finished_ns"] for r in rep["records"]))
            if layout > 1:
                rep["binaries"] = {**rep["binaries"], "layout": layout,
                                   "sha256": {"release/examples/perf_lab": f"{side}{layout}"}}
                rep["binaries_finished"] = copy.deepcopy(rep["binaries"])
            out.append({"n": n, "side": side, "path": f"pass-{n}-{side}.json", "report": rep})
        t += 100
    return sorted(out, key=lambda p: p["n"])


def round_layouts(k, blocks=2):
    """The layouts round K's blocks ran, as passes() takes them: round 1 (k 0) the plain build, a
    confirmation every side's build in a link order of its own (benches/PROTOCOL.md §5, confirmation rounds)."""
    return [k + 1] * blocks if k else None


def run_gate(ps, sides=("cand", "base", "main"), require=("base", "main"), **kw):
    kw.setdefault("context", CONTEXT)
    summary = gate_module.gate(ps, {s: REVS[s] for s in sides}, "cand", list(require), HARNESS, **kw)
    summary["timing_inputs"] = gate_module.round_inputs(kw["context"].get("host", ""))
    return summary


def worse(factor, n):
    """The candidate's run n: `factor` give or take a few percent of it, so blocks' contrasts
    differ (identical ones tie: their p is 2^-blocks); no difference stays none."""
    return factor ** (1 + 0.05 * ((n * 7) % 5 - 2))


def slower(factor, series="q06", base=(4.8, 4.85, 4.8)):
    """records_of: the candidate's `series` about `factor` times the baselines'."""
    def records_of(side, n):
        values = [v * (worse(factor, n) if side == "cand" else 1) for v in base]
        return [record(samples={"q01": [10.0, 10.1, 9.9], series: values})]
    return records_of


class Schedule(unittest.TestCase):
    def test_identical_sides_pass(self):
        summary = run_gate(passes())
        self.assertEqual((summary["errors"], summary["blocking"], summary["flagged"]), ([], [], []))
        self.assertTrue(summary["passed"])

    def test_one_baseline_never_passes_a_gate_that_requires_two(self):
        summary = run_gate(passes(sides=("base", "cand")), sides=("cand", "base"))
        self.assertIn("required baselines missing: main", summary["errors"])
        self.assertFalse(summary["passed"])

    def test_each_case_s_runs_are_a_back_to_back_palindrome(self):
        """Round 8: a palindrome of whole passes isn't time-balanced (a case's runs on each side
        sit where the other cases' durations put them); its six runs back to back, mirrored, are."""
        def two(side, n):
            return [record(), record(case="kernel-intersect", samples={"triangles": [50.0]})]
        whole_passes = passes(two)
        t = 10 ** 6
        for p in whole_passes:  # each run runs every case before the next run starts
            for r in p["report"]["records"]:
                r.update(started_ns=t, finished_ns=t + 10)
                t += 10
            p["report"].update(started_ns=p["report"]["records"][0]["started_ns"], finished_ns=t)
        self.assertTrue(any("aren't back to back" in e for e in run_gate(whole_passes)["errors"]))
        cyclic = passes(order_of=lambda b: [(s, 1) for s in SIDES] + [(s, 2) for s in SIDES])
        self.assertTrue(any("not a palindrome" in e for e in run_gate(cyclic)["errors"]))

    def test_overlapping_blocks_are_refused(self):
        ps = passes()
        for p in ps[6:]:
            for r in p["report"]["records"]:
                r["started_ns"] -= 130
                r["finished_ns"] -= 130
        self.assertIn("blocks 1 and 2 overlap", run_gate(ps)["errors"])

    def test_fewer_blocks_than_the_round_are_diagnostic_only(self):
        one = passes(blocks=1)
        self.assertTrue(any("1 blocks, at least 2" in e for e in run_gate(one)["errors"]))
        diagnostic = run_gate(one, min_blocks=1)
        self.assertEqual(diagnostic["errors"], [])
        self.assertTrue(diagnostic["diagnostic"])
        self.assertFalse(diagnostic["passed"])

    def test_a_pass_must_say_what_it_ran(self):
        ps = passes()
        ps[3]["report"]["git"]["dirty"] = 2
        ps[4]["report"]["binaries"]["revision"] = REVS["base"]
        ps[5]["report"]["prepared"]["changed"] = ["/fast/lubm.nt"]
        del ps[6]["report"]["finished_ns"]
        errors = " ".join(run_gate(ps)["errors"])
        for text in ("dirty 2", "expected " + REVS[ps[4]["side"]], "prepared data changed", "unfinished pass"):
            self.assertIn(text, errors)


class NothingTimed(unittest.TestCase):
    """Spec (owner's release, Wed 11 Nov): a timed part that produced nothing must not read as a
    pass; the release verdict reads each part's report. `release_gate.py report` over no passes
    wrote PASSED and exited 0, and the verdict over that report passed."""

    def report(self, root: Path, family: list[str] | None = None) -> tuple[int, dict, str]:
        directory = root / "passes"
        argv = ["release_gate.py", "report", "--passes", str(directory), "--candidate", "cand",
                *[a for s in SIDES for a in ("--side", f"{s}={REVS[s]}")], "--require", "base,main",
                "--harness-revision", HARNESS, "--min-blocks", "2",
                "--out", str(root / "release-gate.md"), "--json", str(root / "release-gate.json")]
        if family is not None:
            plan = {"run": sorted({h.split("|")[1] for h in family}), "not_run": {}, "elsewhere": {},
                    "family": family}
            (root / "plan.json").write_text(json.dumps(plan), encoding="utf-8")
            argv += ["--family", str(root / "plan.json")]
        with patch.object(sys, "argv", argv), \
                contextlib.redirect_stdout(io.TextIOWrapper(io.BytesIO(), encoding="utf-8")):
            code = gate_module.main()
        return (code, json.loads((root / "release-gate.json").read_text(encoding="utf-8")),
                (root / "release-gate.md").read_text(encoding="utf-8"))

    def assert_not_passed(self, code: int, summary: dict, text: str):
        self.assertFalse(summary["passed"])
        self.assertNotIn("**PASSED.**", text)
        self.assertNotEqual(code, 0)
        self.assertIs(gate_module.verdict([summary], Rounds.W3C, Rounds.GUARDS)[0], False)

    def test_a_round_that_blocks_nothing_stands_and_its_markdown_and_json_say_undecided(self):
        """Spec (the owner's bar, 2 Dec 2026: no word says "no loss" without a bound, and this gate bounds
        none): `report` on a clean round nothing screens. Its report stands (exit 0: the fleet step
        succeeds; the verdict and a confirmation read it), and its Markdown and JSON say undecided. With its
        fleet plan's family, as release-gate.sh gives it."""
        family = run_gate(passes())["family"]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "passes"
            directory.mkdir()
            for p in passes():
                (directory / p["path"]).write_text(json.dumps(p["report"]), encoding="utf-8")
            code, summary, text = self.report(Path(tmp), family)
        self.assertEqual(summary.get("timing"), "undecided", text)
        self.assertIn("**UNDECIDED: nothing blocks", text)
        self.assertNotIn("**PASSED", text)
        self.assertEqual((code, summary["passed"]), (0, True), "SPEC the round's report stands")

    def test_a_report_over_no_passes_is_not_passed(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "passes").mkdir()
            self.assert_not_passed(*self.report(Path(tmp)))

    def test_a_part_whose_passes_are_all_missing_is_not_passed(self):
        """The part planned two cases (its family declared); every block was set aside as
        disturbed (release-gate.sh aside: disturbed-pass-N-SIDE-STAMP.json), so no pass is left."""
        family = [f"{s}|{c}|time/q01" for s in ("base", "main") for c in ("lab-olympics", "lubm-q1")]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "passes"
            directory.mkdir()
            for n, side in enumerate(SIDES * 2, start=1):
                (directory / f"disturbed-pass-{n}-{side}-1794390000.json").write_text("{}", encoding="utf-8")
            (directory / "quiet-block-1-disturbed-1794390000.json").write_text(
                json.dumps({"verdict": "disturbed"}), encoding="utf-8")
            self.assert_not_passed(*self.report(Path(tmp), family))

    def test_the_verdict_refuses_a_report_that_timed_nothing_written_before_the_fix(self):
        """A report written by the earlier `report` over no
        passes (no planned case, no error, passed) passed the verdict; the verdict reads such reports
        too. Its shape: every report since 18 Oct carries `planned`, here empty."""
        earlier = run_gate([])
        earlier["errors"] = [e for e in earlier["errors"] if not e.startswith("nothing timed")]
        earlier["passed"] = True
        self.assertEqual((earlier["planned"], earlier["passes"], earlier["errors"]), ([], [], []))
        passed, text = gate_module.verdict([earlier], Rounds.W3C, Rounds.GUARDS)
        self.assertFalse(passed)
        self.assertIn("nothing timed", text)


class Watched(unittest.TestCase):
    """Spec (timing-guard proposal §1, the master's word of 8 Dec 2026, 1 a and 2 a): a timed pass
    counts only if its own record says it was watched and found quiet. A disturbed block is never
    part of a verdict, all its sides together, a repeat disturbed again included; a pass without a
    watch reads unwatched; either blocks the round. A gate pass from before the record has its
    block's quiet-block-<n>.json beside it (watcher version 1), which counts as its watch."""

    def report(self, ps: list[dict], sidecars: dict[int, dict] | None = None) -> tuple[int, dict, str]:
        """`release_gate.py report` over the passes `ps` (and the blocks' sidecars), as the gate runs it."""
        family = run_gate(passes())["family"]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "passes"
            directory.mkdir()
            for p in ps:
                (directory / p["path"]).write_text(json.dumps(p["report"]), encoding="utf-8")
            for n, v in (sidecars or {}).items():
                (directory / f"quiet-block-{n}.json").write_text(json.dumps(v), encoding="utf-8")
            return NothingTimed.report(self, Path(tmp), family)

    @staticmethod
    def watching(ps: list[dict], watch_of) -> list[dict]:
        """The passes with each block's watch `watch_of(block)` (None: no watch record)."""
        for p in ps:
            p["report"].pop("watch", None)
            if (w := watch_of(p["report"]["block"])) is not None:
                p["report"]["watch"] = w
        return ps

    def test_a_pass_with_no_watch_and_no_sidecar_reads_unwatched_and_the_gate_does_not_pass(self):
        code, summary, text = self.report(self.watching(passes(), lambda b: None))
        self.assertFalse(summary["passed"], text)
        self.assertNotEqual(code, 0)
        self.assertTrue(any("unwatched" in e for e in summary["errors"]), summary["errors"])

    def test_a_disturbed_block_is_left_out_on_all_sides_and_too_few_blocks_read_disturbed_rerun(self):
        disturbed = {**QUIET, "verdict": "disturbed", "unowned_share": 0.4}
        ps = self.watching(passes(blocks=3), lambda b: disturbed if b == 2 else dict(QUIET))
        code, summary, text = self.report(copy.deepcopy(ps))
        self.assertFalse(summary["passed"], text)
        self.assertNotEqual(code, 0)
        kept, reading = gate_module.watched(ps)
        self.assertEqual(sorted({(p["report"]["block"], p["side"]) for p in kept}),
                         [(b, s) for b in (1, 3) for s in sorted(SIDES)])
        self.assertEqual(reading["verdict"], "disturbed: rerun")
        self.assertTrue(any("disturbed: rerun" in e for e in summary["errors"]), summary["errors"])

    def test_a_repeat_disturbed_again_is_left_out_too(self):
        """benches/PROTOCOL.md kept it (since 20 Oct 2026) and only listed it; since 8 Dec 2026 a
        disturbed block is never part of a verdict."""
        disturbed = {**QUIET, "verdict": "disturbed", "unowned_share": 0.4}
        ps = self.watching(passes(), lambda b: disturbed if b == 2 else dict(QUIET))
        code, summary, text = self.report(ps, {1: dict(QUIET), 2: {**disturbed, "repeat": True}})
        self.assertFalse(summary["passed"], text)
        self.assertNotEqual(code, 0)

    def test_a_version_1_sidecar_keeps_an_old_watched_pass_watched(self):
        """An old gate pass has no `watch`; its block's sidecar (release-gate.sh's watcher, version 1)
        is its watch: quiet with samples, the round stands; one that took no sample is unwatched."""
        v1 = {"verdict": "quiet", "samples": 30, "unowned_share": 0.0, "stopped": 0, "paused": 0}
        for case, second, stands in (("both blocks watched", v1, True),
                                     ("block 2 took no sample", {**v1, "samples": 0}, False)):
            with self.subTest(case):
                code, summary, text = self.report(self.watching(passes(), lambda b: None), {1: v1, 2: second})
                self.assertEqual((summary["passed"], code == 0), (stands, stands), text)


class Layouts(unittest.TestCase):
    def test_any_k_blocks_in_a_row_run_every_layout(self):
        # Round 8: the old rotation never ran a third of the layouts when 3 divided K.
        for k in range(2, 10):
            for first in range(1, k + 1):
                self.assertEqual({gate_module.block_layout(b, k) for b in range(first, first + k)},
                                 set(range(1, k + 1)), (k, first))

    def test_the_layout_is_the_unit_and_one_build_s_blocks_are_their_own(self):
        """Round 8: blocks of one layout aren't independent (its effect, tau^2 / K, stays however
        many repeat it): its blocks' mean is one unit. One build per side: each block is one."""
        contrasts = [0.020, 0.021, -0.010, -0.011]
        self.assertEqual(gatestats.loss_test(contrasts, [1, 1, 2, 2])["units"], 2)
        self.assertEqual(gatestats.loss_test(contrasts, [1, 2, 3, 4])["units"], 4)
        self.assertEqual(gatestats.loss_test(contrasts, [1, 1, 1, 1])["units"], 4)

    def test_layout_components_are_a_revision_s_own(self):
        """Round 8: gate-power.py's layout split pooled revisions, so their difference passed for a
        layout's."""
        spec_ = importlib.util.spec_from_file_location("gate_power", ROOT / "benches/probes/gate-power.py")
        probe = importlib.util.module_from_spec(spec_)
        spec_.loader.exec_module(probe)
        runs = {("a" * 40, 1): [10.0, 10.1], ("a" * 40, 2): [10.0, 10.1],
                ("b" * 40, 1): [20.0, 20.1], ("b" * 40, 2): [10.0, 10.1]}
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for (rev, layout), values in runs.items():
                for i, v in enumerate(values):
                    path = Path(tmp) / f"{rev[0]}{layout}{i}.json"
                    path.write_text(json.dumps({"binaries": {"revision": rev, "layout": layout}, "records": [
                        {"case": "lab-olympics", "status": "ok", "samples": {"q01": [v]}}]}), encoding="utf-8")
                    paths.append(path)
            rows = {r["binary"]: r["layout_sd"] for r in probe.layout_components(paths, 0.001)}
        self.assertLess(rows["aaaaaaaa"], 0.001)
        self.assertGreater(rows["bbbbbbbb"], 0.3)

    def test_the_a_a_probe_counts_what_the_readings_block(self):
        """Gate-power.py aa kept only p-values, so a series the gate blocks
        on by its readings (below resolution without a measured whole run, or emerged) counted as no
        false block. Six passes of one build, one round: q06 at 0.0 in all, and no wall, blocks every
        split; q06 at 0.0 in three and 5.0 in three has emerged where every block's baseline is a 0.0
        and its candidate a 5.0, 3! 3! of 6! orders, 0.05 (one round rejects nothing by Holm). With
        no series left to test, the shares divided by zero."""
        spec_ = importlib.util.spec_from_file_location("gate_power", ROOT / "benches/probes/gate-power.py")
        probe = importlib.util.module_from_spec(spec_)
        spec_.loader.exec_module(probe)
        for case, q06, low, high in (("all below", [0.0] * 6, 1.0, 1.0),
                                     ("half below", [0.0, 5.0] * 3, 0.025, 0.075)):
            with self.subTest(case), tempfile.TemporaryDirectory() as tmp:
                paths = []
                for n, v in enumerate(q06, start=1):
                    path = Path(tmp) / f"pass-{n}.json"
                    path.write_text(json.dumps(report("base", n, [record(samples={"q06": [v] * 3})])),
                                    encoding="utf-8")
                    paths.append(path)
                out = probe.aa([paths], 1000, 1)
                self.assertEqual(out["family-wise false losses (gates with any)"], 0.0, out)
                share = out["family-wise false blocks (losses, or readings below the step that block)"]
                self.assertGreaterEqual(share, low, out)
                self.assertLessEqual(share, high, out)


class Rounds(unittest.TestCase):
    W3C = {"passed": True, "errors": []}
    GUARDS = {"passed": True, "errors": [], "guards": 81}

    def round_(self, factor, k=0, **kw):
        kw.setdefault("layouts", round_layouts(k))
        return run_gate(passes(slower(factor), **kw), context={**CONTEXT, "round": k})

    def test_a_loss_needs_two_rounds_and_the_family_s_holm(self):
        first = self.round_(1.08)
        self.assertEqual({(f["side"], f["dimension"]) for f in first["flagged"]},
                         {("base", "time/q06"), ("main", "time/q06")})
        passed, text = gate_module.verdict([first], self.W3C, self.GUARDS)
        self.assertIs(passed, False, "a confirmation due blocks: NOT PASSED, never undecided")
        self.assertIn("**pending**", text)
        with patch.object(gate_module, "checkout_rev", lambda checkout, cand, harness: harness):  # no repository
            job = gate_module.confirm_job([first], "C:/repo")
        self.assertEqual((job["id"], job["requires"]["hosts"]), ("rg-cccccccc-confirm", ["timed-host"]))
        self.assertEqual(job["steps"][0][2:], ["plan-cases", "lab-olympics"])
        self.assertEqual({s[2] for s in job["steps"][1:-2] if s[:2] != ["bash", "-c"]}, {"block"})
        confirmed, text = gate_module.verdict([first, self.round_(1.08, 1)], self.W3C, self.GUARDS)
        self.assertIs(confirmed, False)
        self.assertIn("**confirmed loss**: lab-olympics against base: time/q06", text)
        # Not confirmed: undecided (None), never passed: this gate bounds no loss.
        self.assertIsNone(gate_module.verdict([first, self.round_(1.0, 1)], self.W3C, self.GUARDS)[0])

    def test_rows_no_round_confirms_are_undecided_never_passed(self):
        """The owner's bar (the master, 2 Dec 2026): no word says "no loss" without a bound, and this gate
        bounds none. Two clean rounds that confirm nothing passed the timed part: at the v1.5.1 head 1,006
        row-rounds read "no loss shown" and the verdict's timing would have passed. Spec: each such row is
        undecided; the verdict says UNDECIDED, never PASSED; a round that blocks nothing says UNDECIDED."""
        first, second = self.round_(0.99), self.round_(0.99, 1)  # 1 % faster: measured, nothing screened
        word, text = gate_module.verdict([first, second], self.W3C, self.GUARDS)
        self.assertIsNone(word, f"SPEC undecided\n{text}")
        self.assertIn("**UNDECIDED**", text)
        self.assertNotIn("**PASSED**", text)
        self.assertIn("- **undecided**: ", text)
        statuses = {r["status"] for rows in first["comparisons"].values() for row in rows.values()
                    for r in row["dimensions"].values()}
        self.assertNotIn("no loss shown", statuses)
        self.assertIn("undecided", statuses)
        self.assertIn("**UNDECIDED: nothing blocks", gate_module.render(first))
        self.assertNotIn("**PASSED", gate_module.render(first))

    def test_a_loss_first_seen_while_confirming_another_is_confirmed_not_dropped(self):
        """Round 8: combine() followed only round 1's flags, so a loss round 2 showed passed."""
        family = ["base|a|time/q", "base|b|time/q"]
        r1 = {"family": family, "pvalues": {family[0]: 0.001, family[1]: 0.5}}
        r2 = {"pvalues": {family[0]: 0.001, family[1]: 0.0001}}
        d = gate_module.decide([[r1, r2]])
        self.assertEqual((d["losses"], d["pending"]), ([family[0]], [family[1]]))
        d = gate_module.decide([[r1, r2, {"pvalues": {family[1]: 0.0002}}]])
        self.assertEqual(sorted(d["losses"]), family)
        # Round 3 only where it could still decide: in a family of a thousand, a round-2 p of
        # 0.004 can't reach Holm's alpha / m.
        many = family + [f"base|c{i}|time/q" for i in range(1000)]
        r1 = {"family": many, "pvalues": {**{h: 0.5 for h in many}, family[0]: 0.001}}
        d = gate_module.decide([[r1, {"pvalues": {family[0]: 0.5, family[1]: 0.004}}]])
        self.assertEqual(d["pending"], [])

    def test_the_test_is_one_sided_holm_and_the_rounds_as_declared(self):
        self.assertAlmostEqual(gatestats.t_sf(2.015048, 5), 0.05, places=5)
        self.assertAlmostEqual(gatestats.t_sf(6.313752, 1), 0.05, places=5)
        self.assertAlmostEqual(gatestats.t_ppf(0.95, 5), 2.015048, places=4)
        faster = self.round_(0.8)
        q06 = faster["comparisons"]["base"]["lab-olympics"]["dimensions"]["time/q06"]
        self.assertGreater(q06["p"], 0.95)
        self.assertEqual(faster["flagged"], [])
        self.assertEqual(gatestats.holm({"a": 0.01, "b": 0.02, "c": 0.03}), {"a", "b", "c"})
        self.assertEqual(gatestats.holm({"a": 0.01, "b": 0.04, "c": 0.04}), {"a"})
        self.assertAlmostEqual(gatestats.combine_rounds([0.01, 0.02]), 0.02 / 0.9)
        self.assertAlmostEqual(gatestats.combine_rounds([0.5, 0.001, 0.001]), 0.01)

    def test_a_confirmation_runs_whole_squares_of_its_timed_sides(self):
        """The candidate is timed whatever revision it shares; only a main that is base's
        build isn't. Counting revisions gave three timed sides 2 blocks."""
        for cand, main, sides in (("b", "m", 3), ("m", "m", 3), ("b", "b", 2), ("c", "m", 3), ("c", "b", 2)):
            with self.subTest(cand=cand, main=main), patch.dict(REVS, {"cand": cand * 40, "base": "b" * 40, "main": main * 40}):
                summary = run_gate(passes(slower(1.08), blocks=6))
                for calibrated in (None, 3):
                    measure = {"lab-olympics": {"blocks": calibrated}} if calibrated else None
                    with patch.object(gate_module, "checkout_rev", return_value="x"):
                        job = gate_module.confirm_job([summary], "C:/repo", measure=measure)
                    n = len([s for s in job["steps"] if s[2] == "block"])
                    self.assertEqual(n % sides, 0, (cand, main, calibrated, n))
                    rotating = {**summary, "context": {**summary["context"], "layouts": 3}}
                    with patch.object(gate_module, "checkout_rev", return_value="x"):
                        steps = gate_module.confirm_job([rotating], "C:/repo", measure=measure)["steps"]
                    run = [s[5] for s in steps if s[2] == "block"]
                    self.assertEqual((set(run), len(run) % sides), ({"1", "2", "3"}, 0), "SPEC layouts: every one, whatever the sides")
                    self.assertGreaterEqual(n, calibrated or gate_module.CONFIRM_BLOCKS[0])

    def test_a_hypothesis_no_round_compared_is_never_a_pass(self):
        """A baseline that reports no memory leaves
        the family's memory hypotheses not compared (compare_case, "unsupported by this baseline"),
        out of the p-values; decide() saw none and verdict() said PASSED over no test. The shared
        decision result carries each untested hypothesis with its reason, and the verdict names it
        and doesn't pass, whether every hypothesis or one of them went untested."""
        def records_of(side, n):
            return [record(samples={"q01": [10.0, 10.1, 9.9], "q06": [4.8, 4.85, 4.8]},
                           anon=None if side != "cand" else 2_000_000)]
        memory = [f"{s}|lab-olympics|memory/anon_kernel" for s in ("base", "main")]
        for family in (memory, memory + ["base|lab-olympics|time/q01"]):
            with self.subTest(hypotheses=len(family)):
                s = run_gate(passes(records_of, blocks=4), family=family)
                passed, text = gate_module.verdict([s], self.W3C, self.GUARDS)
                self.assertIs(passed, False, "a row not compared blocks: NOT PASSED, never undecided")
                self.assertNotIn("**PASSED**", text)
                for h in memory:
                    side = h.split("|")[0]
                    self.assertIn(f"**not compared**: lab-olympics against {side}: memory/anon_kernel: "
                                  f"{side} reports none (unsupported by this baseline)", text)
                self.assertEqual(sorted(gate_module.decide([[s]])["not_compared"]), sorted(memory))

    def test_a_round_beyond_the_statistical_slots_that_compared_nothing_is_never_a_pass(self):
        """Decide() took not-compared reasons from the three
        statistical slots only, so a fourth round that tested nothing was dropped and the verdict
        PASSED. Three rounds compare the memory hypotheses; the fourth's baseline reports none."""
        def records_of(base_anon):
            def of(side, n):
                return [record(samples={"q01": [10.0, 10.1, 9.9], "q06": [4.8, 4.85, 4.8]},
                               anon=1_000_000 if side == "cand" else base_anon)]
            return of
        family = [f"{s}|lab-olympics|memory/anon_kernel" for s in ("base", "main")]
        rounds = [run_gate(passes(records_of(1_000_000 if k < 3 else None), blocks=4, layouts=round_layouts(k, 4)), family=family,
                           context={**CONTEXT, "round": k}) for k in range(4)]
        passed, text = gate_module.verdict(rounds, self.W3C, self.GUARDS)
        self.assertIs(passed, False, "a row not compared blocks: NOT PASSED, never undecided")
        self.assertIn("**not compared**: lab-olympics against base: memory/anon_kernel", text)
        # The three alone block nothing: undecided (None), their rows unbounded.
        self.assertIsNone(gate_module.verdict(rounds[:3], self.W3C, self.GUARDS)[0])

    def test_a_refused_plan_of_the_gate_s_jobs_exits_as_refused(self):
        """`release_gate.py jobs --plan` returned 0 when the
        fleet check refused the set, as abba.py run --plan did. It exits 1; a taken plan 0."""
        with tempfile.TemporaryDirectory() as tmp:
            checkout = Path(tmp) / "checkout"
            isolation.repo(checkout, 1)
            for code, expected in ((1, 1), (0, 0)):
                with self.subTest(fleet_check=code), \
                        patch.object(sys, "argv", ["release_gate.py", "jobs", "HEAD", "--base", "HEAD", "--main", "HEAD",
                                                   "--checkout", str(checkout), "--out", str(Path(tmp) / "out"),
                                                   "--plan"]), \
                        patch.object(gate_module, "jobs", return_value={"rg-x": {"id": "rg-x"}}), \
                        patch.object(gate_module, "set_plan", return_value="plan"), \
                        patch.object(gate_module, "toml_set", return_value=""), \
                        patch.object(gate_module.cases_registry, "load_at", return_value=[]), \
                        patch.object(gate_module, "fleet_call", return_value=(code, "said")) as fleet, \
                        contextlib.redirect_stdout(io.TextIOWrapper(io.BytesIO(), encoding="utf-8")):
                    self.assertEqual(gate_module.main(), expected)
                    self.assertEqual([c.args[0] for c in fleet.call_args_list], ["check"])

    def test_nothing_flagged_needs_no_confirmation(self):
        clean = self.round_(1.0)
        self.assertIsNone(gate_module.confirm_job([clean], "C:/repo"))
        self.assertIsNone(gate_module.verdict([clean], self.W3C, self.GUARDS)[0])  # nothing blocks: undecided

    def test_two_parts_on_one_host_are_not_rounds_of_each_other(self):
        """Placed by capability, the timed and the big part may land on one host: grouped by host,
        the big part's round 0 read as a confirmation of the timed part's (and its losses as
        confirmed). A part is its prefix; a confirmation keeps its part's."""
        timed, big = self.round_(1.0), run_gate(passes(slower(1.0)), context={**CONTEXT, "prefix": "rg-cccccccc-big"})
        confirm = run_gate(passes(slower(1.0)), context={**CONTEXT, "round": 1})
        parts = gate_module.rounds_of([timed, big, confirm])
        self.assertEqual(sorted(len(rounds) for rounds in parts), [1, 2])
        self.assertEqual([r["context"]["prefix"] for r in max(parts, key=len)], ["rg-cccccccc", "rg-cccccccc"])

    def test_a_confirmation_runs_where_its_first_round_ran_and_says_why(self):
        """Its pin is the gate's one genuine locality (its builds, its floor, its rounds combined);
        a report naming no host gives no confirmation job, never one on a host named in code."""
        first = self.round_(1.08)
        with patch.object(gate_module, "checkout_rev", lambda checkout, cand, harness: harness):
            job = gate_module.confirm_job([first], "C:/repo")
            self.assertEqual((job["requires"]["hosts"], job["requires"]["roles"]), (["timed-host"], ["measure", "build"]))
            self.assertIn("first round", job["pin_reason"])
            # Its host's floor and entry, from the private overlay, as every timed job's.
            self.assertEqual((job["env"]["NRESE_BENCH_OVERLAY_REV"], [i["name"] for i in job["inputs"]]),
                             (OVERLAY_HEAD, ["checkout"]))
            hostless = run_gate(passes(slower(1.08)), context={**CONTEXT, "host": ""})
            with self.assertRaises(SystemExit):
                gate_module.confirm_job([hostless], "C:/repo")

    def test_each_confirmation_round_builds_and_times_a_link_order_of_its_own(self):
        """Spec (benches/PROTOCOL.md §5, confirmation rounds): a gate of one layout times round 1 on
        the plain build and each confirmation on every side's build in one link order drawn for that round,
        which the round builds first, after its run's attempt is recorded (plan-cases) and before any block."""
        def planned(rounds):
            with patch.object(gate_module, "checkout_rev", lambda checkout, cand, harness: harness):
                steps = gate_module.confirm_job(rounds, "C:/repo")["steps"]
            builds = [s for s in steps if s[:2] == ["bash", "-c"] and "release-gate.sh build" in s[2]]
            blocks = [s for s in steps if s[2] == "block"]
            self.assertEqual(sorted(s[-1] for s in builds), sorted({REVS["cand"], REVS["base"], REVS["main"]}))
            self.assertEqual(steps[0][2], "plan-cases")
            self.assertLess(max(steps.index(s) for s in builds), min(steps.index(s) for s in blocks))
            (order,) = {re.search(r"GATE_ORDERS=(\d+) ", s[2])[1] for s in builds}
            self.assertEqual({s[5] for s in blocks}, {order}, "SPEC fresh-order: every block of every side")
            return int(order)
        first = self.round_(1.08)
        self.assertEqual(gate_module.orders_of(first["verified_binary_hashes"]), {"1"}, "SPEC fresh-order: round 1 is the plain build")
        order = planned([first])
        self.assertEqual(planned([json.loads(json.dumps(first))]), order, "SPEC fresh-order: read back from its file, the same")
        self.assertGreater(order, 1)
        self.assertEqual(planned([first]), order, "SPEC fresh-order: the same rounds, the same order: a job written again draws no second time")
        self.assertNotEqual(planned([self.round_(1.08, blocks=3)]), order, "SPEC fresh-order: another gate, another order")

    def test_a_confirmation_has_its_host_alone_only_from_its_first_block(self):
        """Spec (benches/PROTOCOL.md §5, confirmation rounds): "The builds run beside other work; the round has its host
        alone from its first block." """
        with patch.object(gate_module, "checkout_rev", lambda checkout, cand, harness: harness):
            job = gate_module.confirm_job([self.round_(1.08)], "C:/repo")
        alone = [s for k, s in enumerate(job["steps"]) if k not in job["untimed_steps"]]
        self.assertEqual((job["class"], alone[0][2:4]), ("exclusive", ["block", "1"]))
        self.assertEqual(alone, job["steps"][len(job["untimed_steps"]):], "SPEC alone: every step from there on")
        self.assertEqual([s for s in alone if "release-gate.sh build" in s[2]], [])
        self.assertEqual(len(job["step_needs"]), len(job["untimed_steps"]))
        for needs in job["step_needs"]:
            self.assertGreater(needs["ram_gb"], 4.2)  # what a build took (paired looks, 26 December 2026)
            self.assertLess(needs["cores"], job["requires"]["cores"], "SPEC beside other work")
            self.assertEqual(int(job["env"]["CARGO_BUILD_JOBS"]), needs["cores"], "it takes no more than it asks")

    def test_a_harness_that_knows_order_2_alone_gets_no_job_in_another(self):
        with tempfile.TemporaryDirectory(dir=isolation.SCRATCH, ignore_cleanup_errors=True) as tmp:
            gate_file = Path(tmp, "benches/fast/release_gate.py")
            gate_file.parent.mkdir(parents=True)
            gate_file.write_text("import x\nCONFIRM_LAYOUT = 2\n", encoding="utf-8")
            (older,) = isolation.repo(Path(tmp), 1)
            with patch.object(gate_module, "checkout_rev", lambda checkout, cand, harness: harness), \
                    self.assertRaisesRegex(SystemExit, "link order 2 alone"):
                gate_module.confirm_job([{**self.round_(1.08), "harness": older}], tmp)

    def test_no_link_order_of_an_earlier_round_is_drawn_again(self):
        # Two orders to draw from: with one of them used, the other is drawn, whatever the rounds hold.
        with patch.object(gate_module.paired, "SEEDS", 3):
            for used, left in ((2, 3), (3, 2)):
                for factor in (1.07, 1.08, 1.09, 1.1):
                    rounds = [self.round_(factor), self.round_(factor, 1, layouts=[used, used])]
                    self.assertEqual(gate_module.fresh_order(rounds), left)

    def test_a_round_given_twice_neither_confirms_itself_nor_pushes_a_later_one_out(self):
        first = self.round_(1.08)
        second, third = self.round_(1.08, 1), self.round_(1.08, 2)
        landed = {**self.round_(1.08, 1, layouts=[1, 1]), "landing": True}
        self.assertNotIn("not each one from 0 on once", gate_module.verdict([landed], self.W3C, self.GUARDS)[1], "a landing's one report")
        for given in ([first, first], [first, first, second, third], [first, third], [second, third], [landed, landed]):
            with self.subTest(rounds=[r["context"]["round"] for r in given]):
                word, text = gate_module.verdict(given, self.W3C, self.GUARDS)
                self.assertEqual(("confirmed loss" in text, "not each one from 0 on once" in text, word), (False, True, False), text)

    def test_the_printed_command_names_only_rows_that_a_look_can_time(self):
        # Each refused row alone would make the paired look refuse the whole command (paired_plan()).
        catalog = gate_module.cases_registry.load()
        listed = [f"base|{row}" for row in ("lab-olympics|time/q06-text-filter", "lab-olympics|time/q99", "dl-transitive|time/saturate", "el-classify-endpoint|time/request",
                                            "commits-disk|time/--store {scratch}/store", "no-such-case|time/_")]
        part = [{"candidate": {"revision": REVS["cand"]}, "baselines": {"base": REVS["base"]}, "harness": HARNESS, "family": listed,
                 "context": {"host": "timed-host"}, "case_seconds": {"commits-disk": {"cand": 1.25, "base": 0.5}}}]
        policy = gate_module.load_policy((ROOT / gate_module.POLICY_FILE).read_text(encoding="utf-8"))
        *out, line = gate_module.look_lines([part], listed, policy)
        self.assertEqual([re.search(r"no such look at: ([\w-]+): ", x)[1] for x in out], ["lab-olympics", "dl-transitive", "el-classify-endpoint", "no-such-case"])
        argv = shlex.split(re.search("`(.*)`", line)[1])
        with patch.object(sys, "argv", ["release_gate.py", *argv[2:]]), patch.object(gate_module, "paired_command", return_value=0) as taken:
            self.assertEqual(gate_module.main(), 0)
        args = taken.call_args.args[0]
        self.assertEqual(args.row, ["lab-olympics=time/q06-text-filter", "commits-disk=time/--store {scratch}/store"])
        self.assertEqual(args.seconds, ["lab-olympics=60.0", "commits-disk=1.2"], "SPEC look: no calibration is asked for")
        controls = [{"case": c, "rows": [r.partition("=")[2] for r in args.row if r.startswith(f"{c}=")], "skips": "x", "changes": []} for c in args.control]
        planned = gate_module.paired_plan({"reference": REVS["base"], "controls": controls, "failing": []}, catalog)
        self.assertEqual([c["rows"] for c in planned["controls"]], [["time/q06-text-filter"], ["time/--store {scratch}/store"]])
        self.assertEqual(len(gate_module.look_lines([part], listed[1:2], policy)), 1, "no command without a row")

    def test_a_row_that_moves_with_the_build_is_said_to_and_a_lean_to_a_loss_gets_more_orders(self):
        """Spec (benches/PROTOCOL.md §5, confirmation rounds): a row slower on one build and faster on another is no
        confirmed loss, and none shown to be none. Where its rounds lean to a loss together it is called undecided and
        the verdict gives the command that times it in more link orders; so it does for a confirmed loss."""
        def said(*factors, **kw):
            rounds = [self.round_(f, k, blocks=4, layouts=round_layouts(k, 4), **kw) for k, f in enumerate(factors)]
            word, text = gate_module.verdict(rounds, self.W3C, self.GUARDS)
            looks = [shlex.split(re.search("`(.*)`", line)[1]) for line in text.splitlines() if "in more link orders" in line]
            return word, text, [{(a[k + 1]) for k in range(len(a)) if a[k] == "--row"} for a in looks], looks
        row = {"lab-olympics=time/q06"}  # a fixture's row: the catalogue's case has none of that name
        self.enterContext(patch.object(gate_module.paired, "required", lambda case, family, named: named))
        for factors, lean in (((1.25, 0.9), True), ((0.9, 1.25, 1.0), True), ((1.1, 0.8), False)):
            with self.subTest(factors):
                word, text, rows, _ = said(*factors)
                line = next(x for x in text.splitlines() if "moves with the build: lab-olympics against base: time/q06" in x)
                self.assertEqual(("**undecided**" in line, rows), (lean, [row, row] if lean else []), f"SPEC moves\n{line}")
                self.assertRegex(line, r"the plain build x\S+ \[.*; link order 2 x")
                self.assertNotIn("confirmed loss", text)
                self.assertIsNone(word, "SPEC moves: it blocks nothing by itself")
        word, text, rows, looks = said(1.1, 1.1)
        self.assertEqual((word, rows), (False, [row, row]), "SPEC look: a confirmed loss")
        self.assertNotIn("moves with the build", text)
        self.assertRegex(text, r"\*\*confirmed loss\*\*: .*the plain build x1\.\d+ \[.*; link order 2 x1\.")
        self.assertEqual(sorted(a[a.index("--base") + 1] for a in looks), sorted([REVS["base"], REVS["main"]]))
        self.assertEqual({(a[a.index("--host") + 1], a[a.index("--orders") + 1], a[a.index("--within") + 1]) for a in looks}, {("timed-host", "11", "3")})
        # The gate's own parser takes the command as it stands.
        with patch.object(sys, "argv", ["release_gate.py", *looks[0][2:]]), patch.object(gate_module, "paired_command", return_value=0) as taken:
            self.assertEqual(gate_module.main(), 0)
        self.assertEqual((taken.call_args.args[0].control, taken.call_args.args[0].row), (["lab-olympics"], ["lab-olympics=time/q06"]))
        self.assertNotIn("moves with the build", said(1.1, 1.0)[1], "one round that shows nothing is no move")

    def test_the_verdict_takes_no_confirmation_from_a_plain_build_round(self):
        """Spec (benches/PROTOCOL.md §5, confirmation rounds): the verdict refuses a confirmation round
        whose passes didn't verify every side's build in one link order of its own before any round is combined,
        whatever its own report said: a round 2 timed on the plain builds (its report's check off), one whose
        report records no builds (a harness from before the check), one whose build kept one of round
        1's timed binaries (a build script that copied it), one missing a timed side, one whose sides ran two
        link orders, and one declaring a
        side round 1 timed apart as another's build confirm no loss; a round 2 that moved every timed
        binary of every side does."""
        tools = [f"release/examples/{t}" for t in ("perf_lab", "tableau_consistency", "context_classify", "classify")]
        tools.append("release/nrese-server")

        def built(layout, kept=(), sides=tuple(REVS)):
            # A report's recorded builds (verified_binary_hashes), given here so the rounds read the same to
            # a reporter from before the check, which records none. A tool in `kept` is layout 1's file.
            return {s: {str(layout): {t: f"{s}-{t}-l{1 if t in kept else layout}" for t in tools}} for s in sides}

        def recorded(summary, hashes):
            return {**summary, "verified_binary_hashes": hashes}

        first = recorded(self.round_(1.08), built(1))
        moved = recorded(self.round_(1.08, 1), built(2))
        self.assertIn("**confirmed loss**", gate_module.verdict([first, moved], self.W3C, self.GUARDS)[1])
        plain = recorded(self.round_(1.08, 1, layouts=[1, 1]), built(1))
        older = {k: v for k, v in self.round_(1.08, 1).items() if k != "verified_binary_hashes"}
        copied = recorded(self.round_(1.08, 1), built(2, kept=("release/nrese-server",)))
        kept = recorded(self.round_(1.08, 1), built(2, kept=("release/examples/classify",)))
        missing = recorded(self.round_(1.08, 1), built(2, sides=("cand", "base")))
        folded = {**missing, "baselines": {**missing["baselines"], "main": REVS["base"]}}
        apart = recorded(self.round_(1.08, 1), {**built(2, sides=("cand", "base")), **built(3, sides=("main",))})
        # The correct round 2, only declaring a gate of two layouts, which rotates and so would ask nothing here.
        rotating = {**moved, "context": {**moved["context"], "layouts": 2}}
        for name, second in (("plain", plain), ("older", older), ("server copied", copied), ("classifier copied", kept),
                             ("side missing", missing), ("side folded", folded), ("two orders", apart), ("layouts changed", rotating)):
            with self.subTest(name):
                word, text = gate_module.verdict([first, second], self.W3C, self.GUARDS)
                self.assertNotIn("confirmed loss", text)
                self.assertIs(word, False)
                self.assertIn("confirmation round 1", text)
        with self.subTest("a third round"):  # in a link order of its own, with no program of an earlier round's
            third = recorded(self.round_(1.08, 2), built(3))
            self.assertIn("**confirmed loss**", gate_module.verdict([first, moved, third], self.W3C, self.GUARDS)[1])
            again = recorded(self.round_(1.08, 2), built(2))
            of_second = {s: {"3": {**tools_, "release/nrese-server": f"{s}-release/nrese-server-l2"}} for s, by in built(3).items() for tools_ in by.values()}
            for third, said in ((again, "link order 2 is an earlier round's"), (recorded(self.round_(1.08, 2), of_second), "release/nrese-server is an earlier round's build")):
                word, text = gate_module.verdict([first, moved, third], self.W3C, self.GUARDS)
                self.assertIn(said, text)
                self.assertIs(word, False)
        with self.subTest("no valid layout count"):  # both rounds declaring one, a copied server behind it
            def invalid(r):
                return {**r, "context": {**r["context"], "layouts": -1}}
            word, text = gate_module.verdict([invalid(first), invalid(copied)], self.W3C, self.GUARDS)
            self.assertNotIn("confirmed loss", text)
            self.assertIs(word, False)

    def test_a_confirmation_round_that_timed_the_plain_build_is_refused(self):
        """Spec (benches/PROTOCOL.md §5, confirmation rounds): a release gate's confirmation round
        (round 1 or later of a one-layout gate) counts only when every side's passes verified its build
        in the round's link order: decided by the builds' recorded layout and hashes, not by the time. Round 1
        (round 0) runs the plain build."""
        plain = run_gate(passes(slower(1.0)), context={**CONTEXT, "round": 1}, confirm_layout=True)
        self.assertEqual([e for e in plain["errors"] if e.startswith("confirmation round")],
                         [f"confirmation round 1: {side} ran its plain build, not one in the round's link order"
                          for side in ("base", "cand", "main")])
        self.assertFalse(plain["passed"])
        shuffled = run_gate(passes(slower(1.0), layouts=[2, 2]), context={**CONTEXT, "round": 1}, confirm_layout=True)
        first = run_gate(passes(slower(1.0)), context={**CONTEXT, "round": 0}, confirm_layout=True)
        for summary in (shuffled, first):
            self.assertEqual([e for e in summary["errors"] if e.startswith("confirmation round")], [])

    def test_a_part_s_passes_must_come_from_the_host_its_report_names(self):
        """A timed part judged its passes by its report's host (its floor) without
        checking that they ran there; the fleet may move a timed job between steps."""
        def ran_on(host):
            out = passes(slower(1.0))
            for p in out:
                p["report"]["machine"] = {**MACHINE, "fleet_host": host} if host else \
                    {k: v for k, v in MACHINE.items() if k != "fleet_host"}
            return out
        self.assertEqual(run_gate(ran_on("timed-host"))["errors"], [])
        moved = run_gate(ran_on("shared-a"))["errors"]
        self.assertTrue(any("passes ran on shared-a, not on timed-host" in e for e in moved), moved)
        unsaid = run_gate(ran_on(None))["errors"]
        self.assertTrue(any("don't say which fleet host ran them" in e for e in unsaid), unsaid)
        # A report naming no host (a run outside a fleet job) holds them to none.
        self.assertEqual(run_gate(ran_on(None), context={**CONTEXT, "host": ""})["errors"], [])

    def test_a_part_asks_for_the_data_its_cases_read(self):
        """The fleet places by `has` only what the job can't make: the verified bench assets (frozen
        datasets, ORE ontologies, reference taxonomies). What benches/sparql/prepare.sh makes is the
        job's own ("Data is the job's responsibility, not the fleet's"): no
        capability, but the disk to make it in, its source and its file."""
        need = gate_module.data_needs
        self.assertEqual(need([{"data": "social people=1000"}]), [])
        self.assertEqual(need([{"data": "ore:ore_ont_9724"}]), ["owlrs-bench-assets"])
        self.assertEqual(need([{"data": "el classes=10", "reference": "/fast/ref/x.tax"}]), ["owlrs-bench-assets"])
        self.assertEqual(need([{"data": "volume:bsbm-100m.nt"}]), [])
        self.assertEqual(need([{"data": "volume:watdiv-10m.nt", "queries": "@watdiv-10m"}]), [])
        frozen = {d["file"]: d for d in __import__("tomllib").loads((ROOT / "benches/datasets.toml").read_text(encoding="utf-8"))["dataset"]}
        self.assertEqual(gate_module.data_disk_gb([{"data": "volume:bsbm-100m.nt"}]),
                         -(-2 * frozen["bsbm-100m.nt"]["bytes"] // 10 ** 9))
        # The LUBM data was the assets' until 7 Nov 2026; now a job makes it (the next test).
        self.assertEqual(gate_module.data_disk_gb([{"data": "volume:lubm-10.nt"}]),
                         -(-2 * frozen["lubm-10.nt"]["bytes"] // 10 ** 9))

    def test_a_part_asks_for_what_its_data_s_makers_need_not_the_assets(self):
        """A job sets up what it needs
        where it's missing, never a blanket copy: a set makes the datasets its cases read where a
        host lacks them; only a file no maker here can make asks for the bench assets. The LUBM and
        OWL2Bench makers run in Docker; perf_lab's support-stress generator needs only the build.
        REAS (abba-run-8ac6a2b5-91f067f1) passed --plan and failed at its data step: its
        support-stress files were on one host, and nothing made them."""
        need = gate_module.data_needs
        self.assertEqual(need([{"data": "volume:lubm-10.nt", "extra": ["volume:univ-bench.nt"]}]), ["docker"])
        self.assertEqual(need([{"data": "concat:volume:lubm-1.nt+social people=10"}]), ["docker"])
        self.assertEqual(need([{"data": "volume:owl2bench-rl-1.nt"}]), ["docker"])
        # Riot labels an OWL2Bench file's blank nodes afresh, so a made copy can meet
        # only a form pin; one without it (owl2bench-ql-1.nt) still needs the assets.
        self.assertEqual(need([{"data": "volume:owl2bench-ql-1.nt"}]), ["owlrs-bench-assets"])
        self.assertEqual(need([{"data": "volume:support-stress/copies-8.nq"}]), [])
        self.assertEqual(need([{"data": "volume:era-shacl/ERA.ttl"}]), ["owlrs-bench-assets"])  # no maker here
        self.assertEqual(need([{"data": "volume:lubm-10.nt"}, {"data": "ore:ore_ont_9724"}]),
                         ["docker", "owlrs-bench-assets"])

    def test_a_job_whose_makers_start_containers_declares_them(self):
        """On 8 Nov 2026 (#129's regression), a timing job making LUBM data asked the fleet
        for Docker, and the fleet refused it, since a shared host's envelope can't hold containers a
        script starts unseen. The fleet's contract (F61, job spec 9): the job declares them (`spec = 9`,
        `containers`, Linux), each within every step's ask; their memory comes out of every step's
        slice, so the job asks that much more and its builds and blocks keep what they had. The
        makers' env carries the same limits (their containers are held to them)."""
        base = {"roles": ["measure", "build"], "os": "linux", "cores": 16, "ram_gb": 12}
        lubm = [{"data": "volume:lubm-10.nt", "extra": ["volume:univ-bench.nt"]}]
        requires, fields, env = gate_module.data_job(lubm, dict(base), harness=None)
        self.assertEqual(fields["spec"], 9)
        [maker] = fields["containers"]
        self.assertGreater(maker["memory_gb"], 0)
        self.assertGreater(maker["cpus"], 0)
        self.assertEqual(requires["ram_gb"], base["ram_gb"] + maker["memory_gb"])  # each slice keeps its 12 GB
        self.assertLessEqual(maker["cpus"], requires["cores"])
        self.assertEqual((requires["os"], "docker" in requires["has"]), ("linux", True))
        self.assertGreaterEqual(requires["disk_gb"], 1)
        self.assertEqual(env, {"NRESE_MAKER_MEMORY_GB": f"{maker['memory_gb']:g}", "NRESE_MAKER_CPUS": f"{maker['cpus']:g}"})
        self.assertEqual(gate_module.data_job([{"data": "volume:owl2bench-rl-1.nt"}], dict(base), harness=None)[1]["spec"], 9)
        # One declared container serves every maker of the job, one at a time: with a SPARQL file made
        # beside, it is at least what benches/sparql/prepare.sh's own containers take (its CAP).
        cap = re.search(r"^CAP=\(--cpus (\d+) --memory (\d+)g", (ROOT / "benches/sparql/prepare.sh").read_text(
            encoding="utf-8"), re.M)
        [both] = gate_module.data_job(lubm + [{"data": "volume:watdiv-10m.nt", "queries": "@watdiv-10m"}],
                                      dict(base), harness=None)[1]["containers"]
        self.assertGreaterEqual((both["memory_gb"], both["cpus"]), (int(cap[2]), int(cap[1])))
        # Only the makers of the job's own files count, not every maker the catalogue names (the first
        # plan of shacl-lubm declared SPARQL's 8 GB for LUBM alone: frozen() reads the whole catalogue).
        self.assertEqual((maker["memory_gb"], maker["cpus"]),
                         gate_module.MAKER_CONTAINERS["bash benches/reasoning/prepare-lubm.sh"])

    def test_a_job_declaring_containers_of_its_own_declares_every_maker_that_can_start_one(self):
        """#132 (8 Nov 2026): a SPARQL file's maker asks the host nothing
        (no Docker in `has`), yet benches/sparql/prepare.sh starts its container wherever Docker is. A job that is
        spec 9 anyway (a suite cell, its measured container declared) is watched, so that maker must be declared too;
        a job declaring nothing of its own still declares nothing for it (abba: no watcher switched on)."""
        base = {"roles": ["measure"], "os": "linux", "cores": 16, "ram_gb": 12}
        sparql = [{"data": "volume:watdiv-10m.nt", "queries": "@watdiv-10m"}]
        requires, fields, env = gate_module.data_job(sparql, dict(base), harness=None, containers_declared=True)
        memory, cpus = gate_module.MAKER_CONTAINERS["bash benches/sparql/prepare.sh"]
        self.assertEqual(fields, {"spec": 9, "containers": [{"name": "maker", "memory_gb": memory, "cpus": cpus}]})
        self.assertEqual((requires["ram_gb"], env["NRESE_MAKER_MEMORY_GB"]), (base["ram_gb"] + memory, f"{memory:g}"))
        self.assertEqual(gate_module.data_job(sparql, dict(base), harness=None)[1:], ({}, {}))
        # No maker that starts a container: nothing declared, whatever the job declares itself.
        assets = [{"data": "volume:era-shacl/ERA.ttl"}]
        self.assertEqual(gate_module.data_job(assets, dict(base), harness=None, containers_declared=True)[1:], ({}, {}))

    def test_a_release_gate_part_asks_what_its_harness_makes_and_how(self):
        """A part's data is made by its harness's own
        prepare (release-gate.sh prepare runs the harness worktree's release_gate.py and catalogue), so
        its declaration, its makers' env and its memory are the harness's (its MAKER_CONTAINERS and
        catalogue), not the planning tree's. A harness whose LUBM maker takes 6 GB and 4 CPUs is
        declared so; one whose catalogue has LUBM from the bench assets declares nothing."""
        with tempfile.TemporaryDirectory() as tmp:
            sized = harness_commit(Path(tmp) / "sized", lubm_size=(6, 4))
            timed = gate_module.jobs(sized, sized, (Path(tmp) / "sized").as_posix(), "rg-test", 2, "shacl-lubm",
                                     checks=False)["rg-test-timed"]
            self.assertEqual(timed["containers"], [{"name": "maker", "memory_gb": 6, "cpus": 4}])
            self.assertEqual((timed["env"]["NRESE_MAKER_MEMORY_GB"], timed["env"]["NRESE_MAKER_CPUS"]), ("6", "4"))
            # The sizes are the catalogue's [makers], declared data; nothing in the
            # harness's code, a table of the same name written or changed there, alters what the job is told.
            coded = harness_commit(Path(tmp) / "coded", lubm_size=(6, 4), after=(
                f'MAKER_CONTAINERS = {{"{LUBM_MAKER}": (9, 9)}}\nMAKER_CONTAINERS["{LUBM_MAKER}"] = (9, 9)\n'))
            self.assertEqual(gate_module.jobs(coded, coded, (Path(tmp) / "coded").as_posix(), "rg-test", 2,
                                              "shacl-lubm", checks=False)["rg-test-timed"]["containers"],
                             [{"name": "maker", "memory_gb": 6, "cpus": 4}])
            assets = harness_commit(Path(tmp) / "assets", lubm_made_by="the bench assets' copy")
            timed = gate_module.jobs(assets, assets, (Path(tmp) / "assets").as_posix(), "rg-test", 2, "shacl-lubm",
                                     checks=False)["rg-test-timed"]
            self.assertNotIn("containers", timed)
            self.assertIn("owlrs-bench-assets", timed["requires"]["has"])
            sized_ram = gate_module.jobs(sized, sized, (Path(tmp) / "sized").as_posix(), "rg-test", 2, "shacl-lubm",
                                         checks=False)["rg-test-timed"]["requires"]["ram_gb"]
            self.assertEqual(sized_ram, timed["requires"]["ram_gb"] + 6)  # its blocks' ask, plus the harness's maker

    def test_a_harness_whose_makers_it_can_t_declare_is_refused(self):
        """A harness whose makers start
        containers it declares no size for (between engine-v2 73281252 and this package: unlabelled,
        unlimited), or whose tables are code, or whose catalogue can't be read, would have its data
        step stopped or its data unknown: refused at the plan, saying why.
        A harness's tables are its catalogue's [makers] alone, so every harness
        whose tables are code is refused for having no [makers], whatever the code says."""
        with tempfile.TemporaryDirectory() as tmp:
            for name, kw, cases, why in (
                    ("unsized", {"lubm_size": None}, "shacl-lubm", "container"),
                    ("computed", {"tables": 'MAKER_CONTAINERS = {"bash " + "x": (1, 1)}\n'}, "shacl-lubm",
                     "[makers]"),
                    ("uncatalogued", {"catalogue": False, "lubm_size": None}, "shacl-lubm", "datasets.toml"),
                    # A harness from before [makers] whose sizes are code (this package's
                    # commits before it; 406a7387 declared 4/8 where H's code made 6/4): refused, never run.
                    ("sizes as code", {"legacy": True}, "shacl-lubm", "[makers]"),
                    # Sized makers whose scripts don't take the declaration.
                    ("unheld", {"helper": False}, "shacl-lubm", "ns_maker_args"),
                    # SPARQL's maker shares the declared container, so its size counts too.
                    ("no SPARQL size", {"sparql_size": False}, "shacl-lubm,watdiv-10m", "prepare.sh"),
                    # A file the harness's catalogue doesn't name: its data step can't make or check it.
                    ("unnamed file", {"drop": ("lubm-10.nt",)}, "shacl-lubm", "lubm-10.nt"),
                    # The witnesses: a write after the literal of a harness whose tables are
                    # code (the builder declared 4/8 where H says 6/4): refused, never run.
                    *((f"changed by {how}", {"legacy": True, "after": text}, "shacl-lubm", "[makers]")
                      for how, text in (
                          ("subscript", f'MAKER_CONTAINERS["{LUBM_MAKER}"] = (6, 4)\n'),
                          ("augmented", f'MAKER_CONTAINERS |= {{"{LUBM_MAKER}": (6, 4)}}\n'),
                          ("update", f'MAKER_CONTAINERS.update({{"{LUBM_MAKER}": (6, 4)}})\n'),
                          ("setdefault", 'MAKER_CONTAINERS.setdefault("bash x", (1, 1))\n'),
                          ("del", f'del MAKER_CONTAINERS["{LUBM_MAKER}"]\n'),
                          ("a function", 'def grow():\n    global MAKER_CONTAINERS\n    MAKER_CONTAINERS = {}\n'))),
                    ("assigned twice", {"legacy": True, "after": f'MAKER_CONTAINERS = {{"{LUBM_MAKER}": (6, 4)}}\n'},
                     "shacl-lubm", "[makers]"),
                    ("re-assigned annotated", {"legacy": True,
                                               "after": f'MAKER_CONTAINERS: dict = {{"{LUBM_MAKER}": (6, 4)}}\n'},
                     "shacl-lubm", "[makers]"),
                    ("malformed [makers]", {"lubm_size": (0, 4)}, "shacl-lubm", "[makers]")):
                with self.subTest(name):
                    repo = Path(tmp) / name.replace(" ", "-")
                    harness = harness_commit(repo, **kw)
                    with self.assertRaises(SystemExit) as refused:
                        gate_module.jobs(harness, harness, repo.as_posix(), "rg-test", 2, cases, checks=False)
                    self.assertIn(why, str(refused.exception))

    def test_a_harness_s_makers_are_its_catalogue_s_and_its_code_is_never_read(self):
        """A harness without [makers] whose
        release_gate.py gives LUBM's maker Docker through an alias (the witness: its literal says [],
        `x = DATASET_MAKERS[LUBM]; x.append("docker")` after it) was planned with no container, no Docker
        and its blocks' memory alone, while its data step starts LUBM's containers. The boundary
        (8 Nov 2026): a harness's maker tables come only from its catalogue's [makers]; one without is
        refused before admission, naming the remedy, and no Python of the harness is read. Each row on
        its own: the witness (refused), and two guards that pass before and after: [makers] 6/4 declared
        6/4 though the harness's code raises and says 9/9; its release_gate.py never shown."""
        legacy = (f'DATASET_MAKERS = {{"{LUBM_MAKER}": [], "bash benches/reasoning/prepare-owl2bench.sh": ["docker"], '
                  '"perf_lab generate support-stress": []}\n'
                  'FORM_ONLY = {"bash benches/reasoning/prepare-owl2bench.sh"}\n'
                  'SPARQL_PREPARE = "benches/sparql/prepare.sh"\n'
                  f'_legacy_needs = DATASET_MAKERS["{LUBM_MAKER}"]\n_legacy_needs.append("docker")\n')
        real = subprocess.run

        def planned(repo: Path, harness: str):
            shown = []

            def run(args, *a, **kw):
                if list(args[:2]) == ["git", "-C"] and len(args) > 4 and args[3] == "show":
                    shown.append(str(args[4]).split(":", 1)[-1])
                return real(args, *a, **kw)
            try:
                with patch.object(subprocess, "run", run):
                    timed = gate_module.jobs(harness, harness, repo.as_posix(), "rg-test", 2, "shacl-lubm",
                                             checks=False)["rg-test-timed"]
            except SystemExit as refused:
                return str(refused), shown
            return timed, shown

        with tempfile.TemporaryDirectory() as tmp:
            with self.subTest("r3 witness: no [makers], Docker added by an alias in its code"):
                repo = Path(tmp) / "alias"
                got, shown = planned(repo, harness_commit(repo, tables=legacy))
                self.assertIsInstance(got, str, f"planned, not refused: {got}")
                for said in ("[makers]", "merge refactor/engine-v2", "--harness"):
                    self.assertIn(said, got)
                self.assertNotIn("benches/fast/release_gate.py", shown)
            with self.subTest("guard: [makers] 6/4, its code raising and saying 9/9"):
                repo = Path(tmp) / "inert"
                got, shown = planned(repo, harness_commit(repo, lubm_size=(6, 4), after=(
                    'raise RuntimeError("the harness code ran")\n'
                    f'MAKER_CONTAINERS = {{"{LUBM_MAKER}": (9, 9)}}\n')))
                self.assertIsInstance(got, dict, f"refused: {got}")
                self.assertEqual(got["containers"], [{"name": "maker", "memory_gb": 6, "cpus": 4}])
                self.assertEqual((got["env"]["NRESE_MAKER_MEMORY_GB"], got["env"]["NRESE_MAKER_CPUS"]), ("6", "4"))
                self.assertIn("benches/datasets.toml", shown)  # the probe sees the harness's reads
                self.assertNotIn("benches/fast/release_gate.py", shown)

    def test_a_catalogue_s_makers_are_refused_where_a_file_s_maker_would_be_ambiguous_or_unbounded(self):
        """A file's maker is the [makers] start its made_by
        begins with, so two starts one of which begins the other would depend on their order (which a
        save re-sorts); a container must be finite and positive; an entry must be a table."""
        for label, makers in (
                ("overlapping starts", {LUBM_MAKER + " 10": {"needs": ["docker"], "container": [6, 4]},
                                        LUBM_MAKER: {"needs": ["docker"], "container": [4, 8]}}),
                ("infinite memory", {LUBM_MAKER: {"needs": ["docker"], "container": [float("inf"), 8]}}),
                ("not a table", {LUBM_MAKER: 4}),
                ("an unknown key", {LUBM_MAKER: {"needs": ["docker"], "size": 4}})):
            with self.subTest(label), self.assertRaises(ValueError):
                gate_module.catalogue_makers(makers)

    def test_saving_the_catalogue_keeps_its_makers_as_they_are(self):
        """`suite.py data freeze` rewrites benches/datasets.toml (datasets.save()); its
        [makers] come back as they were, an empty section too (its presence says the catalogue holds them,
        so a harness with it isn't read as one from before them)."""
        from suitekit import datasets
        import tomllib
        for makers in (tomllib.loads((ROOT / "benches/datasets.toml").read_text(encoding="utf-8"))["makers"], {}):
            with self.subTest(makers=len(makers)), tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / "benches").mkdir()
                datasets.save(Path(tmp), {"budget_gb": 300, "makers": makers, "dataset": []})
                saved = tomllib.loads((Path(tmp) / "benches/datasets.toml").read_text(encoding="utf-8"))
                self.assertEqual(saved.get("makers"), makers)

    def test_this_tree_s_tables_are_the_literals_a_harness_reader_reads(self):
        """harness_tables() reads a harness's makers from its catalogue's [makers], never running its
        code: this tree, read so from a commit, gives the tables its own data step uses (one source:
        catalogue_makers()), and its SPARQL data step is SPARQL_PREPARE: the one path planning and
        preparation both use, the catalogue's own."""
        import tomllib
        makers = tomllib.loads((ROOT / "benches/datasets.toml").read_text(encoding="utf-8"))["makers"]
        [sparql] = [s for s, m in makers.items() if m.get("sparql")]
        self.assertEqual("bash " + gate_module.SPARQL_PREPARE, sparql)
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "benches/fast").mkdir(parents=True)
            shutil.copy2(ROOT / "benches/fast/release_gate.py", repo / "benches/fast/release_gate.py")
            shutil.copy2(ROOT / "benches/datasets.toml", repo / "benches/datasets.toml")
            harness = commit_all(repo)
            read = gate_module.harness_tables(repo.as_posix(), harness)
        own = gate_module.local_tables()
        self.assertEqual((read.makers, read.form_only, read.sparql, read.containers, read.catalogue),
                         (own.makers, own.form_only, own.sparql, own.containers, own.catalogue))

    def test_a_job_whose_makers_start_no_container_asks_as_before(self):
        """No maker that starts containers, no
        declaration: the job's spec, memory and capabilities as data_needs() and data_disk_gb() say."""
        base = {"roles": ["measure", "build"], "os": "linux", "cores": 16, "ram_gb": 12}
        for cases in ([{"data": "social people=1000"}], [{"data": "ore:ore_ont_9724"}],
                      [{"data": "volume:support-stress/copies-8.nq"}],
                      [{"data": "volume:watdiv-10m.nt", "queries": "@watdiv-10m"}]):
            with self.subTest(cases=cases):
                requires, fields, env = gate_module.data_job(cases, dict(base), harness=None)
                self.assertEqual((fields, env), ({}, {}))
                has, disk = gate_module.data_needs(cases), gate_module.data_disk_gb(cases)
                self.assertEqual(requires, base | ({"has": has} if has else {}) | ({"disk_gb": disk} if disk else {}))

    def test_a_release_gate_part_making_lubm_declares_its_maker(self):
        """The release gate's parts are the other job builder: the same declaration, from the same
        function, and its TOML is what the fleet reads (an inline table per container)."""
        import tomllib
        with patch.object(gate_module, "harness_tables", LOCAL_TABLES, create=True):  # a fake harness: this tree's
            found = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "shacl-lubm", checks=False)
        timed = found["rg-test-timed"]
        self.assertEqual(timed["spec"], 9)
        [maker] = timed["containers"]
        self.assertEqual(timed["env"]["NRESE_MAKER_MEMORY_GB"], f"{maker['memory_gb']:g}")
        read = tomllib.loads(gate_module.toml_set({"id": "rg-test", "fail": "continue"}, list(found.values())))
        self.assertEqual(read["job"][0]["containers"], [maker])
        self.assertEqual(read["job"][0]["spec"], 9)

    def test_a_dataset_is_as_pinned_by_its_bytes_or_by_its_rdfc_form(self):
        """7 Nov 2026: riot labels univ-bench.nt's blank nodes afresh on every make, so a made copy's
        bytes aren't the pin while its RDFC-1.0 canonical N-Quads' SHA-256 is the verified copy's
        (stage-data-probe-1, stage-data-rdfc-1). A file pinned by form (`rdfc_sha256`) passes by
        either; one pinned by bytes alone, by its bytes only; a form pin with nothing to compute the
        form with fails closed."""
        import hashlib
        problem = gate_module.pin_problem
        never = lambda _: self.fail("a bytes-only pin asked for the form")  # noqa: E731
        with tempfile.TemporaryDirectory() as d:
            path = Path(d, "f.nt")
            path.write_bytes(b"<a> <b> _:x .\n")
            sha, other = hashlib.sha256(b"<a> <b> _:x .\n").hexdigest(), "0" * 64
            self.assertIsNone(problem(path, {"sha256": sha}, never))
            self.assertIn("sha256", problem(path, {"sha256": other}, never))
            self.assertIsNone(problem(path, {"sha256": other, "rdfc_sha256": "f" * 64}, lambda _: "f" * 64))
            self.assertIn("RDFC-1.0", problem(path, {"sha256": other, "rdfc_sha256": "f" * 64}, lambda _: "e" * 64))
            self.assertIn("rdfc", problem(path, {"sha256": other, "rdfc_sha256": "f" * 64}, None))

    def test_a_copy_of_an_older_release_is_made_again_not_used(self):
        """7 Nov 2026: lubm-10 and lubm-100 became their sorted distinct lines (UBA's threads order
        them anew on every make), so the asset hosts' copies are an older release, at another size.
        Where a maker can make the file, the data step makes it rather than stopping on the old copy;
        the data view takes the first copy that is its pin (dataset_source())."""
        import hashlib
        if shutil.which("bash") is None:
            self.skipTest("needs bash")
        new, old = b"<a> <b> <c> .\n<d> <e> <f> .\n", b"<d> <e> <f> .\n<a> <b> <c> .\n<a> <b> <c> .\n"
        entry = {"made_by": "bash benches/reasoning/prepare-lubm.sh 10", "bytes": len(new),
                 "sha256": hashlib.sha256(new).hexdigest()}
        with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as cache, \
                tempfile.TemporaryDirectory() as general:
            root, cache, general = Path(root), Path(cache), Path(general)
            (general / "lubm-10.nt").write_bytes(old)
            (root / "benches/reasoning").mkdir(parents=True)
            (root / "benches/reasoning/prepare-lubm.sh").write_text(
                f"#!/usr/bin/env bash\nprintf '%s' '{new.decode()}' > \"$NRESE_DATASET_DIR/lubm-10.nt\"\n",
                encoding="utf-8", newline="\n")
            (root / "benches/datasets.toml").write_text(
                '[[dataset]]\nfile = "lubm-10.nt"\n' + "".join(f'{k} = {json.dumps(v)}\n' for k, v in entry.items()),
                encoding="utf-8")
            with patch.dict(os.environ, {"SPARQL_DATA": str(cache)}), \
                    patch.object(gate_module.hosts_registry, "input_path", return_value=general):
                lines, ok = gate_module.data_state([{"data": "volume:lubm-10.nt"}], make=True, root=root)
            self.assertTrue(ok, "\n".join(lines))
            self.assertEqual((cache / "lubm-10.nt").read_bytes(), new)
            self.assertEqual((general / "lubm-10.nt").read_bytes(), old)  # the assets are read-only
            # The view: the first copy that is its pin, the older release skipped by its size.
            chosen, problem = gate_module.dataset_source("lubm-10.nt", entry, [general, cache], None)
            self.assertEqual((chosen, problem), (cache / "lubm-10.nt", None))
            (cache / "lubm-10.nt").unlink()
            chosen, problem = gate_module.dataset_source("lubm-10.nt", entry, [general, cache], None)
            self.assertEqual(chosen, general / "lubm-10.nt")
            self.assertIn("bytes", problem)

    def test_a_record_says_which_frozen_bytes_its_case_loaded(self):
        """A comparison can hold a verdict to the same input only
        if each record says which bytes its case loaded. The prepared manifest's hash where it holds
        the file unchanged, else the file's own; None where the file isn't there, or the run can't
        read it (the Docker runtime's volume)."""
        import hashlib
        with tempfile.TemporaryDirectory() as data, tempfile.TemporaryDirectory() as fast_data:
            data, fast_data = Path(data), Path(fast_data)
            (data / "lubm-10.nt").write_bytes(b"<a> <b> <c> .\n")
            case = {"name": "t", "data": "volume:lubm-10.nt", "extra": ["volume:univ-bench.nt"]}
            stat = (data / "lubm-10.nt").stat()
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "FAST_DATA", fast_data), \
                    patch.object(fast.hosts, "input_path", return_value=data), \
                    patch.dict(os.environ, {"NRESE_FAST_BIN": str(fast_data)}), patch.dict(fast._DIGESTS, clear=True):
                self.assertEqual(fast.case_inputs(case), {"lubm-10.nt": hashlib.sha256(b"<a> <b> <c> .\n").hexdigest(),
                                                          "univ-bench.nt": None})
            (fast_data / fast.PREPARED).write_text(json.dumps({"files": {(data / "lubm-10.nt").as_posix(): {
                "bytes": stat.st_size, "mtime_ns": stat.st_mtime_ns, "sha256": "p" * 64}}}), encoding="utf-8")
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "FAST_DATA", fast_data), \
                    patch.object(fast.hosts, "input_path", return_value=data), \
                    patch.dict(os.environ, {"NRESE_FAST_BIN": str(fast_data)}), patch.dict(fast._DIGESTS, clear=True):
                self.assertEqual(fast.case_inputs(case)["lubm-10.nt"], "p" * 64)  # the prepared manifest's
            with patch.object(fast, "RUNTIME", "docker"), patch.dict(fast._DIGESTS, clear=True):
                self.assertEqual(fast.case_inputs(case), {"lubm-10.nt": None, "univ-bench.nt": None})
            # A concatenation's order is part of what was loaded.
            (data / "univ-bench.nt").write_bytes(b"<u> <v> <w> .\n")
            ab = {"name": "t", "data": "concat:volume:lubm-10.nt+volume:univ-bench.nt"}
            ba = {"name": "t", "data": "concat:volume:univ-bench.nt+volume:lubm-10.nt"}
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "FAST_DATA", fast_data), \
                    patch.object(fast.hosts, "input_path", return_value=data), \
                    patch.dict(os.environ, {"NRESE_FAST_BIN": str(fast_data)}), patch.dict(fast._DIGESTS, clear=True):
                self.assertNotEqual(fast.case_inputs(ab), fast.case_inputs(ba))
                # The same concatenations listed in another order are the same input.
                both = {"name": "t", "data": "volume:lubm-10.nt", "extra": [ab["data"], ba["data"]]}
                self.assertEqual(fast.case_inputs(both), fast.case_inputs({**both, "extra": both["extra"][::-1]}))
            # An ORE case's converted ontology is a loaded external file, hashed.
            (fast_data / "ore").mkdir()
            (fast_data / "ore" / "ore_ont_9724.nt").write_bytes(b"<o> <p> <q> .\n")
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "FAST_DATA", fast_data), \
                    patch.object(fast.hosts, "input_path", return_value=data), \
                    patch.dict(os.environ, {"NRESE_FAST_BIN": str(fast_data)}), patch.dict(fast._DIGESTS, clear=True):
                self.assertEqual(fast.case_inputs({"name": "o", "data": "ore:ore_ont_9724"}),
                                 {"ore:ore_ont_9724": hashlib.sha256(b"<o> <p> <q> .\n").hexdigest()})
                # A file there but unreadable is unknown, and the run goes on.
                with patch.object(fast, "file_digest", side_effect=PermissionError("denied")), \
                        patch.dict(fast._DIGESTS, clear=True):
                    self.assertEqual(fast.case_inputs({"name": "o", "data": "ore:ore_ont_9724"}), {"ore:ore_ont_9724": None})
                # A kind of input nothing here resolves is an external file of unknown bytes: never none.
                self.assertEqual(fast.case_inputs({"name": "n", "data": "url:https://example.org/x.nt"}),
                                 {"url:https://example.org/x.nt": None})

    def test_which_external_files_a_case_loads_has_one_answer(self):
        """The recorder and the comparison decide what an input
        is by one function (suitekit.inputs.declared()); a kind it doesn't know is external, of
        unknown bytes; only a bare generator spec is generated."""
        from suitekit import inputs
        self.assertEqual(inputs.declared({"data": "social people=1000"}), set())
        self.assertEqual(inputs.declared({"data": "none"}), set())
        self.assertEqual(inputs.declared({"data": "volume:lubm-10.nt", "extra": ["volume:univ-bench.nt"]}),
                         {"lubm-10.nt", "univ-bench.nt"})
        self.assertEqual(inputs.declared({"data": "ore:ore_ont_9724"}), {"ore:ore_ont_9724"})
        self.assertEqual(inputs.declared({"data": "el classes=10", "reference": "/fast/ref/x.tax"}),
                         {"reference:/fast/ref/x.tax"})
        self.assertEqual(inputs.declared({"data": "concat:volume:univ-bench.nt+social people=10"}),
                         {"univ-bench.nt", "concat:volume:univ-bench.nt+social people=10"})
        self.assertEqual(inputs.declared({"data": "url:https://example.org/x.nt"}), {"url:https://example.org/x.nt"})

    def test_the_catalogue_keeps_a_form_pin_and_a_note_when_it_is_written_again(self):
        """7 Nov 2026: `suite.py data` rewrites benches/datasets.toml from a fixed list of keys, so a
        freeze would have dropped univ-bench.nt's `rdfc_sha256` (its only pin a made copy can meet)
        and a file's `note` (lubm-100's make time) without a word."""
        from suitekit import datasets
        entry = {"file": "univ-bench.nt", "made_by": "bash benches/reasoning/prepare-lubm.sh 1", "bytes": 47781,
                 "sha256": "2" * 64, "rdfc_sha256": "7" * 64, "note": "made in 8 s on dev-a-wsl"}
        with tempfile.TemporaryDirectory() as root:
            (Path(root) / "benches").mkdir()
            datasets.save(Path(root), {"budget_gb": 300, "dataset": [entry]})
            self.assertEqual(datasets.load(Path(root))["dataset"], [entry])
        # A freeze that changes the bytes drops the form pin, which was the old graph's
        # (it accepted the old graph after a re-freeze); the same bytes keep it.
        same = datasets.refreeze(dict(entry), 47781, "2" * 64, "2026-11-08")
        self.assertEqual((same["rdfc_sha256"], same.get("frozen")), ("7" * 64, None))
        changed = datasets.refreeze(dict(entry), 47781, "3" * 64, "2026-11-08")
        self.assertNotIn("rdfc_sha256", changed)
        self.assertEqual((changed["sha256"], changed["frozen"]), ("3" * 64, "2026-11-08"))

    def test_the_data_step_makes_a_missing_file_aside_and_keeps_only_what_its_pin_accepts(self):
        """A maker writes into a directory aside (NRESE_DATASET_DIR, never
        the shared volume); each file the cases need is checked against its pin and only then renamed
        into the cache. A file that isn't its pin stays out, the cache as it was, and only it fails."""
        import hashlib
        if shutil.which("bash") is None:
            self.skipTest("needs bash")
        made = {"univ-bench.nt": b"<a> <b> <c> .\n", "lubm-1.nt": b"<q> <r> <s> .\n"}
        pins = {"univ-bench.nt": hashlib.sha256(made["univ-bench.nt"]).hexdigest(),
                "lubm-1.nt": hashlib.sha256(b"<not> <what> <it makes> .\n").hexdigest()}
        with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as cache:
            root, cache = Path(root), Path(cache)
            (root / "benches/reasoning").mkdir(parents=True)
            (root / "benches/reasoning/prepare-lubm.sh").write_text(
                '#!/usr/bin/env bash\nset -e\nd=${NRESE_DATASET_DIR:?}\n'
                + "".join(f"printf '%s' '{body.decode()}' > \"$d/{name}\"\n" for name, body in made.items()),
                encoding="utf-8", newline="\n")
            (root / "benches/datasets.toml").write_text("".join(
                f'[[dataset]]\nfile = "{name}"\nmade_by = "bash benches/reasoning/prepare-lubm.sh 1"\n'
                f'bytes = {len(made[name])}\nsha256 = "{pins[name]}"\n\n' for name in made), encoding="utf-8")
            with patch.dict(os.environ, {"SPARQL_DATA": str(cache)}), \
                    patch.object(gate_module.hosts_registry, "input_path", return_value=None):
                lines, ok = gate_module.data_state([{"data": "volume:lubm-1.nt", "extra": ["volume:univ-bench.nt"]}],
                                                   make=True, root=root)
            text = "\n".join(lines)
            self.assertFalse(ok, text)
            self.assertEqual(sorted(p.name for p in cache.iterdir()), ["univ-bench.nt"], text)  # nothing else, no aside
            self.assertEqual((cache / "univ-bench.nt").read_bytes(), made["univ-bench.nt"])
            self.assertIn("made univ-bench.nt", text)
            self.assertIn("FAILED lubm-1.nt", text)

    def test_the_data_probe_says_what_a_host_holds_and_what_it_cannot_make(self):
        """The probe (release_gate.py data; release-gate.sh prepare with --make): a file in the cache
        at its frozen size is held, at another size it differs, absent it is missing with its maker;
        a missing WatDiv query set can't be made again (a clock-seeded generator), only copied."""
        frozen = {d["file"]: d for d in __import__("tomllib").loads(
            (ROOT / "benches/datasets.toml").read_text(encoding="utf-8"))["dataset"]}
        with tempfile.TemporaryDirectory() as cache:
            (Path(cache) / "watdiv-10m.nt").write_bytes(b"x" * 10)
            with patch.dict(os.environ, {"SPARQL_DATA": cache}), \
                    patch.object(gate_module.hosts_registry, "input_path", return_value=None):
                lines, ok = gate_module.data_state([{"data": "volume:watdiv-10m.nt", "queries": "@watdiv-10m"},
                                                    {"data": "volume:bsbm-100m.nt"}])
        self.assertFalse(ok)
        text = "\n".join(lines)
        self.assertIn(f"DIFFERS watdiv-10m.nt: {Path(cache) / 'watdiv-10m.nt'} is 10 bytes, frozen "
                      f"{frozen['watdiv-10m.nt']['bytes']}", text)
        self.assertIn("MISSING bsbm-100m.nt: made by `bash benches/sparql/prepare.sh bsbm-100m`", text)
        self.assertIn("MISSING query set watdiv-10m", text)
        self.assertIn("can't be made again", text)
        # A concatenation's parts are inputs too ("no frozen inputs" where both were absent).
        with tempfile.TemporaryDirectory() as cache, patch.dict(os.environ, {"SPARQL_DATA": cache}), \
                patch.object(gate_module.hosts_registry, "input_path", return_value=None):
            lines, ok = gate_module.data_state([{"data": "concat:volume:univ-bench.nt+volume:lubm-1.nt"}])
        self.assertFalse(ok)
        self.assertEqual(sorted(line.split(":")[0] for line in lines), ["MISSING lubm-1.nt", "MISSING univ-bench.nt"])

    def test_a_query_set_is_held_only_as_pinned_by_name_and_digest(self):
        """Data pins: `data --make` said "held" for 56 files of the right count and
        wrong contents. A set is held only with exactly its pinned names, each with its SHA-256
        (benches/sparql/queries.sha256): wrong contents, other names, and a bench-inputs revision
        that delivers another set all fail, and the cache keeps what it had; the right revision's
        set is taken (a git input of the job, read by
        `git archive`). The CLI exits nonzero on a failure, and release-gate.sh prepare stops on it."""
        right = {"C1-1.rq": b"SELECT * { ?s ?p ?o }\n", "L1-1.rq": b"SELECT ?s { ?s ?p 1 }\n",
                 "S1-1.rq": b"ASK { ?s ?p ?o }\n"}
        wrong = {name: body + b"# not the pinned one\n" for name, body in right.items()}
        renamed = {f"X{name}": body for name, body in right.items()}
        sha = lambda body: __import__("hashlib").sha256(body).hexdigest()  # noqa: E731
        case = [{"data": "none", "queries": "@watdiv-10m"}]

        def write(directory, files):
            directory.mkdir(parents=True, exist_ok=True)
            for name, body in files.items():
                (directory / name).write_bytes(body)

        with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as repo:
            root, repo = Path(root), Path(repo)
            (root / "benches/sparql").mkdir(parents=True)
            (root / "benches/sparql/queries.sha256").write_text(
                "".join(f"{sha(body)}  watdiv-10m/{name}\n" for name, body in right.items()), encoding="utf-8")
            git = lambda *a: __import__("subprocess").run(["git", "-C", str(repo), *a], capture_output=True,  # noqa: E731
                                                          text=True, check=True).stdout.strip()
            git("init", "-q")
            revs = {}
            for label, files in (("wrong", wrong), ("right", right)):
                for old in (repo / "queries" / "watdiv-10m").glob("*.rq"):
                    old.unlink()
                write(repo / "queries" / "watdiv-10m", files)
                git("add", "-A")
                git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", label)
                revs[label] = git("rev-parse", "HEAD")

            def state(cached, make=False, rev=""):
                with tempfile.TemporaryDirectory() as cache:
                    if cached is not None:
                        write(Path(cache) / "queries" / "watdiv-10m", cached)
                    with patch.dict(os.environ, {"SPARQL_DATA": cache, "BENCH_INPUTS_REV": rev}), \
                            patch.object(gate_module.hosts_registry, "input_path", return_value=None):
                        lines, ok = gate_module.data_state(case, make=make, root=root, inputs_repo=repo)
                    held = {p.name: p.read_bytes() for p in (Path(cache) / "queries" / "watdiv-10m").glob("*.rq")}
                return lines, ok, held

            lines, ok, _ = state(right)
            self.assertTrue(ok, lines)
            for what, cached, why in (("same count, wrong contents", wrong, "differ from their SHA-256 pins"),
                                      ("same count, other names", renamed, "pinned files missing"),
                                      ("absent", None, "no ")):
                with self.subTest(what):
                    lines, ok, held = state(cached)
                    self.assertFalse(ok, lines)
                    self.assertIn(why, "\n".join(lines))
            # The revision with the wrong set: refused, the cache as it was; the right one: taken.
            lines, ok, held = state(wrong, make=True, rev=revs["wrong"])
            self.assertFalse(ok, lines)
            self.assertIn("aren't its pins", "\n".join(lines))
            self.assertEqual(held, wrong)
            lines, ok, held = state(wrong, make=True, rev=revs["right"])
            self.assertTrue(ok, lines)
            self.assertEqual(held, right)
            # The probe never takes a set; an unknown revision is a failure, not a pass.
            self.assertEqual(state(None, rev=revs["right"])[2], {})
            self.assertFalse(state(None, make=True, rev="0" * 40)[1])
            # The CLI's exit says it (release-gate.sh prepare stops on a nonzero one).
            with tempfile.TemporaryDirectory() as cache:
                write(Path(cache) / "queries" / "watdiv-10m", wrong)
                with patch.dict(os.environ, {"SPARQL_DATA": cache, "BENCH_INPUTS_REV": "0" * 40}), \
                        patch.object(gate_module.hosts_registry, "input_path", return_value=None), \
                        patch.object(gate_module, "ROOT", root), \
                        patch.object(gate_module.cases_registry, "load", return_value=[{"name": "q", **case[0]}]), \
                        patch.object(sys, "argv", ["release_gate.py", "data", "--cases", "q", "--make"]), \
                        patch.object(sys.stdout, "reconfigure", lambda **kw: None, create=True), \
                        patch("builtins.print"):
                    self.assertEqual(gate_module.main(), 1)


class Verdicts(unittest.TestCase):
    def test_the_candidate_failing_a_case_blocks_and_a_baseline_failing_is_reported(self):
        def records_of(side, n):
            if side == "main":
                r = record(status="failed")
                r["notes"] = ['Error: "unknown argument --reason-runs"']
                return [r]
            return [record()]
        summary = run_gate(passes(records_of))
        row = summary["comparisons"]["main"]["lab-olympics"]
        self.assertFalse(row["comparable"])
        self.assertIn("main can't run it (unknown argument --reason-runs", row["reason"])
        self.assertTrue(summary["passed"])
        failing = run_gate(passes(lambda side, n: [record(status="wrong" if side == "cand" else "ok")]))
        self.assertIn("lab-olympics", failing["candidate_failures"])
        self.assertFalse(failing["passed"])

    def test_a_baseline_off_its_route_with_right_answers_is_compared(self):
        def records_of(side, n):
            r = record()
            if side == "base":
                r["status"] = "off-route"
                r["routes"] = [{"path": "q.q06.operators", "expected": "has wcoj", "got": ["join"], "ok": False}]
            return [r]
        summary = run_gate(passes(records_of))
        row = summary["comparisons"]["base"]["lab-olympics"]
        self.assertTrue(row["comparable"])
        self.assertIn("off the route", " ".join(row["notes"]))
        self.assertTrue(summary["passed"])

    def test_stopping_at_a_declared_limit_where_a_baseline_finished_blocks(self):
        def records_of(side, n):
            if side == "cand":
                return [record(status="memory-limit", expected="memory-limit")]
            return [record(expected="memory-limit")]
        summary = run_gate(passes(records_of), min_blocks=1)
        self.assertTrue(any("stops at its declared outcome (memory-limit) where base completed" in b
                            for b in summary["blocking"]))

    def test_cases_not_run_block_and_those_left_to_the_big_host_must_be_timed_there(self):
        self.assertFalse(run_gate(passes(), not_run={"bsbm-bi-100m": "its cap is 28 GB"})["passed"])
        here = run_gate(passes(), elsewhere={"bsbm-bi-100m": "timed on dev-a-wsl"})
        ok = {"passed": True, "errors": [], "guards": 81}
        w3c = {"passed": True, "errors": []}
        passed, text = gate_module.verdict([here], w3c, ok)
        self.assertFalse(passed)
        self.assertIn("NOT timed anywhere: bsbm-bi-100m", text)
        big = {**here, "planned": ["bsbm-bi-100m"], "elsewhere": {}, "context": {**CONTEXT, "host": "dev-a-wsl", "prefix": "rg-cccccccc-big"}}
        self.assertIsNone(gate_module.verdict([here, big], w3c, ok)[0])  # nothing blocks: undecided

    def test_a_series_the_candidate_lost_blocks(self):
        def records_of(side, n):
            samples = {"q01": [10.0]} if side == "cand" else {"q01": [10.0], "q06": [4.8]}
            return [record(samples=samples)]
        self.assertTrue(any("time/q06: lost" in b for b in run_gate(passes(records_of))["blocking"]))

    def test_answers_that_differ_from_a_baseline_block_unless_a_check_pins_them(self):
        def records_of(side, n):
            return [record(rows={"q01": 5, "q06": 1000 if side == "main" else 1033})]
        unpinned = run_gate(passes(records_of))
        self.assertTrue(any("q06: rows [1033] here, [1000] on main: answers differ" in b for b in unpinned["blocking"]))
        pinned = run_gate(passes(records_of), catalog=[{"name": "lab-olympics", "check": {"q.q06.rows": 1033}}])
        self.assertTrue(pinned["passed"])

    def test_a_parse_only_query_is_compared_by_its_time_not_by_its_plan_s_size(self):
        """A `--parse-only` run parses and plans each query and runs none, so its report gives no
        `rows` (the perf lab's parse_and_plan, crates/nrese-store/examples/perf_lab/modes.rs);
        fast.py records none and the gate compares the parse-and-plan time. The pair: union-500
        of parse-large as a timed part recorded it, 1002 plan steps here and 1500 on base."""
        case = {"name": "parse-large", "args": ["--parse-only", "--runs", "100"], "metric": "sum_p50_ms"}
        recorded = {"cand": (1002, [0.998, 0.851, 0.836]), "base": (1500, [1.692, 1.107, 1.099])}

        def records_of(side, n):
            steps, ms = recorded[side]
            query = {"name": "union-500", "p50_ms": sorted(ms)[1], "max_ms": max(ms), "steps": steps,
                     "rewrites": 0, "samples_ms": ms}  # parse_and_plan's object, field for field
            o = fast.invocation_observation(case, {"queries": [query], "sum_p50_ms": query["p50_ms"]}, "",
                                            {"sweep": 0, "repeat": 0, "cache": "warm"})
            o.update(exit=0, checks=[], routes=[])
            return [{**record(case="parse-large", samples=o["samples"]), "observations": [o], "counters": o["counters"]}]
        summary = run_gate(passes(records_of, sides=("base", "cand")), sides=("cand", "base"), require=("base",),
                           catalog=[{**case, "timed_only": "it runs no query"}])
        self.assertEqual(summary["blocking"], [])
        # Its answer is judged by no check, and the row says so (benches/cases/README.md, "Answers before time").
        self.assertIn("timed only, no check judges its answer: it runs no query", summary["comparisons"]["base"]["parse-large"]["notes"])
        time = summary["comparisons"]["base"]["parse-large"]["dimensions"]["time/union-500"]
        self.assertAlmostEqual(time["ratio"], 0.851 / 1.107)  # the medians of the recorded samples
        self.assertTrue(summary["passed"])


class MainAdapter(unittest.TestCase):
    """main f9b515e8's perf lab emits no samples_ms."""

    def main_result(self, p50=4.8):
        return {"label": "main", "load_s": 0.2, "peak_mib": 511, "sum_p50_ms": 15.0,
                "queries": [{"name": "q01", "rows": 5, "p50_ms": 10.0, "min_ms": 9.9, "max_ms": 10.2},
                            {"name": "q06", "rows": 1033, "p50_ms": p50, "min_ms": p50, "max_ms": p50}]}

    def test_fast_takes_main_s_p50_as_one_value_per_process(self):
        case = {"name": "lab-olympics", "metric": "sum_p50_ms", "queries": "@olympics"}
        self.assertEqual(fast.samples(case, self.main_result()), {"q01": [10.0], "q06": [4.8]})
        self.assertEqual(fast.estimator(self.main_result()), "process-p50")

    def test_without_routes_unreported_values_are_unchecked_not_wrong(self):
        result = self.main_result()
        with patch.dict(fast.OPTIONS, {"routes": False}):
            value = fast.check("q.q06.value", 1033, result, {}, {})
            route = fast.route("q.q06.operators", "has dictionary string test", result)
        self.assertIsNone(value["ok"])
        self.assertIsNone(route["ok"])
        self.assertFalse(fast.check("q.q06.value", 1033, result, {}, {})["ok"])  # with routes: wrong

    def test_main_is_compared_by_process_p50s_on_both_sides(self):
        def records_of(side, n):
            if side == "main":
                return [record(samples={"q01": [10.0], "q06": [4.8]}, estimator="process-p50")]
            return [record(samples={"q01": [10.0, 10.1, 9.9], "q06": [17.0, 18.0, 30.0]})]
        row = run_gate(passes(records_of))["comparisons"]["main"]["lab-olympics"]
        self.assertIn("one p50 per process", " ".join(row["notes"]))
        self.assertAlmostEqual(row["dimensions"]["time/q06"]["new"], 18.0)  # the process p50, not the pool

    @staticmethod
    def summary_or_crash(ps, **kw):
        """The round's summary, or the reporter's exception as text (F's crashed: no report)."""
        try:
            return run_gate(ps, **kw), None
        except Exception as error:  # the defect's outcome, asserted against as an answer
            return None, f"no report: {type(error).__name__}: {error}"

    def test_a_series_a_baseline_reports_as_null_is_not_compared(self):
        """F f8699964's report (12 Nov 2026) crashed in quantum(): main's perf lab writes no
        first_ms, so fast.py's reopen-dbpedia series `cold/<query>/first` were [null] on every main
        pass. A null is no reading: such a series is treated like one main doesn't report (not
        compared, unsupported by this baseline), and the series main does report are judged."""
        def records_of(side, n):
            if side == "main":
                return [record(samples={"cold/q01/first": [None], "cold/q01/repeat": [10.0]},
                               estimator="process-p50")]
            return [record(samples={"cold/q01/first": [40.0, 41.0, 39.0], "cold/q01/repeat": [10.0, 10.1, 9.9]})]
        summary, crash = self.summary_or_crash(passes(records_of))
        row = summary["comparisons"]["main"]["lab-olympics"] if summary else {"not_compared": {}}
        self.assertEqual(row["not_compared"].get("time/cold/q01/first", crash),
                         "not on every pass of main (unsupported by this baseline)")
        self.assertNotIn("time/cold/q01/first", row["dimensions"])
        self.assertIn("time/cold/q01/repeat", row["dimensions"])
        self.assertIn("time/cold/q01/first", summary["comparisons"]["base"]["lab-olympics"]["dimensions"])

    def test_a_series_the_candidate_reports_as_null_is_lost_and_blocks(self):
        """The same null on the candidate, where the baseline reports the series: its evidence is
        lost, which blocks (compare_case), never a crash and never a pass."""
        def records_of(side, n):
            first = [None, None, None] if side == "cand" else [40.0, 41.0, 39.0]
            return [record(samples={"cold/q01/first": first, "cold/q01/repeat": [10.0, 10.1, 9.9]})]
        summary, crash = self.summary_or_crash(passes(records_of, sides=("base", "cand")), sides=("cand", "base"),
                                               require=("base",))
        self.assertIs(summary["passed"] if summary else crash, False)
        row = summary["comparisons"]["base"]["lab-olympics"]
        self.assertEqual(row["not_compared"].get("time/cold/q01/first"), "lost on the candidate (blocks)")
        self.assertIn("time/cold/q01/first: lost (on base, not on every pass of the candidate)", row["blocks"])

    def test_a_null_in_one_of_a_pass_s_processes_loses_the_series_on_that_pass(self):
        """With one p50 per process (main's estimator on either side),
        a candidate pass whose first process reported the series as null and whose second reported
        it was compared on the second alone, and passed. The series isn't read on that pass: lost."""
        def records_of(side, n):
            if side == "main":
                return [record(samples={"cold/q01/first": [10.0], "cold/q01/repeat": [10.0]}, estimator="process-p50")]
            rec = record(samples={"cold/q01/first": [None, 10.0], "cold/q01/repeat": [10.0, 10.0]})
            rec["observations"] = [observation({"cold/q01/first": [None], "cold/q01/repeat": [10.0]}),
                                   observation({"cold/q01/first": [10.0], "cold/q01/repeat": [10.0]})]
            return [rec]
        summary, crash = self.summary_or_crash(passes(records_of, sides=("main", "cand")), sides=("cand", "main"),
                                               require=("main",))
        self.assertIs(summary["passed"] if summary else crash, False)
        row = summary["comparisons"]["main"]["lab-olympics"]
        self.assertEqual(row["not_compared"].get("time/cold/q01/first"), "lost on the candidate (blocks)")
        self.assertIn("time/cold/q01/repeat", row["dimensions"])

    def test_a_prepared_run_generates_nothing(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(fast, "FAST_DATA", Path(tmp)), \
                patch.object(fast, "RUNTIME", "native"), patch.dict(fast.OPTIONS, {"prepared": True}), \
                patch.object(fast, "container") as container, \
                patch.object(fast, "native_dirs", lambda: {"/fast": Path(tmp), "/target": Path(tmp)}):
            with self.assertRaisesRegex(RuntimeError, "missing input: social people=10 was not prepared"):
                fast.ensure_data("social people=10")
            container.assert_not_called()

    @unittest.skipIf(os.name == "nt", "the gate prepares on a Linux host (shared data: hardlinks to read-only blobs)")
    def test_a_concatenation_is_its_parts_as_they_are(self):
        """PR #64: a concatenation made while a part wasn't its freeze outlived the part's
        repair, and the shared index handed it to the next gate; prepare recorded bytes of no frozen
        input as prepared. Witness: dl-abox-lubm1's `concat:volume:univ-bench.nt+volume:lubm-1.nt`.
        A making stopped between the file and its sums left the old
        sums beside the new file, and they matched once the part was restored."""
        case = {"name": "c", "data": "concat:volume:a.nt+volume:b.nt"}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "data").mkdir()
            a, b = root / "data" / "a.nt", root / "data" / "b.nt"
            a.write_text("<urn:a> <urn:p> <urn:o> .\n", encoding="utf-8")
            # A making stopped as it moves the sums in: `mv` that fails there. The file and the sums
            # are left as a kill at that point leaves them (the making's trap takes only its partials).
            stopper = root / "bin" / "mv"
            stopper.parent.mkdir()
            stopper.write_text(f'#!/bin/sh\ncase "$*" in *.parts*) exit 1 ;; esac\nexec "{shutil.which("mv")}" "$@"\n',
                               encoding="utf-8")
            stopper.chmod(0o755)

            def prepared(gate: str, stopped: bool = False) -> str:
                """The case prepared in GATE's data, sharing the host's blobs: its concatenation."""
                data = root / gate
                path = f"{stopper.parent}{os.pathsep}{os.environ['PATH']}" if stopped else os.environ["PATH"]
                with patch.object(fast, "FAST_DATA", data), patch.object(fast, "RUNTIME", "native"), \
                        patch.object(fast, "SHARED", root / "shared"), patch.object(fast, "FAST_LOCK", root / "lock"), \
                        patch.object(fast, "native_dirs", lambda: {"/fast": data, "/data": root / "data"}), \
                        patch.object(fast, "load_cases", list), patch.object(fast, "select", lambda *_: [case]), \
                        patch.object(fast, "binaries", dict), patch.object(fast.manifest, "git", lambda _: {}), \
                        patch.dict(fast.OPTIONS, {"prepared": False}), patch.dict(os.environ, {"PATH": path}):
                    self.assertEqual(fast.prepare(None), 1 if stopped else 0)
                concat = data / "concat-a-b.nt"
                if not stopped:
                    recorded = json.loads((data / fast.PREPARED).read_text(encoding="utf-8"))["files"]
                    self.assertEqual(recorded[concat.as_posix()]["sha256"], fast.file_digest(concat))
                return concat.read_text(encoding="utf-8")

            frozen, altered = "<urn:b> <urn:p> <urn:o> .\n", "<urn:b> <urn:p> <urn:o> . # not its freeze\n"
            whole = a.read_text(encoding="utf-8") + frozen
            b.write_text(altered, encoding="utf-8")
            prepared("gate-1")
            b.write_text(frozen, encoding="utf-8")  # its freeze again
            self.assertEqual(prepared("gate-2"), whole, "SPEC concat-parts: not the shared one of other bytes")
            self.assertEqual(prepared("gate-1"), whole, "SPEC concat-parts: nor this gate's own")
            b.write_text(altered, encoding="utf-8")
            prepared("gate-1", stopped=True)
            b.write_text(frozen, encoding="utf-8")
            self.assertEqual(prepared("gate-1"), whole,
                             "SPEC concat-parts: nor one whose making stopped between the file and its sums")

    def test_a_query_set_kept_with_the_data_is_in_the_case_manifest_by_its_name(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "watdiv-10m").mkdir()
            (Path(tmp) / "watdiv-10m" / "C1-1.rq").write_text("SELECT * { ?s ?p ?o }", encoding="utf-8")
            case = {"name": "watdiv", "queries": "@watdiv-10m", "metric": "sum_p50_ms", "data": "none"}
            with patch.dict("os.environ", {"NRESE_FAST_QUERY_SETS": tmp}), patch.object(fast, "RUNTIME", "native"):
                found = fast.case_manifest([case])
        self.assertEqual(found["series"]["watdiv"], ["C1-1"])

    def test_prepared_files_are_checked_by_size_and_time(self):
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp) / "d.nt"
            data.write_text("x")
            stat = data.stat()
            files = {data.as_posix(): {"bytes": stat.st_size, "mtime_ns": stat.st_mtime_ns, "sha256": "-"}}
            self.assertEqual(fast.changed_inputs(files), [])
            data.write_text("xy")
            self.assertEqual(fast.changed_inputs(files), [data.as_posix()])


class DeclaredMetric(unittest.TestCase):
    """On 7 Nov 2026, C1's A-B-B-A abba-run-2102481f-fbbc9ee1 timed
    ql-memberships-type-commits-wide, which declares `commits.read_p50_ms`, by the commit latency
    (`time/_`, ratio 0.98), while B's reader read in ~10 ms against A's 0.004 ms: a loss in no
    hypothesis. fast.samples() took a section's `samples_ms` (the commits') for any metric of that
    section. A case's timed series is the metric it declares."""
    CASE = {"name": "ql-memberships-type-commits-wide", "metric": "commits.read_p50_ms", "tool": "perf_lab"}

    @staticmethod
    def result(read_p50, commit_ms=0.2077):
        return {"commits": {"commits": 400, "p50_ms": commit_ms, "p99_ms": 0.9461, "reads": 10010,
                            "read_p50_ms": read_p50, "read_p99_ms": 0.119, "samples_ms": [commit_ms] * 400}}

    def test_a_case_is_timed_by_the_metric_it_declares(self):
        self.assertEqual(fast.samples(self.CASE, self.result(0.004)), {"_": [0.004]})
        # Its section's own latency keeps its samples (the commits' p50 is what they sample).
        self.assertEqual(fast.samples({**self.CASE, "metric": "commits.p50_ms"}, self.result(0.004))["_"],
                         [0.2077] * 400)
        # Another statistic of a sampled section is that statistic, not the samples' median.
        self.assertEqual(fast.samples({**self.CASE, "metric": "commits.p99_ms"}, self.result(0.004)), {"_": [0.9461]})

    def test_a_metric_in_seconds_is_a_series_in_milliseconds(self):
        """`commits.whole_s` reached the series in seconds, where the comparison's
        floors are milliseconds. A metric declared in seconds (`*_s`) is milliseconds in the series,
        per process and over repeated processes alike; a p50 sample series is as it was."""
        case = {"name": "rule-delta-sweep", "metric": "commits.whole_s", "tool": "perf_lab"}
        whole = lambda s: {"commits": {"whole_s": s, "p50_ms": 0.2, "samples_ms": [0.2] * 4}}  # noqa: E731
        self.assertEqual(fast.samples(case, whole(3.0)), {"_": [3000.0]})
        self.assertEqual(fast.samples(case, {**whole(3.0), "_repeats": [whole(3.0), whole(3.2)]}), {"_": [3000.0, 3200.0]})
        self.assertEqual(fast.metric_value(case, whole(3.0)), 3000.0)
        self.assertEqual(fast.samples({**case, "metric": "commits.p50_ms"}, whole(3.0)), {"_": [0.2] * 4})

    def test_a_600_ms_whole_run_loss_is_a_regression_in_compare(self):
        """The real caller: `fast.py compare` (compare_reports) with its 2 ms floor
        called 3.0 s -> 3.6 s "slower, below absolute floor" and exited 0. Specified independently: a
        whole run 600 ms slower, 20 % and far above 2 ms, is a regression."""
        from suitekit import compare
        case = {"name": "rule-delta-sweep", "metric": "commits.whole_s", "tool": "perf_lab"}

        def report(seconds):
            records = []
            for rep in (1, 2):
                result = {"commits": {"whole_s": seconds, "p50_ms": 0.2, "samples_ms": [0.2] * 4}}
                records.append({"case": case["name"], "rep": rep, "status": "ok", "checks": [], "routes": [],
                                "metric": fast.metric_value(case, result), "samples": fast.samples(case, result)})
            return {"reps": 2, "machine": {"host": "fixture", "governor": "performance"},
                    "started": "2026-11-08T02:00:00", "records": records}
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = compare.compare_reports(report(3.0), report(3.6))
        self.assertEqual(code, 1, out.getvalue())
        self.assertNotIn("below absolute floor", out.getvalue())

    @staticmethod
    def saved(case, metric, series, units=None):
        records = []
        for rep in (1, 2):
            r = {"case": case, "rep": rep, "status": "ok", "checks": [], "routes": [], "metric": metric,
                 "samples": {"_": list(series)}}
            if units is not None:
                r["series_units"] = units
            records.append(r)
        return {"reps": 2, "machine": {"host": "fixture", "governor": "performance"},
                "started": "2026-11-08T02:00:00", "records": records}

    def compared(self, base, new):
        from suitekit import compare
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = compare.compare_reports(base, new)
        return code, out.getvalue()

    def test_reports_of_two_timing_unit_generations_are_normalised_or_refused(self):
        """Reports before 8 Nov 2026 saved `commits.whole_s` in seconds and
        timed it by its section's commit latencies; new ones save milliseconds of the whole run. A
        record says its generation (`series_units`; none: 1); compare normalises what that generation
        fixes exactly and refuses what it can't, before any verdict."""
        # The verdicts first (a red run fails at a verdict, not at a missing name); generation 2 literal.
        # An old rule-delta-sweep record timed its commit latencies: another quantity, refused.
        old = self.saved("rule-delta-sweep", 3.0, [0.2, 0.2, 0.2])
        new = self.saved("rule-delta-sweep", 3000.0, [3000.0], units=2)
        code, text = self.compared(old, new)
        self.assertEqual(code, 2, text)
        self.assertNotIn("faster", text)
        self.assertIn("timing units", text)
        # A load_s case was milliseconds in both generations: an old 3.0 s load against a new 3.6 s is
        # a 600 ms regression.
        load = next(c["name"] for c in __import__("suitekit.cases", fromlist=["load"]).load() if c.get("metric") == "load_s")
        code, text = self.compared(self.saved(load, 3000.0, [3000.0]),
                                   self.saved(load, 3600.0, [3600.0], units=2))
        self.assertEqual(code, 1, text)
        self.assertIn("SLOWER", text)
        # Same generation on both sides compares as it always did.
        code, text = self.compared(self.saved("rule-delta-sweep", 3.0, [10.0] * 3),
                                   self.saved("rule-delta-sweep", 3.0, [20.0] * 3))
        self.assertEqual(code, 1, text)  # 10 ms more, above the 2 ms floor
        # A generation compare doesn't know is refused.
        code, text = self.compared(new, self.saved("rule-delta-sweep", 3600.0, [3600.0], units=99))
        self.assertEqual(code, 2, text)
        self.assertIn("unknown timing units", text)
        # Every record fast.py writes says its generation: compare's own.
        from suitekit import compare
        self.assertEqual(fast.SERIES_UNITS, compare.SERIES_UNITS)
        self.assertEqual(compare.SERIES_UNITS, 2)

    def test_an_old_seconds_series_is_milliseconds_after_normalising(self):
        """A generation-1 record of a seconds field whose series was its own value (no section samples):
        its metric and series times 1000."""
        from suitekit import compare
        record = {"case": "x", "metric": 3.0, "samples": {"_": [3.0, 3.1]}}
        self.assertEqual(compare.normalised(record, "phase.whole_s"),
                         {**record, "metric": 3000.0, "samples": {"_": [3000.0, 3100.0]},
                          "series_units": compare.SERIES_UNITS})
        self.assertIsNone(compare.normalised({**record, "case": "y"}, "commits.whole_s"))  # section latency
        self.assertEqual(compare.normalised(dict(record), "load_s")["metric"], 3.0)  # was ms already

    CHECK = "closure_after_commits.equal"  # rule-delta-sweep's registry check (benches/cases/core.toml)

    @classmethod
    def two_cases(cls, units, sweep_status="ok", sweep_peak=1000):
        """Two reports: rule-delta-sweep of one generation (1: seconds and its commit latencies;
        2: milliseconds of the whole run) beside an unchanged rl-hierarchy."""
        records = []
        for rep in (1, 2):
            ok = sweep_status == "ok"
            sweep = {"case": "rule-delta-sweep", "rep": rep, "status": sweep_status, "routes": [],
                     "checks": [{"path": cls.CHECK, "want": "true", "got": ok, "ok": ok}],
                     "metric": 3.0 if units is None else 3000.0,
                     "samples": {"_": [0.2, 0.2, 0.2] if units is None else [3000.0]},
                     "peak_mib": sweep_peak, "memory_kind": "lifetime"}
            hierarchy = {"case": "rl-hierarchy", "rep": rep, "status": "ok", "checks": [], "routes": [],
                         "metric": 100.0, "samples": {"_": [100.0]}, "peak_mib": 500, "memory_kind": "lifetime"}
            for r in (sweep, hierarchy):
                if units is not None:
                    r["series_units"] = units
                records.append(r)
        return {"reps": 2, "machine": {"host": "fixture", "governor": "performance"},
                "started": "2026-11-08T02:00:00", "records": records}

    def test_refused_timing_keeps_the_case_s_status_checks_and_memory(self):
        """Refusing a case's timing (units of two generations) dropped its whole
        record, so a case gone from ok to wrong beside an unchanged one exited 0. Specified
        (compare.py's order, "nothing lost hides behind a time"): only the refused
        case's time is not compared; its status, checks and memory are, and their failure is nonzero."""
        no_ratio = lambda text: self.assertIsNone(re.search(r"^rule-delta-sweep +\d", text, re.M), text)  # noqa: E731
        with self.subTest("ok -> wrong beside an unchanged case: an acceptance failure, the status named"):
            code, text = self.compared(self.two_cases(None), self.two_cases(2, sweep_status="wrong"))
            self.assertEqual(code, 1, text)
            self.assertRegex(text, r"rule-delta-sweep +status ok -> wrong +CHANGED")
            no_ratio(text)
            self.assertRegex(text, r"rl-hierarchy .* same")
        with self.subTest("the wrong case alone: no timing left, its failure is the verdict (1), not the refusal (2)"):
            def alone(report):
                return {**report, "records": [r for r in report["records"] if r["case"] == "rule-delta-sweep"]}
            code, text = self.compared(alone(self.two_cases(None)), alone(self.two_cases(2, sweep_status="wrong")))
            self.assertEqual(code, 1, text)
            self.assertIn("status ok -> wrong", text)
        with self.subTest("a refused case's peak still counts: 1000 -> 2000 MiB"):
            code, text = self.compared(self.two_cases(None), self.two_cases(2, sweep_peak=2000))
            self.assertEqual(code, 1, text)
            self.assertRegex(text, r"rule-delta-sweep +peak .*1000 -> 2000 MiB +MORE MEMORY")
        with self.subTest("guard (as at 6822c034): all ok, the refused case listed, no ratio for it, exit 0"):
            code, text = self.compared(self.two_cases(None), self.two_cases(2))
            self.assertEqual(code, 0, text)
            self.assertRegex(text, r"rule-delta-sweep.*not compared")
            no_ratio(text)

    def test_refused_timing_keeps_the_wrong_status_in_compact_reports(self):
        """The same through `fast.py compare` on compact records alone (their full reports not here):
        they keep status, checks and `series_units`, so the verdict is the full reports'."""
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for name, report in (("base", self.two_cases(None)), ("new", self.two_cases(2, sweep_status="wrong"))):
                full = Path(tmp) / f"{name}-full.json"
                full.write_text(json.dumps(report), encoding="utf-8")
                paths.append(fast.write_compact(full, Path(tmp) / f"{name}.json"))
                full.unlink()
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = fast.compare(argparse.Namespace(base=str(paths[0]), new=str(paths[1])))
        self.assertEqual(code, 1, out.getvalue())
        self.assertRegex(out.getvalue(), r"rule-delta-sweep +status ok -> wrong +CHANGED")
        self.assertIn("full report isn't here", out.getvalue())

    def test_c1_s_read_slowdown_is_a_loss_in_its_family(self):
        """The run's own values, per pass: A 0.004 ms in every block, B 10.371, 9.843 and 10.547 ms."""
        a = [fast.samples(self.CASE, self.result(0.004))["_"] for _ in range(3)]
        b = [fast.samples(self.CASE, self.result(ms, 0.2056))["_"] for ms in (10.371, 9.843, 10.547)]
        blocks = [1, 2, 3]
        r = gate_module.dimension(a, blocks, b, blocks, {}, "ms")
        self.assertEqual(r["status"], "loss shown", r)
        self.assertGreater(r["ratio"], 1000)


class Memory(unittest.TestCase):
    def test_the_scope_s_anon_and_kernel_memory_is_gated_its_page_cache_reported(self):
        summary = run_gate(passes(lambda side, n: [record(cgroup=5000 if side == "cand" else 1000,
                                                          anon=int((worse(2, n) if side == "cand" else 1) * 10 ** 9))]))
        row = summary["comparisons"]["base"]["lab-olympics"]
        self.assertEqual(row["reported"]["cgroup_peak_mib"], [1000, 5000])
        self.assertNotIn("memory/cgroup", row["dimensions"])
        self.assertIn(("base", "memory/anon_kernel"), {(f["side"], f["dimension"]) for f in summary["flagged"]})
        self.assertEqual(fast.anon_kernel_bytes("anon 1000\nfile 99999\nkernel 200\n"), 1200)
        self.assertEqual(fast.anon_kernel_bytes("anon 10\nfile 5\nslab 5\nkernel_stack 2\n"), 17)

    def test_a_difference_within_the_counter_s_step_is_tested_never_neutral(self):
        """Round 8: below the resolution the old judge said neutral without a test. A consistent
        loss of one step is a loss; an inconsistent one is `unresolved`, reported."""
        def dim(cand):
            blocks = list(range(1, len(cand) + 1))
            return gate_module.dimension([[500.0]] * len(cand), blocks, [[v] for v in cand], blocks, {}, "MiB")
        self.assertEqual(dim([501.0] * 6)["status"], "loss shown")  # tied: p = 2^-6
        self.assertEqual(dim([501.0] * 2)["p"], 0.25)  # never 0 (two tied blocks were p = 0 in both rounds)
        unresolved = dim([501.0, 500.0, 500.0])
        self.assertEqual(unresolved["status"], "unresolved")
        self.assertGreater(unresolved["p"], 0.045)


class BelowResolution(unittest.TestCase):
    """The below-resolution design (14 Nov 2026): a block median below the counter's
    step is a reading, standing for half a step, never dropped. Below it on both sides in every
    block: `below resolution`, outside the Holm family, covered by the case's measured whole run or
    blocking; on the candidate alone: `vanished`, a gain."""

    STEP = 0.1  # the EL classifier's printed step, in ms

    def dim(self, base, cand):
        blocks = list(range(1, len(base) + 1))
        return gate_module.dimension([[v] * 5 for v in base], blocks, [[v] * 5 for v in cand], blocks, {}, "ms",
                                     step=self.STEP)

    def test_a_phase_below_one_step_on_both_sides_is_below_resolution_not_incomplete(self):
        # Before: every block dropped, the hypothesis `incomplete`, blocking the release under the
        # wrong name (el-classify's prepare, 0.0 on every pass of both sides).
        self.assertEqual(self.dim([0.0] * 6, [0.0] * 6)["status"], "below resolution")

    def test_a_cost_appearing_where_the_base_read_below_one_step_is_a_loss(self):
        # Before: the blocks where the baseline read 0.0 were dropped, exactly those where the cost
        # appeared. Four blocks alike at 10 ms and four where the baseline reads 0.0 and the
        # candidate 5.0: contrasts 0 x 4 and log(5 / 0.05) x 4, mean log(100) / 2 (a ratio of 10),
        # t = sqrt(7) on 7 degrees of freedom, one-sided p = 1/4 - 11 / (15 pi), about 0.016573.
        r = self.dim([10.0] * 4 + [0.0] * 4, [10.0] * 4 + [5.0] * 4)
        self.assertEqual(r["status"], "loss shown", r)
        self.assertEqual(r["blocks"], 8)
        self.assertAlmostEqual(r["ratio"], 10.0, places=9)
        self.assertAlmostEqual(r["p"], 1 / 4 - 11 / (15 * math.pi), places=6)

    def test_a_phase_falling_below_one_step_on_the_candidate_alone_has_vanished(self):
        self.assertEqual(self.dim([5.0] * 6, [0.0] * 6)["status"], "vanished")

    def test_a_block_without_readings_makes_the_series_incomplete(self):
        # Spec (fail closed: a missing reading never passes). The baseline at 5.0 in three blocks,
        # the candidate at 0.0 where it has readings: one block left made it `vanished`, two left it
        # `unresolved`, both passing.
        base = [[5.0]] * 3
        for case, new, new_blocks in (("two empty", [[0.0], [], []], [1, 2, 3]), ("two absent", [[0.0]], [1]),
                                      ("one empty", [[0.0], [0.0], []], [1, 2, 3])):
            with self.subTest(case):
                r = gate_module.dimension(base, [1, 2, 3], new, new_blocks, {}, "ms", step=self.STEP)
                self.assertEqual(r["status"], "incomplete", r)

    def test_a_block_without_readings_fails_the_verdict(self):
        # The gate: the candidate's prepare at 0.0 in blocks 1 and 2 and empty in block 3, the
        # baselines' at 5.0, its whole run alike: the release doesn't pass.
        def records_of(side, n):
            block = (n - 1) // 6 + 1  # six passes a block: three sides, twice each
            prepare = ([0.0] * 5 if block < 3 else []) if side == "cand" else [5.0] * 5
            return [record(samples={"read": [10.0, 10.1, 9.9, 10.0, 10.2], "prepare": prepare,
                                    "wall": [300.0, 301.0, 299.5, 300.2, 300.4]})]
        summary = run_gate(passes(records_of, blocks=3))
        passed, text = gate_module.verdict([summary], Rounds.W3C, Rounds.GUARDS)
        self.assertFalse(passed, text)
        self.assertTrue([b for b in summary["blocking"] if "against base: time/prepare: incomplete" in b],
                        summary["blocking"])

    def test_a_cost_appearing_from_below_one_step_in_every_block_has_emerged(self):
        # Decided by the readings, not by a test that can't confirm it: three blocks of 0.0 -> 5.0
        # tie at p = 2^-3, and Holm over about 1,200 hypotheses would need 15 such blocks.
        self.assertEqual(self.dim([0.0] * 3, [5.0] * 3)["status"], "emerged")

    def test_a_cost_appearing_where_a_side_printed_only_zeros_has_emerged(self):
        """Review W3 (benches/PROTOCOL.md §5: below the step on the baseline alone, it blocks). A reading of 0 says nothing
        of the step it was printed in; the tool does: the tableau's 0.001 ms, v1.5.0's classifier's 0.1."""
        def run(entry):
            def records_of(side, n):
                new = side == "cand"
                return [record(samples={"prepare": [0.050123 if new else 0.0] * 5, "wall": [300.0, 301.0, 299.5, 300.2, 300.4]})]
            return run_gate(passes(records_of, blocks=3), **({"catalog": [{"name": "lab-olympics", **entry}]} if entry else {}))
        for name, entry, status in (("no entry", None, "emerged"), ("a tableau", {"tool": "tableau"}, "emerged"),
                                    ("a classifier of 0.1 ms", {"tool": "classify-horn"}, "below resolution")):
            with self.subTest(name):
                summary = run(entry)
                self.assertEqual(summary["comparisons"]["base"]["lab-olympics"]["dimensions"]["time/prepare"]["status"], status)
                self.assertEqual(bool(summary["emerged"]), status == "emerged")

    def test_a_step_known_is_not_guessed_from_readings_that_happen_to_be_round(self):
        """Review W3: a tableau prints 0.001 ms; a phase it reads at 0.010 every time isn't printed in 0.01 ms."""
        def records_of(side, n):
            return [record(samples={"prepare": [0.014 if side == "cand" else 0.01] * 5, "wall": [300.0, 301.0, 299.5, 300.2, 300.4]})]
        summary = run_gate(passes(records_of, blocks=3), catalog=[{"name": "lab-olympics", "tool": "tableau"}])
        self.assertEqual(summary["comparisons"]["base"]["lab-olympics"]["dimensions"]["time/prepare"]["step"], 0.001)

    def test_an_emerged_cost_blocks_the_verdict_unless_the_owner_s_entry_covers_it(self):
        # Spec (a blocking verdict of its own, which the owner may take out):
        # a phase at 0.0 on both baselines in every block and 5.0 on the candidate, its case's
        # whole run alike, blocks the release; an [[emerged]] entry for its case and dimension whose
        # `max` reaches the candidate's 5.0 accepts it, one below 5.0 doesn't.
        def records_of(side, n):
            prepare = [5.0] * 5 if side == "cand" else [0.0] * 5
            return [record(samples={"read": [10.0, 10.1, 9.9, 10.0, 10.2], "prepare": prepare,
                                    "wall": [300.0, 301.0, 299.5, 300.2, 300.4]})]
        summary = run_gate(passes(records_of, blocks=3))
        passed, text = gate_module.verdict([summary], Rounds.W3C, Rounds.GUARDS)
        self.assertFalse(passed, text)
        self.assertIn("**emerged**: lab-olympics against base: time/prepare: 0 -> 5 ms", text)

        def entry(limit):
            return gate_module.load_policy(
                f'[[emerged]]\ncase = "lab-olympics"\ndimension = "time/prepare"\nmax = {limit}\n'
                'approved = "2026-11-14"\nby = "the maintainer"\nreason = "r"\nquote = "q"\nsource = "s"\n')
        # TOML `true` is Python's 1: no limit the owner wrote.
        for bad, read in (("true", "True"), ("0", "0"), ("-1.0", "-1.0"), ("nan", "nan"), ("inf", "inf")):
            with self.subTest(max=bad):
                self.assertEqual(entry(bad).errors, [f"emerged 1: max: a finite number above 0, not {read}"])
        self.assertEqual(entry(5.0).errors, [])
        passed, text = gate_module.verdict([summary], Rounds.W3C, Rounds.GUARDS, entry(5.0))
        self.assertIsNone(passed, text)  # covered: nothing blocks, the other rows undecided
        self.assertIn("accepted emerged cost: lab-olympics against base: time/prepare", text)
        self.assertFalse(gate_module.verdict([summary], Rounds.W3C, Rounds.GUARDS, entry(4.9))[0])

    def test_a_series_below_resolution_is_out_of_the_holm_family_unless_a_round_tested_it(self):
        # Its p of 1 in the family would only lower every other's alpha / m.
        tested, below = "base|c|time/read", "base|c|time/prepare"
        rnd = {"family": [tested, below], "pvalues": {tested: 0.01}, "resolution": {below: "below resolution"}}
        d = gate_module.decide([[rnd]])
        self.assertEqual(d["m"], 1, d)
        self.assertEqual(d["outside"], {below: ["below resolution"]})
        second = {"family": [tested, below], "pvalues": {tested: 0.01, below: 0.5}, "resolution": {}}
        self.assertEqual(gate_module.decide([[rnd, second]])["m"], 2)

    def test_a_series_below_resolution_needs_its_case_s_measured_whole_run(self):
        # The cover is the classifier process's whole run, `time/wall`: with it the phase blocks
        # nothing and counts nowhere as untested; without it, the phase blocks.
        def run(samples):
            summary = run_gate(passes(lambda side, n: [record(samples=dict(samples, prepare=[0.0] * 5))], blocks=3))
            return summary, [b for b in summary["blocking"] if "against base: time/prepare" in b]
        summary, blocks = run({"wall": [300.0, 301.0, 299.5, 300.2, 300.4]})
        self.assertEqual(blocks, [], summary["blocking"])
        self.assertEqual(summary["resolution"].get("base|lab-olympics|time/prepare"), "below resolution")
        self.assertNotIn("base|lab-olympics|time/prepare", summary["untested"] + list(summary["pvalues"]))
        summary, blocks = run({"read": [10.0, 10.1, 9.9, 10.0, 10.2]})
        self.assertEqual(len(blocks), 1, summary["blocking"])
        self.assertIn("no measured time/wall covers it", blocks[0])

    def test_a_row_accepted_below_the_step_shows_this_runs_medians_and_a_report_without_comparisons_raises_nothing(self):
        # Spec (accepted rows, 18 Nov 2026): beside a row decided below the counter's step that the
        # policy accepted for a release, the verdict prints this run's medians, unit and step; a part
        # whose report holds no comparisons reads "no reading in the report", never a raise.
        summary = run_gate(passes(lambda side, n: [record(samples={"wall": [300.0, 301.0, 299.5, 300.2, 300.4],
                                                                   "prepare": [0.0] * 5})], blocks=3))
        policy = gate_module.load_policy(
            'approver = "the maintainer"\n[[accepted]]\nrelease = "1.5"\nagainst = "main"\nbaseline_commit = "928100bdc095"\n'
            'tree = "180860fbadc7"\napproved = "2026-11-15"\nby = "the maintainer"\nreason = "r"\nquote = "q"\nsource = "s"\n'
            'rows = [{ row = 9, case = "lab-olympics", dimension = "time/prepare", ratio = 1.5, interval = [1.2, 1.8] }]\n')
        self.assertEqual(policy.errors, [])

        def line(part):
            text = gate_module.verdict([part], Rounds.W3C, Rounds.GUARDS, policy)[1]
            return next(line for line in text.splitlines()
                        if line.startswith("- decided below the counter's step: lab-olympics against main: time/prepare"))
        self.assertRegex(line(summary), r"; now below resolution: 0 -> 0 ms, step [\d.e-]+; known, accepted for 1\.5, row 9: ")
        summary["comparisons"] = None
        self.assertIn("; now no reading in the report; known, accepted for 1.5, row 9: ", line(summary))

    def test_only_a_case_counting_live_bytes_declares_the_live_peak(self):
        # Spec: --count-allocations alone counts calls and bytes, as the
        # baselines' perf labs do, and declares no live peak, so the three counted cases are
        # compared on time and anon/kernel memory only; a case counting live bytes (--count-live)
        # declares memory/live against each baseline it isn't absent for.
        catalog = fast.load_cases()
        counted = ["alloc-load", "alloc-lubm10", "index-join-keys"]
        family = gate_module.family_of(catalog, counted)
        self.assertEqual([h for h in family if h.endswith("|memory/live")], [])
        self.assertIn("base|alloc-load|time/_", family)
        self.assertIn("base|alloc-load|memory/anon_kernel", family)
        live = dict(next(c for c in catalog if c["name"] == "alloc-load"), name="alloc-load-live",
                    args=["--count-allocations", "--count-live"])
        self.assertIn("base|alloc-load-live|memory/live", gate_module.family_of([live], ["alloc-load-live"]))


class ToolPhases(unittest.TestCase):
    def test_a_classifier_case_declares_every_phase_and_its_whole_run(self):
        # Spec (benches/cases/README.md, what the tool can resolve; the below-resolution design,
        # 14 Nov 2026): a phase printing 0.0 at the tool's 0.1 ms step is a reading below its
        # resolution, judged as such and covered by the process's whole run (`wall`), never left
        # out: el-shallow-existentials' prepare and write and el-classify's and
        # el-classify-irregular's prepare are in their families with every other phase and `wall`,
        # against each baseline; horn-classify has read, owl, write and `wall` against base (main
        # lacks the Horn classifier: absent).
        catalog = fast.load_cases()
        cases = ["el-shallow-existentials", "el-classify", "el-classify-irregular", "horn-classify"]
        family = gate_module.family_of(catalog, cases)
        times = lambda case, side: sorted(h.split("|")[2] for h in family
                                          if h.startswith(f"{side}|{case}|time/"))
        el = ["time/assemble", "time/normalise", "time/prepare", "time/read", "time/saturate", "time/wall",
              "time/write"]
        for side in ("base", "main"):
            with self.subTest(side=side):
                self.assertEqual(times("el-shallow-existentials", side), el)
                self.assertEqual(times("el-classify", side), el)
                self.assertEqual(times("el-classify-irregular", side), el)
                self.assertIn(f"{side}|el-shallow-existentials|memory/anon_kernel", family)
        self.assertEqual(times("horn-classify", "base"), ["time/owl", "time/read", "time/wall", "time/write"])
        self.assertEqual(times("horn-classify", "main"), [])

    def test_a_tableau_case_declares_its_nine_phases_and_each_file_s_whole_run(self):
        # Spec (release_gate.COVER, the below-resolution design, 14 Nov 2026): a tableau case is
        # declared as a classifier's is, every phase the tool prints and its whole run, `wall`
        # (tableau_consistency's whole_ms: each file from reading to its answer), against base; main
        # lacks the tableau (absent). The catalogued tableau cases whose outcome is ok.
        catalog = fast.load_cases()
        cases = ["dl-abox-lubm1", "dl-datatypes", "dl-keys-100", "dl-keys-400", "dl-keys-1200", "dl-keys-2400",
                 "dl-keys-8x3", "dl-keys-128x3", "dl-nominals", "dl-number", "dl-number-fragment", "dl-pipeline",
                 "dl-roles", "dl-transitive"]
        family = gate_module.family_of(catalog, cases)
        phases = ["time/blocking", "time/compile", "time/datatypes", "time/expand", "time/normalise", "time/parse",
                  "time/read", "time/saturate", "time/search", "time/wall"]
        for case in cases:
            with self.subTest(case=case):
                self.assertEqual(sorted(h.split("|")[2] for h in family if h.startswith(f"base|{case}|time/")), phases)
                self.assertEqual([h for h in family if h.startswith(f"main|{case}|")], [])

    def test_a_tableau_phase_below_the_step_is_covered_only_by_its_measured_whole_run(self):
        # Spec (release_gate.uncovered, COVER): a series below the counter's step on both sides in
        # every block is covered only by its case's declared and measured whole run. A tableau case,
        # its family as the gate declares it: its `blocking` phase reads 0.000 ms on both sides in
        # every block; with each file's whole run measured it blocks nothing and stays out of the
        # Holm family; with no whole run measured it blocks.
        family = gate_module.family_of(fast.load_cases(), ["dl-number-fragment"])

        def blocking(wall):
            def records_of(side, n):
                samples = {"read": [0.101, 0.100, 0.102], "normalise": [0.042, 0.041, 0.043], "blocking": [0.0] * 3}
                if wall:
                    samples["wall"] = [0.150, 0.151, 0.149]
                return [record(case="dl-number-fragment", samples=samples)]
            summary = run_gate(passes(records_of, blocks=3, sides=("base", "cand")), sides=("cand", "base"),
                               require=("base",), family=family)
            return summary, [b for b in summary["blocking"] if "against base: time/blocking" in b]
        summary, blocks = blocking(wall=True)
        self.assertEqual(blocks, [], summary["blocking"])
        self.assertEqual(summary["resolution"].get("base|dl-number-fragment|time/blocking"), "below resolution")
        self.assertNotIn("base|dl-number-fragment|time/blocking", summary["pvalues"])
        summary, blocks = blocking(wall=False)
        self.assertEqual(len(blocks), 1, summary["blocking"])
        self.assertIn("no measured time/wall covers it", blocks[0])


class Evidence(unittest.TestCase):
    def test_a_declared_hypothesis_without_candidate_evidence_fails_closed(self):
        """With the baseline's memory reading and none from the candidate, the
        hypothesis went untested and the gate passed a confirmed loss. A reading lost on the
        candidate blocks; a baseline without the metric is stated, not missing."""
        dims = ("time/q01", "time/q06", "memory/anon_kernel")
        family = [f"{s}|lab-olympics|{d}" for s in ("base", "main") for d in dims]
        rows = [  # case, the baseline's reading, the candidate's per pass n, the declared family's extra
            ("complete", 1_000_000, lambda n: 2_000_000, []),
            ("absent", 1_000_000, lambda n: None, []),
            ("partial", 1_000_000, lambda n: None if n % 3 == 0 else 2_000_000, []),
            ("unsupported by the baseline", None, lambda n: 2_000_000, []),
            ("declared, never measured", 1_000_000, lambda n: 1_000_000, ["base|lab-olympics|time/q99"]),
        ]
        out = {}
        for name, base_anon, cand_anon, extra in rows:
            def records_of(side, n, base_anon=base_anon, cand_anon=cand_anon):
                anon = cand_anon(n) if side == "cand" else base_anon
                return [record(samples={"q01": [10.0, 10.1, 9.9], "q06": [4.8, 4.85, 4.8]}, anon=anon)]
            s = run_gate(passes(records_of, blocks=4), family=family + extra)
            memory = "base|lab-olympics|memory/anon_kernel"
            out[name] = (memory in s["pvalues"], any("memory/anon_kernel" in b for b in s["blocking"]),
                         any("no evidence from the candidate" in e for e in s["errors"]),
                         "unsupported" in s["not_compared"].get(memory, ""))
        self.assertEqual(out, {
            "complete": (True, False, False, False),
            "absent": (False, True, False, False),
            "partial": (False, True, False, False),
            "unsupported by the baseline": (False, False, False, True),
            "declared, never measured": (True, False, True, False),
        })


@patch.object(gate_module, "harness_tables", LOCAL_TABLES, create=True)  # fake harnesses: this tree's metadata
class Parts(unittest.TestCase):
    def test_plan_never_lowers_a_cap(self):
        catalog = [{"name": "small", "cap_gb": 4}, {"name": "bsbm-bi-100m", "cap_gb": 28},
                   {"name": "huge", "cap_gb": 60}]
        run, not_run, elsewhere = gate_module.plan(catalog, 24)
        self.assertEqual(run, ["small"])
        self.assertIn("its cap is 28 GB", not_run["bsbm-bi-100m"])
        run, not_run, elsewhere = gate_module.plan(catalog, 24, big_gb=28)
        self.assertEqual((run, sorted(not_run)), (["small"], ["huge"]))
        self.assertIn("timed in the big part", elsewhere["bsbm-bi-100m"])  # a part, never a host's name
        run, not_run, elsewhere = gate_module.plan(catalog, 28, min_gb=24)  # the big host's share
        self.assertEqual(run, ["bsbm-bi-100m"])

    def test_guards_are_read_from_performance_md_and_must_each_pass(self):
        names = gate_module.guard_names((ROOT / "docs/design/performance.md").read_text(encoding="utf-8"))
        self.assertIn("ordered_dedup_uses_any_complete_sort_order_without_gathering", names)
        log = ("test a::ordered_dedup_uses_any_complete_sort_order_without_gathering ... ok\n"
               "test cycles_are_counted_without_their_solutions ... ignored\n")
        errors, _ = gate_module.guards_check(["ordered_dedup_uses_any_complete_sort_order_without_gathering",
                                              "cycles_are_counted_without_their_solutions", "a_missing_guard_name"], log)
        self.assertEqual(len(errors), 2)
        self.assertIn("ignored", errors[0])
        self.assertIn("no test of that name ran", errors[1])

    def test_w3c_counts_are_required_per_suite(self):
        with tempfile.TemporaryDirectory() as tmp:
            logs = Path(tmp)
            (logs / "w3c_owl2_rl.log").write_text(
                "W3C OWL 2 RL test cases (RDF-based semantics): 86 passed, 0 failed (0 expected), 3 skipped\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s\n")
            (logs / "w3c_shacl.log").write_text("W3C SHACL Core: 98 of 98 pass\n")
            (logs / "w3c_sparql11.log").write_text(
                "W3C SPARQL 1.1 on engine v2: passed / failed / skipped (failures shared with the reference)\n"
                "  QueryEvaluation: 239 / 0 / 0 (0)\n  total: 505 / 0 / 0 (0)\n")
            (logs / "tableau-w3c.tsv").write_text("a\tConsistencyTest\tAL\tpass\t0\n" * 410 +
                                                  "b\tInconsistencyTest\tAL\tdisputed\t0\n")
            # Each suite's counts from its own kit's log or table (the gate's declared kits).
            _, kits, bad = gate_module.load_w3c_expected(
                (ROOT / "benches/fast/w3c-expected.toml").read_text(encoding="utf-8"))
            self.assertEqual(bad, [])
            counts = gate_module.kit_counts(logs, kits)
            expected = {"OWL 2 RL": {"passed": 86, "skipped": 3}, "SHACL Core": {"passed": 98},
                        "SPARQL 1.1": {"passed": 505}, "OWL 2 DL": {"passed": 410, "disputed": 1},
                        "SHACL-SPARQL": {"passed": 22}}
            errors = gate_module.w3c_check(counts, expected)
            self.assertEqual(errors, ["SHACL-SPARQL: no counts (its kit didn't run, or its data was missing)"])
            counts["OWL 2 RL"]["skipped"] = 89
            self.assertIn("OWL 2 RL: 89 skipped, at most 3 known", gate_module.w3c_check(counts, expected))

    def test_every_runners_summary_lines_are_counted(self):
        """Each W3C runner's own summary lines, as they print them, give its suite's counts; per-manifest
        lines are summed under the suite, and a runner's listed failures are `known`, apart from `failed`."""
        log = "\n".join([
            "W3C OWL 2 QL test cases (Direct Semantics): 120 passed, 9 failed (9 expected), 4 skipped; 30 conclusions "
            "asked as queries, 2 through anonymous individuals",
            "W3C OWL 2 QL test cases (Direct Semantics), assessment Off: 53 passed, 7 failed (7 expected), 2 skipped",
            "W3C OWL 2 QL test cases (Direct Semantics), assessment On: 55 passed, 5 failed (5 expected), 2 skipped",
            "W3C RDF syntax suites: passed / failed",
            "  untested http://x/y: the test type rdft:X is not run by this runner",
            "  rdf11/rdf-turtle: 290 / 1",
            "  rdf11/rdf-xml: 160 / 0",
            "  rdf12/rdf-turtle/syntax: 80 / 0",
            "W3C JSON-LD 1.1 suites: passed / failed / not run",
            "  toRdf-manifest.jsonld: 400 / 0 / 50",
            "  expand-manifest.jsonld: 350 / 0 / 20",
            "W3C RDFC-1.0: 82 of 82 passed",
            "W3C N3 parser suites: passed / failed (expected failures)",
            "  manifest-parser.ttl: 300 / 1 (1)",
            "  manifest-extended.ttl: 200 / 0 (0)",
            "N3 reasoner tests: 90 in scope, 90 passed; 30 out of scope:",
            "   12  builtins not supported",
            "sparql10 PositiveQuery: 300/300",
            "sparql11 NegativeUpdate: 40/41",
            "400 ontologies of species DL checked",
            "280 test cases compared",
            "75 ontologies in both syntaxes compared, 900 axioms",
        ])
        counts = gate_module.log_counts(log)
        self.assertEqual(counts["OWL 2 QL"], {"passed": 120, "failed": 0, "known": 9, "skipped": 4})
        self.assertEqual(counts["OWL 2 QL (Off)"], {"passed": 53, "failed": 0, "known": 7, "skipped": 2})
        self.assertEqual(counts["OWL 2 QL (On)"], {"passed": 55, "failed": 0, "known": 5, "skipped": 2})
        self.assertEqual(counts["RDF 1.1 syntax"], {"passed": 450, "known": 1, "groups": 2})
        self.assertEqual(counts["RDF 1.2 syntax"], {"passed": 80, "known": 0, "groups": 1})
        self.assertEqual(counts["JSON-LD 1.1"], {"passed": 750, "failed": 0, "skipped": 70, "groups": 2})
        self.assertEqual(counts["RDFC-1.0"], {"passed": 82, "failed": 0})
        self.assertEqual(counts["N3 parser"], {"passed": 500, "failed": 0, "known": 1, "groups": 2})
        self.assertEqual(counts["N3 reasoner"], {"passed": 90, "failed": 0, "skipped": 30})
        self.assertEqual(counts["SPARQL syntax"], {"passed": 340, "known": 1, "groups": 2})
        self.assertEqual(counts["OWL 2 RDF/XML round trip"], {"checked": 400})
        self.assertEqual(counts["OWL 2 profiles"], {"checked": 280})
        self.assertEqual(counts["OWL 2 functional syntax"], {"checked": 75})
        # A per-manifest line counts only under its runner's own heading.
        self.assertNotIn("RDF 1.1 syntax", gate_module.log_counts("  rdf11/rdf-turtle: 290 / 1\n"))

    def test_a_summary_the_gate_cannot_trust_fails_its_suite(self):
        """Run serially, libtest puts `test NAME ... ` before a test's first line: still counted. A manifest
        reported twice, or a part larger than its whole, makes the suite unreadable, which fails it, so a
        duplicate can't make up for a missing line and a negative count can't cancel a failure."""
        serial = gate_module.log_counts("running 1 test\ntest w3c_rdfc10_suite ... W3C RDFC-1.0: 86 of 86 passed\nok\n")
        self.assertEqual(serial["RDFC-1.0"], {"passed": 86, "failed": 0})
        twice = gate_module.log_counts("W3C JSON-LD 1.1 suites: passed / failed / not run\n"
                                       "  toRdf-manifest.jsonld: 455 / 0 / 12\n  toRdf-manifest.jsonld: 455 / 0 / 12\n")
        self.assertEqual(twice["JSON-LD 1.1"], {"unreadable": "toRdf-manifest.jsonld reported twice"})
        for log, suite in (("W3C RDFC-1.0: 86 of 85 passed\n", "RDFC-1.0"),
                           ("W3C N3 parser suites: passed / failed (expected failures)\n"
                            "  manifest-parser.ttl: 300 / 1 (1)\n  manifest-extended.ttl: 200 / 1 (2)\n", "N3 parser"),
                           ("sparql11 PositiveQuery: 12/11\n", "SPARQL syntax")):
            counts = gate_module.log_counts(log)
            self.assertIn("unreadable", counts[suite], log)
            self.assertEqual(gate_module.w3c_check(counts, {suite: {"passed": 1}}),
                             [f"{suite}: its summary can't be read ({counts[suite]['unreadable']})"])
        # A kit declared without a suite would pass on its exit code alone.
        _, _, bad = gate_module.load_w3c_expected('[kit."a:b"]\nsuites = []\n')
        self.assertIn("at least one", " ".join(bad))

    def test_listed_failures_are_counted_exactly_and_checks_at_least(self):
        """A list that grows or shrinks fails until w3c-expected.toml states the new count; a runner that
        counts what it checked must check at least its stated number."""
        expected = {"OWL 2 QL": {"passed": 120, "known": 9}, "OWL 2 profiles": {"checked": 280}}
        counts = {"OWL 2 QL": {"passed": 120, "failed": 0, "known": 9}, "OWL 2 profiles": {"checked": 280}}
        self.assertEqual(gate_module.w3c_check(counts, expected), [])
        for known in (7, 11):
            counts["OWL 2 QL"]["known"] = known
            self.assertEqual(gate_module.w3c_check(counts, expected), [
                f"OWL 2 QL: {known} listed failures, 9 stated (w3c-expected.toml changes with the list)"])
        counts["OWL 2 QL"]["known"] = 9
        counts["OWL 2 profiles"]["checked"] = 279
        self.assertEqual(gate_module.w3c_check(counts, expected),
                         ["OWL 2 profiles: 279 checked, at least 280 required"])
        # A suite that states neither a pass nor a check count above 0 is refused when the file is read:
        # `0 of 0 passed` would meet it.
        for counts in ("skipped = 1", "passed = 0", "checked = 0"):
            _, _, bad = gate_module.load_w3c_expected(f'[kit."a:b"]\nsuites = ["S"]\n[suite."S"]\n{counts}\n')
            self.assertEqual(bad, ["S: no passed or checked count above 0"], counts)

    def test_a_summary_is_read_whole_and_every_manifest_is_reported(self):
        """Each summary pattern takes the whole line (a trailing `0bad` is no count), a suite reported per
        manifest is held to its stated number of manifests, and GeoSPARQL's parts add up to its whole."""
        garbled = gate_module.log_counts("W3C SPARQL 1.1 on engine v2: passed / failed / skipped\n"
                                         "  total: 531 / 0 / 0bad (0)\n")
        self.assertNotIn("SPARQL 1.1", garbled)
        # Round 3's witnesses: a QL summary with a tail of its own, and a libtest footer cut short.
        ql = "W3C OWL 2 QL test cases (Direct Semantics): 51 passed, 9 failed (9 expected), 2 skipped"
        self.assertIn("OWL 2 QL", gate_module.log_counts(ql + "\n"))
        self.assertNotIn("OWL 2 QL", gate_module.log_counts(ql + "; garbage\n"))
        footer = "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.25s"
        self.assertEqual(gate_module.log_counts(footer + "\n")["test results"], {"passed": 0, "failed": 1})
        self.assertNotIn("test results", gate_module.log_counts("test result: ok. 0 passed; 0 failed;\n"))
        self.assertNotIn("test results", gate_module.log_counts(footer.removesuffix("s") + "\n"))
        one_missing = gate_module.log_counts("W3C JSON-LD 1.1 suites: passed / failed / not run\n"
                                             "  toRdf-manifest.jsonld: 900 / 0 / 12\n"
                                             "  expand-manifest.jsonld: 376 / 0 / 9\n")
        self.assertEqual(gate_module.w3c_check(one_missing, {"JSON-LD 1.1": {"passed": 884, "groups": 3,
                                                                             "skipped": 22}}),
                         ["JSON-LD 1.1: 2 manifests reported, 3 stated"])
        geo = gate_module.log_counts("GeoSPARQL compliance benchmark: 194 of 193 queries match the reference, "
                                     "18 don't (18 disputed)\n")
        self.assertIn("unreadable", geo["GeoSPARQL"])

    def test_the_jobs_run_the_whole_gate_in_blocks_asking_by_capability_one_set(self):
        """The gate asks by capability, never a host, and goes as one set.
        Each timed part builds every side where it times them (its own first step: no binaries
        staged between hosts, which WSL hosts refuse), holding that host alone from there."""
        found = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, None)
        timed, checks = found["rg-test-timed"], found["rg-test-checks"]
        self.assertEqual((timed["kind"], timed["class"]), ("owlrs.timed", "exclusive"))
        for job in found.values():
            self.assertNotIn("hosts", job["requires"], job["id"])
            self.assertNotIn("after", job, job["id"])
        self.assertEqual((timed["requires"]["roles"], timed["requires"]["os"]), (["measure", "build"], "linux"))
        self.assertEqual(checks["requires"]["roles"], ["test"])
        # The first step builds every side and prepares the data; no step is untimed, so a part starts
        # only where it can time and keeps that host (planner held_between_steps).
        self.assertNotIn("untimed_steps", timed)
        self.assertIn("release-gate.sh build", timed["steps"][0][2])
        self.assertIn("release-gate.sh prepare", timed["steps"][0][2])
        self.assertEqual(timed["steps"][0][4], "c" * 40)  # the harness, then the revisions
        self.assertEqual([s[2] for s in timed["steps"][1:]], ["block"] * 3 + ["report", "clean"])
        # No step asks less memory than the blocks: placed by a smaller ask, the builds could land on
        # a host the blocks don't fit, whose hold then ends without them.
        for job in (timed, found["rg-test-big"]):
            asks = [n.get("ram_gb", job["requires"]["ram_gb"]) for n in job.get("step_needs", [])]
            self.assertTrue(all(a >= job["requires"]["ram_gb"] for a in asks), job["id"])
        import tomllib
        whole = tomllib.loads(gate_module.toml_set({"id": "rg-test", "fail": "continue"}, list(found.values())))
        self.assertEqual((whole["set"]["id"], [j["id"] for j in whole["job"]]), ("rg-test", list(found)))
        self.assertEqual(whole["job"][0]["steps"], timed["steps"])
        self.assertNotIn("_plan", whole["job"][0])  # the planner's own figures stay out of the job
        blocks_ = [s for s in timed["steps"] if s[2] == "block"]
        self.assertEqual([s[3] for s in blocks_], ["1", "2", "3"])  # 2 asked: one whole square of three sides
        self.assertEqual(blocks_[0][2:], ["block", "1", "c" * 40, "1", "-", f"base={gate_module.BASE}",
                                          f"main={gate_module.MAIN}", f"cand={'c' * 40}"])
        self.assertEqual(timed["env"]["GATE_MIN_BLOCKS"], "3")
        for job in found.values():
            self.assertNotIn("priority", job)
            self.assertEqual(job["priority_class"], "merge-gate")
        import tomllib
        self.assertEqual(tomllib.loads(gate_module.toml_job(timed))["steps"], timed["steps"])

    def test_every_timed_job_reads_the_private_overlay_on_its_host(self):
        """The lead's decision of 21 Nov 2026 (the fleet stages one git input, the checkout): a timed
        job carries the private overlay's hosts.toml and commit in its environment, written where the
        overlay is, and its inputs are as they were, so its checkout is exactly the harness's tree.
        A writer without the overlay stops: its jobs would run without their hosts (no CPU pinning,
        no cold-cache command, every configuration "-")."""
        found = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "lab-olympics", big_gb=None)
        timed = [job for job in found.values() if job["kind"] == "owlrs.timed"]
        self.assertEqual([j["id"] for j in timed], ["rg-test-timed"])
        for job in timed:
            self.assertEqual((job["env"]["NRESE_BENCH_HOSTS"], job["env"]["NRESE_BENCH_OVERLAY_REV"]),
                             (isolation.OVERLAY_HOSTS, OVERLAY_HEAD), job["id"])
            self.assertEqual([(i["name"], i["source"].get("rev")) for i in job["inputs"]], [("checkout", "c" * 40)],
                             "the harness's commit, alone: no input of the overlay's")
        with patch.dict(os.environ, {"NRESE_BENCH_PRIVATE": "", "BENCH_INPUTS_GIT": str(ROOT / "no-such-inputs")}), \
                self.assertRaises(SystemExit) as stopped:
            gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "lab-olympics")
        self.assertIn("private bench overlay", str(stopped.exception))

    def test_on_its_host_a_report_judges_by_the_floor_its_writer_had(self):
        """The lead's decision of 21 Nov 2026: a host's A-A' noise floor travels with the job as its
        hosts do. `release_gate.py report` on the timed host, with only the job's environment, judges
        by the floor the overlay folder gives on the writing machine; without it the host found none,
        and its verdict fell silently back to the round's own spread."""
        def report_floor(root: Path) -> str | None:
            """The floor `report` judged a round on timed-host by (its source), None for none."""
            directory = root / "passes"
            directory.mkdir(exist_ok=True)
            for p in passes():
                (directory / p["path"]).write_text(json.dumps(p["report"]), encoding="utf-8")
            argv = ["release_gate.py", "report", "--passes", str(directory), "--candidate", "cand",
                    *[a for s in SIDES for a in ("--side", f"{s}={REVS[s]}")], "--require", "base,main",
                    "--harness-revision", HARNESS, "--min-blocks", "2", "--context", "host=timed-host",
                    "--json", str(root / "release-gate.json")]
            with patch.object(sys, "argv", argv), \
                    contextlib.redirect_stdout(io.TextIOWrapper(io.BytesIO(), encoding="utf-8")):
                gate_module.main()
            return json.loads((root / "release-gate.json").read_text(encoding="utf-8"))["policy"]["floor"]

        with tempfile.TemporaryDirectory() as tmp:
            inputs = Path(tmp) / "inputs"
            (inputs / "overlay" / "noise-floor").mkdir(parents=True)
            (inputs / "overlay" / "noise-floor" / "timed-host.toml").write_text(gate_module.write_floor(
                {"host": "timed-host", "blocks": 8, "cases": {"lab-olympics": {"time/q06": 0.04}}}, "aa-fixture"),
                encoding="utf-8", newline="\n")
            isolation.overlay_repo(inputs)
            folder = {"NRESE_BENCH_PRIVATE": (inputs / "overlay").as_posix()}
            with patch.dict(os.environ, folder):
                here = report_floor(Path(tmp))
                job = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "lab-olympics",
                                       big_gb=None)["rg-test-timed"]
            carried = {k: v for k, v in job["env"].items() if k.startswith("NRESE_BENCH_")}
            with patch.dict(os.environ, {**folder, "NRESE_BENCH_PRIVATE": "", **carried}):  # the host: no folder
                there = report_floor(Path(tmp))
            self.assertEqual(there, "timed-host.toml: aa-fixture, 8 blocks")
            self.assertEqual(here, there)
            with patch.dict(os.environ, {**folder, **carried}), self.assertRaises(ValueError):  # two overlays
                gate_module.host_floor("timed-host")

    def test_the_big_cases_run_on_a_linux_host_never_native_windows(self):
        """Round 8: the big job went to the development machine, native Windows, with the build's ELF binaries. It
        asks for Linux and the memory of its cases, and builds its own binaries there."""
        found = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, None)
        big = found["rg-test-big"]
        self.assertEqual((big["requires"]["os"], big["requires"]["ram_gb"]), ("linux", 32))
        self.assertIn("release-gate.sh build", big["steps"][0][2])
        self.assertNotIn("untimed_steps", big)
        # Its own gate directory: on the timed part's host it would overwrite that part's plan.
        self.assertNotEqual(big["env"]["GATE_NAME"], found["rg-test-timed"]["env"]["GATE_NAME"])
        self.assertFalse([i for i in big["inputs"] if "artifact" in i["source"]])
        self.assertEqual(big["env"]["GATE_MIN_GB"], "24")
        # The private input repository is a git input of a part whose cases read a WatDiv query set,
        # and of no other (decided on 2 Nov 2026).
        with tempfile.TemporaryDirectory() as repo:
            run = lambda *a: __import__("subprocess").run(["git", "-C", repo, *a], capture_output=True,  # noqa: E731
                                                          text=True, check=True)
            run("init", "-q")
            run("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "inputs")
            head = run("rev-parse", "HEAD").stdout.strip()
            with patch.dict(os.environ, {"BENCH_INPUTS_GIT": repo}):
                watdiv = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "watdiv-10m", checks=False)
                other = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "lab-olympics", checks=False)
        self.assertIn({"name": "BENCH_INPUTS", "source": {"git": Path(repo).as_posix(), "rev": head}},
                      watdiv["rg-test-timed"]["inputs"])
        self.assertNotIn("BENCH_INPUTS", [i["name"] for i in other["rg-test-timed"]["inputs"]])
        # Only the first git input is checked out: the job is told the commit to take the sets from.
        self.assertEqual(watdiv["rg-test-timed"]["env"]["BENCH_INPUTS_REV"], head)
        self.assertNotIn("BENCH_INPUTS_REV", other["rg-test-timed"]["env"])
        # Gate directories: two requests at one candidate, and the timed part and
        # the checks, all named gate-v2-CAND8, one mutable gate directory on a shared host. Each
        # request's each part has its own; the same request gives the same names (its resume).
        with patch.dict(os.environ, {"BENCH_INPUTS_GIT": str(ROOT / "no-such-inputs")}):
            first = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "review-first", 3, "lab-olympics")
            second = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "review-second", 3, "kernel-intersect")
            again = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "review-first", 3, "lab-olympics")
        names = [job["env"]["GATE_NAME"] for job in [*first.values(), *second.values()]]
        self.assertEqual(len(names), len(set(names)), names)
        self.assertEqual([j["env"]["GATE_NAME"] for j in first.values()], [j["env"]["GATE_NAME"] for j in again.values()])
        # A selection with no case above the timed part's memory has no big part.
        small = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, "lab-olympics")
        self.assertEqual(sorted(small), ["rg-test-checks", "rg-test-timed"])
        # And the step itself: on another system than Linux, unpack refuses.
        import shutil
        import subprocess
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("no bash")
        with tempfile.TemporaryDirectory() as tmp:
            shim = Path(tmp) / "shim"
            shim.mkdir()
            (shim / "uname").write_text("#!/bin/sh\necho MINGW64_NT-10.0\n", encoding="utf-8", newline="\n")
            (shim / "uname").chmod(0o755)
            env = {**__import__("os").environ, "NRESE_GATE_DIR": f"{tmp}/gate", "GATE_BIN": f"{tmp}/bin",
                   "FLEET_OUT": f"{tmp}/out", "FLEET_INPUT_BINARIES": tmp}
            env["PATH"] = str(shim) + __import__("os").pathsep + env["PATH"]
            done = subprocess.run([bash, "-c", f'PATH="$(cygpath -u "{shim}" 2>/dev/null || echo "{shim}"):$PATH" '
                                   f'exec bash scripts/release-gate.sh unpack'], cwd=ROOT, env=env,
                                  capture_output=True, text=True, encoding="utf-8")
            # The gate's own checkout (of this checkout's commit), if it made one, is under tmp.
            left = remove_checkouts_under(tmp)
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)
        self.assertIn("is not Linux", done.stdout)
        self.assertEqual(left, [], "a checkout this test made stayed registered")

    def test_a_block_of_two_sides_is_complete_with_its_four_reports(self):
        """20 Oct 2026: release-gate.sh block counted six reports a block whatever the sides, so an
        A-B-B-A of two (the agents' confirmation rounds) never completed."""
        import shutil
        import subprocess
        # Every python3 call the gate makes goes to this test's own interpreter: a gate host's is
        # 3.11 or later (tomllib), a machine running the suite may have an older python3.
        bash, python = shutil.which("bash"), sys.executable
        if bash is None:
            self.skipTest("no bash")
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp).as_posix()
            # fast.py block as it numbers its reports (2 per side a block); every other python3 call the real one.
            shim = Path(tmp) / "shim"
            shim.mkdir()
            (shim / "python3").write_text(f"""#!/usr/bin/env bash
case " $* " in
  *" benches/fast/fast.py block "*)
    n=0; out=; sides=()
    while [ $# -gt 0 ]; do case $1 in --block) n=$2 ;; --out) out=$2 ;; --side) sides+=("${{2%%:*}}") ;; esac; shift; done
    per=$(( 2 * ${{#sides[@]}} ))
    for k in $(seq 1 $per); do echo '{{"finished_ns": 1}}' > "$out/pass-$(( per * (n - 1) + k ))-x$k.json"; done
    echo '{{"verdict": "unwatched", "why": "GATE_QUIET=0"}}' > "$out/quiet-block-$n.json" ;;  # as fast.py's watch
  *) exec "{Path(python).as_posix()}" "$@" ;;
esac
""", encoding="utf-8", newline="\n")
            (shim / "python3").chmod(0o755)
            setup = f'''
. scripts/lib/gate-publish.sh
GATE={t}/gate GATE_BIN={t}/bin
b=$GATE_BIN/bin-test; mkdir -p "$b/release" "$GATE" {t}/out
echo tool > "$b/release/tool"; echo {head} > "$b/REVISION"; echo timing=watchdog > "$b/CAPABILITIES"
(cd "$b" && sha256sum release/tool > SHA256SUMS)
point {head} "$b"
echo '{{"run": ["lab-olympics"]}}' > "$GATE/plan.json"
'''
            env = {**os.environ, "NRESE_GATE_DIR": f"{t}/gate", "GATE_BIN": f"{t}/bin", "FLEET_OUT": f"{t}/out",
                   "GATE_QUIET": "0"}
            subprocess.run([bash, "-c", setup], cwd=ROOT, env=env, check=True, capture_output=True)
            done = subprocess.run([bash, "-c", f'PATH="$(cygpath -u "{shim}" 2>/dev/null || echo "{shim}"):$PATH" '
                                   f'exec bash scripts/release-gate.sh block 2 {head} 1 - base={head} main={head} '
                                   f'cand={head}'],
                                  cwd=ROOT, env=env, capture_output=True, text=True, encoding="utf-8")
            # An A-B-B-A's A' (benches/suite/abba.py) is A's build by design: timed, never skipped.
            aa = subprocess.run([bash, "-c", f'PATH="$(cygpath -u "{shim}" 2>/dev/null || echo "{shim}"):$PATH" '
                                 f'exec bash scripts/release-gate.sh block 3 {head} 1 - a={head} a2={head} b={head}'],
                                cwd=ROOT, env=env, capture_output=True, text=True, encoding="utf-8")
            reports = len(list(Path(tmp).glob("out/passes/pass-*.json"))) - 4  # block 2's: base and cand
            left = remove_checkouts_under(tmp)  # the harness's checkout, by its path alone
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(left, [], "a checkout this test made stayed registered")
        self.assertIn("block 2: done", done.stdout)
        self.assertIn("main is the same build as another side", done.stdout)  # timed once, as base
        self.assertEqual((aa.returncode, reports), (0, 6), aa.stdout + aa.stderr)  # a, a2, b: twice each
        self.assertNotIn("same build", aa.stdout)

    def test_prepare_refuses_an_input_that_isnt_its_freeze(self):
        """#50's D6 harness (IB0556-0730): prepare linked an input whose hash
        isn't its freeze (benches/datasets.toml) into the data view, recorded "NOT the freeze" and
        went on, and the passes read it. Witness: copies-17's update script altered."""
        import shutil
        import subprocess
        bash, python = shutil.which("bash"), shutil.which("python3")
        if bash is None or python is None:
            self.skipTest("no bash or python3")
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp).as_posix()
            try:
                (Path(tmp) / "link").symlink_to(tmp)
            except OSError:
                self.skipTest("the data view is symlinks: the gate prepares on a Linux host")
            # The plan runs copies-17 alone; fast.py prepare leaves a mark; every other python3 call the real one.
            shim = Path(tmp) / "shim"
            shim.mkdir()
            (shim / "python3").write_text(f"""#!/usr/bin/env bash
case " $* " in
  *" benches/fast/release_gate.py plan "*) echo '{{"run": ["support-copies-17"], "not_run": [], "elsewhere": []}}' ;;
  *" benches/fast/fast.py prepare "*) touch "{t}/prepared" ;;
  *) exec "{Path(python).as_posix()}" "$@" ;;
esac
""", encoding="utf-8", newline="\n")
            (shim / "python3").chmod(0o755)
            inputs = Path(tmp) / "inputs" / "support-stress"
            inputs.mkdir(parents=True)
            # Each at its pinned size, its bytes altered: the data step takes them as there, and the
            # view's freeze check is what must refuse them (7 Nov 2026: at another size, a file a job
            # can make is made instead, and that path has its own test).
            pinned = {d["file"]: d["bytes"] for d in __import__("tomllib").loads(
                (ROOT / "benches/datasets.toml").read_text(encoding="utf-8"))["dataset"]}
            altered = b"INSERT DATA { <http://example.org/s> a <http://example.org/Absent> }\n"
            for name in ("copies-17.nq", "copies-17.nq.reader", "copies-17.nq.commits.ru"):
                size = pinned[f"support-stress/{name}"]
                (inputs / name).write_bytes((altered * (size // len(altered) + 1))[:size])
            view = Path(tmp) / "gate" / "data" / "support-stress"
            view.mkdir(parents=True)
            (view / "copies-17.nq.commits.ru").symlink_to(inputs / "copies-17.nq.commits.ru")  # an earlier view's
            setup = f'''
. scripts/lib/gate-publish.sh
GATE={t}/gate GATE_BIN={t}/bin
b=$GATE_BIN/bin-test; mkdir -p "$b/release" {t}/out
echo tool > "$b/release/tool"; echo {head} > "$b/REVISION"; echo timing=watchdog > "$b/CAPABILITIES"
(cd "$b" && sha256sum release/tool > SHA256SUMS)
point {head} "$b"
'''
            env = {**os.environ, "NRESE_GATE_DIR": f"{t}/gate", "GATE_BIN": f"{t}/bin", "FLEET_OUT": f"{t}/out",
                   "BENCH_GENERAL_DATA": (Path(tmp) / "inputs").as_posix(), "SPARQL_DATA": f"{t}/sparql",
                   "NRESE_FAST_SHARED": f"{t}/shared"}
            subprocess.run([bash, "-c", setup], cwd=ROOT, env=env, check=True, capture_output=True)
            done = subprocess.run([bash, "-c", f'PATH="$(cygpath -u "{shim}" 2>/dev/null || echo "{shim}"):$PATH" '
                                   f'exec bash scripts/release-gate.sh prepare {head}'],
                                  cwd=ROOT, env=env, capture_output=True, text=True, encoding="utf-8")
            linked = sorted(p.name for p in view.iterdir())
            prepared = (Path(tmp) / "prepared").exists()
            # The harness's checkout this run made, removed by its path alone: never a `prune`, which
            # takes any registration whose directory this process space can't see, another space's
            # live checkout among them (release-gate.sh's drop_checkout; PR #64).
            left = remove_checkouts_under(tmp)
        self.assertNotEqual(done.returncode, 0, f"SPEC frozen inputs: prepare went on\n{done.stdout}{done.stderr}")
        self.assertIn("NOT the freeze support-stress/copies-17.nq.commits.ru", done.stdout + done.stderr)
        self.assertEqual((linked, prepared), ([], False),
                         "SPEC frozen inputs: no input that isn't its freeze in the view, and no data prepared")
        self.assertEqual(left, [], "the harness checkout this test made stayed registered")

    def test_a_main_that_is_the_base_is_timed_once_and_declared_once(self):
        """The jobs require a main, so a confirmation passes the base
        twice and every block timed it twice. The gate takes the base's runs for it, and its
        hypotheses aren't declared beside the base's."""
        sides = {"cand": REVS["cand"], "base": REVS["base"], "main": REVS["base"]}
        ps = passes(sides=("base", "cand"))
        for p in ps:
            if p["side"] == "base":
                for key in ("binaries", "binaries_finished"):
                    p["report"][key]["revision"] = REVS["base"]
        family = [f"{s}|lab-olympics|time/{q}" for s in ("base", "main") for q in ("q01", "q06")]
        s = gate_module.gate(ps, sides, "cand", ["base", "main"], HARNESS, context=CONTEXT, family=family)
        self.assertEqual((s["errors"], s["aliases"], sorted(s["family"])),
                         ([], {"main": "base"}, sorted(h for h in family if h.startswith("base|"))))
        self.assertTrue(s["passed"])
        self.assertIn("main is base's build", gate_module.render(s))

    def test_a_job_s_checkout_holds_the_candidate_and_the_harness_or_there_is_no_job(self):
        """Keepers, 20 Oct 2026: a confirmation's candidate rebased onto the harness was built in a
        checkout at the harness, which doesn't contain it, and the build failed with exit 2."""
        import subprocess
        with tempfile.TemporaryDirectory() as tmp:
            git = lambda *a: subprocess.run(["git", "-C", tmp, *a], capture_output=True, text=True,  # noqa: E731
                                            check=True).stdout.strip()
            git("init", "-q")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base")
            root = git("rev-parse", "HEAD")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "harness")
            harness = git("rev-parse", "HEAD")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "rebased candidate")
            rebased = git("rev-parse", "HEAD")
            git("checkout", "-q", "-b", "elsewhere", root)
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "diverged")
            diverged = git("rev-parse", "HEAD")

            def checkout_of(candidate):
                found = gate_module.jobs(candidate, harness, tmp, "rg-test", 2, None, base=root, main=root,
                                         checks=False, big_gb=None)
                return found["rg-test-timed"]["inputs"][0]["source"]["rev"]
            self.assertEqual((checkout_of(rebased), checkout_of(root)), (rebased, harness))
            # A side the checkout's history doesn't hold is a git input of its own;
            # one it holds isn't. The bench-inputs repository is the job's input where it exists and
            # a case reads a WatDiv set (the full catalogue does), absent otherwise (the test found this PC's repository and failed elsewhere's
            # contract).
            for inputs_repo, extra in ((str(Path(tmp) / "no-such-inputs"), []), (tmp, ["BENCH_INPUTS"])):
                with patch.dict(os.environ, {"BENCH_INPUTS_GIT": inputs_repo}):
                    found = gate_module.jobs(rebased, harness, tmp, "rg-test", 2, None, base=diverged, main=root,
                                             checks=False, big_gb=None)
                names = [i["name"] for i in found["rg-test-timed"]["inputs"]]
                self.assertEqual(names, ["checkout", f"side-{diverged[:8]}", *extra])
            with self.assertRaises(SystemExit) as refused:
                checkout_of(diverged)
            self.assertIn("contains the other", str(refused.exception))

    def test_a_cached_build_counts_only_with_its_whole_identity(self):
        """Round 8: binaries from before counted by revision alone, whatever toolchain, flags or
        linker made them."""
        import shutil
        import subprocess
        bash = shutil.which("bash")
        if bash is None or shutil.which("rustc") is None:
            self.skipTest("no bash or rustc")
        script = r'''
. scripts/lib/gate-publish.sh
GATE_BIN=$1 GATE=$1/gate-x
a=$(identity_dir HEAD 1)
[ "$a" = "$(identity_dir HEAD 1)" ] && echo same
[ "$a" != "$(RUSTFLAGS="-C opt-level=2" identity_dir HEAD 1)" ] && echo flags
[ "$a" != "$(identity_dir HEAD 2)" ] && echo layout
d=$1/build; mkdir -p "$d/release"
printf "x Linker: LLD 22.1.8 y" > "$d/release/tool"; lld_of "$d"
printf "no linker" > "$d/release/other"; lld_of "$d" 2>/dev/null || echo not-lld
'''
        with tempfile.TemporaryDirectory() as tmp:
            done = subprocess.run([bash, "-c", script, "-", Path(tmp).as_posix()], cwd=ROOT,
                                  capture_output=True, text=True, encoding="utf-8")
        self.assertEqual(done.stdout.split(), ["same", "flags", "layout", "LLD", "22.1.8", "not-lld"],
                         done.stderr[-500:])

    def test_the_command_line_plans_the_family_and_splits_into_blocks(self):
        import subprocess
        script = ROOT / "benches/fast/release_gate.py"
        done = subprocess.run([sys.executable, "-B", str(script), "plan", "--max-gb", "24"], capture_output=True,
                              text=True, encoding="utf-8")
        self.assertEqual(done.returncode, 0, done.stderr[-500:])
        plan = json.loads(done.stdout)
        self.assertTrue(plan["run"] and plan["family"])
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "plan.json").write_text(done.stdout, encoding="utf-8")
            (Path(tmp) / "measure.toml").write_text(f'[case.{plan["run"][0]}]\nblocks = 3\n', encoding="utf-8")
            done = subprocess.run([sys.executable, "-B", str(script), "blocks", "--plan", str(Path(tmp) / "plan.json"),
                                   "--measure", str(Path(tmp) / "measure.toml"), "--square", "1", "--out", tmp],
                                  capture_output=True, text=True, encoding="utf-8")
            self.assertEqual(done.returncode, 0, done.stderr[-500:])
            third = json.loads((Path(tmp) / "plan-block-3.json").read_text(encoding="utf-8"))
        self.assertEqual(third["run"], plan["run"][:1])

    def test_an_empty_case_selection_is_refused_never_every_case(self):
        from types import SimpleNamespace
        with self.assertRaises(SystemExit):
            fast.select([{"name": "a", "area": "query"}], SimpleNamespace(cases="", areas=None))

    def test_a_block_that_work_not_its_own_disturbed_is_noted_in_the_report(self):
        """COT-13 (20 Oct 2026): the watcher no longer stops work that isn't the job's own; it
        leaves it running and records it, and the report says which blocks it disturbed."""
        with tempfile.TemporaryDirectory() as tmp:
            for n, verdict in ((1, {"verdict": "quiet", "samples": 30, "unowned_share": 0.0}),
                               (2, {"verdict": "disturbed", "samples": 30, "unowned_share": 0.4,
                                    "not_resumed": ["pid 51"]})):
                (Path(tmp) / f"quiet-block-{n}.json").write_text(json.dumps(verdict), encoding="utf-8")
            verdicts, notes = gate_module.quiet_verdicts(Path(tmp))
        self.assertEqual(sorted(verdicts), [1, 2])
        self.assertEqual(len(notes), 2)
        self.assertTrue(notes[0].startswith("block 2: disturbed") and "40%" in notes[0], notes)
        self.assertIn("not resumed", notes[1])

    @unittest.skipUnless(sys.platform.startswith("linux"), "the watcher watches /proc (Linux)")
    def test_a_blocks_attempts_from_every_crash_point_one_repeat_at_most_a_verdict_before_acceptance(self):
        """A disturbed block is left out of the statistics, both
        sides, and repeated once; a disturbed repeat is accepted here, marked, and left out by the
        report (since 8 Dec 2026). The verdicts are fast.py block's (faked). A restart
        accepted a disturbed block, or ran a third attempt. One table over the states a crash leaves
        a block in: what the restarted step runs and keeps. git, the watcher and fast.py are faked
        (the watcher's --resume is the real one); no repository is touched."""
        import hashlib
        import shutil
        import subprocess
        bash, python = shutil.which("bash"), sys.executable  # as above: this test's own interpreter
        head = "a" * 40
        reports = [f"pass-{k}-x{k}.json" for k in range(1, 5)]
        complete = {r: '{"finished_ns": 1}' for r in reports}
        archived = {f"disturbed-{r[:-5]}-9.json": "{}" for r in reports}
        quiet, disturbed = '{"verdict": "quiet"}', '{"verdict": "disturbed"}'
        # case, the state file, files in passes, an earlier watcher's record, the verdicts of the
        # attempts it runs -> exit, attempts run, pass-*, disturbed-pass-*, final state, a report
        # note; and a fault: mv failing on paths that contain a text, or a directory where the
        # state is written (its temporary file) or renamed to
        faults = {
            "a state that can't be written: nothing run":
                (None, {}, None, ["quiet"], (2, 0, 0, 0, None, None), ("squat", "block-1.state.new")),
            "a state that can't be renamed: nothing run":
                (None, {}, None, ["quiet"], (2, 0, 0, 0, "squatted", None), ("squat", "block-1.state")),
            "an acceptance that can't be saved: not accepted":
                ("1:ran", {**complete, "quiet-block-1.json": quiet}, None, [], (2, 0, 4, 0, "1:ran", None),
                 ("squat", "block-1.state.new")),
            "an archival move that fails: no repeat":
                ("1:ran", {**complete, "quiet-block-1.json": disturbed}, None, ["quiet"], (2, 0, 4, 0, "1:archiving", None),
                 ("mv", "disturbed-pass")),
            # Spec (timing-guard review r1, S4): a harness whose fast.py doesn't watch its blocks would
            # time the whole block and then fail for want of a verdict: refused before anything runs.
            "a harness from before the timing guard: refused, nothing run":
                (None, {}, None, ["quiet"], (2, 0, 0, 0, None, None), ("old harness", "")),
            # Spec (r2, S4): the capability is quiet-watch.py's WATCH_VERSION, not a text in fast.py.
            "a harness whose fast.py names the watch only in a comment: refused, nothing run":
                (None, {}, None, ["quiet"], (2, 0, 0, 0, None, None), ("old harness", '# with watched("block")')),
            # Spec: a harness whose blocks don't check the host against its declaration (fast.py's
            # HOST_DECLARATION) would time a host in any state: refused before anything runs.
            "a harness from before the declared-host check: refused, nothing run":
                (None, {}, None, ["quiet"], (2, 0, 0, 0, None, None), ("unchecked harness", 'with watched("block") as watch:')),
        }
        rows = [
            ("fresh, quiet", None, {}, None, ["quiet"], (0, 1, 4, 0, "1:accepted", None)),
            ("fresh, disturbed then quiet", None, {}, None, ["disturbed", "quiet"],
             (0, 2, 4, 4, "2:accepted", "left out of the statistics")),
            ("fresh, disturbed twice: accepted, marked", None, {}, None, ["disturbed", "disturbed"],
             (0, 2, 4, 4, "2:accepted", "its repeat disturbed, left out")),
            ("a crash during attempt 1: resumed", "1:running", dict(list(complete.items())[:2]), None, ["quiet"],
             (0, 1, 4, 0, "1:accepted", None)),
            ("attempt 1 run, its verdict not recorded: run again", "1:ran", complete, None, ["quiet"],
             (0, 1, 4, 0, "1:accepted", None)),
            ("attempt 1 disturbed, a crash before archiving", "1:ran", {**complete, "quiet-block-1.json": disturbed},
             None, ["quiet"], (0, 1, 4, 4, "2:accepted", "left out of the statistics")),
            ("a crash midway through archiving", "1:archiving",
             {**dict(list(complete.items())[2:]), **dict(list(archived.items())[:2]), "quiet-block-1.json": disturbed},
             None, ["quiet"], (0, 1, 4, 4, "2:accepted", "left out of the statistics")),
            ("archived, a crash before the repeat", "2:start", archived, None, ["quiet"], (0, 1, 4, 4, "2:accepted", None)),
            ("a crash during the repeat: resumed, never a third", "2:running",
             {**archived, **dict(list(complete.items())[:1])}, None, ["disturbed"],
             (0, 1, 4, 4, "2:accepted", "its repeat disturbed, left out")),
            ("the repeat disturbed and recorded: kept, nothing run", "2:ran",
             {**archived, **complete, "quiet-block-1.json": disturbed}, None, [], (0, 0, 4, 4, "2:accepted", None)),
            ("accepted before: nothing run", "1:accepted", {**complete, "quiet-block-1.json": quiet}, None, [],
             (0, 0, 4, 0, "1:accepted", None)),
            ("complete and disturbed, no state, an earlier record unresolved: stopped", None,
             {**complete, "quiet-block-1.json": disturbed}, "pid 51\n", [], (2, 0, 4, 0, None, None)),
            ("a third attempt: never started", "3:start", {}, None, [], (2, 0, 0, 0, "3:start", None)),
        ]
        rows = [(*row, None) for row in rows] + [(case, *rest) for case, rest in faults.items()]
        for case, state, files, frozen, verdicts, expected, fault in rows:
            with self.subTest(case), tempfile.TemporaryDirectory() as tmp:
                t = Path(tmp).as_posix()
                shim = Path(tmp) / "shim"
                shim.mkdir()
                (Path(tmp) / "verdicts").write_text("".join(f"{v}\n" for v in verdicts), encoding="utf-8")
                # fast.py block writes the block's reports (each run counted) and, watching the block
                # itself, the next verdict beside them; quiet-watch.py's --resume is the real watcher's.
                (shim / "python3").write_text(f"""#!/usr/bin/env bash
case " $* " in
  *" benches/fast/fast.py block "*)
    echo run >> {t}/runs
    n=0; out=; sides=()
    while [ $# -gt 0 ]; do case $1 in --block) n=$2 ;; --out) out=$2 ;; --side) sides+=("${{2%%:*}}") ;; esac; shift; done
    per=$(( 2 * ${{#sides[@]}} ))
    for k in $(seq 1 $per); do echo '{{"finished_ns": 1}}' > "$out/pass-$(( per * (n - 1) + k ))-x$k.json"; done
    v=$(head -1 {t}/verdicts); sed -i 1d {t}/verdicts
    printf '{{"verdict": "%s", "watcher": 2, "scope": "block", "samples": 9, "unowned_share": 0.5}}\\n' "$v" \\
      > "$out/quiet-block-$n.json" ;;
  *"quiet-watch.py"*" --resume "*) exec "{Path(python).as_posix()}" "{(ROOT / 'scripts/lib/quiet-watch.py').as_posix()}" "$2" --resume ;;
  *) exec "{Path(python).as_posix()}" "$@" ;;
esac
""", encoding="utf-8", newline="\n")
                (shim / "python3").chmod(0o755)
                # git, faked: the revision is a fixed id, its tree a fast.py that watches its blocks
                # and its quiet-watch.py's version (an older harness's: neither), a worktree those
                # files; anything else the step asks fails loudly (no repository is touched).
                old = fault[1] if fault and fault[0] in ("old harness", "unchecked harness") else None
                tree = {"benches/fast/fast.py": 'with watched("block") as watch:\nHOST_DECLARATION = 1' if old is None
                        else old,
                        "scripts/lib/quiet-watch.py": "WATCH_VERSION = 2" if old is None or fault[0] == "unchecked harness"
                        else ""}
                blob = {p: hashlib.sha1(b"blob %d\0%s\n" % (len(s) + 1, s.encode())).hexdigest() for p, s in tree.items()}
                listed = "; ".join(f"printf '100644 blob {blob[p]}\\t{p}\\0'" for p in tree)
                written = "; ".join(f"mkdir -p \"${{@: -2:1}}/{p.rpartition('/')[0]}\"; printf '%s\\n' '{s}' > \"${{@: -2:1}}/{p}\""
                                    for p, s in tree.items())
                (shim / "git").write_text(f"""#!/usr/bin/env bash
while [ "$1" = -c ] || [ "$1" = -C ]; do shift 2; done
case "$1 $2" in
  "rev-parse --short=8") echo "${{3:0:8}}" ;;
  "rev-parse --show-object-format") echo sha1 ;;
  "rev-parse HEAD") echo {head} ;;
  "ls-tree -r") {listed} ;;
  "worktree add") {written} ;;
  "status --porcelain") ;;
  *) if [ "$1" = rev-parse ] && [ $# -eq 2 ]; then echo "$2"; else echo "fake git: $*" >&2; exit 99; fi ;;
esac
""", encoding="utf-8", newline="\n")
                (shim / "git").chmod(0o755)
                if fault and fault[0] == "mv":
                    (shim / "mv").write_text(f'#!/bin/sh\ncase "$*" in *{fault[1]}*) echo "injected mv failure" >&2; exit 1 ;; '
                                             'esac\nexec /bin/mv "$@"\n', encoding="utf-8", newline="\n")
                    (shim / "mv").chmod(0o755)
                setup = f'''
. scripts/lib/gate-publish.sh
GATE={t}/gate GATE_BIN={t}/bin
b=$GATE_BIN/bin-test; mkdir -p "$b/release" "$GATE" {t}/out/passes
echo tool > "$b/release/tool"; echo {head} > "$b/REVISION"; echo timing=watchdog > "$b/CAPABILITIES"
(cd "$b" && sha256sum release/tool > SHA256SUMS)
point {head} "$b"
echo '{{"run": ["lab-olympics"]}}' > "$GATE/plan.json"
'''
                env = {**os.environ, "NRESE_GATE_DIR": f"{t}/gate", "GATE_BIN": f"{t}/bin", "FLEET_OUT": f"{t}/out",
                       "PATH": f"{shim}{os.pathsep}{os.environ['PATH']}"}
                subprocess.run([bash, "-c", setup], cwd=ROOT, env=env, check=True, capture_output=True)
                passes = Path(tmp) / "out" / "passes"
                for name, content in files.items():
                    (passes / name).write_text(content, encoding="utf-8")
                if state:
                    attempt, stage = state.split(":")
                    (passes / "block-1.state").write_text(f"attempt={attempt}\nstage={stage}\n", encoding="utf-8")
                if fault and fault[0] == "squat":
                    (passes / fault[1]).mkdir()  # a directory where the state is written or renamed to
                if frozen:
                    (Path(tmp) / "gate" / "quiet").mkdir(parents=True)
                    (Path(tmp) / "gate" / "quiet" / "frozen").write_text(frozen, encoding="utf-8")
                done = subprocess.run([bash, "-c", f'PATH="{shim}:$PATH" exec bash scripts/release-gate.sh block 1 {head} 1 - '
                                       f'base={head} cand={head}'], cwd=ROOT, env=env, capture_output=True, text=True)
                runs = Path(tmp) / "runs"
                final = passes / "block-1.state"
                found = (done.returncode, len(runs.read_text().split()) if runs.exists() else 0,
                         len(list(passes.glob("pass-*.json"))), len(list(passes.glob("disturbed-pass-*.json"))),
                         "squatted" if final.is_dir() else
                         ":".join(line.split("=", 1)[1] for line in final.read_text().split()) if final.exists() else None)
                self.assertEqual(found, expected[:5], done.stdout + done.stderr)
                if frozen:
                    self.assertEqual((Path(tmp) / "gate" / "quiet" / "frozen").read_text(), frozen)
                notes = gate_module.quiet_verdicts(passes)[1]
                if expected[5]:
                    self.assertTrue(any(expected[5] in note for note in notes), notes)

    def test_report_writes_markdown_and_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for p in passes():
                (directory / p["path"]).write_text(json.dumps(p["report"]), encoding="utf-8")
            summary = run_gate(gate_module.load_passes(directory))
            text = gate_module.render(summary)
            self.assertIn("**UNDECIDED: nothing blocks", text)  # a round bounds no loss: never PASSED
            self.assertIn("## Against main", text)


# The owner-approved trade-offs' tests: test_release_acceptance.py's Tradeoffs (the verdict reads
# them at the candidate's tree).


@patch.object(gate_module, "harness_tables", LOCAL_TABLES, create=True)  # fake harnesses: this tree's metadata
class Measurement(unittest.TestCase):
    """benches/NOISY.md: the noise reduced in the harness, not tolerated."""

    def test_a_case_whose_noise_needs_more_blocks_is_tested_on_them_and_the_jobs_run_them(self):
        measure = {"a": {"blocks": 2}, "b": {"blocks": 4}, "c": {"blocks": 3}}
        self.assertEqual(gate_module.blocks(["a", "b", "c"], measure, square=1),  # one side: no squares
                         [["a", "b", "c"], ["a", "b", "c"], ["b", "c"], ["b"]])
        with self.assertRaises(TypeError):  # No square given planned 2 and 8 blocks for three sides
            gate_module.blocks(["a"], measure)
        # The plan files follow the job's minimum (jobs() with 4 blocks a round and a case
        # needing 2: 6 block steps, the plan 3), and a declared outcome's case keeps its one block.
        plan = gate_module.blocks(["a", "b", "c"], measure, 6, square=3, checked={"c"})
        self.assertEqual([sorted(cases) for cases in plan], [["a", "b", "c"]] + [["a", "b"]] * 5)
        # Whole Latin squares of the timed sides (tf2-gate-1: a first run's cost; a case in 2
        # blocks of three sides leaves one side never opening): 2 -> 3, 4 -> 6, 3 stays.
        self.assertEqual(gate_module.blocks(["a", "b", "c"], measure, square=3),
                         [["a", "b", "c"]] * 3 + [["b"]] * 3)
        timed = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, None, measure=measure)["rg-test-timed"]
        planned = [i for i, s in enumerate(timed["steps"]) if s[2:] == ["plan-blocks", "c" * 40]]
        self.assertEqual(planned, [1])  # after the builds, before the first block
        self.assertEqual(timed["steps"][2][2], "block")
        self.assertEqual([s[6] for s in timed["steps"] if s[2] == "block"], [f"plan-block-{k}.json" for k in range(1, 7)])
        self.assertEqual((timed["env"]["GATE_SQUARE"], timed["env"]["GATE_MIN_BLOCKS"]), ("3", "3"))
        two = gate_module.jobs("c" * 40, "c" * 40, "C:/repo", "rg-test", 2, None, measure=measure,
                               main=gate_module.BASE)["rg-test-timed"]  # main is base's build: two sides
        self.assertEqual(len([s for s in two["steps"] if s[2] == "block"]), 4)

        def records_of(side, n):
            return [record()] + ([record(case="lab-yago-tiny")] if n <= 12 else [])
        summary = run_gate(passes(lambda side, n: [record(), record(case="lab-yago-tiny")], blocks=3)[:12] +
                           [p for p in passes(records_of, blocks=3) if p["n"] > 12])
        self.assertEqual(summary["errors"], [])
        row = summary["comparisons"]["base"]
        self.assertEqual(row["lab-olympics"]["dimensions"]["time/q01"]["units"], 3)
        self.assertEqual(row["lab-yago-tiny"]["dimensions"]["time/q01"]["units"], 2)

    def test_the_passes_measure_alike_and_the_host_s_policy_holds(self):
        ps = passes()
        ps[3]["report"]["options"] = {**ps[3]["report"]["options"], "measure": "a" * 64}
        self.assertIn("the passes measured with different calibrations (fast.py --measure)", run_gate(ps)["errors"])
        ps = passes()
        state = {"frequency": {"driver": ["amd-pstate-epp"], "governor": ["performance"], "boost": "1"}}
        for p in ps:
            p["report"]["host_state"] = copy.deepcopy(state)
        ps[5]["report"]["host_state"]["frequency"]["governor"] = ["powersave"]
        self.assertTrue(any("frequency policy changed" in e for e in run_gate(ps)["errors"]))
        self.assertEqual(fast.scope_stalls_ms("x\nfast-scope-pressure cpu=1500 io=250000 memory=\n"),
                         {"cpu": 1.5, "io": 250.0})

    def test_an_earlier_process_s_count_of_rows_differs_as_the_last_one_s_does(self):
        """Fix check 1, W2 (benches/PROTOCOL.md §5: answers that differ and no check pins block): the last process's count
        stood for all of a case's."""
        def records_of(side, n):
            one = record()
            first = copy.deepcopy(one["observations"][0])
            first["rows"], one["observations"][0]["rows"] = {"q01": 9 if side == "cand" else 10}, {"q01": 10}
            return [{**one, "observations": [first, *one["observations"]]}]
        self.assertTrue([b for b in run_gate(passes(records_of))["blocking"] if "q01: rows [9, 10] here, [10] on" in b])

    def test_a_series_in_coarse_steps_is_tested_at_its_step(self):
        self.assertEqual(gate_module.quantum([[[4.0, 5.0]], [[17.4, 5.5]]]), 0.1)
        self.assertEqual(gate_module.quantum([[[0.0091, 4.0]]]), 0.0)

    def test_a_series_one_side_prints_coarsely_keeps_that_side_s_step(self):
        """Spec (benches/PROTOCOL.md §5: a series reported in coarser steps has its step as resolution). The tools
        print to the nanosecond from v1.5.2 on; the baseline's 0.1 ms steps are no finer for it."""
        coarse = lambda side, n: [record(samples={"normalise": [0.8] * 3 if side != "cand" else [0.812345] * 3})]  # noqa: E731
        found = run_gate(passes(coarse))["comparisons"]["base"]["lab-olympics"]["dimensions"]["time/normalise"]
        self.assertEqual(found["step"], 0.1)

    def test_calibrate_buys_runs_where_cheap_and_blocks_where_noise_needs_them_within_budget(self):
        quiet = [10.0, 10.01, 9.99, 10.0, 10.0, 10.01]
        noisy = [10.0, 10.4, 9.7, 10.2, 9.9, 10.3]

        def records_of(side, n):
            i = (n - 1) % 6
            out = [record(case="lab-olympics", samples={"q01": [quiet[i]] * 5}),
                   record(case="q-paths", samples={"broader-closure": [noisy[i]] * 5})]
            for r in out:
                r["case_s"] = 10.0
            return out
        ps = passes(records_of)
        catalog = [{"name": "lab-olympics", "metric": "sum_p50_ms", "queries": "@olympics", "args": []},
                   {"name": "q-paths", "metric": "sum_p50_ms", "queries": "q-paths", "args": ["--runs", "10"]}]
        cheap = gate_module.calibrate(catalog, ps, budget_min=1, m=10, batch=False)["cases"]
        self.assertEqual((cheap["lab-olympics"]["runs"], cheap["lab-olympics"]["warmup"]), (200, 3))
        self.assertEqual((cheap["lab-olympics"]["blocks"], cheap["q-paths"]["blocks"]), (2, 2))
        rich = gate_module.calibrate(catalog, ps, budget_min=240, m=10, batch=False)
        # Two blocks are one degree of freedom (t at alpha / m: about 64): even the quiet case buys one.
        self.assertEqual(rich["cases"]["lab-olympics"]["blocks"], 3)
        self.assertGreater(rich["cases"]["q-paths"]["blocks"], 3)
        self.assertLessEqual(rich["minutes"], 240)
        import tomllib
        self.assertEqual(tomllib.loads(gate_module.write_measure(rich, "a test"))["case"]["q-paths"]["blocks"],
                         rich["cases"]["q-paths"]["blocks"])

    def test_calibrate_sizes_a_horn_case_by_one_classification_not_by_its_whole_process(self):
        # Spec (calibrate: a context classifier's process repeats its classification `repeat` times,
        # its time DL_MS = 3000 ms at most): its largest phase, 300 ms, is
        # one classification, so 3000 ms buys ten; the process's whole run (910 ms for three
        # classifications and the process around them) is no classification.
        def records_of(side, n):
            r = record(case="horn-x", samples={"read": [100.0] * 5, "owl": [300.0] * 5, "write": [50.0] * 5,
                                               "wall": [910.0] * 5})
            r["case_s"] = 5.0
            return [r]
        catalog = [{"name": "horn-x", "tool": "classify-horn", "metric": "whole_ms", "repeat": 3, "args": []}]
        plan = gate_module.calibrate(catalog, passes(records_of), budget_min=240, m=10, batch=False)
        self.assertEqual(plan["cases"]["horn-x"].get("repeat"), 10)

    def test_compare_keeps_a_classifier_s_whole_process_out_of_its_phases_sum(self):
        # Spec: the whole process holds its phases. A case whose phases
        # fell from 100 to 50 ms while its process grew from 300 to 350 ms (+17 %, above the 10 %
        # floor and 2 ms) is timed 100 -> 50 by its phases, and its whole process is a slowdown
        # (exit 1); summed, both sides were 400 ms and nothing showed.
        def report(phase_ms, wall_ms):
            records = [{"case": "el-x", "rep": rep, "status": "ok", "checks": [], "routes": [], "inputs": {},
                        "metric": 2 * phase_ms, "samples": {"read": [phase_ms] * 5, "saturate": [phase_ms] * 5,
                                                            "wall": [wall_ms] * 5}} for rep in (1, 2)]
            return {"reps": 2, "machine": {"host": "fixture", "governor": "performance"},
                    "started": "2026-11-14T08:00:00", "records": records}
        code, text = DeclaredMetric.compared(self, report(50.0, 300.0), report(25.0, 350.0))
        self.assertEqual(code, 1, text)
        self.assertIn("whole process: 300 -> 350 ms", text)
        self.assertIn("SLOWER", text.split("whole process:")[1].splitlines()[0])
        line = next(l for l in text.splitlines() if l.lstrip().startswith("el-x"))
        self.assertEqual([float(x) for x in line.split()[1:3]], [100.0, 50.0], line)

    def test_compare_refuses_a_whole_process_line_from_part_of_its_evidence(self):
        # Spec (compare.py's order, 1. Missing: series and repetitions one side has and the other
        # doesn't): a repetition of either side without a valid wall reading,
        # while the other side has it, makes the whole process not comparable (exit 1), never a line
        # from the rest and never silence. Neither side with it: an older report, phases only.
        def report(*walls):
            records = []
            for rep, wall in enumerate(walls, 1):
                samples = {"read": [50.0] * 5, "saturate": [50.0] * 5}
                if wall != "absent":
                    samples["wall"] = wall
                records.append({"case": "el-x", "rep": rep, "status": "ok", "checks": [], "routes": [],
                                "inputs": {}, "metric": 100.0, "samples": samples})
            return {"reps": len(walls), "machine": {"host": "fixture", "governor": "performance"},
                    "started": "2026-11-14T08:00:00", "records": records}
        full = report([300.0] * 5, [300.0] * 5)
        for label, base, new in (("the new run without it", full, report("absent", "absent")),
                                 ("an empty reading", full, report([], [])),
                                 ("only nulls", full, report([None] * 5, [None] * 5)),
                                 ("one repetition without it", full, report([300.0] * 5, "absent")),
                                 ("an older base without it", report("absent", "absent"), full)):
            with self.subTest(label):
                code, text = DeclaredMetric.compared(self, base, new)
                self.assertEqual(code, 1, text)
                self.assertIn("whole process NOT COMPARABLE", text)
        code, text = DeclaredMetric.compared(self, report("absent", "absent"), report("absent", "absent"))
        self.assertEqual(code, 0, text)
        self.assertNotIn("whole process", text)

    def test_fast_applies_the_calibration_alike_and_pools_repeated_processes(self):
        case = {"name": "x", "tool": "perf_lab", "args": ["--runs", "5", "--qerror"], "repeat": 1}
        with patch.dict(fast.MEASURE, {"x": {"runs": 41, "warmup": 3, "batch": 7, "repeat": 2}}, clear=True), \
                patch.dict(fast.OPTIONS, {"batch": False}):
            got = fast.measured(case)
        self.assertEqual(got["args"], ["--runs", "41", "--qerror", "--warmup", "3"])
        self.assertEqual(got["repeat"], 2)
        with patch.dict(fast.MEASURE, {"x": {"batch": 7, "batch_queries": ["q01", "q07"]}}, clear=True), \
                patch.dict(fast.OPTIONS, {"batch": True}):
            self.assertEqual(fast.measured(case)["args"][-4:], ["--batch", "7", "--batch-queries", "q01,q07"])
        result = {"queries": [{"name": "q", "samples_ms": [3.0]}],
                  "_repeats": [{"queries": [{"name": "q", "samples_ms": [1.0, 2.0]}]},
                               {"queries": [{"name": "q", "samples_ms": [3.0]}]}]}
        self.assertEqual(fast.samples({"metric": "sum_p50_ms"}, result), {"q": [1.0, 2.0, 3.0]})


class Instances(unittest.TestCase):
    """lks-abba-11 and -13 timed the same two files: creaders' read p50 x1.032 and x0.951, each at
    p = 0.001; lks-aa-20 timed a build against a byte-identical copy: x1.048 in one session, x0.983
    in the next. The offset is the cached file instance's, the same in every block that times it."""

    def test_every_block_times_a_fresh_copy_and_the_gate_refuses_a_build_timed_in_place(self):
        with tempfile.TemporaryDirectory() as tmp:
            built = Path(tmp) / "bin-cccccccc-l1"
            (built / "release" / "examples").mkdir(parents=True)
            (built / "release" / "examples" / "perf_lab").write_bytes(b"\x7fELF perf lab")
            (built / ".refs").mkdir()
            side = {"name": "cand", "bin": built.as_posix()}
            first, = fast.fresh_copies([side], Path(tmp) / "block-1")
            second, = fast.fresh_copies([side], Path(tmp) / "block-2")
            lab = [Path(s["bin"]) / "release" / "examples" / "perf_lab" for s in (first, second)]
            self.assertEqual([x.read_bytes() for x in lab], [b"\x7fELF perf lab"] * 2)
            self.assertFalse(lab[0].samefile(built / "release" / "examples" / "perf_lab"))
            self.assertFalse(lab[0].samefile(lab[1]))
            self.assertEqual((first["built"], (Path(first["bin"]) / ".refs").exists()), (built.as_posix(), False))
        ps = passes()
        del ps[2]["report"]["instance"]
        self.assertIn("timed its side's build in place", " ".join(run_gate(ps)["errors"]))

    def test_a_block_removes_only_the_copies_it_made_also_when_a_copy_fails(self):
        """block removed a block-<n>-<pid> directory that was there before it,
        copied outside its cleanup, and took any side name as a path."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "instances"
            other = root / f"block-1-{os.getpid()}"
            other.mkdir(parents=True)
            (other / "keep").write_text("another block's", encoding="utf-8")
            built = Path(tmp) / "bin"
            (built / "release").mkdir(parents=True)
            (built / "release" / "tool").write_text("tool", encoding="utf-8")
            sides = [{"name": "base", "bin": built.as_posix()}, {"name": "cand", "bin": built.as_posix()}]
            with fast.block_copies(sides, root, 1) as timed:
                self.assertTrue(all(Path(s["bin"], "release", "tool").is_file() for s in timed))
            self.assertEqual(sorted(p.name for p in root.iterdir()), [other.name])
            with self.assertRaises(OSError), fast.block_copies([*sides, {"name": "main", "bin": f"{tmp}/none"}], root, 1):
                pass
            self.assertEqual(sorted(p.name for p in root.iterdir()), [other.name])
            self.assertTrue((other / "keep").is_file())
        with self.assertRaises(SystemExit):
            fast.parse_side("../escape:/bin:rev")

    def test_each_square_of_blocks_gives_every_side_every_place_once_drawn_from_the_seed(self):
        """tf2-gate-1 (20 Oct 2026): a block's first run cost 15.8 % on one series. With the mirror
        alternating per pair of blocks the middle side (main; A' in an A-B-B-A) never opened."""
        firsts = set()
        for seed in [None, *map(str, range(20))]:
            for square in range(3):
                orders = [[s for s, run in fast.palindrome(list(SIDES), 3 * square + j, seed) if run == 1]
                          for j in (1, 2, 3)]
                for place in range(3):
                    self.assertEqual(sorted(o[place] for o in orders), sorted(SIDES), (seed, square, orders))
            firsts.add(fast.palindrome(list(SIDES), 1, seed)[0][0])
            self.assertEqual(fast.palindrome(list(SIDES), 3, seed), fast.palindrome(list(SIDES), 3, seed))
        self.assertEqual(firsts, set(SIDES))
        self.assertEqual([fast.palindrome(["a", "b"], b)[0][0] for b in (1, 2, 3)], ["a", "b", "a"])

    def test_a_loss_is_judged_against_the_host_s_a_a_floor(self):
        """An A-A' gate (every side one revision, each block its own copies) gives the floor; a
        round whose candidate is 3.5 % slower in every block, by its instances' luck as in
        lks-abba-11, is no loss against it, while a 15 % loss still is."""
        import math
        import random

        def offset(side, n):  # each block's copy of a side: its own offset
            return math.exp(random.Random(f"{side}{(n - 1) // 6}").gauss(0, 0.04))

        def copies(side, n):
            return [record(samples={"q06": [v * offset(side, n) for v in (4.8, 4.85, 4.8)]})]
        aa = passes(copies, blocks=8, sides=("base", "cand"))  # main, the same build, timed once as base
        for p in aa:
            for key in ("binaries", "binaries_finished"):
                p["report"][key]["revision"] = REVS["base"]
        summary = gate_module.gate(aa, {s: REVS["base"] for s in ("cand", "base", "main")}, "cand",
                                   ["base", "main"], HARNESS, context=CONTEXT)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "timed-host.toml"
            path.write_text(gate_module.write_floor(gate_module.noise_floor(summary), "aa-test"), encoding="utf-8")
            floor = gate_module.read_floor(path)
        self.assertGreater(floor["cases"]["lab-olympics"]["time/q06"], 0.03)

        def flagged(factor, floor_):
            s = run_gate(passes(slower(factor), blocks=4), floor=floor_)
            return {f["side"] for f in s["flagged"] if f["dimension"] == "time/q06"}
        self.assertEqual(flagged(1.035, None), {"base", "main"})
        self.assertEqual(flagged(1.035, floor), set())
        self.assertEqual(flagged(1.15, floor), {"base", "main"})
        with self.assertRaises(ValueError):  # a gate of two revisions is no A-A' run
            gate_module.noise_floor(run_gate(passes()))


class MeasurementSides(unittest.TestCase):
    """A side is built and timed from its revision, or from its measurement commit: a commit on
    that revision alone that changes nothing but its perf lab (PROTOCOL.md §5). T0, 28 Oct 2026:
    until then the gate patched main's and v1.5's perf lab at build time, code no commit held."""

    PERF_LAB = "crates/nrese-store/examples/perf_lab.rs"
    DL = "crates/nrese-dl/examples/"
    ENGINE = "crates/nrese-store/src/lib.rs"

    def setUp(self):
        self.repo = tempfile.mkdtemp(prefix="measurement-sides-")
        self.addCleanup(shutil.rmtree, self.repo, True)
        self.git("init", "-q")
        self.side = self.commit({self.ENGINE: "pub fn engine() {}\n", self.PERF_LAB: "fn main() { spawn(); }\n",
                                 "Cargo.lock": "# the side's\n"}, "the side")
        self.later = self.commit({"README.md": "later\n"}, "a later revision")

    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-C", self.repo, *args], capture_output=True, text=True, check=True).stdout.strip()

    def commit(self, changes: dict, message: str, on: str | None = None) -> str:
        """A commit of `changes` (path: text, or None to delete) on `on` (else the current HEAD)."""
        if on:
            self.git("checkout", "-q", "--detach", on)
        for path, text in changes.items():
            file = Path(self.repo, path)
            if text is None:
                file.unlink()
            else:
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(text, encoding="utf-8")
        self.git("add", "-A")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.org", "commit", "-q", "-m", message)
        return self.git("rev-parse", "HEAD")

    def test_only_a_commit_on_the_side_that_changes_just_its_perf_lab_is_built_for_it(self):
        loop = {self.PERF_LAB: "fn main() { arm(); }\n"}
        outside, parent = "changes more than its perf lab", "isn't a commit on"
        cases = {  # name: (its changes, the revision it is on, None if built for the side, else why not)
            "its perf lab": (loop, self.side, None),
            "its perf lab and its two DL tools": ({**loop, f"{self.DL}tableau_consistency.rs": "fn main() {}\n",
                                                   f"{self.DL}context_classify.rs": "fn main() {}\n"}, self.side, None),
            "another DL example": ({**loop, f"{self.DL}dl_classify.rs": "fn main() {}\n"}, self.side, outside),
            "the engine as well": ({**loop, self.ENGINE: "pub fn engine() { faster() }\n"}, self.side, outside),
            "its lockfile": ({**loop, "Cargo.lock": "# another\n"}, self.side, outside),
            "the engine moved into the perf lab": ({self.ENGINE: None,
                                                    "crates/nrese-store/examples/lib.rs": "pub fn engine() {}\n"},
                                                   self.side, outside),
            "on another revision": (loop, self.later, parent),
        }
        wrong = []
        for name, (changes, on, why) in cases.items():
            commit = self.commit(changes, name, on)
            if "two DL tools" in name:  # beside a paired result: git's own list of the difference, from the side's tree
                change = gate_module.measured_change(self.repo, self.side, commit)
                self.assertEqual((change["tree"], sorted(change["paths"])),
                                 (self.git("rev-parse", f"{self.side}^{{tree}}"), sorted(changes)))
                self.assertIn("3 files changed", change["stat"])
            try:
                got = "built" if gate_module.measured_at(self.repo, self.side, {self.side: commit}) == commit else "?"
            except SystemExit as e:
                got = str(e)
            if (got == "built") != (why is None) or (why and why not in got):
                wrong.append(f"{name}: {got}")
        self.assertEqual(wrong, [], "SPEC measurement side: its only parent is the side, and it changes "
                                    "nothing outside the sources of the perf lab and the two DL tools")

    def test_only_a_product_file_makes_a_new_comparison(self):
        """Review W1: a paired look's mark is found by its trees' product files, the landing timing's own definition
        (product_changed()): a test or a page under crates/ gave a fresh look, a root manifest none."""
        for name, path, product in (("a test", "crates/nrese-store/tests/t.rs", False), ("a page", "README.md", False),
                                    ("a source", self.ENGINE, True), ("an example", self.PERF_LAB, True),
                                    ("the root manifest", "Cargo.toml", True), ("the lockfile", "Cargo.lock", True)):
            with self.subTest(name):
                commit = self.commit({path: f"// {name}\n"}, name, self.side)
                self.assertEqual(gate_module.product_changed(self.repo, self.side, commit), product)
                self.assertEqual(gate_module.product_files(self.repo, self.side) != gate_module.product_files(self.repo, commit), product)

    def test_a_change_outside_the_perf_lab_is_seen_whatever_the_diff_configuration(self):
        """PR #54: under a user's diff.ignoreSubmodules=all, `git diff` left a gitlink
        added outside the perf lab out of its paths, and the commit was built for the side."""
        self.git("config", "diff.ignoreSubmodules", "all")
        self.git("checkout", "-q", "--detach", self.side)
        self.git("update-index", "--add", "--cacheinfo", f"160000,{self.side},outside-submodule")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.org", "commit", "-q", "-m", "a gitlink outside")
        gitlink = self.git("rev-parse", "HEAD")
        with self.assertRaisesRegex(SystemExit, "changes more than its perf lab .*outside-submodule"):
            gate_module.measured_at(self.repo, self.side, {self.side: gitlink})
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        self.assertEqual(gate_module.measured_at(self.repo, self.side, {self.side: loop}), loop,
                         "SPEC measurement side: its perf lab alone is still built for it")

    def test_a_replace_ref_changes_nothing_the_check_reads(self):
        """PR #54: a replace ref stands other objects in for the
        stored ones; standing the side's tree in for an engine change hid the change. The
        check reads the objects as stored (STORED_OBJECTS): the change is refused, and a valid
        commit is admitted whatever stands in for its tree, which the gate's checkout doesn't read
        either (test_the_build_compiles_the_commit_checked)."""
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        engine = self.commit({self.ENGINE: "pub fn engine() { faster() }\n"}, "the engine", self.side)
        tree = lambda commit: self.git("rev-parse", f"{commit}^{{tree}}")
        self.git("replace", tree(engine), tree(self.side))
        with self.assertRaisesRegex(SystemExit, "changes more than its perf lab .*crates/nrese-store/src/lib.rs"):
            gate_module.measured_at(self.repo, self.side, {self.side: engine})
        self.git("replace", "-d", tree(engine))
        self.git("replace", tree(loop), tree(engine))
        self.assertEqual(gate_module.measured_at(self.repo, self.side, {self.side: loop}), loop)

    def gate_beside(self, loop: str) -> Path:
        """The gate's scripts beside the side's commits, in a commit of their own on HEAD, its side
        measured at LOOP: the commit the gate is launched from, whose checkout its code runs from
        (release-gate.sh); a scratch directory for its runs."""
        for rel in ("scripts/release-gate.sh", "benches/fast/release_gate.py", ".gitignore"):
            Path(self.repo, rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / rel, Path(self.repo, rel))
        shutil.copytree(ROOT / "scripts/lib", Path(self.repo, "scripts/lib"), ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copytree(ROOT / "benches/suite/suitekit", Path(self.repo, "benches/suite/suitekit"),
                        ignore=shutil.ignore_patterns("__pycache__"))
        Path(self.repo, "benches/fast/measurement-sides.toml").write_text(
            f'[side.{self.side}]\ncommit = "{loop}"\nref = "refs/measure/t-{self.side[:8]}"\n', encoding="utf-8")
        self.git("add", ".gitignore", "scripts", "benches")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.org", "commit", "-q", "-m", "the gate")
        tmp = Path(tempfile.mkdtemp(prefix="measurement-build-"))
        self.addCleanup(shutil.rmtree, tmp, True)
        return tmp

    def test_the_build_compiles_the_revisions_bytes(self):
        """PR #54: worktree() took HEAD and a clean status for the revision's
        source, and both trust the index and the attributes. A smudge filter (info/attributes) made
        the checkout other bytes, and a reused checkout changed under core.checkStat=minimal with its
        size and mtime kept stayed clean: the build went on with either. Now it refuses both, and a
        checkout as stored still builds."""
        bash = shutil.which("bash")
        if bash is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        git_dir = Path(self.git("rev-parse", "--absolute-git-dir"))

        def build(gate: str) -> str:
            env = {**os.environ, "NRESE_GATE_DIR": (tmp / gate / "gate").as_posix(),
                   "GATE_BIN": (tmp / gate / "bin").as_posix(), "FLEET_OUT": (tmp / gate / "out").as_posix()}
            done = subprocess.run([bash, "scripts/release-gate.sh", "build", self.side], cwd=self.repo, env=env,
                                  capture_output=True, text=True)
            return done.stdout + done.stderr

        went = f"build {self.side} at {loop}"
        # A filter pair rewrites the engine at checkout and back for status: HEAD and a clean
        # status agree with the rewritten bytes.
        self.git("config", "filter.other.smudge", "sed s/engine/rival/")
        self.git("config", "filter.other.clean", "sed s/rival/engine/")
        (git_dir / "info").mkdir(exist_ok=True)
        (git_dir / "info" / "attributes").write_text("*.rs filter=other\n", encoding="utf-8")
        smudged = build("smudged")
        (git_dir / "info" / "attributes").unlink()
        self.git("config", "--remove-section", "filter.other")
        # A checkout as stored builds. Its engine then changed, size and mtime kept, under a stat
        # cache that compares only those, its entry older than the index (not racily clean).
        stored = build("stat")
        src = self.space(tmp / "stat" / "gate") / "build" / f"src-{loop[:8]}"
        engine = src / self.ENGINE
        old = os.stat(engine).st_mtime_ns - 10**10
        os.utime(engine, ns=(old, old))
        self.git("-C", src.as_posix(), "update-index", "-q", "--refresh")
        engine.write_text(engine.read_text(encoding="utf-8").replace("engine", "engin3"), encoding="utf-8")
        os.utime(engine, ns=(old, old))
        self.git("config", "core.checkStat", "minimal")
        self.git("config", "core.trustctime", "false")
        changed = build("stat")
        self.git("config", "--unset", "core.checkStat")
        self.git("config", "--unset", "core.trustctime")
        # A checkout as stored, plus a file the repository ignores, which status doesn't show and
        # a build may read (nrese-server's build.rs embeds apps/nrese-console/dist/):
        # it builds without it (the gate's own leftovers go the same way).
        clean = build("ignored")
        (git_dir / "info" / "exclude").write_text("dist/\n", encoding="utf-8")
        extra = self.space(tmp / "ignored" / "gate") / "build" / f"src-{loop[:8]}" / "dist" / "index.html"
        extra.parent.mkdir(parents=True)
        extra.write_text("<p>not the revision's</p>\n", encoding="utf-8")
        ignored = build("ignored")
        self.assertEqual((went in smudged, went in stored, went in changed, went in clean, went in ignored,
                          extra.exists()), (False, True, False, True, True, False),
                         f"SPEC the gate builds the revision's stored bytes and nothing else\n--- smudged\n"
                         f"{smudged}\n--- changed\n{changed}\n--- ignored\n{ignored}")
        self.assertIn("doesn't hold", smudged + changed)

    def test_the_gates_own_checkout_may_hold_its_scratch_a_built_one_not(self):
        """The gate writes ignored scratch into its own harness checkout (fast.py's
        tmp/fast/queries, the watcher's __pycache__, cargo-guarded's tmp logs) and checks that
        checkout again before each block: only a checkout to be built must hold nothing else."""
        self.git("checkout", "-q", "--detach", self.side)
        scratch = Path(self.repo, "tmp", "fast", "queries", "q.rq")
        scratch.parent.mkdir(parents=True)
        scratch.write_text("SELECT * {}\n", encoding="utf-8")
        self.assertEqual(gate_module.checkout_differs(self.repo, self.side), [],
                         "SPEC the harness's checkout: its stored bytes, the gate's scratch beside them")
        self.assertIn("tmp/fast/queries/q.rq (not in the revision)",
                      gate_module.checkout_differs(self.repo, self.side, nothing_else=True),
                      "SPEC a checkout to be built: nothing else")
        # Code the harness would import isn't scratch: a sourceless benches/suite/csv.pyc
        # (ignored as *.py[cod]) loads before the standard library's csv.
        planted = Path(self.repo, "benches", "suite", "csv.pyc")
        planted.parent.mkdir(parents=True, exist_ok=True)
        planted.write_bytes(b"\x00not the revision's\n")
        self.assertEqual(gate_module.checkout_differs(self.repo, self.side),
                         ["benches/suite/csv.pyc (not in the revision)"],
                         "SPEC the harness's checkout: no code but the revision's")

    def test_the_gates_own_checkout_holds_nothing_else_outside_its_scratch(self):
        """PR #60: the harness's checkout refused only names that looked like code, by a
        case-sensitive suffix. An ignored benches/cases/private.toml put an unreviewed case in the
        plan (the catalogue reads every *.toml), and Windows imports benches/suite/csv.PYC as
        csv.pyc. A scratch root that was a link was left out before links were looked at."""
        self.git("checkout", "-q", "--detach", self.side)
        named = lambda: [d.split(" (")[0] for d in gate_module.checkout_differs(self.repo, self.side)]
        for planted in ("benches/cases/private.toml", "benches/suite/csv.PYC"):
            path = Path(self.repo, planted)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"not the revision's\n")
            with self.subTest(planted=planted):
                self.assertEqual(named(), [planted], "SPEC the harness's checkout: its revision and its scratch")
            path.unlink()
        elsewhere = tempfile.mkdtemp(prefix="linked-scratch-")
        self.addCleanup(shutil.rmtree, elsewhere, True)
        try:
            os.symlink(elsewhere, Path(self.repo, "tmp"), target_is_directory=True)
        except OSError as error:
            self.skipTest(f"no directory link here: {error}")
        self.assertEqual(named(), ["tmp"], "SPEC the scratch is the checkout's own directory")

    def test_no_bytecode_from_before_the_run_is_executed(self):
        """PR #60: the gate kept Python's caches in $GATE/pycache, where they outlive a
        run and no check reads them: an unchecked-hash .pyc planted there for suitekit/cases.py ran
        in place of the source the gate had checked. No cache older than a run runs in it: an
        earlier run's go with it, and one planted where they were kept, or beside the source, isn't
        read."""
        bash = shutil.which("bash")
        if bash is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        import py_compile
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        gate = tmp / "planted"
        build = lambda: self.run_gate(tmp, "planted", "build", self.side)
        went = f"build {self.side} at {loop}"
        self.assertIn(went, build(), "an earlier run")
        source = str(Path(self.repo, "benches/suite/suitekit/cases.py").resolve())
        body = tmp / "planted.py"
        body.write_text('raise RuntimeError("PR60 planted bytecode executed")\n', encoding="utf-8")
        self.assertEqual(list((gate / "gate" / "run").glob("*/[0-9]*-*")), [], "SPEC an earlier run's caches go with it")
        planted = []
        for prefix in ((gate / "gate" / "pycache").as_posix(), None):
            held, sys.pycache_prefix = sys.pycache_prefix, prefix
            try:
                planted.append(importlib.util.cache_from_source(source))
            finally:
                sys.pycache_prefix = held
        for cached in planted:
            py_compile.compile(str(body), cfile=str(cached), dfile=source, doraise=True,
                               invalidation_mode=py_compile.PycInvalidationMode.UNCHECKED_HASH)
        output = build()
        self.assertNotIn("PR60 planted bytecode executed", output, "SPEC the gate runs the source it checked")
        self.assertIn(went, output)

    def test_nothing_the_launching_checkout_holds_beside_its_commit_runs(self):
        """PR #60: files in the checkout the gate was launched from, beside
        its commit's, ran in the validator before anything was checked: a sourceless
        suitekit/cases/__init__.pyc (git clean -fd keeps it), an untracked suitekit/cases/__init__.py
        or benches/suite/csv.py (no rule of what may lie there tells one from a commit hook's new
        file). The gate's code runs from a checked checkout of the launching commit: nothing else
        in the launching checkout runs, nor stops the gate."""
        if shutil.which("bash") is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        import py_compile
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        went = f"build {self.side} at {loop}"
        ran = "PR60 A LAUNCHING CHECKOUT FILE RAN"
        body = tmp / "planted.py"
        body.write_text(f'raise RuntimeError("{ran}")\n', encoding="utf-8")
        planted = []
        for name in ("benches/suite/suitekit/cases/__init__.py", "benches/suite/csv.py",
                     "benches/suite/target/__init__.pyc", "benches/suite/__pycache__/__init__.pyc"):
            path = Path(self.repo, name)
            path.parent.mkdir(parents=True, exist_ok=True)
            if name.endswith(".pyc"):
                py_compile.compile(str(body), cfile=str(path), doraise=True)
            else:
                shutil.copy(body, path)
            planted.append(path)
        output = self.run_gate(tmp, "sources", "build", self.side)
        self.assertNotIn(ran, output, "SPEC nothing beside the launching commit's files runs")
        self.assertIn(went, output, "SPEC nor stops the gate")
        # The sourceless package, also in a directory no walk can list (0111).
        planted[0].unlink()
        py_compile.compile(str(body), cfile=str(planted[0].with_suffix(".pyc")), doraise=True)
        output = self.run_gate(tmp, "sourceless", "build", self.side)
        self.assertNotIn(ran, output, "SPEC nothing beside the launching commit's files runs")
        self.assertIn(went, output, "SPEC nor stops the gate")
        if os.name == "nt" or os.geteuid() == 0:
            self.skipTest("a directory only searchable needs a non-root POSIX user")
        os.chmod(planted[0].parent, 0o111)
        self.addCleanup(os.chmod, planted[0].parent, 0o755)
        output = self.run_gate(tmp, "unlisted", "build", self.side)
        self.assertNotIn(ran, output, "SPEC nothing beside the launching commit's files runs")
        self.assertIn(went, output, "SPEC nor stops the gate")

    def without_flock(self, tmp: Path) -> str:
        """A PATH of this one's commands but flock, as on a host without it (Git Bash): ns.sh then
        locks with suitekit/lock.py. A program that this user may not read is left out."""
        if shutil.which("flock") is None:
            return os.environ.get("PATH", "")
        farm = tmp / "no-flock"
        farm.mkdir()
        for entry in os.environ.get("PATH", "").split(os.pathsep):
            for name in os.listdir(entry) if os.path.isdir(entry) else ():
                target = Path(entry, name)
                if name != "flock" and not os.path.lexists(farm / name) and os.path.isfile(target) \
                        and os.access(target, os.X_OK):
                    (farm / name).symlink_to(target)
        return farm.as_posix()

    def test_no_python_of_the_launching_checkout_runs_in_the_libraries(self):
        """PR #60: scripts/lib/ns.sh, sourced from the launching checkout,
        named that checkout's suite for the Python it starts: where there is no flock it locks with
        suitekit/lock.py, and a changed one there ran in `clean --patch-keyed --remove`. The
        libraries' Python is the launching commit's: the checked checkout's, or for `clean`, which
        makes none, its lock helper's bytes alone."""
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        ran = "PR60 A LAUNCHING CHECKOUT LOCK RAN"
        Path(self.repo, "benches/suite/suitekit/lock.py").write_text(f'raise RuntimeError("{ran}")\n',
                                                                     encoding="utf-8")
        path = self.without_flock(tmp)
        # BIN NAME IDENTITY-LINE AGE: a build there, its files and references AGE old.
        make = r'''b=$1/$2; mkdir -p "$b/release/examples" "$b/.refs"; echo tool > "$b/release/examples/perf_lab"
printf 'revision x\n%s\nlayout 1\n' "$3" > "$b/IDENTITY"; echo built > "$b/BUILD.txt"
(cd "$b" && sha256sum release/examples/perf_lab > SHA256SUMS); touch "$b/.refs/gate-$2"
find "$b" -maxdepth 2 -exec touch -d "$4" {} +'''
        subprocess.run([bash, "-c", make, "make", (tmp / "keyed" / "bin").as_posix(), "bin-unused",
                        "patch perf_lab_watchdog.py 0123456789abcdef", "3 days ago"], check=True)
        output = self.run_gate(tmp, "keyed", "clean", "--patch-keyed", "--remove", path=path)
        self.assertNotIn(ran, output, "SPEC no Python of the launching checkout runs")
        self.assertIn("released-now\tbin-unused", output, "SPEC the build goes, under the launching commit's lock")
        subprocess.run([bash, "-c", make, "make", (tmp / "clean" / "bin").as_posix(), "bin-old",
                        "profile release --locked", "30 days ago"], check=True)
        output = self.run_gate(tmp, "clean", "clean", path=path)
        self.assertNotIn(ran, output, "SPEC no Python of the launching checkout runs")
        self.assertIn("unused builds removed: bin-old", output, "SPEC clean locks with the launching commit's Python")
        self.assertEqual(list((tmp / "clean" / "gate" / "run").glob("*/[0-9]*-*")), [], "SPEC and leaves no run of its own")

    def test_a_callers_paths_are_the_launching_checkouts(self):
        """PR #60: the gate runs its code from a checkout of its own, and
        `jobs HEAD --out ../plans` resolved its paths from the worktree that runs the gate.
        The output is relative to the caller and the jobs name the caller's checkout."""
        if shutil.which("bash") is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        # The jobs place their parts by the host registry, which the gate's commit holds.
        Path(self.repo, "benches").mkdir(exist_ok=True)
        shutil.copy(ROOT / "benches/hosts.toml", Path(self.repo, "benches/hosts.toml"))
        tmp = self.gate_beside(loop)
        plans = tmp / "plans"
        for start in ("first", "next"):
            output = self.run_gate(tmp, "jobs", "jobs", "HEAD", "--base", "HEAD", "--main", "HEAD", "--no-checks",
                                   "--out", os.path.relpath(plans, self.repo))
            written = sorted(plans.glob("*.toml"))
            self.assertTrue(written, f"SPEC the {start} start writes the jobs where the caller said:\n{output}")
        for file in written:
            repositories = re.findall(r'git = "([^"]+)"', file.read_text(encoding="utf-8"))
            self.assertTrue(repositories, file.name)
            for repository in repositories:
                self.assertEqual(Path(repository).resolve(), Path(self.repo).resolve(),
                                 f"SPEC the jobs' repository is the launching checkout: {file.name}")

    def test_the_report_reads_its_own_jobs_plan_not_the_gate_directory_s(self):
        """`release-gate.sh report` read $GATE/plan.json and inputs.txt, which another
        request's preparation on the same host could have replaced; the report then judged its passes
        against another family. It reads the copies its own job's prepare left in its results ($OUT);
        a confirmation, which prepares nothing (GATE_PLAN), reads its part's."""
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        head = self.git("rev-parse", "HEAD")
        args_file = tmp / "report-args.txt"
        (tmp / "shim").mkdir()
        (tmp / "shim" / "python3").write_text(f"""#!/usr/bin/env bash
case " $* " in *" benches/fast/release_gate.py report "*)
  printf '%s\\n' "$@" > "{args_file.as_posix()}"; echo '{{}}' > "$FLEET_OUT/release-gate.json"; exit 0 ;; esac
exec "{Path(sys.executable).as_posix()}" "$@"
""", encoding="utf-8", newline="\n")
        (tmp / "shim" / "python3").chmod(0o755)

        def report(name: str, extra: dict) -> list[str]:
            env = self.gate_env(tmp, name)
            gate, out = Path(env["NRESE_GATE_DIR"]), Path(env["FLEET_OUT"])
            gate.mkdir(parents=True, exist_ok=True)
            out.mkdir(parents=True, exist_ok=True)
            # The gate directory: another request's plan; the job's results: its own.
            for where, label in ((gate, "another"), (out, "its-own")):
                (where / "plan.json").write_text(json.dumps(
                    {"run": [label], "not_run": {f"{label}-not": "why"}, "elsewhere": {}, "family": []}), encoding="utf-8")
                (where / "inputs.txt").write_text(f"{label} inputs\n", encoding="utf-8")
            (gate / "plan-confirm1.json").write_text(json.dumps(
                {"run": ["confirm"], "not_run": {"confirm-not": "why"}, "elsewhere": {}}), encoding="utf-8")
            args_file.unlink(missing_ok=True)
            done = subprocess.run([bash, "scripts/release-gate.sh", "report", head, f"cand={head}", f"base={head}"],
                                  cwd=self.repo, env={**env, **extra}, capture_output=True, text=True)
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            return args_file.read_text(encoding="utf-8").splitlines()

        def value(args: list[str], flag: str) -> str:
            return args[args.index(flag) + 1]

        own = report("own", {})
        out = Path(self.gate_env(tmp, "own")["FLEET_OUT"])
        self.assertEqual(Path(value(own, "--family")), out / "plan.json")
        self.assertEqual(Path(value(own, "--inputs")), out / "inputs.txt")
        self.assertIn("its-own-not=why", own)
        self.assertNotIn("another-not=why", own)
        confirm = report("confirm", {"GATE_PLAN": "plan-confirm1.json"})
        gate = Path(self.gate_env(tmp, "confirm")["NRESE_GATE_DIR"])
        self.assertEqual(Path(value(confirm, "--family")), gate / "plan.json")
        self.assertIn("confirm-not=why", confirm)

    def test_a_report_that_fails_leaves_no_earlier_report_standing(self):
        """A part rerun in its results directory whose report
        fails before writing (a pass file truncated: load_passes() raises) left the earlier run's
        PASSED release-gate.json in place; the step took its existence for a report and the verdict
        passed it. The earlier report goes before the new one is made: none stands, the step fails."""
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        head = self.git("rev-parse", "HEAD")
        env = self.gate_env(tmp, "rerun")
        gate, out = Path(env["NRESE_GATE_DIR"]), Path(env["FLEET_OUT"])
        gate.mkdir(parents=True)
        (out / "passes").mkdir(parents=True)
        (out / "plan.json").write_text(json.dumps({"run": ["lab-olympics"], "not_run": {}, "elsewhere": {},
                                                   "family": []}), encoding="utf-8")
        (out / "inputs.txt").write_text("inputs\n", encoding="utf-8")
        (out / "passes" / "pass-1-cand.json").write_text("", encoding="utf-8")
        earlier = run_gate(passes())  # the earlier run's report: it passed
        self.assertTrue(earlier["passed"])
        (out / "release-gate.json").write_text(json.dumps(earlier, default=str), encoding="utf-8")
        (out / "release-gate.md").write_text(gate_module.render(earlier), encoding="utf-8")
        done = subprocess.run([bash, "scripts/release-gate.sh", "report", head, f"cand={head}", f"base={head}"],
                              cwd=self.repo, env=env, capture_output=True, text=True)
        self.assertFalse((out / "release-gate.json").exists(), "the earlier PASSED report still stands")
        self.assertFalse((out / "release-gate.md").exists())
        self.assertNotEqual(done.returncode, 0, done.stdout + done.stderr)
        # The rerun's own report failed where the reviewer's did: reading the empty pass file.
        self.assertIn("JSONDecodeError", (out / "report.log").read_text(encoding="utf-8"))

    def test_the_report_step_keeps_a_round_that_blocks_nothing_and_logs_it_undecided(self):
        """Spec (the owner's bar, 2 Dec 2026: no word says "no loss" without a bound, and this gate bounds
        none): the reporter's exit 0 is a round that blocks nothing. The step keeps its report for the
        verdict and a confirmation, ends 0, and its log says undecided, never passed."""
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        head = self.git("rev-parse", "HEAD")
        (tmp / "shim").mkdir()
        (tmp / "shim" / "python3").write_text(f"""#!/usr/bin/env bash
case " $* " in *" benches/fast/release_gate.py report "*)
  echo '{{"timing": "undecided"}}' > "$FLEET_OUT/release-gate.json"; exit 0 ;; esac
exec "{Path(sys.executable).as_posix()}" "$@"
""", encoding="utf-8", newline="\n")
        (tmp / "shim" / "python3").chmod(0o755)
        env = self.gate_env(tmp, "undecided")
        gate, out = Path(env["NRESE_GATE_DIR"]), Path(env["FLEET_OUT"])
        gate.mkdir(parents=True)
        out.mkdir(parents=True)
        (out / "plan.json").write_text(json.dumps({"run": ["lab-olympics"], "not_run": {}, "elsewhere": {},
                                                   "family": []}), encoding="utf-8")
        (out / "inputs.txt").write_text("inputs\n", encoding="utf-8")
        done = subprocess.run([bash, "scripts/release-gate.sh", "report", head, f"cand={head}", f"base={head}"],
                              cwd=self.repo, env=env, capture_output=True, text=True)
        said = done.stdout + done.stderr
        self.assertIn("timed part: undecided (", said)
        self.assertNotIn("timed part: passed", said)
        self.assertEqual(done.returncode, 0, said)
        self.assertTrue((out / "release-gate.json").is_file(), "SPEC the round's report stands")

    def test_callers_at_once_share_no_code_checkout(self):
        """PR #60: the code checkout, shared under the launching commit's name,
        had no owner: of two `jobs` started at once on one gate directory, one met the other's
        checkout half made (a directory, not yet a checkout) and both failed. Each invocation makes,
        checks and removes its own: one paused while making it stops no other, neither leaves
        anything behind, and a clean and a restart after them run."""
        if shutil.which("bash") is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        # The jobs place their parts by the host registry, which the gate's commit holds.
        Path(self.repo, "benches").mkdir(exist_ok=True)
        shutil.copy(ROOT / "benches/hosts.toml", Path(self.repo, "benches/hosts.toml"))
        tmp = self.gate_beside(loop)
        # git, but the first `worktree add` makes its directory and waits there until released.
        signals = tmp / "signals"
        signals.mkdir()
        hold = tmp / "hold" / "git"
        hold.parent.mkdir()
        hold.write_text(f'''#!/usr/bin/env bash
case " $* " in
  *" worktree add "*)
    if mkdir "{signals.as_posix()}/claimed" 2>/dev/null; then
      mkdir -p "${{@: -2:1}}" && touch "{signals.as_posix()}/made"
      while [ ! -e "{signals.as_posix()}/go" ]; do sleep 0.05; done
    fi ;;
esac
exec "{Path(shutil.which("git")).as_posix()}" "$@"
''', encoding="utf-8", newline="\n")
        hold.chmod(0o755)
        path = hold.parent.as_posix() + os.pathsep + os.environ.get("PATH", "")
        jobs = lambda out: ("jobs", "HEAD", "--base", "HEAD", "--main", "HEAD", "--no-checks", "--out",
                            (tmp / out).as_posix())
        start = lambda out: subprocess.Popen(
            [shutil.which("bash"), "scripts/release-gate.sh", *jobs(out)], cwd=self.repo,
            env=self.gate_env(tmp, "at-once", path), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        first = start("jobs-a")
        self.addCleanup(lambda: first.poll() is None and first.kill())
        try:
            deadline = time.monotonic() + 120
            while not (signals / "made").exists():
                self.assertIsNone(first.poll(), "the first caller ended before making its checkout")
                self.assertLess(time.monotonic(), deadline, "the first caller made no checkout")
                time.sleep(0.05)
            second = start("jobs-b")
            self.addCleanup(lambda: second.poll() is None and second.kill())
            output = second.communicate(timeout=300)[0]
            self.assertEqual(second.returncode, 0, f"SPEC a caller beside a half-made checkout runs:\n{output}")
        finally:
            (signals / "go").touch()
        output = first.communicate(timeout=300)[0]
        self.assertEqual(first.returncode, 0, f"SPEC so does the one paused while making it:\n{output}")
        for out in ("jobs-a", "jobs-b"):
            self.assertTrue(list((tmp / out).glob("*.toml")), f"{out}: no jobs written")
        self.assertEqual(list((tmp / "at-once" / "gate" / "run").glob("*/[0-9]*-*")), [], "SPEC each removes its own")
        self.assertIn("MiB reclaimed", self.run_gate(tmp, "at-once", "clean"), "SPEC a clean after them runs")
        output = self.run_gate(tmp, "at-once", *jobs("jobs-c"))
        self.assertTrue(list((tmp / "jobs-c").glob("*.toml")), f"SPEC and a restart:\n{output}")
        listed = self.git("worktree", "list", "--porcelain")
        self.assertEqual(listed.count("worktree "), 1, f"SPEC no checkout stays registered:\n{listed}")

    def test_what_a_dead_run_left_stops_neither_clean_nor_build(self):
        """PR #60: a code checkout left half made (a directory, not a checkout)
        stopped `build` and `clean` alike, clean behind the bootstrap that refused it. `clean` makes
        no code checkout: it removes what dead invocations left, keeps a live one's, and the build
        runs after it."""
        bash = shutil.which("bash")
        if bash is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        gate = tmp / "stale" / "gate"
        head = self.git("rev-parse", "--short=8", "HEAD")
        # A dead invocation's pid, and a live one's, as the gate's shell numbers them.
        dead = subprocess.run([bash, "-c", "echo $$"], capture_output=True, text=True, check=True).stdout.strip()
        live = subprocess.Popen([bash, "-c", "echo $$; exec sleep 300"], stdout=subprocess.PIPE, text=True)
        self.addCleanup(live.wait)
        self.addCleanup(live.kill)
        alive = live.stdout.readline().strip()
        # This process space's run directory: the one a first start (its help) leaves.
        self.run_gate(tmp, "stale")
        space, = (gate / "run").iterdir()
        for pid in (dead, alive):
            (space / f"{pid}-abcdef" / f"src-{head}").mkdir(parents=True)
        (gate / f"src-{head}").mkdir()  # a19ce1b9's shared code checkout, half made
        output = self.run_gate(tmp, "stale", "clean")
        self.assertIn("MiB reclaimed", output, f"SPEC clean runs:\n{output}")
        self.assertFalse((space / f"{dead}-abcdef").exists(), "SPEC what a dead invocation left goes")
        self.assertTrue((space / f"{alive}-abcdef").exists(), "SPEC a live one's stays")
        output = self.run_gate(tmp, "stale", "build", self.side)
        self.assertIn(f"build {self.side} at {loop}", output, f"SPEC and the build runs:\n{output}")

    def test_clean_asks_only_its_own_process_space(self):
        """PR #60: clean took a pid it couldn't find for a dead run's, and a
        live WSL caller's, asked from Git Bash on the same host and gate directory, lost its code
        checkout under it. Clean asks only its own process space: another space's run stays and is
        reported; what a killed run of its own left goes, its checkout's registration with it."""
        bash = shutil.which("bash")
        if bash is None or os.name == "nt":
            self.skipTest("a killed process group: POSIX")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        gate = tmp / "spaces" / "gate"
        head = self.git("rev-parse", "--short=8", "HEAD")
        # git, but `worktree add` waits once its checkout is made, until the run is killed there.
        signals = tmp / "signals"
        signals.mkdir()
        hold = tmp / "hold" / "git"
        hold.parent.mkdir()
        git = Path(shutil.which("git")).as_posix()
        hold.write_text(f'''#!/usr/bin/env bash
case " $* " in
  *" worktree add "*)
    "{git}" "$@" || exit
    touch "{signals.as_posix()}/made"
    while :; do sleep 0.05; done ;;
esac
exec "{git}" "$@"
''', encoding="utf-8", newline="\n")
        hold.chmod(0o755)
        path = hold.parent.as_posix() + os.pathsep + os.environ.get("PATH", "")
        run = subprocess.Popen([bash, "scripts/release-gate.sh"], cwd=self.repo, start_new_session=True,
                               env=self.gate_env(tmp, "spaces", path),
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(lambda: run.poll() is None and os.killpg(run.pid, signal.SIGKILL))
        deadline = time.monotonic() + 120
        while not (signals / "made").exists():
            self.assertIsNone(run.poll(), "the run ended before making its checkout")
            self.assertLess(time.monotonic(), deadline, "the run made no checkout")
            time.sleep(0.05)
        os.killpg(run.pid, signal.SIGKILL)
        run.wait()
        killed = [checkout.parent for checkout in (gate / "run").rglob(f"src-{head}")]
        self.assertEqual(len(killed), 1, f"the killed run left its checkout: {killed}")
        # Another space's run, live there, under a pid this space doesn't have; its checkout is
        # registered under a path this space can't see (WSL's /mnt/c/... from Git Bash): moved away.
        foreign = gate / "run" / "space-elsewhere" / f"{run.pid}-abcdef"
        checkout = foreign / f"src-{head}"
        foreign.mkdir(parents=True)
        self.git("worktree", "add", "-q", "--detach", str(checkout), "HEAD")
        checkout.rename(foreign / "out-of-view")
        output = self.run_gate(tmp, "spaces", "clean")
        self.assertTrue(foreign.exists(), f"SPEC another process space's run stays:\n{output}")
        self.assertIn("clean: 1 runs of another process space kept", output, "SPEC and is reported")
        self.assertFalse(killed[0].exists(), f"SPEC what a killed run of this space left goes:\n{output}")
        (foreign / "out-of-view").rename(checkout)
        back = subprocess.run(["git", "-C", str(checkout), "rev-parse", "HEAD"], capture_output=True, text=True)
        self.assertEqual(back.stdout.strip(), self.git("rev-parse", "HEAD"),
                         f"SPEC another space's checkout stays registered (Sol, R4 sol-loop S1):\n{back.stderr}")
        listed = self.git("worktree", "list", "--porcelain")
        self.assertEqual(listed.count("worktree "), 2,
                         f"SPEC the killed run's registration goes, the main's and the other space's stay:\n{listed}")

    def test_a_registration_left_without_its_checkout_stops_no_build(self):
        """PR #60: clean prunes no repository-wide
        registrations (another process space's live checkouts are among them), and a build
        checkout of this space's left registered without its directory (a removal killed after its
        .git went, or a clean killed between removing and deregistering) stopped the next build of
        that revision there. Clean deregisters what it removes itself, and the build makes its own
        space's path again over a registration left there: no other space has that path."""
        if shutil.which("bash") is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        self.run_gate(tmp, "left")  # its help: this process space's directory
        build = self.space(tmp / "left" / "gate") / "build" / f"src-{loop[:8]}"
        build.parent.mkdir(parents=True)
        self.git("worktree", "add", "-q", "--detach", str(build), loop)
        (build / ".git").unlink()  # its removal killed halfway, the .git file gone first
        self.run_gate(tmp, "left", "clean")
        self.assertFalse(build.exists(), "clean removed the build directory")
        listed = self.git("worktree", "list", "--porcelain")
        self.assertNotIn(build.name, listed, f"SPEC and its registration with it:\n{listed}")
        # A clean killed between the two: the directory gone, its registration left.
        build.parent.mkdir(parents=True, exist_ok=True)
        self.git("worktree", "add", "-q", "--detach", str(build), loop)
        shutil.rmtree(build)
        output = self.run_gate(tmp, "left", "build", self.side)
        self.assertIn(f"build {self.side} at {loop}", output, f"SPEC the next build makes its checkout:\n{output}")

    def test_a_registration_missing_here_is_never_taken_over(self):
        """PR #60: `worktree add -f` at a path shared by revision took over a
        registration whose directory was missing here, which may be another process space's live
        checkout under the same path (another mount namespace sharing the repository). The build
        makes its checkout under its own space's path: the other checkout stays registered and
        works."""
        if shutil.which("bash") is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        other = tmp / "elsewhere" / "gate" / "build" / f"src-{loop[:8]}"
        other.parent.mkdir(parents=True)
        self.git("worktree", "add", "-q", "--detach", str(other), loop)
        away = other.with_name("out-of-view")
        other.rename(away)
        output = self.run_gate(tmp, "elsewhere", "build", self.side)
        self.assertIn(f"build {self.side} at {loop}", output, f"the build makes its own checkout:\n{output}")
        away.rename(other)
        back = subprocess.run(["git", "-C", str(other), "rev-parse", "HEAD"], capture_output=True, text=True)
        self.assertEqual(back.stdout.strip(), loop, f"SPEC the other checkout stays registered:\n{back.stderr}")

    def test_clean_never_deletes_a_checkout_it_cannot_remove(self):
        """PR #60: where git couldn't remove a checkout, clean's
        fallback deleted it: on shared storage another process space's live harness checkout,
        whose .git names that space's repository mount. Clean deletes only its own space's
        checkouts so; any other it removes by git, or leaves."""
        if shutil.which("bash") is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        head = self.git("rev-parse", "--short=8", "HEAD")
        other = tmp / "shared" / "gate" / f"src-{head}"
        other.parent.mkdir(parents=True)
        self.git("worktree", "add", "-q", "--detach", str(other), "HEAD")
        (other / ".git").unlink()  # Git for Windows hides it, and Windows won't overwrite a hidden file
        (other / ".git").write_text("gitdir: /elsewhere/repository/.git/worktrees/other\n", encoding="utf-8")
        output = self.run_gate(tmp, "shared", "clean")
        self.assertIn("MiB reclaimed", output, f"clean ran:\n{output}")
        self.assertTrue((other / ".gitignore").is_file(), f"SPEC another space's checkout stays:\n{output}")

    def test_a_checkout_past_windows_path_limit_is_made_and_removed(self):
        """The Windows merge check of PR #60's R4 (gate-windows-6e6f0dd18d-1793236830): the gate's
        checkouts lie a few directories down, and under the job's work directory the tree's longest
        path (123 characters) passed Windows' 260: Git for Windows refused to write it, and the gate
        had no checkout to run from. Its checkouts are made, checked and removed whatever the length
        of the paths in them. (A checkout's own root stays within git's: an explicit GIT_DIR, which
        `worktree add` gives its child, must be shorter than PATH_MAX - 40, 220 on Windows,
        core.longpaths or not.) Only Windows has the limit: elsewhere this holds as it is."""
        if shutil.which("bash") is None:
            self.skipTest("needs bash")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        tmp = self.gate_beside(loop)
        # A 193-character path in the gate's commit, by plumbing: never in this checkout's files.
        long = "benches/" + "p" * 90 + "/" + "q" * 90 + ".txt"
        blob = subprocess.run(["git", "-C", self.repo, "hash-object", "-w", "--stdin"], input="a long path\n",
                              capture_output=True, text=True, check=True).stdout.strip()
        self.git("update-index", "--add", "--cacheinfo", f"100644,{blob},{long}")
        commit = self.git("-c", "user.name=t", "-c", "user.email=t@example.org", "commit-tree", self.git("write-tree"),
                          "-p", "HEAD", "-m", "a long path")
        self.git("update-ref", "HEAD", commit)
        name = "long"
        output = self.run_gate(tmp, name)
        self.assertIn("release-gate.sh build REV", output, f"SPEC the code checkout is made and checked:\n{output}")
        self.assertEqual(list((tmp / name / "gate" / "run").glob("*/[0-9]*-*")), [], "SPEC and removed")
        listed = self.git("worktree", "list", "--porcelain")
        self.assertEqual(listed.count("worktree "), 1, f"SPEC its registration with it:\n{listed}")

    def space(self, gate: Path) -> Path:
        """This process space's directory in GATE (release-gate.sh's $SPACE), where the gate's
        runs and checkouts lie."""
        space, = (gate / "run").glob("space-*")
        return space

    def gate_env(self, tmp: Path, name: str, path: str | None = None) -> dict[str, str]:
        """A release-gate.sh run's environment: its gate, binaries and results under TMP/NAME, its
        python3 this Python (bytecode planted for it carries its tag), then PATH (this process's by
        default)."""
        shim = tmp / "shim" / "python3"
        if not shim.exists():
            shim.parent.mkdir()
            shim.write_text(f'#!/usr/bin/env bash\nexec "{Path(sys.executable).as_posix()}" "$@"\n',
                            encoding="utf-8", newline="\n")
            shim.chmod(0o755)
        gate = tmp / name
        return {**os.environ, "NRESE_GATE_DIR": (gate / "gate").as_posix(), "GATE_BIN": (gate / "bin").as_posix(),
                "FLEET_OUT": (gate / "out").as_posix(),
                "PATH": shim.parent.as_posix() + os.pathsep + (path or os.environ.get("PATH", ""))}

    def run_gate(self, tmp: Path, name: str, *command: str, path: str | None = None) -> str:
        """release-gate.sh COMMAND from the test's checkout in gate_env's environment; the output."""
        done = subprocess.run([shutil.which("bash"), "scripts/release-gate.sh", *command], cwd=self.repo,
                              env=self.gate_env(tmp, name, path), capture_output=True, text=True)
        return done.stdout + done.stderr

    def test_the_build_compiles_the_commit_checked(self):
        """PR #54: a replace ref made after the check returned stood
        another engine in for the checked commit's in the checkout the build compiles, and HEAD
        and a clean status didn't show it. release-gate.sh build, from the check to the checkout,
        reads the objects as stored: with no replace ref (the control) and with one made right
        after the check, its worktree holds the commit checked."""
        bash = shutil.which("bash")
        if bash is None or shutil.which("flock") is None:
            self.skipTest("the gate builds on Linux hosts (bash, flock)")
        loop = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        engine = self.commit({self.ENGINE: "pub fn engine() { faster() }\n"}, "another engine", self.side)
        tmp = self.gate_beside(loop)
        # The check as it is; right after it (INJECT), a replace ref standing another engine in.
        (tmp / "shim").mkdir()
        (tmp / "shim" / "python3").write_text(f"""#!/usr/bin/env bash
out=$("{Path(sys.executable).as_posix()}" "$@"); code=$?
case " $* " in *" benches/fast/release_gate.py measured-at "*) [ -z "${{INJECT:-}}" ] || git replace $INJECT ;; esac
printf '%s\\n' "$out"; exit $code
""", encoding="utf-8", newline="\n")
        (tmp / "shim" / "python3").chmod(0o755)
        tree = lambda commit: self.git("rev-parse", f"{commit}^{{tree}}")
        got = {}
        for name, inject in (("no replace ref", ""), ("one made after the check", f"{tree(loop)} {tree(engine)}")):
            gate = tmp / name.replace(" ", "-")
            env = {**os.environ, "NRESE_GATE_DIR": (gate / "gate").as_posix(), "GATE_BIN": (gate / "bin").as_posix(),
                   "FLEET_OUT": (gate / "out").as_posix(), "INJECT": inject,
                   "PATH": (tmp / "shim").as_posix() + os.pathsep + os.environ.get("PATH", "")}
            done = subprocess.run([bash, "scripts/release-gate.sh", "build", self.side], cwd=self.repo, env=env,
                                  capture_output=True, text=True)
            src = self.space(gate / "gate") / "build" / f"src-{loop[:8]}"
            got[name] = tuple((src / p).read_text(encoding="utf-8") if (src / p).exists() else done.stdout + done.stderr
                              for p in (self.ENGINE, self.PERF_LAB))
            if inject:
                self.git("replace", "-d", tree(loop))
        self.assertEqual(got, {name: ("pub fn engine() {}\n", "fn main() { arm(); }\n") for name in got},
                         "SPEC measurement side: the gate compiles the commit it checked")

    def test_a_message_in_another_encoding_is_no_error(self):
        """PR #54: the commit object was decoded in the locale's encoding, so
        a measurement commit whose message is ISO-8859-1 stopped the check with UnicodeDecodeError."""
        message = Path(tempfile.mkdtemp(prefix="measurement-message-"), "message")
        self.addCleanup(shutil.rmtree, message.parent, True)
        message.write_bytes(b"its perf lab, caf\xe9\n")
        self.git("checkout", "-q", "--detach", self.side)
        Path(self.repo, self.PERF_LAB).write_text("fn main() { arm(); }\n", encoding="utf-8")
        self.git("add", self.PERF_LAB)
        self.git("-c", "user.name=t", "-c", "user.email=t@example.org", "-c", "i18n.commitEncoding=ISO-8859-1",
                 "commit", "-q", "-F", str(message))
        commit = self.git("rev-parse", "HEAD")
        self.assertEqual(gate_module.measured_at(self.repo, self.side, {self.side: commit}), commit)

    def test_a_graft_or_a_shallow_boundary_moves_no_parent(self):
        """PR #54: the parent query walked history, so a graft or a shallow
        boundary refused a valid measurement commit; its parent is the one its object names."""
        commit = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        git_dir = Path(self.git("rev-parse", "--absolute-git-dir"))
        for name, text in (("info/grafts", f"{commit} {self.later}\n"), ("shallow", f"{commit}\n")):
            with self.subTest(name):
                (git_dir / name).parent.mkdir(exist_ok=True)
                (git_dir / name).write_text(text, encoding="utf-8")
                try:
                    self.assertEqual(gate_module.measured_at(self.repo, self.side, {self.side: commit}), commit)
                finally:
                    (git_dir / name).unlink()

    def test_a_side_without_a_measurement_commit_is_built_from_itself(self):
        self.assertEqual(gate_module.measured_at(self.repo, self.later, {}), self.later)

    def test_a_measurement_commit_is_built_only_as_its_side(self):
        """Built as a side of its own, it would share its side's build directory under
        another REVISION, and the second of the two builds would be refused."""
        commit = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        with self.assertRaisesRegex(SystemExit, f"is the measurement commit of {self.side[:12]}"):
            gate_module.measured_at(self.repo, commit, {self.side: commit})

    def test_a_job_that_builds_a_side_takes_its_measurement_commit_as_an_input(self):
        commit = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        inputs = gate_module.measurement_inputs(self.repo, self.later, [self.side, self.later, self.side],
                                                {self.side: commit})  # `later` doesn't reach `commit`
        self.assertEqual(inputs, [{"name": f"measure-{self.side[:8]}", "source": {"git": self.repo, "rev": commit}}])

    def test_a_job_takes_no_measurement_commit_its_checkout_already_reaches(self):
        """IB0343-654a: the fleet stages a job's checkout with its history and takes one git
        input (F150), so a measurement commit the checkout reaches is no input of its own; one it doesn't
        reach still is. Both checkouts hold the side itself, so neither takes it as an input."""
        commit = self.commit({self.PERF_LAB: "fn main() { arm(); }\n"}, "its perf lab", self.side)
        holding = self.commit({"README.md": "holds it\n"}, "a checkout that reaches it", commit)
        kept = [{"name": f"measure-{self.side[:8]}", "source": {"git": self.repo, "rev": commit}}]
        with patch.object(gate_module, "measurement_sides", return_value={self.side: commit}):
            self.assertEqual(gate_module.side_inputs(self.repo, holding, [self.side]), [])
            self.assertEqual(gate_module.side_inputs(self.repo, self.later, [self.side]), kept)
            # A replace ref here that gives `later` the commit as a parent reaches it
            # only in this repository, not in the history a job's checkout is staged with.
            self.git("replace", "--graft", self.later, self.side, commit)
            self.assertEqual(gate_module.side_inputs(self.repo, self.later, [self.side]), kept)

    def test_main_and_v1_5_are_measured_at_their_commits(self):
        table = gate_module.tomllib.loads(gate_module.MEASUREMENT_SIDES.read_text(encoding="utf-8"))["side"]
        self.assertTrue({gate_module.MAIN, gate_module.BASE} <= set(table))
        for rev, side in table.items():
            with self.subTest(side=rev):
                self.assertRegex(rev, r"^[0-9a-f]{40}$")
                self.assertRegex(side["commit"], r"^[0-9a-f]{40}$")
                self.assertTrue(re.fullmatch(rf"refs/measure/[a-z0-9]+-{rev[:8]}", side["ref"]), side["ref"])


class PatchKeyedBuilds(unittest.TestCase):
    """The builds of a perf lab patched at build time (before T0) can't be reused after it: their
    identity names the patch. `clean --patch-keyed` lists them, and with --remove their binaries go
    unless a gate used them within GATE_LIVE_HOURS; their IDENTITY, BUILD.txt and SHA256SUMS stay."""

    def test_only_an_unused_patch_keyed_build_loses_its_binaries_and_only_when_asked(self):
        bash = shutil.which("bash")
        if not bash:
            self.skipTest("needs bash")
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp).as_posix()
            setup = f'''
make() {{  # NAME IDENTITY-LINE REF-AGE
  b={t}/bin/$1; mkdir -p "$b/release/examples" "$b/.refs"; echo tool > "$b/release/examples/perf_lab"
  printf 'revision x\\n%s\\nlayout 1\\n' "$2" > "$b/IDENTITY"; echo built > "$b/BUILD.txt"
  (cd "$b" && sha256sum release/examples/perf_lab > SHA256SUMS); touch -d "$3" "$b/.refs/gate-$1"
}}
make bin-unused 'patch perf_lab_watchdog.py 0123456789abcdef' '3 days ago'
make bin-live 'patch perf_lab_watchdog.py 0123456789abcdef' 'now'
make bin-after 'profile release --locked' '3 days ago'
'''
            env = {**os.environ, "NRESE_GATE_DIR": f"{t}/gate", "GATE_BIN": f"{t}/bin", "FLEET_OUT": f"{t}/out"}
            subprocess.run([bash, "-c", setup], env=env, check=True, capture_output=True)

            def clean(*args: str) -> dict[str, str]:
                done = subprocess.run([bash, "scripts/release-gate.sh", "clean", "--patch-keyed", *args], cwd=ROOT,
                                      env=env, capture_output=True, text=True, encoding="utf-8")
                self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                return {line.split("\t")[1]: line.split("\t")[0] for line in done.stdout.splitlines()}

            def binaries() -> set[str]:
                return {d.name for d in Path(tmp, "bin").iterdir() if (d / "release").is_dir()}

            self.assertEqual(clean(), {"bin-unused": "would-release", "bin-live": "kept-live"})
            self.assertEqual(binaries(), {"bin-unused", "bin-live", "bin-after"}, "SPEC: a dry run removes nothing")
            self.assertEqual(clean("--remove"), {"bin-unused": "released-now", "bin-live": "kept-live"})
            self.assertEqual(binaries(), {"bin-live", "bin-after"})
            self.assertEqual({p.name for p in Path(tmp, "bin", "bin-unused").iterdir() if p.is_file()},
                             {"IDENTITY", "BUILD.txt", "SHA256SUMS"}, "SPEC: the record stays")
            self.assertEqual(clean(), {"bin-unused": "released", "bin-live": "kept-live"})
            self.assertTrue(Path(tmp, "out", "patch-keyed-builds.tsv").is_file())
            # The gate's own checkout (of this checkout's commit), if it made one, is under tmp.
            self.assertEqual(remove_checkouts_under(tmp), [], "a checkout this test made stayed registered")

    def test_a_patch_keyed_build_is_never_a_verified_build(self):
        """A gate's pointer or an archive from before T0 could hand a block a build of
        patched source; build_verified, which block, reuse and pack go through, refuses it."""
        bash = shutil.which("bash")
        if not bash:
            self.skipTest("needs bash")
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp).as_posix()
            script = f'''
. scripts/lib/gate-publish.sh
for kind in patched plain; do
  b={t}/bin-$kind; mkdir -p "$b/release"; echo tool > "$b/release/tool"; echo r > "$b/REVISION"
  (cd "$b" && sha256sum release/tool > SHA256SUMS)
  [ $kind = patched ] && echo "patch perf_lab_watchdog.py 0123456789abcdef" > "$b/IDENTITY" || echo "layout 1" > "$b/IDENTITY"
  build_verified "$b" r && echo "$kind verified" || echo "$kind refused"
done
'''
            done = subprocess.run([bash, "-c", script], cwd=ROOT, capture_output=True, text=True, encoding="utf-8")
        self.assertEqual(done.stdout.split("\n")[:2], ["patched refused", "plain verified"], done.stderr)


class AbsentSides(unittest.TestCase):
    """Decided on 11 Nov (IB1347, 2): a side declared absent for a case (the
    catalogue's product gap, or the owner's [[absence]] entry in the policy file of the tree the block
    runs) is never run in the timed blocks."""

    def test_a_declared_absent_side_is_never_run_and_the_block_s_schedule_still_holds(self):
        # Spec: main lacks the case by the catalogue, base by the policy's entry: only the candidate's
        # perf lab runs it; the absent sides' passes carry a record that says so, in the palindrome's
        # place, so the round's schedule check holds; the block exits 0.
        case = {"name": "lab-olympics", "area": "query", "what": "w", "semantics": "none", "data": "none",
                "metric": "p50_ms", "cap_gb": 1, "systems": [], "sweep": [["q01"]],
                "absent": {"main": "supported inference"}}
        ran = []

        def run_case(case_, label, rep):
            ran.append(os.environ["NRESE_FAST_REVISION"])
            return record(case=case_["name"])
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp) / "tree"
            (tree / "benches").mkdir(parents=True)
            (tree / "benches/release-tradeoffs.toml").write_text(
                '[[absence]]\npattern = "lab-*"\nside = "base"\nreason = "its perf lab has no such mode"\n'
                'port = "after v1.5"\napproved = "2026-11-11"\nby = "the maintainer"\nquote = "q"\nsource = "s"\n',
                encoding="utf-8")
            args = argparse.Namespace(side=[f"{s}:bin-{s}:{REVS[s]}" for s in SIDES], block=1, layout=1,
                                      seed=None, measure=None, fresh_copies=None, out=Path(tmp) / "out", batch=False)
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "ROOT", tree), \
                    patch.object(fast, "QUIET_HOME", Path(tmp) / "quiet-home"), \
                    patch.object(fast, "load_cases", return_value=[case]), \
                    patch.object(fast, "select", return_value=[case]), \
                    patch.object(fast, "prepared_inputs", return_value={"errors": [], "sha256": "p" * 64, "files": {}}), \
                    patch.object(fast, "pinned_cpus", return_value=None), \
                    patch.object(fast, "host_state", return_value=DECLARED_HOST), \
                    patch.object(fast, "binaries", return_value={"verified": True}), \
                    patch.object(fast, "case_inputs", return_value={}), \
                    patch.object(fast, "changed_inputs", return_value=[]), \
                    patch.object(fast.manifest, "git", return_value={"commit": HARNESS, "dirty": 0}), \
                    patch.object(fast.manifest, "machine", return_value=MACHINE), \
                    patch.object(fast, "run_case", side_effect=run_case), contextlib.redirect_stdout(io.StringIO()):
                code = fast.block(args)
            written = [json.loads(p.read_text(encoding="utf-8")) for p in sorted((Path(tmp) / "out").glob("pass-*.json"))]
        self.assertEqual(ran, [REVS["cand"]] * 2, "SPEC only the candidate's perf lab runs the case")
        self.assertEqual(code, 0)
        found = {(r["side"], r["run"]): r["records"][0] for r in written}
        for side, why in (("main", "main has no supported inference"),
                          ("base", "absent by the owner's decision: its perf lab has no such mode")):
            for run in (1, 2):
                self.assertEqual(found[(side, run)]["status"], "absent")
                self.assertIn(why, found[(side, run)]["notes"][0])
        passes_ = [{"n": i, "side": r["side"], "path": f"pass-{i}", "report": r} for i, r in enumerate(written, 1)]
        self.assertEqual(gate_module.schedule_errors(passes_, list(SIDES), 1), [])

    def test_every_pass_of_a_block_carries_its_block_s_watch_verdict(self):
        """Spec (timing-guard proposal §2-§4): `fast.py block` watches the whole block, whoever calls
        it (the gate, abba, a set's job), and puts the block's verdict into every pass-*.json; under
        the gate (NRESE_QUIET_STATE) also as the block's quiet-block-<n>.json, which the gate's retry
        reads. The watcher is a stub that reads disturbed."""
        case = {"name": "lab-olympics", "area": "query", "what": "w", "semantics": "none", "data": "none",
                "metric": "p50_ms", "cap_gb": 1, "systems": [], "sweep": [["q01"]]}
        seen = {"verdict": "disturbed", "watcher": 2, "scope": "block", "samples": 9, "unowned_share": 0.4}

        @contextlib.contextmanager
        def stub(scope):
            reading = {}
            yield reading
            reading.update(seen)
        with tempfile.TemporaryDirectory() as tmp:
            args = argparse.Namespace(side=[f"{s}:bin-{s}:{REVS[s]}" for s in SIDES], block=1, layout=1,
                                      seed=None, measure=None, fresh_copies=None, out=Path(tmp) / "out", batch=False)
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "ROOT", Path(tmp) / "tree"), \
                    patch.dict(os.environ, {"NRESE_QUIET_STATE": str(Path(tmp) / "quiet")}), \
                    patch.object(fast, "watched", stub, create=True), \
                    patch.object(fast, "load_cases", return_value=[case]), \
                    patch.object(fast, "select", return_value=[case]), \
                    patch.object(fast, "prepared_inputs", return_value={"errors": [], "sha256": "p" * 64, "files": {}}), \
                    patch.object(fast, "pinned_cpus", return_value=None), \
                    patch.object(fast, "host_state", return_value=DECLARED_HOST), \
                    patch.object(fast, "binaries", return_value={"verified": True}), \
                    patch.object(fast, "case_inputs", return_value={}), \
                    patch.object(fast, "changed_inputs", return_value=[]), \
                    patch.object(fast.manifest, "git", return_value={"commit": HARNESS, "dirty": 0}), \
                    patch.object(fast.manifest, "machine", return_value=MACHINE), \
                    patch.object(fast, "run_case", side_effect=lambda c, label, rep: record(case=c["name"])), \
                    contextlib.redirect_stdout(io.StringIO()):
                fast.block(args)
            written = [json.loads(p.read_text(encoding="utf-8")) for p in sorted((Path(tmp) / "out").glob("pass-*.json"))]
            sidecar = Path(tmp) / "out" / "quiet-block-1.json"
            kept = json.loads(sidecar.read_text(encoding="utf-8")) if sidecar.is_file() else None
        self.assertEqual(len(written), 2 * len(SIDES))
        self.assertEqual([r.get("watch") for r in written], [seen] * len(written))
        self.assertEqual(kept, seen)

    def block_watched_by_a_stub(self, tmp: Path, run_case, env: dict) -> list[dict]:
        """fast.py block's passes, watched by a stub quiet-watch.py (here on any system) that writes a
        quiet verdict at once and exits with STUB_EXIT; its --resume settles a journal by removing it."""
        case = {"name": "lab-olympics", "area": "query", "what": "w", "semantics": "none", "data": "none",
                "metric": "p50_ms", "cap_gb": 1, "systems": [], "sweep": [["q01"]]}
        stub = tmp / "tree" / "scripts" / "lib" / "quiet-watch.py"
        stub.parent.mkdir(parents=True)
        stub.write_text("""import json, os, sys
from pathlib import Path
state = Path(sys.argv[1])
if sys.argv[2:] == ["--resume"]:
    (state / "frozen").unlink()
    sys.exit(0)
(state / "verdict.new").write_text(json.dumps({"verdict": "quiet", "watcher": 2, "samples": 3, "unowned_share": 0.0}))
os.replace(state / "verdict.new", state / "verdict.json")
sys.exit(int(os.environ.get("STUB_EXIT", "0")))
""", encoding="utf-8")
        args = argparse.Namespace(side=[f"{s}:bin-{s}:{REVS[s]}" for s in SIDES], block=1, layout=1,
                                  seed=None, measure=None, fresh_copies=None, out=tmp / "out", batch=False)
        with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "ROOT", tmp / "tree"), \
                patch.object(fast, "unwatchable", return_value=None), patch.object(fast, "QUIET_HOME", tmp / "home", create=True), \
                patch.dict(os.environ, env), \
                patch.object(fast, "load_cases", return_value=[case]), \
                patch.object(fast, "select", return_value=[case]), \
                patch.object(fast, "prepared_inputs", return_value={"errors": [], "sha256": "p" * 64, "files": {}}), \
                patch.object(fast, "pinned_cpus", return_value=None), \
                patch.object(fast, "host_state", return_value=DECLARED_HOST), \
                patch.object(fast, "binaries", return_value={"verified": True}), \
                patch.object(fast, "case_inputs", return_value={}), \
                patch.object(fast, "changed_inputs", return_value=[]), \
                patch.object(fast.manifest, "git", return_value={"commit": HARNESS, "dirty": 0}), \
                patch.object(fast.manifest, "machine", return_value=MACHINE), \
                patch.object(fast, "run_case", side_effect=run_case), contextlib.redirect_stdout(io.StringIO()):
            if "NRESE_QUIET_STATE" not in env:
                os.environ.pop("NRESE_QUIET_STATE", None)  # the default directory (patch.dict restores it)
            fast.block(args)
        return [json.loads(p.read_text(encoding="utf-8")) for p in sorted((tmp / "out").glob("pass-*.json"))]

    def test_a_watcher_that_fails_leaves_its_block_unwatched_whatever_verdict_it_wrote(self):
        """Spec (timing-guard review r1, S2): a watcher whose sampling raised after one quiet sample
        wrote "quiet" from its `finally` and exited non-zero, and the block published clean passes
        from an incomplete watch. Its verdict counts only after a clean exit."""
        with tempfile.TemporaryDirectory() as tmp:
            spawn, started = subprocess.Popen, []

            def run_case(c, label, rep):  # the block lasts until the stub has exited (r2, S7: not ended by the block)
                next(p for p in started if "quiet-watch.py" in str(p.args)).wait(timeout=30)
                return record(case=c["name"])
            with patch.object(fast.subprocess, "Popen", side_effect=lambda *a, **k: started.append(spawn(*a, **k)) or started[-1]):
                written = self.block_watched_by_a_stub(Path(tmp), run_case, {"NRESE_QUIET_STATE": str(Path(tmp) / "quiet"),
                                                                             "STUB_EXIT": "1"})
        self.assertEqual(len(written), 2 * len(SIDES))
        self.assertEqual({r["watch"]["verdict"] for r in written}, {"unwatched"})
        self.assertEqual({r["watch"]["why"] for r in written}, {"watcher failed (exit 1)"})

    @staticmethod
    def dead_run(home: Path) -> Path:
        """A watch directory in `home` of a run no longer alive, its journal unsettled."""
        ended = subprocess.Popen([sys.executable, "-c", "pass"])
        ended.wait()
        (home / str(ended.pid)).mkdir(parents=True)
        (home / str(ended.pid) / "frozen").write_text("pid 51 777 boot-1\n", encoding="utf-8")
        return home / str(ended.pid)

    def test_a_journal_a_dead_run_left_in_the_default_directory_is_resumed_before_the_next_block(self):
        """Spec (timing-guard review r1, S3): without NRESE_QUIET_STATE each run watched from a new
        directory, so a journal a killed watcher left was never found again and what it suspended
        stayed stopped. The next block settles it before it times anything."""
        with tempfile.TemporaryDirectory() as tmp:
            dead = self.dead_run(Path(tmp) / "home")
            left = []

            def run_case(c, label, rep):
                left.append((dead / "frozen").exists())
                return record(case=c["name"])
            self.block_watched_by_a_stub(Path(tmp), run_case, {})
            self.assertEqual((left, dead.exists()), ([False] * 2 * len(SIDES), False))

    @unittest.skipUnless(Path("/proc").is_dir(), "a pid lives while /proc/<pid> does (Linux)")
    def test_a_dead_runs_journal_whose_watcher_still_lives_is_left_alone(self):
        """Spec (timing-guard review r2, S3): a watcher outlives its runner killed mid-block, and can
        still write while a new run settles the journal. Settled only once both are gone."""
        with tempfile.TemporaryDirectory() as tmp:
            dead = self.dead_run(Path(tmp) / "home")
            (dead / "watcher.pid").write_text(str(os.getpid()), encoding="utf-8")  # this test: alive
            self.block_watched_by_a_stub(Path(tmp), lambda c, label, rep: record(case=c["name"]), {})
            self.assertTrue((dead / "frozen").exists())

    def test_of_two_runs_settling_a_dead_runs_directory_only_the_one_whose_claim_came_first_does(self):
        """Spec (timing-guard review r2, S3): two new runs could settle one dead run's directory at
        once. Each claims it by renaming it; one that listed it but lost the rename leaves it alone."""
        with tempfile.TemporaryDirectory() as tmp:
            dead = self.dead_run(Path(tmp))
            first, second = fast.claim(dead), fast.claim(dead)  # both listed it before either renamed
            self.assertEqual((first, second), (dead.with_name(f"{dead.name}.{os.getpid()}"), None))
            self.assertTrue((first / "frozen").exists())

    def test_a_link_at_a_claims_name_is_not_followed_in_a_private_session(self):
        """Spec (timing-guard review r5, S1): in a private session the claim's destination is resolved
        (hosts.evidence_path), so a link at the claim's name moved the dead run's directory to the
        link's target. A link there is no claim: the directory is left where it is."""
        with tempfile.TemporaryDirectory() as tmp:
            dead, elsewhere = self.dead_run(Path(tmp) / "home"), Path(tmp) / "elsewhere"
            elsewhere.mkdir()
            try:
                dead.with_name(f"{dead.name}.{os.getpid()}").symlink_to(elsewhere, target_is_directory=True)
            except OSError:
                self.skipTest("a link needs a privilege on Windows: checked on Linux")
            with patch.object(fast.hosts, "private_session", return_value=True), \
                    contextlib.redirect_stdout(io.StringIO()):
                claimed = fast.claim(dead)
            self.assertEqual((claimed, (dead / "frozen").exists(), list(elsewhere.iterdir())), (None, True, []))

    def test_a_watcher_whose_pid_cannot_be_recorded_is_not_left_running(self):
        """Spec (timing-guard review r5, S2): the watcher started before its watcher.pid was checked and
        written, so a refused or failed write raised with the watcher still running, its pid nowhere
        for a later run to find. A refused path starts none; a failed write stops the one started."""
        for row, refuse in (("refused", True), ("write failed", False)):
            with self.subTest(row), tempfile.TemporaryDirectory() as tmp:
                tree, state, spawn, started = Path(tmp) / "tree", Path(tmp) / "quiet", subprocess.Popen, []
                (tree / "scripts" / "lib").mkdir(parents=True)
                (tree / "scripts" / "lib" / "quiet-watch.py").write_text("import time\ntime.sleep(60)\n", encoding="utf-8")
                (state / "watcher.pid").mkdir(parents=True)  # a directory: the write fails
                checked = fast.hosts.evidence_path

                def evidence_path(path, *a, **k):
                    if refuse and Path(path).name == "watcher.pid":
                        raise ValueError(f"refused: {path}")
                    return checked(path, *a, **k)
                try:
                    with patch.object(fast, "ROOT", tree), patch.object(fast, "unwatchable", return_value=None), \
                            patch.dict(os.environ, {"NRESE_QUIET_STATE": str(state)}), \
                            patch.object(fast.hosts, "evidence_path", side_effect=evidence_path), \
                            patch.object(fast.subprocess, "Popen", side_effect=lambda *a, **k: started.append(spawn(*a, **k)) or started[-1]), \
                            self.assertRaises((ValueError, OSError)):
                        with fast.watched("block"):
                            pass
                    self.assertEqual([p.args for p in started if p.poll() is None], [])
                    self.assertEqual(len(started), 0 if refuse else 1)
                finally:
                    for p in started:
                        p.kill()
                        p.wait()

    def test_settling_a_dead_runs_directory_removes_only_what_a_watch_writes_and_follows_no_link(self):
        """Spec (timing-guard review r2, S6): settling removed any pid-named directory whole, and
        followed a link named like a pid. Only a watch's own files go, and a link is no run's."""
        with tempfile.TemporaryDirectory() as tmp:
            home, elsewhere = Path(tmp) / "home", Path(tmp) / "elsewhere"
            (self.dead_run(home) / "notes.txt").write_text("a stranger's", encoding="utf-8")
            elsewhere.mkdir()
            (elsewhere / "frozen").write_text("pid 52 778 boot-1\n", encoding="utf-8")
            with contextlib.suppress(OSError):  # a link needs a privilege on Windows: then checked on Linux only
                (home / self.dead_run(Path(tmp) / "pids").name).symlink_to(elsewhere, target_is_directory=True)
            self.block_watched_by_a_stub(Path(tmp), lambda c, label, rep: record(case=c["name"]), {})
            self.assertEqual([p.name for p in home.glob("*/*") if not p.parent.is_symlink()], ["notes.txt"])
            self.assertTrue((elsewhere / "frozen").exists())

    def test_a_dead_runs_journal_that_is_a_link_is_neither_resumed_nor_removed(self):
        """Spec (timing-guard review r3, S9): settling resumed a `frozen` that is a link, acting on its
        target as a journal. Only a journal that is a file is resumed; a link is left there."""
        with tempfile.TemporaryDirectory() as tmp:
            home, target = Path(tmp) / "home", Path(tmp) / "elsewhere"
            target.write_text("pid 53 779 boot-1\n", encoding="utf-8")
            dead = self.dead_run(home)
            (dead / "frozen").unlink()
            try:
                (dead / "frozen").symlink_to(target)
            except OSError:
                self.skipTest("a link needs a privilege on Windows: checked on Linux")
            self.block_watched_by_a_stub(Path(tmp), lambda c, label, rep: record(case=c["name"]), {})
            self.assertEqual(target.read_text(encoding="utf-8"), "pid 53 779 boot-1\n")
            self.assertEqual([(p.name, (p / "frozen").is_symlink()) for p in home.iterdir()], [(dead.name, True)])


class DeclaredHost(unittest.TestCase):
    """A timed block runs only on a host in the state it declares (hosts.toml `config`: its governor, the
    background processes it keeps; scripts/hosts/hygiene.py undeclared()), and a round whose host left that
    state in any pass, or whose state wasn't checked against it, has no verdict. A host that is wrong
    throughout passes the between-passes policy check, so only its declaration can catch it."""

    def block(self, state):
        case = {"name": "lab-olympics", "area": "query", "what": "w", "semantics": "none", "data": "none",
                "metric": "p50_ms", "cap_gb": 1, "systems": [], "sweep": [["q01"]]}
        ran = []
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp) / "tree"
            (tree / "benches").mkdir(parents=True)
            args = argparse.Namespace(side=[f"{s}:bin-{s}:{REVS[s]}" for s in SIDES], block=1, layout=1,
                                      seed=None, measure=None, fresh_copies=None, out=Path(tmp) / "out", batch=False)
            err = io.StringIO()
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "ROOT", tree), \
                    patch.object(fast, "QUIET_HOME", Path(tmp) / "quiet-home"), \
                    patch.object(fast, "load_cases", return_value=[case]), \
                    patch.object(fast, "select", return_value=[case]), \
                    patch.object(fast, "prepared_inputs", return_value={"errors": [], "sha256": "p" * 64, "files": {}}), \
                    patch.object(fast, "pinned_cpus", return_value=None), \
                    patch.object(fast, "host_state", return_value=state), \
                    patch.object(fast, "binaries", return_value={"verified": True}), \
                    patch.object(fast, "case_inputs", return_value={}), \
                    patch.object(fast, "changed_inputs", return_value=[]), \
                    patch.object(fast.manifest, "git", return_value={"commit": HARNESS, "dirty": 0}), \
                    patch.object(fast.manifest, "machine", return_value=MACHINE), \
                    patch.object(fast, "run_case", side_effect=lambda c, label, rep: ran.append(label) or record()), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
                code = fast.block(args)
            written = sorted(p.name for p in (Path(tmp) / "out").glob("pass-*.json"))
        return code, ran, written, err.getvalue()

    def test_a_block_on_a_host_out_of_its_declared_state_runs_no_case_and_writes_no_pass(self):
        for state in ({**DECLARED_HOST, "undeclared": ["governor powersave, declared performance"]},
                      None,  # no state could be read
                      {"problems": ["hygiene.py failed: x"]}):  # read, but not against the declaration
            code, ran, written, err = self.block(state)
            self.assertEqual((code, ran, written), (75, [], []), state)
            self.assertIn("declared state", err)
        self.assertIn("governor powersave, declared performance", self.block(
            {**DECLARED_HOST, "undeclared": ["governor powersave, declared performance"]})[3])

    def test_a_block_on_a_host_in_its_declared_state_runs(self):
        code, ran, written, _ = self.block(DECLARED_HOST)
        self.assertEqual(code, 0)
        self.assertEqual(len(ran), 6)
        self.assertEqual(len(written), 6)

    def test_a_pass_that_met_the_host_out_of_its_declared_state_is_an_error_in_the_verdict(self):
        ps = passes()
        for p in ps:
            p["report"]["host_state"] = copy.deepcopy(DECLARED_HOST)
            p["report"]["host_state_finished"] = copy.deepcopy(DECLARED_HOST)
        self.assertFalse([e for e in run_gate(ps)["errors"] if "declared" in e])
        # The governor changed during pass 4: its finished state says so.
        ps[3]["report"]["host_state_finished"]["undeclared"] = ["governor powersave, declared performance"]
        errors = [e for e in run_gate(ps)["errors"] if "declared state" in e]
        self.assertEqual(len(errors), 1)
        self.assertIn("governor powersave, declared performance", errors[0])
        self.assertIn("4", errors[0])

    def test_a_pass_whose_host_state_was_not_checked_against_its_declaration_is_an_error(self):
        ps = passes()
        for p in ps:
            p["report"]["host_state"] = copy.deepcopy(DECLARED_HOST)
        del ps[2]["report"]["host_state"]["undeclared"]
        self.assertTrue(any("not checked against its declaration" in e for e in run_gate(ps)["errors"]))

    def test_host_check_writes_the_state_and_exits_75_out_of_the_declared_state(self):
        """`fast.py host-check --out FILE`: a lead's own timed job's first step; its record holds the
        host's state (governor included) and it stops when the host isn't in its declared state."""
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "host-state.json"
            for state, code in ((DECLARED_HOST, 0), ({**DECLARED_HOST, "undeclared": ["localsearch-3 runs"]}, 75),
                                (None, 75)):
                with patch.object(fast, "host_state", return_value=state), \
                        contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(fast.host_check(argparse.Namespace(out=out)), code, state)
                self.assertEqual(json.loads(out.read_text(encoding="utf-8")), state)

    def test_a_pass_whose_start_or_end_reading_failed_or_is_missing_is_an_error(self):
        """A native pass is checked at both ends: a reading that failed (hygiene.py's problems only), or
        none at all, is never taken for a host in its declared state."""
        for broken in ({"problems": ["hygiene.py failed: x"]}, None):
            for key in ("host_state", "host_state_finished"):
                ps = passes()
                if broken is None:
                    del ps[4]["report"][key]
                else:
                    ps[4]["report"][key] = copy.deepcopy(broken)
                errors = [e for e in run_gate(ps)["errors"] if "not checked against its declaration" in e]
                self.assertEqual(len(errors), 1, (broken, key))
                self.assertIn("5", errors[0])

    def test_the_declaration_is_the_config_in_force_and_an_unresolved_one_is_none(self):
        """declared_state(): None where this host or its configuration can't be resolved (a job without
        the overlay), which fails closed; {} only for a configuration that declares neither key."""
        config = {"since": "2026-10-12", "governor": "performance", "note": "private text"}
        for found, entry, want in ((None, None, None), (("h", {}), None, None), (("h", {}), {"since": "x"}, {}),
                                   (("h", {}), config, {"governor": "performance"})):
            with patch.object(fast.hosts, "current", return_value=found), \
                    patch.object(fast.hosts, "configuration", return_value=entry):
                self.assertEqual(fast.declared_state(), want, (found, entry))

    def test_a_host_whose_declaration_is_unresolved_is_not_in_its_declared_state(self):
        def launched(start, argv, **kwargs):
            seen.append(argv)
            return subprocess.CompletedProcess(argv, 0, json.dumps({"problems": []}), "")
        seen = []
        with patch.object(fast, "declared_state", return_value=None), patch.object(fast, "on_linux", return_value=True), \
                patch.object(fast, "RUNTIME", "native"), patch.object(fast, "pinned_cpus", return_value=None), \
                patch.object(fast.hosts, "launch", launched):
            state = fast.host_state()
        self.assertNotIn("--declared", seen[0])
        self.assertIn("declaration", fast.undeclared_host(state))

    def test_host_check_never_writes_private_evidence_into_the_checkout(self):
        # On a fleet host and in a session with neither the fleet nor the overlay alike: the host's state is private
        # whoever runs it.
        # The test's own folder inside the checkout: nothing there but what a faulty host_check would write.
        inside = tempfile.TemporaryDirectory(dir=fast.hosts.ROOT)
        self.addCleanup(inside.cleanup)
        out = Path(inside.name) / "host-state.json"
        for fleet in (True, False):
            with patch.dict(os.environ, {"FLEET_HOST": "timed-host"} if fleet else {}), \
                    patch.object(fast.hosts, "private_session", return_value=fleet), \
                    patch.object(fast, "host_state", return_value=DECLARED_HOST), \
                    contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
                code = fast.host_check(argparse.Namespace(out=out))
            self.assertFalse(out.exists(), fleet)
            self.assertNotEqual(code, 0, fleet)


LADDER = {"name": "ladder", "area": "access", "what": "w", "semantics": "owl2-rl", "data": "none", "metric": "x_ms",
          "cap_gb": 1, "systems": [], "sweep": [["--support-sets", "4"], ["--support-sets", "16"]],
          "page_cache": ["warm", "cold"]}
SOLO = {"name": "solo", "area": "query", "what": "w", "semantics": "none", "data": "none", "metric": "p50_ms",
        "cap_gb": 1, "systems": [], "sweep": [["q01"]]}


class ReversedSweep(unittest.TestCase):
    """The cases a gate names (GATE_REVERSED) run once more per side at the end of each block with their sweep
    entries in reverse order, so that "the case is slower" can be told from "slower in that place of its
    sequence": the row is read in the block's order, this run beside it. The run is no row: it isn't a record of
    the pass, enters no comparison, family or floor, and its failure fails no block."""

    def block(self, cases, env, run_case):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp) / "tree"
            (tree / "benches").mkdir(parents=True)
            args = argparse.Namespace(side=[f"{s}:bin-{s}:{REVS[s]}" for s in SIDES], block=1, layout=1,
                                      seed=None, measure=None, fresh_copies=None, out=Path(tmp) / "out", batch=False)
            with patch.object(fast, "RUNTIME", "native"), patch.object(fast, "ROOT", tree), \
                    patch.dict(os.environ, env), \
                    patch.object(fast, "QUIET_HOME", Path(tmp) / "quiet-home"), \
                    patch.object(fast, "load_cases", return_value=cases), \
                    patch.object(fast, "select", return_value=cases), \
                    patch.object(fast, "prepared_inputs", return_value={"errors": [], "sha256": "p" * 64, "files": {}}), \
                    patch.object(fast, "pinned_cpus", return_value=None), \
                    patch.object(fast, "host_state", return_value=DECLARED_HOST), \
                    patch.object(fast, "binaries", return_value={"verified": True}), \
                    patch.object(fast, "case_inputs", return_value={}), \
                    patch.object(fast, "changed_inputs", return_value=[]), \
                    patch.object(fast.manifest, "git", return_value={"commit": HARNESS, "dirty": 0}), \
                    patch.object(fast.manifest, "machine", return_value=MACHINE), \
                    patch.object(fast, "run_case", side_effect=run_case), contextlib.redirect_stdout(io.StringIO()):
                if "GATE_REVERSED" not in env:
                    os.environ.pop("GATE_REVERSED", None)  # patch.dict restores it
                code = fast.block(args)
            written = [json.loads(p.read_text(encoding="utf-8")) for p in sorted((Path(tmp) / "out").glob("pass-*.json"))]
        return code, written

    def test_the_reversed_plan_runs_the_later_entries_first_each_with_its_own_cache_order(self):
        # Spec: the sweep entries in reverse, each entry's processes in their own order, so the first process is
        # still warm (it runs the setup: an emptied mode can't come first), each identity marked reversed.
        plan = fast.reversed_plan(fast.invocation_plan(LADDER))
        self.assertEqual([(i["sweep"], i["cache"]) for i in plan], [(1, "warm"), (1, "cold"), (0, "warm"), (0, "cold")])
        self.assertEqual({i["order"] for i in plan}, {"reversed"})
        self.assertNotIn(plan[0]["cache"], fast.EMPTIED)

    def test_a_reversed_run_launches_the_later_entries_first(self):
        # Spec: what run_case(..., sweep_order="reversed") measures, down to the processes it launches.
        case = {**LADDER, "args": [], "queries": "", "repeat": 1}
        launched = []
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)

            def measured(name, cap, argv, env=None, timeout=None):
                launched.append(argv[-1].rsplit("'--support-sets' ", 1)[1].strip("'"))
                (scratch / "ladder.json").write_text(json.dumps({"peak_mib": 100, "support": {"first": {"read_ms": 5}}}))
                return 0, "", "", 1
            with patch.object(fast, "SCRATCH", scratch), patch.object(fast, "container", measured), \
                    patch.object(fast, "page_cache_modes", return_value=(["warm", "cold"], "")), \
                    patch.object(fast, "drop_page_cache", return_value=True):
                record = fast.measure(case, "rev", 1, {}, {}, "none", sweep_order="reversed")
                plain = fast.measure(case, "seq", 1, {}, {}, "none")
        self.assertEqual(launched, ["16", "16", "4", "4", "4", "4", "16", "16"])
        self.assertEqual({o["identity"].get("order") for o in record["observations"]}, {"reversed"})
        self.assertEqual({o["identity"].get("order") for o in plain["observations"]}, {None})

    def test_a_named_case_runs_once_more_per_side_reversed_beside_its_rows(self):
        calls = []

        def run_case(case, label, rep, **kw):
            calls.append((case["name"], kw.get("sweep_order")))
            return record(case=case["name"])
        code, written = self.block([LADDER, SOLO], {"GATE_REVERSED": "ladder,solo,not-in-this-block"}, run_case)
        self.assertEqual(code, 0)
        # The block's palindrome as ever, then the named case once per side, reversed, after every row's run.
        self.assertEqual(calls[:12], [(c, None) for c in ("ladder", "solo") for _ in range(6)])
        self.assertEqual(calls[12:], [("ladder", "reversed")] * len(SIDES))
        for report_ in written:
            self.assertEqual([r["case"] for r in report_["records"]], ["ladder", "solo"], "SPEC rows unchanged")
            beside = report_.get("beside")
            if report_["run"] == 2:
                self.assertIsNone(beside, "SPEC once per side: in its first run's pass")
                continue
            by_case = {r["case"]: r for r in beside}
            self.assertEqual(by_case["ladder"]["order"], "reversed")
            # A named case of one entry has nothing to reverse: said, not run; another block's case: nothing.
            self.assertEqual(by_case["solo"]["status"], "not run")
            self.assertIn("one sweep entry", by_case["solo"]["notes"][0])
            self.assertNotIn("not-in-this-block", by_case)

    def test_a_failed_reversed_run_fails_no_block(self):
        def run_case(case, label, rep, **kw):
            return record(case=case["name"], status="failed" if kw.get("sweep_order") else "ok")
        code, written = self.block([LADDER], {"GATE_REVERSED": "ladder"}, run_case)
        self.assertEqual(code, 0)
        self.assertEqual({r["beside"][0]["status"] for r in written if r["run"] == 1}, {"failed"})

    def test_without_a_named_case_a_block_runs_as_before(self):
        calls = []
        code, written = self.block([LADDER, SOLO], {},
                                   lambda case, label, rep: calls.append(case["name"]) or record(case=case["name"]))
        self.assertEqual((code, len(calls)), (0, 12))
        self.assertFalse([r for r in written if "beside" in r])

    def sided(self, seq, rev, failed=()):
        """A round's passes (one block per value) whose ladder reads seq[side][block - 1] in the block's order and
        rev[side][block - 1] reversed: each a record's median, its samples of uneven counts and skewed around it, so
        a mean is not it (both series alike). `failed`: the (side, block) whose reversed run failed."""
        def samples(value):
            return {"--support-sets 4": [value - 10, value, value + 50],
                    "--support-sets 16": [value * 2 - 1, value * 2, value * 2 + 30, value * 2 + 40, value * 2 + 2]}

        def records_of(side, n):
            return [record(case="ladder", samples=samples(seq[side][(n - 1) // 6]))]
        ps = passes(records_of, blocks=len(seq["cand"]))
        for p in ps:
            if p["report"]["run"] == 1:
                side, block = p["side"], p["report"]["block"]
                status = "failed" if (side, block) in failed else "ok"
                p["report"]["beside"] = [{**record(case="ladder", samples=samples(rev[side][block - 1]), status=status),
                                          "order": "reversed"}]
        return ps

    def test_the_report_shows_each_series_in_sequence_and_reversed_and_tests_neither(self):
        # Spec: each ratio is the median over the blocks where both sides read of the block's candidate value
        # against its baseline value, each a median of the side's passes there and each pass's value its samples'
        # median. Three blocks of ratios 1.0, 1.1 and 1.6 (in sequence 1.4, 1.5, 2.2): their mean, a pooled median
        # and the samples' means all differ from it.
        seq = {"cand": [2100.0, 1650.0, 2200.0], "base": [1500.0, 1100.0, 1000.0], "main": [1500.0] * 3}
        rev = {"cand": [1500.0, 1210.0, 1600.0], "base": [1500.0, 1100.0, 1000.0], "main": [1500.0] * 3}
        ps = self.sided(seq, rev)
        rows = {(r["series"], r["baseline"]): r for r in run_gate(ps)["sweep_orders"]}
        self.assertEqual(set(rows), {(s, b) for s in ("--support-sets 4", "--support-sets 16") for b in ("base", "main")})
        row = rows[("--support-sets 4", "base")]
        self.assertEqual(row["case"], "ladder")
        self.assertAlmostEqual(row["in_sequence"], 1.5)
        self.assertAlmostEqual(row["reversed"], 1.1)
        self.assertEqual((row["blocks"], row["unread"]), (3, {}))
        # A reversed run that failed on one side leaves its block out on both: never a candidate's good blocks
        # against a baseline's other ones.
        one = {(r["series"], r["baseline"]): r
               for r in run_gate(self.sided(seq, rev, failed={("cand", 3)}))["sweep_orders"]}[("--support-sets 4", "base")]
        self.assertAlmostEqual(one["reversed"], statistics.median([1.0, 1.1]))
        self.assertEqual((one["blocks"], one["unread"]), (2, {"cand": {"failed": 1}}))
        # Disjoint blocks, and a side with no reading at all: the row stays, with no ratio, 0 blocks and what failed.
        for failed, unread in (({("cand", 2), ("cand", 3), ("base", 1)}, {"cand": {"failed": 2}, "base": {"failed": 1}}),
                               ({("cand", 1), ("cand", 2), ("cand", 3)}, {"cand": {"failed": 3}})):
            got = {(r["series"], r["baseline"]): r for r in run_gate(self.sided(seq, rev, failed=failed))["sweep_orders"]}
            self.assertEqual(set(got), set(rows), failed)
            kept = got[("--support-sets 4", "base")]
            self.assertIsNone(kept["reversed"], failed)
            self.assertAlmostEqual(kept["in_sequence"], 1.5)
            self.assertEqual((kept["blocks"], kept["unread"]), (0, unread), failed)
            self.assertIn("failed", gate_module.render(run_gate(self.sided(seq, rev, failed=failed))))
        # Outside the family: the round's tests are the same with the reversed runs as without them.
        plain = self.sided(seq, rev)
        for p in plain:
            p["report"].pop("beside", None)
        with_, without = run_gate(ps), run_gate(plain)
        self.assertEqual(without["sweep_orders"], [])
        for key in ("family", "pvalues", "flagged", "comparisons", "errors", "blocking"):
            self.assertEqual(with_[key], without[key], key)
        text = gate_module.render(with_)
        self.assertIn("in sequence", text)
        self.assertIn("reversed", text)

    def test_a_named_case_that_was_not_run_reversed_has_its_row(self):
        # Spec: a named case its block couldn't run reversed (a harness whose catalogue gives it one sweep entry)
        # keeps its rows, with the reason, never vanishes.
        ps = passes(lambda side, n: [record(case="solo")])
        for p in ps:
            if p["report"]["run"] == 1:
                p["report"]["beside"] = [{"case": "solo", "status": "not run", "order": "reversed",
                                          "notes": ["one sweep entry: nothing to reverse"]}]
        rows = run_gate(ps)["sweep_orders"]
        self.assertEqual({(r["case"], r["series"], r["baseline"]) for r in rows},
                         {("solo", s, b) for s in ("q01", "q06") for b in ("base", "main")})
        # Each row names its own two sides' runs that read nothing.
        for r in rows:
            self.assertEqual(r["unread"], {s: {"not run": 2} for s in ("cand", r["baseline"])}, r)
            self.assertEqual((r["reversed"], r["blocks"]), (None, 0), r)

    def test_a_named_series_read_in_neither_order_has_its_row(self):
        # Spec: a series the case's runs carry but never read (null samples on every pass, in sequence and
        # reversed) keeps its own rows, with no ratio and no block, beside the series that read.
        def samples():
            return {"q01": [10.0, 10.1, 9.9], "cold/q01/first": [None, None, None]}
        ps = passes(lambda side, n: [record(case="solo", samples=samples())])
        for p in ps:
            if p["report"]["run"] == 1:
                p["report"]["beside"] = [{**record(case="solo", samples=samples()), "order": "reversed"}]
        rows = {(r["series"], r["baseline"]): r for r in run_gate(ps)["sweep_orders"]}
        self.assertEqual(set(rows), {(s, b) for s in ("q01", "cold/q01/first") for b in ("base", "main")})
        for b in ("base", "main"):
            self.assertEqual(rows[("q01", b)]["blocks"], 2)
            unread = rows[("cold/q01/first", b)]
            self.assertEqual((unread["in_sequence"], unread["reversed"], unread["blocks"]), (None, None, 0))

    def test_a_part_s_minutes_count_the_reversed_runs(self):
        # Spec: each block that holds a named case runs it once more per timed side: that time is planned too.
        measure = {"ladder": {"seconds": 120}, "solo": {"seconds": 60}}
        blocks_ = [["ladder", "solo"], ["solo"]]
        plain = gate_module.plan_minutes(1, 3, blocks_, measure)
        named = gate_module.plan_minutes(1, 3, blocks_, measure, reversed_cases=["ladder"])
        self.assertAlmostEqual(named["timed_min"] - plain["timed_min"], 3 * 120 / 60)

    def test_the_gate_s_jobs_carry_the_named_cases_into_every_round(self):
        ladder = "support-ladder-256-capped"  # two sweep entries
        with tempfile.TemporaryDirectory() as tmp:
            sized = harness_commit(Path(tmp) / "sized", lubm_size=(6, 4))
            where = (Path(tmp) / "sized").as_posix()
            named = gate_module.jobs(sized, sized, where, "rg-test", 2, f"shacl-lubm,{ladder}", checks=False,
                                     reversed_cases=ladder)["rg-test-timed"]
            plain = gate_module.jobs(sized, sized, where, "rg-test", 2, f"shacl-lubm,{ladder}", checks=False)["rg-test-timed"]
            # A case of one sweep entry has nothing to reverse: refused when planned, never charged or run.
            with self.assertRaisesRegex(SystemExit, "one sweep entry"):
                gate_module.jobs(sized, sized, where, "rg-test", 2, "shacl-lubm", checks=False, reversed_cases="shacl-lubm")
        self.assertEqual(named["env"]["GATE_REVERSED"], ladder)
        self.assertNotIn("GATE_REVERSED", plain["env"])
        # The part's minutes: each of its blocks runs the ladder once more on each timed side (a minute uncalibrated).
        blocks_ = int(plain["env"]["GATE_MIN_BLOCKS"])
        self.assertAlmostEqual(named["_plan"]["timed_min"] - plain["_plan"]["timed_min"], 3 * blocks_)
        # Round 2 runs them too: its job reads them from round 1's context (release-gate.sh report --context), and
        # charges the reversed run once per timed side: a main that is base's build runs nothing.
        first = run_gate(passes(slower(1.08)), context={**CONTEXT, "reversed": "lab-olympics"})
        plain_first = run_gate(passes(slower(1.08)))
        for r in (first, plain_first):  # round 1's measured seconds a pass: two minutes on every side
            r["case_seconds"] = {"lab-olympics": {side: 120.0 for side in ("cand", "base", "main")}}
        aliased = copy.deepcopy(first)
        aliased["baselines"]["main"] = aliased["baselines"]["base"]
        aliased_plain = copy.deepcopy(plain_first)
        aliased_plain["baselines"]["main"] = aliased_plain["baselines"]["base"]
        # A gate of one build on every side (the noise floor's): the candidate and base are both timed.
        same, same_plain = copy.deepcopy(aliased), copy.deepcopy(aliased_plain)
        for r in (same, same_plain):
            r["candidate"]["revision"] = r["baselines"]["base"]
        with patch.object(gate_module, "checkout_rev", lambda checkout, cand, harness: harness):
            job, plain_job = gate_module.confirm_job([first], "C:/repo"), gate_module.confirm_job([plain_first], "C:/repo")
            two, two_plain = gate_module.confirm_job([aliased], "C:/repo"), gate_module.confirm_job([aliased_plain], "C:/repo")
            one, one_plain = gate_module.confirm_job([same], "C:/repo"), gate_module.confirm_job([same_plain], "C:/repo")
        self.assertEqual(job["env"]["GATE_REVERSED"], "lab-olympics")
        self.assertNotIn("GATE_REVERSED", plain_job["env"])
        n = int(job["env"]["GATE_MIN_BLOCKS"])
        self.assertEqual(job["est_min"] - plain_job["est_min"], 3 * 2 * n)
        self.assertEqual(two["est_min"] - two_plain["est_min"], 2 * 2 * int(two["env"]["GATE_MIN_BLOCKS"]))
        self.assertEqual(one["est_min"] - one_plain["est_min"], 2 * 2 * int(one["env"]["GATE_MIN_BLOCKS"]))


if __name__ == "__main__":
    unittest.main()
