"""The job namespace: the one owner of the names of what a benchmark job keeps in Docker or in a
shared directory (scripts/lib/ns.sh is its shell twin; scripts/check-names.sh fails on a name
built anywhere else).

On a shared host several jobs run at once or back to back, and fleet checks every job out into a
directory named `work`: names derived from the checkout's directory collided, so jobs timed each
other's builds and one job's cleanup removed another's volumes (the shared host, 19 Oct 2026). Here:

    namespace(root)      the job's namespace: FLEET_JOB (the fleet job's id) when set, else a
                         digest of the checkout's path; every name below carries it
    name(kind, root)     a container's or volume's name: nrese-<kind>-<namespace>-<checkout>,
                         the checkout's own digest telling apart two checkouts of one job (an
                         A-B-B-A job's base and head)
    labels(root, owner)  docker --label arguments: nrese.ns, nrese.checkout (the checkout's path:
                         the host's sweep leaves a resource whose checkout still exists) and
                         nrese.owner (tool cleanup), plus fleet.job=FLEET_JOB when set
    name_args(...)       `--name NAME` with the labels, for `docker run`
    run_args(...)        `docker run` with its name, labels and memory: the start of every container
                         the suite makes (tests/test_launch_owner.py fails on one built elsewhere); in
                         a fleet job declaring its containers, the declared memory (declared_memory)
    volume(action, ...)  a `docker volume` command: create (labelled), rm, inspect
    directory(base, kind, root)   a job's own directory under a shared one (a kit's binaries,
                         scratch, build context)
    shared(kind)         a host-wide resource every job shares on purpose and none removes:
                         the datasets' and the fast suite's data volumes, the Cargo registry
    clean(root, owner, everything)   removes this namespace's containers, volumes and networks:
                         the checkout's own (or, `everything`, the whole job's), of one owner or all
    lock(path)           the host lock (lock.py: an OS lock the kernel releases when its holder
                         dies); lock_dir() where the named ones live
    pin_images(tags, root)   at the job's start, before its first timed step: every image its
                         measured containers will run, pulled if missing and resolved to its ID,
                         kept for the whole job (every later step reuses the ID, never resolves
                         again). A tag that can't be resolved stops the job (ImageError).
    image_id(tag, root)  the pinned ID to run; a tag the job didn't pin is an error, never run
                         by its tag. pinned(root): the pins, for the result
    docker(argv)         runs Docker (NRESE_DOCKER names another executable: the tests' stub)

    python ns.py pin ROOT TAG...    pin_images for a shell script (scripts/lib/ns.sh ns_pin_images)
"""
from __future__ import annotations

import hashlib
import math
import os
import re
import shutil
import subprocess
import sys
from fractions import Fraction
from pathlib import Path

try:
    from . import hosts
    from .lock import lock
except ImportError:  # run as a script, or imported beside it (runtime.py's scope entry)
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import hosts
    from lock import lock

LABEL_NS, LABEL_CHECKOUT, LABEL_OWNER = "nrese.ns", "nrese.checkout", "nrese.owner"
SHARED = {"cargo": ("NRESE_CARGO_VOLUME", "nrese-cargo")}


def _slug(text: str) -> str:
    return re.sub(r"[^a-z0-9_.-]+", "-", text.lower()).strip(".-") or "x"


def checkout_path(root: Path | str) -> str:
    """The checkout's path as every tool spells it (forward slashes; on Windows the drive form)."""
    return Path(root).resolve().as_posix()


def _digest(text: str, n: int) -> str:
    return hashlib.sha1(text.encode()).hexdigest()[:n]


def namespace(root: Path | str, environ: dict | None = None) -> str:
    env = os.environ if environ is None else environ
    job = env.get("FLEET_JOB", "")
    return _slug(job) if job else "c" + _digest(checkout_path(root), 10)


def name(kind: str, root: Path | str, environ: dict | None = None) -> str:
    return f"nrese-{_slug(kind)}-{namespace(root, environ)}-{_digest(checkout_path(root), 6)}"


def labels(root: Path | str, owner: str, environ: dict | None = None) -> list[str]:
    job = (os.environ if environ is None else environ).get("FLEET_JOB")
    return ["--label", f"{LABEL_NS}={namespace(root, environ)}", "--label", f"{LABEL_CHECKOUT}={checkout_path(root)}",
            "--label", f"{LABEL_OWNER}={owner}"] + (["--label", f"fleet.job={job}"] if job else [])


def name_args(container: str, root: Path | str, owner: str, environ: dict | None = None) -> list[str]:
    return ["--name", container, *labels(root, owner, environ)]


def declared_memory(environ: dict | None = None) -> str | None:
    """In a fleet job that declares its containers (suitekit/fleet_cells.py jobs(): FLEET_JOB and
    NRESE_SUITE_MEMORY_GB, as release_gate.data_job()'s NRESE_MAKER_MEMORY_GB for the makers), every
    suite container's memory, in bytes: exactly the declaration's, which the fleet's watcher matches a
    container by (within two pages; Docker's `1.5g` isn't exact). None elsewhere. A value that isn't a
    positive number of GB is refused before anything starts."""
    env = os.environ if environ is None else environ
    value = env.get("NRESE_SUITE_MEMORY_GB", "") if env.get("FLEET_JOB") else ""
    if not value:
        return None
    try:
        gb = float(value)
    except ValueError:
        gb = math.nan
    if not (math.isfinite(gb) and gb > 0):
        raise ValueError(f"NRESE_SUITE_MEMORY_GB={value}: not a positive size in GB")
    return f"{round(gb * 2**30)}b"


def declared_cpus(environ: dict | None = None) -> str | None:
    """In a fleet job that declares its containers, every suite container's CPU limit (NRESE_SUITE_CPUS):
    a job that shares its host must declare one, and the fleet's watcher matches a container by it. None
    elsewhere. It is given in Docker's own unit, the nearest whole nano-CPUs (_nano_cpus), written exactly:
    1.234567 stays 1.234567 (never rounded coarser), 0.10000000000000001 is 0.1 (Docker refuses a finer value
    as "too precise"). A value _nano_cpus can't hold is refused before anything starts."""
    env = os.environ if environ is None else environ
    value = env.get("NRESE_SUITE_CPUS", "") if env.get("FLEET_JOB") else ""
    if not value:
        return None
    nano = _nano_cpus(value)
    if nano is None:
        raise ValueError(f"NRESE_SUITE_CPUS={value}: not a CPU count Docker can hold (see ns._nano_cpus)")
    whole, part = divmod(nano, 10**9)
    return f"{whole}.{part:09d}".rstrip("0") if part else str(whole)


NANO_CPUS_MAX = 2**63 - 1  # Docker holds a CPU limit as a signed 64-bit count of nano-CPUs


def _nano_cpus(value) -> int | None:
    """A CPU count in Docker's unit, as `docker run --cpus` reads it (docker/cli opts.ParseCPUs: an exact
    rational number, in whole nano-CPUs, held in a signed 64-bit integer): the exact number's nearest whole
    nano-CPUs, ties to even. Spellings: a decimal (an exponent allowed), a ratio `a/b`, or an integer with a
    base prefix (`0x10`). None for anything else, for a count below one nano-CPU (Docker refuses it as too
    precise; rounded, it could become 0, which is no limit) and for one past NANO_CPUS_MAX (Docker would wrap
    it). Declared and asked counts are compared in this unit: the same Docker limit is the same count."""
    text = str(value).strip()
    try:
        exact = Fraction(text)
    except (ValueError, ZeroDivisionError):
        try:
            exact = Fraction(int(text, 0))
        except ValueError:
            return None
    scaled = exact * 10**9
    nano = round(scaled) if scaled >= 1 else 0
    return nano if 1 <= nano <= NANO_CPUS_MAX else None


def _bytes(size: str) -> int | None:
    """A Docker memory size in bytes (`2g`, `2gb`, `512m`, `2147483648b`), None when it isn't one."""
    match = re.fullmatch(r"(\d+(?:\.\d+)?)([kmg]?)b?", str(size).strip().lower())
    return round(float(match[1]) * 1024 ** " kmg".index(match[2] or " ")) if match else None


def run_args(root: Path | str, owner: str, name: str | None = None, memory: str | None = None,
             environ: dict | None = None, cpus: str | None = None) -> list[str]:
    """`docker run` for every container the suite starts: its name (none: Docker's), the labels (in a
    fleet job, its `fleet.job`), its hard memory cap without swap and its CPU limit. In a fleet job declaring its
    containers, the declared memory; a caller asking any other size (in any unit) is refused (ValueError)
    before anything starts, since the fleet's watcher would stop the step at it (fleet Spec 9). The same for
    its CPUs, where the job declares them (NRESE_SUITE_CPUS)."""
    declared = declared_memory(environ)
    if declared and memory is not None and _bytes(memory) != _bytes(declared):
        raise ValueError(f"a container asking {memory} in a fleet job that declares {declared} for its containers")
    memory = declared or memory
    declared_c = declared_cpus(environ)
    if declared_c and cpus is not None and _nano_cpus(cpus) != _nano_cpus(declared_c):
        raise ValueError(f"a container asking {cpus} CPUs in a fleet job that declares {declared_c} for its containers")
    cpus = declared_c or cpus
    # Under a quiet slot every container started is the measurement's own (nrese.quiet, the slot's token), as every
    # process it runs is: the slot's watcher (scripts/lib/quiet-watch.py) pauses a busy one of the job without it.
    token = (os.environ if environ is None else environ).get("NRESE_QUIET_TOKEN")
    return ["run", *(name_args(name, root, owner, environ) if name else labels(root, owner, environ)),
            *(["--label", f"nrese.quiet={token}"] if token else []),
            *(["--memory", memory, "--memory-swap", memory] if memory else []), *(["--cpus", str(cpus)] if cpus else [])]


def volume(action: str, volume_name: str, root: Path | str | None = None, owner: str = "",
           environ: dict | None = None) -> list[str]:
    if action == "create":
        if root is None:
            raise ValueError("a volume is created with its labels: its checkout and owner")
        return ["volume", "create", *labels(root, owner, environ), volume_name]
    if action not in ("rm", "inspect"):
        raise ValueError(action)
    return ["volume", action, volume_name]


def directory(base: Path, kind: str, root: Path | str, environ: dict | None = None) -> Path:
    return Path(base) / _slug(kind) / name("dir", root, environ).removeprefix("nrese-dir-")


def shared(kind: str) -> str:
    variable, default = SHARED[kind]
    return os.environ.get(variable) or default


def target_mount(volume_name: str) -> str:
    """What containers mount as /target: the directory of prebuilt binaries a job names (NRESE_TARGET_VOLUME,
    absolute), so one harness times any revision's build; else the checkout's own VOLUME_NAME. A volume name from
    outside is refused: another job's would be its build to time and its volume to remove."""
    given = os.environ.get("NRESE_TARGET_VOLUME", "")
    if given and not os.path.isabs(given):
        raise SystemExit(f"NRESE_TARGET_VOLUME={given}: a directory of binaries (absolute), not a volume name")
    return given or volume_name


def executable() -> str:
    found = os.environ.get("NRESE_DOCKER") or "docker"
    return shutil.which(found) or found


def docker(argv: list[str], **kw) -> subprocess.CompletedProcess:
    kw.setdefault("capture_output", True)
    kw.setdefault("text", True)
    return hosts.launch(subprocess.run, [executable(), *argv], **kw)


def clean(root: Path | str, owner: str | None = None, everything: bool = False,
          environ: dict | None = None, run=docker) -> list[str]:
    """Removes this namespace's containers (running ones too: they are this job's) and volumes;
    returns what it removed. Never anything without this namespace's label."""
    filters = ["--filter", f"label={LABEL_NS}={namespace(root, environ)}"]
    if not everything:
        filters += ["--filter", f"label={LABEL_CHECKOUT}={checkout_path(root)}"]
    if owner:
        filters += ["--filter", f"label={LABEL_OWNER}={owner}"]
    removed = []
    for item in run(["ps", "-a", "-q", *filters]).stdout.split():
        if run(["rm", "-f", "-v", item]).returncode == 0:
            removed.append(item)
    for item in run(["volume", "ls", "-q", *filters]).stdout.split():
        if run(["volume", "rm", item]).returncode == 0:
            removed.append(item)
    for item in run(["network", "ls", "-q", *filters]).stdout.split():
        if run(["network", "rm", item]).returncode == 0:
            removed.append(item)
    return removed


def lock_dir() -> Path:
    return Path(os.environ.get("NRESE_LOCK_DIR") or Path.home() / ".nrese-locks")


def pins_file(root: Path | str, environ: dict | None = None) -> Path:
    return lock_dir() / "pins" / f"{namespace(root, environ)}.tsv"


def pinned(root: Path | str, environ: dict | None = None) -> dict[str, str]:
    path = pins_file(root, environ)
    lines = path.read_text(encoding="utf-8").splitlines() if path.is_file() else []
    return dict(line.split("\t", 1) for line in lines if "\t" in line)


class ImageError(RuntimeError):
    """An image the job can't run by ID: not resolvable at its start, or not pinned then."""


def pin_images(tags, root: Path | str, environ: dict | None = None, run=None) -> dict[str, str]:
    run = run or docker
    path = pins_file(root, environ)
    with lock(f"{path}.lock"):
        pins = pinned(root, environ)
        new = {}
        for tag in dict.fromkeys(t for t in tags if t and not t.startswith("sha256:")):
            if tag in pins:
                continue  # pinned at the job's start: the same ID for the whole job
            if run(["image", "inspect", tag]).returncode != 0 and run(["pull", "-q", tag]).returncode != 0:
                raise ImageError(f"{tag}: neither on this host nor pullable; the job stops before it times anything")
            image = run(["image", "inspect", "-f", "{{.Id}}", tag]).stdout.strip()
            if not image.startswith("sha256:"):
                raise ImageError(f"{tag}: no image ID ({image!r}); the job stops before it times anything")
            new[tag] = image
        if new:
            path.parent.mkdir(parents=True, exist_ok=True)
            with open(hosts.evidence_path(path, checkout=root), "a", encoding="utf-8", newline="\n") as out:
                out.writelines(f"{tag}\t{image}\n" for tag, image in new.items())
        return {**pins, **new}


def image_id(tag: str, root: Path | str, environ: dict | None = None) -> str:
    if tag.startswith("sha256:"):
        return tag
    found = pinned(root, environ).get(tag)
    if not found:
        raise ImageError(f"{tag}: not pinned at the job's start (ns.pin_images); never run by its tag")
    return found


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "pin":
        try:
            pin_images(sys.argv[3:], sys.argv[2])
        except ImageError as error:
            sys.exit(str(error))
    else:
        sys.exit("usage: ns.py pin ROOT TAG...")
