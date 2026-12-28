#!/usr/bin/env python3
"""Runs a manifest on the reference reasoners (nrese-bench/dl-reference), robustly.

    python reference.py run CASES [--timeout 60] [--cpus 8] [--memory 12g] [--name NAME]

CASES/manifest.tsv is run in one JVM per batch (start-up paid once), results appended to
CASES/results.tsv, taxonomies under CASES/tax. Resumable: tasks with a result are
skipped. The runner keeps the limits itself and leaves a reasoner that ignores interrupts
to a fresh JVM. Behind it stands a watchdog: no new row for the timeout, the limit on our own
work beside the reasoner (BESIDE_S) and a grace period stops the container, the task is
recorded as `error`, since nobody knows whose time it was, and the batch resumes after it.
The container is always removed.
"""

import argparse
import pathlib
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "suite"))
from suitekit import hosts, ns  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parents[3]  # the checkout: the containers' namespace

GRACE = 30
BESIDE_S = 300  # what the runner may take for its own work on a task (Runner.java, BESIDE_SECONDS)
CLOCK = "clock=answer"  # in the last column of every row of this runner's: its time ends with the answer (Runner.java, Clock)
MEMORY, CPUS = "12g", "8"


def limits(memory=None, cpus=None):
    """A reference container's memory and CPUs: those asked; else, in a fleet job that declares its
    containers, the declared ones (ns.run_args); else MEMORY and CPUS."""
    return memory or (None if ns.declared_memory() else MEMORY), cpus or (None if ns.declared_cpus() else CPUS)


def lines(path):
    if not path.exists():
        return []
    return [l for l in path.read_text(encoding="utf-8").splitlines() if l.strip()]


def key(line):
    f = line.split("\t")
    return (f[0], f[1])


def image():
    """The reference image, or its verified alias on this host."""
    return hosts.image("nrese-bench/dl-reference")


@hosts.run_snapshot
def run(cases, timeout, cpus, memory, name=None):
    tag = image()
    name = name or ns.name("dl-reference", ROOT)
    # The reasoners' image, resolved to its ID before the first task and run by it (ns.pin_images).
    try:
        ns.pin_images([tag], ROOT)
    except ns.ImageError as error:
        raise SystemExit(str(error))
    cases = pathlib.Path(cases).resolve()
    manifest = [l for l in lines(cases / "manifest.tsv") if not l.startswith("#")]
    results = cases / "results.tsv"
    part = cases / "results.part.tsv"
    if old := sum(CLOCK not in l and not l.split("\t")[1].startswith("nrese") for l in lines(results)):
        raise SystemExit(f"{results}: {old} rows are timed by an older clock, which held the runner's own work too; start a new folder")
    while True:
        done = {key(l) for l in lines(results)}
        rest = [l for l in manifest if key(l) not in done]
        if not rest:
            break
        hosts.evidence_path(cases / "manifest.rest.tsv").write_text("\n".join(rest) + "\n", encoding="utf-8")
        part.unlink(missing_ok=True)
        subprocess.run([ns.executable(), "rm", "-f", name], capture_output=True)
        hosts.launch(subprocess.run,
            [ns.executable(), *ns.run_args(ROOT, "reasoning", name=name, memory=memory, cpus=cpus), "-d",
             "-v", f"{cases.as_posix()}:/work", ns.image_id(tag, ROOT), "batch", "/work/manifest.rest.tsv",
             "/work/results.part.tsv", "/work/tax", str(timeout)],
            check=True, capture_output=True)
        seen, last = 0, time.monotonic()
        stalled = False
        while True:
            time.sleep(2)
            now = len(lines(part))
            if now != seen:
                seen, last = now, time.monotonic()
            state = subprocess.run(["docker", "inspect", "-f", "{{.State.Running}}", name],
                                   capture_output=True, text=True).stdout.strip()
            if state != "true":
                break
            if time.monotonic() - last > timeout + BESIDE_S + GRACE:
                stalled = True
                subprocess.run(["docker", "stop", "-t", "2", name], capture_output=True)
                break
        finished = lines(part)
        code = subprocess.run(["docker", "inspect", "-f", "{{.State.ExitCode}}", name],
                              capture_output=True, text=True).stdout.strip()
        with open(hosts.evidence_path(results), "a", encoding="utf-8", newline="\n") as f:
            for l in finished:
                f.write(l + "\n")
            # Exit 3: the runner asks for a fresh JVM after a timeout; nothing is lost.
            if len(finished) < len(rest) and (stalled or code != "3"):
                f_ = rest[len(finished)].split("\t")
                detail = "the runner wrote no row past both its limits" if stalled else "the JVM exited"
                f.write("\t".join([f_[0], f_[1], f_[2], "error", str(timeout * 1000), detail, CLOCK]) + "\n")
        print(f"{len(done) + len(finished) + (len(finished) < len(rest))} of {len(manifest)}",
              file=sys.stderr)
    subprocess.run(["docker", "rm", "-f", name], capture_output=True)
    part.unlink(missing_ok=True)
    (cases / "manifest.rest.tsv").unlink(missing_ok=True)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="command", required=True)
    r = sub.add_parser("run")
    r.add_argument("cases")
    r.add_argument("--timeout", type=int, default=60)
    r.add_argument("--cpus", help=f"the container's CPUs (default {CPUS}; in a fleet job that declares its "
                                   "containers, the declared CPUs)")
    r.add_argument("--memory", help=f"the container's memory (default {MEMORY}; in a fleet job that declares "
                                     "its containers, the declared memory)")
    r.add_argument("--name", default="dl-reference",
                   help="the container's kind, in this job's namespace (one per concurrent run of a job)")
    args = p.parse_args()
    memory, cpus = limits(args.memory, args.cpus)
    run(args.cases, args.timeout, cpus, memory, ns.name(args.name, ROOT))


if __name__ == "__main__":
    main()
