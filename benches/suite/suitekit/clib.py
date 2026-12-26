"""Whether a build made on a host can run in an image: the C library version its programs ask for, against the image's.

A program linked on a host with a newer C library than the image's doesn't start there ("version `GLIBC_2.38' not
found"), once for each case, after data and builds have cost their time. The runners ask here where they pin their
images (fast.py pin_images(), driver.py Suite.run()), before any of that.
"""
from __future__ import annotations

import os
import re
import struct
from collections.abc import Callable
from pathlib import Path

from . import ns
from .manifest import PROGRAMS

VERNEED = 0x6FFFFFFE  # SHT_GNU_verneed: the versions a program needs of its libraries
WEAK = 0x2  # VER_FLG_WEAK: the loader starts the program without it
VERSION = re.compile(r"GLIBC_(\d+)\.(\d+)(?:\.\d+)?")


class TooNew(RuntimeError):
    """A program that asks for more than the image has, or an image that doesn't say what it has."""


def asked(program: Path) -> tuple[int, int] | None:
    """The highest C library version `program` can't start without, from its ELF version table: what the loader
    will ask for, never a text the program carries. None where it asks for none or isn't a 64-bit Linux program."""
    data = program.read_bytes()
    if data[:6] != b"\x7fELF\x02\x01":  # 64-bit, little-endian: x86-64 and arm64
        return None
    offset, size, count = struct.unpack_from("<Q", data, 0x28)[0], *struct.unpack_from("<HH", data, 0x3A)
    sections = [struct.unpack_from("<IIQQQQII", data, offset + i * size) for i in range(count)]
    found = []
    for _, kind, _, _, at, _, names, needs in sections:
        if kind != VERNEED:
            continue
        strings = sections[names][4]
        for _ in range(needs):  # one entry a library, and after it one a version
            _, versions, _, first, following = struct.unpack_from("<HHIII", data, at)
            entry = at + first
            for _ in range(versions):
                _, flags, _, name, step = struct.unpack_from("<IHHII", data, entry)
                text = data[strings + name:data.index(b"\0", strings + name)].decode("ascii", "replace")
                if (version := VERSION.fullmatch(text)) and not flags & WEAK:
                    found.append((int(version[1]), int(version[2])))
                entry += step
            at += following
    return max(found, default=None)


def refuse_newer(build: Path, image: str, ask: Callable[[], str]) -> None:
    """Raises TooNew, naming every program of `build` that asks for a newer C library than `image` has. `ask` runs
    `getconf GNU_LIBC_VERSION` in the image and gives what it printed; no version there is no pass."""
    there = [(name, version) for name in PROGRAMS if (build / name).is_file() and (version := asked(build / name))]
    if not there:
        return
    said = ask()
    if not (has := re.search(r"glibc (\d+)\.(\d+)", said)):
        raise TooNew(f"the C library's version of the image {image} can't be read ({said.strip()[:120]!r}): not run")
    has = int(has[1]), int(has[2])
    if newer := [f"{name} asks for C library {version[0]}.{version[1]}" for name, version in there if version > has]:
        raise TooNew(f"{', '.join(newer)}; the image {image} has {has[0]}.{has[1]}. {build} was built on a host with a "
                     "newer one: build it in the image (fast.py build), or on a host with an older library")


def check_named_build(image: str, root: Path | str, owner: str, run: Callable | None = None) -> None:
    """refuse_newer() for the build a job names (NRESE_TARGET_VOLUME, a directory of binaries) and the pinned `image`
    it is mounted into. A build of the checkout's own is made in the image: nothing to ask."""
    if not (given := os.environ.get("NRESE_TARGET_VOLUME", "")):
        return
    memory = ns.declared_memory() or "1g"  # a job's containers have its declared size, this one too
    command = [*ns.run_args(root, owner, memory=memory), "--rm", ns.image_id(image, root), "getconf", "GNU_LIBC_VERSION"]
    refuse_newer(Path(given), image, lambda: (run or ns.docker)(command).stdout or "")
