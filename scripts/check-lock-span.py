#!/usr/bin/env python3
"""Check that dictionary lock spans and guarded-type modules never call into Rayon.

Parallel work under dictionary locks runs through `nrese_exec::slices` instead of Rayon;
the runtime witness tests in `dictionary_index_build_tests.rs` cover the callers.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TERM = ROOT / "crates/nrese-engine/src/term"
LOCK_FILES = [TERM / "dictionary.rs", *sorted((TERM / "dictionary").glob("*.rs"))]
GUARDED_FILES = [TERM / name for name in ("text.rs", "vectors.rs", "pieces.rs")]
RAYON = re.compile(
    r"\b(?:par_iter(?:_mut)?|into_par_iter|par_chunks(?:_mut)?|par_sort\w*|par_extend|par_bridge|par_drain)\b"
    r"|\brayon::(?:join|scope|spawn|broadcast|in_place_scope)\b|\bnrese_exec::(?:sort|workers)::"
)
GUARD = re.compile(
    r"\b(?:inner|text|iri_text|vectors|vector_builder|slot)\.(?:read|write|read_recursive|upgradable_read)\s*\("
)
FN_DEF = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+|async\s+|unsafe\s+)*fn\s+([A-Za-z_]\w*)")
MOD_OPEN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")


def strip_comments(source: str) -> list[str]:
    """Strip `//` and `/* ... */` comments while preserving 1-based line numbers."""
    text = re.sub(r"/\*.*?\*/", lambda m: "\n" * m.group(0).count("\n"), source, flags=re.S)
    return [line.split("//", 1)[0] for line in text.splitlines()]


def scan_file(path: Path, rule1: bool) -> list[str]:
    if not path.is_file() or path.name.endswith("_tests.rs"):
        return []
    rel = path.relative_to(ROOT).as_posix()
    findings, cfg_test, seen_open, held = [], False, False, False
    skip_depth, fn_depth, fn_name = 0, 0, None
    for lineno, code in enumerate(strip_comments(path.read_text(encoding="utf-8")), 1):
        delta = code.count("{") - code.count("}")
        if skip_depth > 0:
            skip_depth = max(0, skip_depth + delta)
            continue
        if code.strip() == "#[cfg(test)]":
            cfg_test = True
            continue
        if cfg_test:
            if not code.strip() or code.lstrip().startswith("#["):
                continue
            cfg_test = False
            if MOD_OPEN.match(code):
                skip_depth = max(0, delta)
                continue
        if rule1:
            if fn_name is None and (m := FN_DEF.match(code)):
                fn_name, fn_depth, seen_open, held = m.group(1), 0, False, False
            if fn_name is not None:
                seen_open = seen_open or "{" in code
                if seen_open:
                    held = held or bool(GUARD.search(code))
                    if held and (m := RAYON.search(code)):
                        findings.append(f"{rel}:{lineno}: {fn_name} calls {m.group(0)} after a dictionary guard")
                fn_depth += delta
                if (seen_open and fn_depth <= 0) or (not seen_open and ";" in code):
                    fn_name, fn_depth, seen_open, held = None, 0, False, False
        elif m := RAYON.search(code):
            findings.append(f"{rel}:{lineno}: guarded module calls {m.group(0)}")
    return findings


def main() -> int:
    findings = [f for p in LOCK_FILES for f in scan_file(p, True)]
    findings += [f for p in GUARDED_FILES for f in scan_file(p, False)]
    for line in findings:
        print(line)
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
