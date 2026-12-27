"""Whether a build made on a host starts in an image: the image's own loader is asked (ldd), before the run.

A program linked on a host with a newer C library than the image's doesn't start there ("version `GLIBC_2.38' not
found"), once for each case, after data and builds have cost their time. The runners ask here where they pin their
images (fast.py pin_images(), driver.py Suite.run()), before any of that. Behind fleet_cells.py that is the suite's
own start: the cell's builds and data are made by then.
"""
from __future__ import annotations

import os
import subprocess
from collections.abc import Callable, Iterable
from pathlib import Path

from . import ns

LIMIT_S = 60  # for the question


class TooNew(RuntimeError):
    """A program that doesn't start in the image, or an image that doesn't say."""


def refuse_newer(programs: Iterable[str], image: str, root: Path | str, owner: str, run: Callable | None = None) -> None:
    """Raises TooNew where one of `programs` (paths in a build's directory) of the build a job names
    (NRESE_TARGET_VOLUME) finds a library, or a version of one, missing in the pinned `image` it is mounted into; no
    answer is no pass. A build of the checkout's own is made in the image: nothing to ask."""
    build = os.environ.get("NRESE_TARGET_VOLUME", "")
    there = [f"/target/{name}" for name in programs if build and (Path(build) / name).is_file()]
    if not there:
        return
    command = [*ns.run_args(root, owner), "--rm", "-v", f"{build}:/target:ro", ns.image_id(image, root),
               "sh", "-c", 'getconf GNU_LIBC_VERSION && ldd "$@"', "ldd", *there]
    try:
        done = (run or ns.docker)(command, timeout=LIMIT_S)
    except subprocess.TimeoutExpired:
        raise TooNew(f"the image {image} didn't say within {LIMIT_S} s whether {build} starts in it: not run") from None
    said = f"{done.stdout or ''}\n{done.stderr or ''}".strip()
    if missing := [line.strip().removeprefix("/target/") for line in said.splitlines()
                   if "=> not found" in line or "' not found (" in line]:
        raise TooNew("\n".join([*missing, f"The image {image} has {said.splitlines()[0]}; {build} was built on a host with "
                                "newer libraries: build it in the image (fast.py build), or on a host with older ones"]))
    if done.returncode:
        raise TooNew(f"the image {image} didn't say whether {build} starts in it: not run ({said[-300:]})")
