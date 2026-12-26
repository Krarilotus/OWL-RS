"""Comparison jobs on the fleet: `fast.py compete` on named cases beside their comparators, each job timing the
release gate's build of a named NRESE revision (NRESE_TARGET_VOLUME).

    compete_fleet.py --cases A,B --nrese REV --out DIR [--host HOST] [--systems S,T] [--runs 3] [--cpus 8]
                     [--start-within MIN] [--est-min MIN]

One job per case and kind of comparator (the suite's stores, the DL kit's reasoners, Nemo's own program): every
container of a job runs under its one declared memory and CPU count (fleet Spec 9, fast.run_args), NRESE's and
its comparators' alike, so a job's systems compete on the same resources (benches/PROTOCOL.md). Writes each job's
TOML into DIR and prints its id and memory, and each comparator no job runs with its reason; nothing is submitted (`fleet submit DIR/*.toml`). Each job waits on free capacity (purpose background) and never starts
after --start-within minutes; its results (compete.json, the suite's runs) are its fleet results.
"""
from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

import compete
import fast
import release_gate as rg
from suitekit import hosts

# The CPUs the step really gets, before any work: the least of nproc and of every quota and cpuset from its own cgroup up to the
# root; a limit that isn't there is none. 0 where that cgroup can't be found, or a limit there can't be read. Fewer than the plan's, and the job stops. Kept in cores.txt and compete.json.
CORES = ("""root=${NRESE_CGROUPS:-/sys/fs/cgroup}; """
         """own=$(sed -n 's/^0:://p' "${NRESE_MEMBERSHIP:-/proc/self/cgroup}" 2>/dev/null || :); """
         """NRESE_STEP_CORES=$(at=$root$own; if [ -n "$own" ] && [ -d "$at" ]; then while :; do """
         """[ -x "$at" ] || echo unreadable; for limit in "$at/cpu.max" "$at/cpuset.cpus.effective"; do [ ! -e "$limit" ] || """
         """{ line=$(cat "$limit" 2>/dev/null) && [ "$line" ] && echo "$line"; } || echo unreadable; done; """
         """[ "$at" != "$root" ] || break; at=${at%/*}; done; fi | """
         """awk -v least="$(nproc)" -v asked="$NRESE_SUITE_CPUS" '$1 == "unreadable" { lost = 1; next } { seen = 1; n = least + 0 } NF == 2 && $1 != "max" { n = $1 / $2 } """
         """NF == 1 { n = 0; k = split($1, part, ","); for (i = 1; i <= k; i++) n += split(part[i], e, "-") == 2 ? e[2] - e[1] + 1 : 1 } """
         """n < least + 0 { least = n } """
         """END { least = seen && !lost ? least + 0 : 0; printf "%.12g", least; exit !(asked + 0 > 0 && least >= asked + 0) }') && enough=1 || enough=; """
         """export NRESE_STEP_CORES; echo "$NRESE_STEP_CORES of $NRESE_SUITE_CPUS" > "$FLEET_OUT/cores.txt"; [ "$enough" ] || { """
         """echo "stopped before any work: the step gets $NRESE_STEP_CORES CPUs, its plan asks for $NRESE_SUITE_CPUS" >&2; exit 4; }; """)
# The step: that check, the gate's build of the revision (its directory by bin_of), then compete on that build.
STEP = ('set -e; export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"; ' + CORES + 'rev=$1; case=$2; systems=$3; runs=$4; '
        'export NRESE_GATE_DIR="$HOME/owlrs/$GATE_NAME" GATE="$HOME/owlrs/$GATE_NAME" GATE_BIN="$HOME/owlrs/gate-v2-bin"; '
        'trap "bash scripts/release-gate.sh clean; docker image rm nrese-bench/dl-reference:$GATE_NAME >/dev/null 2>&1 || true" EXIT; '
        # The fleet runs a step its host stopped once more under the same id: the pins of the stopped run name images
        # that are gone or built anew below. This is the job's one step, so nothing timed before it keeps them.
        '(. scripts/lib/ns.sh; rm -f "$(ns_pins_file "$PWD")"); '
        'bash scripts/release-gate.sh build "$rev"; bin=$(. scripts/lib/gate-publish.sh; bin_of "$rev"); '
        'test -x "$bin/release/nrese-server" || { echo "no build of $rev at $bin"; exit 1; }; '
        # The DL kit's image of this checkout, never an older one the host has under the shared tag, which stays as it is.
        'if [ "$5" = dl ]; then export NRESE_DL_IMAGE="nrese-bench/dl-reference:$GATE_NAME"; '
        'docker build -q -t "$NRESE_DL_IMAGE" benches/reasoning/dl; fi; '
        # The suite's client, where compete's suite run looks for it (CARGO_TARGET_DIR: the checkout's target).
        'bash scripts/cargo-guarded.sh build --release --locked --manifest-path benches/nrese-bench-harness/Cargo.toml; '
        'NRESE_TARGET_VOLUME="$bin" NRESE_FAST_REVISION="$rev" NRESE_FAST_RUNTIME=docker QUEUE_RESULTS="$FLEET_OUT/compete" '
        'uv run --no-project python -B benches/fast/fast.py compete --cases "$case" --systems "$systems" --runs "$runs"')


def kind(case: dict, system: str, semantics: str) -> tuple[str | None, str]:
    """Which of compete's runners a comparator goes to, or None and why these jobs don't run it."""
    of, why = compete.runner(case, system, semantics)
    if of == "rewritten":
        return None, "rewritten queries: their printer takes other memory than the job declares"
    return of, why


def memory_gb(case: dict, of: str) -> int:
    """The memory compete gives every container of a case's runner (compete.suite_run, dl_run, nemo_run): NRESE's and
    the comparators'."""
    cap = int(case["cap_gb"])
    return {"suite": max(cap, 8), "dl": max(cap, compete.DL_MEMORY_GB), "nemo": cap}[of]


def jobs(cases: list[dict], nrese: str, *, runs: int, cpus: int, start_within_min: int, host: str | None, harness: str,
         systems: set[str] | None, est_min: int = 60) -> tuple[list[dict], list[str]]:
    """The jobs for `cases` on NRESE revision `nrese`, and what no job runs ("CASE system:semantics (why)")."""
    out, skipped = [], []
    for case in cases:
        kinds: dict[str, list[str]] = {}
        declared = compete.comparators(case, systems)
        if not declared:
            skipped.append(f"{case['name']} (declares {'none of the systems asked for' if case['systems'] else 'no comparator'})")
        for system, semantics in declared:
            of, why = kind(case, system, semantics)
            if of is None:
                skipped.append(f"{case['name']} {system}:{semantics} ({why})")
            else:
                kinds.setdefault(of, []).append(f"{system}:{semantics}")
        for of, names in kinds.items():
            memory = memory_gb(case, of)
            job_id = f"compete-{case['name']}-{of}-{nrese[:8]}-{harness[:8]}"
            out.append({
                "spec": 9, "containers": [{"name": "compete", "memory_gb": memory, "cpus": cpus}],
                "id": job_id, "group": "compete", "kind": "owlrs.timed", "class": "exclusive", "purpose": "background",
                "priority": 400, "priority_reason": "comparison numbers on free capacity, below gates and timed sets",
                "est_min": est_min, "step_deadline_min": est_min * 3, "start_deadline_min": start_within_min,
                "env": {"GATE_NAME": job_id, "CARGO_BUILD_JOBS": str(cpus), "COMPETE_KIND": of,
                        "NRESE_SUITE_MEMORY_GB": str(memory), "NRESE_SUITE_CPUS": str(cpus), "DOCKER_CPUS": str(cpus)},
                "steps": [["bash", "-c", STEP, "compete-job", nrese, case["name"], ",".join(names), str(runs), of]],
                "requires": {**({"hosts": [host]} if host else {}), "os": "linux", "roles": rg.TIMING_ROLES,
                             "cores": cpus, "ram_gb": cpus + memory, "has": ["docker"]},
                **({"pin_reason": "the host named for these comparisons"} if host else {}),
                # One git input, the checkout (the fleet stages no other, F150): `nrese` must be in its history.
                "inputs": [{"name": "checkout", "source": {"git": str(fast.ROOT), "rev": harness}}],
            })
    return out, skipped


def git_rev(name: str) -> str:
    return subprocess.run(["git", "-C", str(fast.ROOT), "rev-parse", name], capture_output=True, text=True,
                          check=True).stdout.strip()


def held(nrese: str, harness: str) -> bool:
    """Whether the harness's history holds `nrese`: the job's one checkout is the harness, and its build of `nrese`
    (release-gate.sh build) finds only what that history holds."""
    return subprocess.run(["git", "-C", str(fast.ROOT), "merge-base", "--is-ancestor", nrese, harness],
                          capture_output=True, text=True, timeout=60).returncode == 0


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--cases", required=True)
    p.add_argument("--nrese", required=True, help="the NRESE revision to time")
    p.add_argument("--host", help="one host for every job; omitted, the fleet places each job (its systems together)")
    p.add_argument("--out", required=True, type=Path)
    p.add_argument("--systems", help="only these comparators")
    p.add_argument("--runs", type=int, default=3, help="independent process runs (PROTOCOL: 3 for a check)")
    p.add_argument("--cpus", type=int, default=8)
    p.add_argument("--start-within", type=int, default=240, help="minutes after which a job not started ends")
    p.add_argument("--est-min", type=int, default=60)
    args = p.parse_args()
    cases = fast.select(fast.load_cases(), args)
    nrese, harness = git_rev(args.nrese), git_rev("HEAD")
    if not held(nrese, harness):
        raise SystemExit(f"{nrese[:8]} is not in the history of this checkout ({harness[:8]}), the jobs' one input: "
                         "merge it in first")
    made, skipped = jobs(cases, nrese, runs=args.runs, cpus=args.cpus, start_within_min=args.start_within,
                         host=args.host, harness=harness,
                         systems=set(args.systems.split(",")) if args.systems else None, est_min=args.est_min)
    args.out.mkdir(parents=True, exist_ok=True)
    overlay = hosts.overlay_env()
    for job in made:
        path = args.out / f"{job['id']}.toml"
        hosts.evidence_path(path).write_text(rg.toml_job(hosts.overlay_job(job, overlay)), encoding="utf-8", newline="\n")
        print(f"{job['id']}: {job['containers'][0]['memory_gb']} GB, {job['steps'][0][-3]} -> {path}")
    for entry in skipped:
        print(f"not run: {entry}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
