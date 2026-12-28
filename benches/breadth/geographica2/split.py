#!/usr/bin/env python3
"""Geographica 2's synthetic and scalability query lists (geographica2.di.uoa.gr/queries/*.lst,
the instances the benchmark's runtime prints; Apache-2.0) as one file per query:
OUT_DIR/<tier>/<NN>-<name>.rq, the text unchanged. The published real-world lists are one
store's dialect and stay out: ../README.md says where queries/real and queries/census come from.

    split.py LIST_DIR OUT_DIR
"""
import re
import sys
from pathlib import Path

HEADER = re.compile(r"^(?:QUERY|Query) (\d+) - ([A-Za-z0-9_.]+):\s*$", re.M)
TIERS = ("synthetic", "scalability")


def main(source: Path, target: Path) -> int:
    for lst in (source / f"{tier}.lst" for tier in TIERS):
        text = lst.read_text(encoding="utf-8")
        heads = list(HEADER.finditer(text))
        out = target / lst.stem
        out.mkdir(parents=True, exist_ok=True)
        for i, head in enumerate(heads):
            body = text[head.end(): heads[i + 1].start() if i + 1 < len(heads) else len(text)].strip()
            (out / f"{int(head.group(1)):02d}-{head.group(2)}.rq").write_text(body + "\n", encoding="utf-8")
        print(f"{lst.stem}: {len(heads)} queries")
    return 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1]), Path(sys.argv[2])))
