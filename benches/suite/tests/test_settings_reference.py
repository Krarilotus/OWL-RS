"""Bidirectional contract between the single setting registry projection
(`crates/nrese-server/src/config/registry.json`, checked byte-for-byte against
`crates/nrese-server/src/config/settings.rs` by `generated_views_tests`), the generated
JSON Schema (`docs/ops/config-schema.json`), the operator reference
(`docs/ops/config-reference.md`), `docs/limits.md`, the example configuration files, and
production environment variable reads under `crates/`.

Every fact of every setting comes from `registry.json` — no regular-expression parsing of
`settings.rs`. A disagreement in keys, env names, types, units, choices, bounds, defaults,
requiredness, scopes, secrets, older keys or example values fails here, including in pushes
that touch only documentation, schema or example files.

Run: python benches/suite/tests/isolation.py test_settings_reference
"""
from __future__ import annotations

import json
import re
import tomllib
import unittest
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[3]

READS = (
    "crates/nrese-server/src/config/registry.json",
    "crates/**/src/**/*.rs",
    "docs/ops/config-reference.md",
    "docs/ops/config-schema.json",
    "docs/limits.md",
    ".env.example",
    "Dockerfile",
    "ops/researchspace/docker-compose.yml",
)

# Non-setting NRESE_* variables explicitly documented in config-reference.md.
REFERENCE_NON_SETTINGS = frozenset({
    "NRESE_CONFIG_PATH",
    "NRESE_CLASSIFY_TRACE",
})

# Non-setting variables allowed in specific example files.
ENV_EXAMPLE_EXTRA = frozenset({"GOOGLE_API_KEY"})
COMPOSE_EXTRA = frozenset({"NRESE_BIND_IP"})

# Production std::env::var / var_os call sites allowed outside config/source.rs.
# Only source.rs may read arbitrary keys; every other entry names both its file and token.
ALLOWED_GENERIC_ENV_FILE = "crates/nrese-server/src/config/source.rs"
ALLOWED_NAMED_ENV_READS = {
    ("crates/nrese-dl/src/classify/mod.rs", '"NRESE_CLASSIFY_TRACE"'),
    ("crates/nrese-engine/src/index/compression_study.rs", '"NRESE_STUDY_CHECKPOINT"'),
    ("crates/nrese-engine/src/term/vocabulary_study.rs", '"NRESE_STUDY_CHECKPOINT"'),
    ("crates/nrese-exec/src/measure.rs", "ALONE"),
    ("crates/nrese-exec/src/measure.rs", "ALONE_DEADLINE"),
    ("crates/nrese-seed/src/lib.rs", "VARIABLE"),  # tests only
    ("crates/nrese-server/src/main.rs", '"NRESE_TEST_'),
    ("crates/nrese-store/src/ql_consistency/mod.rs", '"NRESE_TEST_'),
}

# Accepted legacy choice aliases (besides each setting's canonical choices in registry.json).
CHOICE_ALIASES: dict[str, frozenset[str]] = {
    "server.deployment_posture": frozenset({
        "open_workbench", "development", "dev",
        "read_only_demo", "readonlydemo", "demo",
        "internal_authenticated", "internal",
        "replacement_grade", "replacement",
    }),
    "store.mode": frozenset({"inmemory", "memory", "ondisk", "disk", "durable"}),
    "reasoner.mode": frozenset({
        "none", "off", "owl2rl", "owl2ql", "owl2dl",
        "rdfs_full", "rdfs_plus", "owl_horst", "owl2_ql", "owl2_rl", "owl2_dl",
    }),
    "auth.mode": frozenset({"bearer_static", "bearer_jwt", "oidc_introspection"}),
}

SIZE_RE = re.compile(r"^\d+(?:\.\d+)?\s*(?:b|k|kib|m|mib|g|gib|t|tib|kb|mb|gb|tb)?$", re.IGNORECASE)
DURATION_RE = re.compile(r"^\d+(?:\.\d+)?\s*(?:ms|s|sec|m|min|h)?$", re.IGNORECASE)
SHARE_RE = re.compile(r"^\d+(?:\.\d+)?%$")


def _load_registry() -> list[dict[str, Any]]:
    raw = json.loads(
        (ROOT / "crates/nrese-server/src/config/registry.json").read_text(encoding="utf-8")
    )
    assert raw.get("format_version") == 1, f"unexpected registry format_version: {raw.get('format_version')!r}"
    return raw["settings"]


def _schema_property(entry: dict[str, Any]) -> dict[str, Any]:
    """Reconstruct the exact JSON Schema property object from one registry.json entry."""
    bounds = entry["bounds"]
    min_val = bounds["min"] if bounds["min"] is not None else 0
    kind = entry["kind"]
    unit = entry["unit"]
    unit_map = {
        "bytes": "bytes",
        "bytes-or-share": "bytes-or-share",
        "duration": "milliseconds",
        "count": "count",
    }

    if kind == "text":
        prop: dict[str, Any] = {"type": "string"}
    elif kind == "bool":
        prop = {"type": "boolean"}
    elif kind == "integer":
        prop = {"type": "integer", "minimum": min_val}
    elif kind == "amount":
        prop = {
            "type": ["integer", "string"],
            "minimum": min_val,
            "x-unit": unit_map[unit],
        }
    elif kind == "limit":
        prop = {
            "type": ["integer", "string"],
            "minimum": min_val,
            "x-unit": unit_map[unit],
            "x-unlimited": ["0", "unlimited"],
        }
    elif kind == "list":
        prop = {
            "anyOf": [
                {"type": "string"},
                {"type": "array", "items": {"type": "string"}},
            ]
        }
    elif kind == "choice":
        prop = {"type": "string", "enum": list(entry["choices"])}
    else:
        raise AssertionError(f"unknown registry kind {kind!r} for {entry['key']}")

    if bounds["max"] is not None:
        prop["maximum"] = bounds["max"]
    prop["description"] = entry["doc"]
    if entry["unset"]["kind"] == "default":
        prop["default"] = entry["unset"]["value"]
    prop["x-env"] = entry["env"]
    if entry["secret"]:
        prop["writeOnly"] = True
    if entry["older"]:
        prop["x-older-keys"] = list(entry["older"])
    return prop


def _expected_schema_from_registry(entries: list[dict[str, Any]]) -> dict[str, Any]:
    """Build the complete expected JSON Schema (2020-12) directly from registry.json."""
    root: dict[str, Any] = {}

    def insert(key: str, prop: dict[str, Any]) -> None:
        node = root
        parts = key.split(".")
        for part in parts[:-1]:
            table = node.setdefault(
                part,
                {"type": "object", "additionalProperties": False, "properties": {}},
            )
            node = table["properties"]
        node[parts[-1]] = prop

    for entry in entries:
        base_prop = _schema_property(entry)
        insert(entry["key"], base_prop)
        for older_key in entry["older"]:
            dep = dict(base_prop)
            dep["deprecated"] = True
            dep["description"] = f"Older name of `{entry['key']}`."
            insert(older_key, dep)

    return {
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://nrese.dev/schema/config.json",
        "title": "NRESE server configuration (config.toml)",
        "type": "object",
        "additionalProperties": False,
        "properties": root,
    }


def _strip_cfg_test_blocks(lines: list[str]) -> list[tuple[int, str]]:
    """Return (1-based line_no, text) excluding #[cfg(test)] block items."""
    out: list[tuple[int, str]] = []
    in_test_block = False
    brace_depth = 0
    pending_cfg_test = False
    for idx, line in enumerate(lines, 1):
        stripped = line.strip()
        if stripped.startswith("#[cfg(test)]"):
            pending_cfg_test = True
            continue
        if pending_cfg_test:
            if stripped.endswith(";"):
                pending_cfg_test = False
                continue
            if "{" in stripped:
                in_test_block = True
                brace_depth = stripped.count("{") - stripped.count("}")
                pending_cfg_test = False
                if brace_depth <= 0:
                    in_test_block = False
                continue
            if stripped.startswith(("mod ", "fn ", "pub ", "#[")):
                continue
            pending_cfg_test = False
        if in_test_block:
            brace_depth += stripped.count("{") - stripped.count("}")
            if brace_depth <= 0:
                in_test_block = False
            continue
        out.append((idx, line))
    return out


def _parse_reference_tables() -> tuple[str, dict[str, dict[str, Any]], list[tuple[int, str]]]:
    """Parse every setting table row in docs/ops/config-reference.md."""
    text = (ROOT / "docs/ops/config-reference.md").read_text(encoding="utf-8")
    lines = text.splitlines()
    rows: dict[str, dict[str, Any]] = {}
    unanchored: list[tuple[int, str]] = []
    in_dl_limits_table = False
    headers: list[str] = []

    for idx, line in enumerate(lines, 1):
        stripped = line.strip()
        if "of type limit" in stripped:
            in_dl_limits_table = True
        elif stripped.startswith("## "):
            in_dl_limits_table = False

        if not stripped.startswith("|"):
            headers = []
            continue
        if re.match(r"^\|[\s:-]+\|", stripped):
            continue
        cells = [c.strip() for c in stripped.strip("|").split("|")]
        if not headers:
            headers = cells
            continue
        if headers in (["Type", "What the value is"], ["Scope", "When it takes effect"]):
            continue

        m = re.search(r'<a id="([^"]+)"></a>', line)
        if not m:
            unanchored.append((idx, stripped))
            continue
        aid = m.group(1)
        if len(cells) == 6:
            parsed = {
                "line": idx,
                "in_dl_limits_table": False,
                "key_cell": cells[0],
                "env_cell": cells[1],
                "type_cell": cells[2],
                "default_cell": cells[3],
                "scope_cell": cells[4],
                "meaning_cell": cells[5],
            }
        elif len(cells) == 5:
            parsed = {
                "line": idx,
                "in_dl_limits_table": False,
                "key_cell": cells[0],
                "env_cell": cells[1],
                "type_cell": cells[2],
                "default_cell": cells[3],
                "scope_cell": "start",
                "meaning_cell": cells[4],
            }
        elif len(cells) == 3:
            c0 = cells[0]
            m_env = re.search(r"\(`(NRESE_[A-Z0-9_]+)`\)", c0)
            env_cell = f"`{m_env.group(1)}`" if m_env else ""
            type_part = c0.split("),", 1)[1].strip() if ")," in c0 else ""
            scope_cell = "repo" if "Scope repo" in cells[2] else "start"
            parsed = {
                "line": idx,
                "in_dl_limits_table": in_dl_limits_table,
                "key_cell": c0,
                "env_cell": env_cell,
                "type_cell": type_part,
                "default_cell": cells[1],
                "scope_cell": scope_cell,
                "meaning_cell": cells[2],
            }
        else:
            raise AssertionError(
                f"docs/ops/config-reference.md:{idx} unexpected table width {len(cells)}"
            )
        if aid in rows:
            raise AssertionError(
                f"docs/ops/config-reference.md:{idx} duplicate anchor id {aid!r}"
            )
        rows[aid] = parsed
    return text, rows, unanchored


def _check_type_cell(entry: dict[str, Any], row: dict[str, Any], wrong: list[str]) -> None:
    """Verify exact kind, unit, delimiter, secret and choice-set match between registry and doc."""
    key = entry["key"]
    kind = entry["kind"]
    unit = entry["unit"]
    rline = row["line"]
    t_raw = row["type_cell"].strip()
    t_low = t_raw.lower()

    if entry["secret"] and "secret" not in t_low:
        wrong.append(f"docs/ops/config-reference.md:{rline}: secret setting {key} missing 'secret' in type")
    if not entry["secret"] and "secret" in t_low:
        wrong.append(f"docs/ops/config-reference.md:{rline}: non-secret setting {key} marked 'secret'")

    if kind == "text":
        if not re.match(r"^text(?:\b|[:,])", t_low):
            wrong.append(f"docs/ops/config-reference.md:{rline}: Text {key} has type {t_raw!r} (expected 'text...')")
    elif kind == "bool":
        if t_low != "bool":
            wrong.append(f"docs/ops/config-reference.md:{rline}: Bool {key} has type {t_raw!r} (expected 'bool')")
        if row["in_dl_limits_table"]:
            wrong.append(
                f"docs/ops/config-reference.md:{rline}: Bool {key} is placed inside the dl.* 'of type limit' table"
            )
    elif kind == "integer":
        if not re.match(r"^integer(?:\b|[,(])", t_low):
            wrong.append(f"docs/ops/config-reference.md:{rline}: Integer {key} has type {t_raw!r} (expected 'integer...')")
    elif kind == "amount":
        if unit == "bytes":
            if t_low != "size":
                wrong.append(f"docs/ops/config-reference.md:{rline}: Amount(bytes) {key} has type {t_raw!r} (expected 'size')")
        elif unit == "bytes-or-share":
            if t_low != "size or share":
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: Amount(bytes-or-share) {key} has type {t_raw!r} (expected 'size or share')"
                )
        elif unit == "duration":
            if t_low != "duration":
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: Amount(duration) {key} has type {t_raw!r} (expected 'duration')"
                )
        else:
            wrong.append(f"{key}: unhandled amount unit {unit!r}")
    elif kind == "limit":
        if row["in_dl_limits_table"]:
            expected_word = {"bytes": "size", "bytes-or-share": "size or share", "duration": "duration", "count": "count"}[unit]
            if t_low != expected_word:
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: Limit({unit}) {key} in dl limits table has type {t_raw!r} (expected {expected_word!r})"
                )
        else:
            if not t_low.startswith("limit"):
                wrong.append(f"docs/ops/config-reference.md:{rline}: Limit({unit}) {key} has type {t_raw!r} (expected 'limit...')")
            elif unit == "bytes" and ("size" not in t_low or "share" in t_low):
                wrong.append(f"docs/ops/config-reference.md:{rline}: Limit(bytes) {key} has type {t_raw!r} (expected size unit)")
            elif unit == "bytes-or-share" and "size or share" not in t_low:
                wrong.append(f"docs/ops/config-reference.md:{rline}: Limit(bytes-or-share) {key} has type {t_raw!r} (expected 'size or share')")
            elif unit == "duration" and "duration" not in t_low:
                wrong.append(f"docs/ops/config-reference.md:{rline}: Limit(duration) {key} has type {t_raw!r} (expected 'duration')")
            elif unit == "count" and "count" not in t_low:
                wrong.append(f"docs/ops/config-reference.md:{rline}: Limit(count) {key} has type {t_raw!r} (expected 'count')")
    elif kind == "list":
        delim = entry["delimiter"]
        if not t_low.startswith("list") or f"(`{delim}`)" not in t_raw:
            wrong.append(
                f"docs/ops/config-reference.md:{rline}: List({delim!r}) {key} has type {t_raw!r} (expected 'list (`{delim}`)...')"
            )
    elif kind == "choice":
        if not t_low.startswith("choice:"):
            wrong.append(f"docs/ops/config-reference.md:{rline}: Choice {key} has type {t_raw!r} (expected 'choice: ...')")
        else:
            # Strip parenthetical alias notes like `(aliases `a`, `b`)` before extracting canonical choices.
            without_parens = re.sub(r"\([^)]*\)", "", t_raw)
            doc_choices = re.findall(r"`([^`]+)`", without_parens)
            expected_choices = list(entry["choices"])
            if set(doc_choices) != set(expected_choices) or len(doc_choices) != len(expected_choices):
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: Choice {key} lists {doc_choices!r}, "
                    f"registry declares {expected_choices!r}"
                )
    else:
        wrong.append(f"{key}: unhandled kind {kind!r}")


def _validate_value_against_entry(entry: dict[str, Any], value: Any, source_desc: str, wrong: list[str], *, from_toml: bool = False) -> None:
    """Validate a concrete example-file value against one registry.json entry."""
    key = entry["key"]
    kind = entry["kind"]
    unit = entry["unit"]
    bounds = entry["bounds"]

    if kind == "choice":
        if not isinstance(value, str):
            wrong.append(f"{source_desc}: {key} expected string choice, got {value!r}")
            return
        norm = value.strip().lower()
        allowed = set(entry["choices"]) | CHOICE_ALIASES.get(key, frozenset())
        if norm not in allowed:
            wrong.append(
                f"{source_desc}: {key}={value!r} is not an allowed choice (expected one of {sorted(entry['choices'])})"
            )
    elif kind == "bool":
        if from_toml:
            if not isinstance(value, bool):
                wrong.append(f"{source_desc}: {key} expected bool, got {value!r}")
        else:
            if str(value) not in ("1", "true", "TRUE", "True", "yes", "on", "0", "false", "FALSE", "False", "no", "off"):
                wrong.append(f"{source_desc}: {key}={value!r} is not a valid boolean")
    elif kind == "integer":
        if from_toml and (isinstance(value, bool) or not isinstance(value, int)):
            wrong.append(f"{source_desc}: {key} expected integer, got {value!r}")
            return
        try:
            n = int(value) if not isinstance(value, bool) else -1
        except ValueError:
            wrong.append(f"{source_desc}: {key}={value!r} is not an integer")
            return
        min_v = bounds["min"] if bounds["min"] is not None else 0
        if n < min_v:
            wrong.append(f"{source_desc}: {key}={n} is below minimum {min_v}")
        if bounds["max"] is not None and n > bounds["max"]:
            wrong.append(f"{source_desc}: {key}={n} exceeds maximum {bounds['max']}")
    elif kind == "amount":
        if isinstance(value, int) and not isinstance(value, bool):
            if value < 0:
                wrong.append(f"{source_desc}: {key}={value} must be non-negative")
            return
        if not isinstance(value, str):
            wrong.append(f"{source_desc}: {key} expected amount, got {value!r}")
            return
        s = value.strip()
        if unit == "bytes":
            if not SIZE_RE.fullmatch(s):
                wrong.append(f"{source_desc}: {key}={value!r} is not a valid byte size")
        elif unit == "bytes-or-share":
            if SHARE_RE.fullmatch(s):
                pct = float(s[:-1])
                if not (0.0 <= pct <= 100.0):
                    wrong.append(f"{source_desc}: {key}={value!r} share outside 0%..100%")
            elif not SIZE_RE.fullmatch(s):
                wrong.append(f"{source_desc}: {key}={value!r} is not a valid size or share")
        elif unit == "duration":
            if not DURATION_RE.fullmatch(s):
                wrong.append(f"{source_desc}: {key}={value!r} is not a valid duration")
    elif kind == "limit":
        if isinstance(value, int) and not isinstance(value, bool):
            if value < 0:
                wrong.append(f"{source_desc}: {key}={value} must be non-negative")
            return
        s = str(value).strip()
        if s.lower() == "unlimited" or s == "0":
            return
        if unit == "count":
            if not s.isdigit():
                wrong.append(f"{source_desc}: {key}={value!r} is not a valid count limit")
        elif unit == "bytes" and not SIZE_RE.fullmatch(s):
            wrong.append(f"{source_desc}: {key}={value!r} is not a valid byte limit")
        elif unit == "bytes-or-share" and not (SHARE_RE.fullmatch(s) or SIZE_RE.fullmatch(s)):
            wrong.append(f"{source_desc}: {key}={value!r} is not a valid size/share limit")
        elif unit == "duration" and not DURATION_RE.fullmatch(s):
            wrong.append(f"{source_desc}: {key}={value!r} is not a valid duration limit")
    elif kind == "list":
        if from_toml and not isinstance(value, (str, list)):
            wrong.append(f"{source_desc}: {key} expected list or string, got {value!r}")
    elif kind == "text":
        if from_toml and not isinstance(value, str):
            wrong.append(f"{source_desc}: {key} expected string, got {value!r}")
        elif key == "server.bind_address":
            if not re.fullmatch(r"[^:\s]+:\d+", str(value).strip()):
                wrong.append(f"{source_desc}: {key}={value!r} is not IP:PORT")


def _parse_dockerfile_envs() -> list[tuple[int, str, str]]:
    """Extract (line_no, KEY, VALUE) from Dockerfile ENV instructions (handling `\\` continuations)."""
    lines = (ROOT / "Dockerfile").read_text(encoding="utf-8").splitlines()
    out: list[tuple[int, str, str]] = []
    in_env = False
    for idx, raw in enumerate(lines, 1):
        s = raw.strip()
        if not in_env:
            if not s.startswith("ENV "):
                continue
            in_env = True
            body = s[4:].strip()
        else:
            body = s
        continues = body.endswith("\\")
        if continues:
            body = body[:-1].strip()
        for tok in body.split():
            if "=" in tok:
                k, v = tok.split("=", 1)
                out.append((idx, k.strip(), v.strip().strip('"').strip("'")))
        if not continues:
            in_env = False
    return out


class SettingsOneHome(unittest.TestCase):
    maxDiff = None

    def test_schema_matches_registry_projection_exactly(self):
        entries = _load_registry()
        keys = [e["key"] for e in entries]
        self.assertEqual(len(keys), len(set(keys)), "duplicate keys in registry.json")
        envs = [e["env"] for e in entries]
        self.assertEqual(len(envs), len(set(envs)), "duplicate env names in registry.json")

        expected_schema = _expected_schema_from_registry(entries)
        actual_schema = json.loads(
            (ROOT / "docs/ops/config-schema.json").read_text(encoding="utf-8")
        )
        self.assertEqual(
            actual_schema,
            expected_schema,
            "docs/ops/config-schema.json differs from crates/nrese-server/src/config/registry.json",
        )

    def test_reference_matches_registry_projection_exactly(self):
        entries = _load_registry()
        ref_text, ref_rows, unanchored = _parse_reference_tables()
        wrong: list[str] = []

        for line_no, raw in unanchored:
            wrong.append(
                f"docs/ops/config-reference.md:{line_no}: setting row has no <a id=\"...\"> anchor: {raw[:80]}"
            )

        entry_map = {e["key"]: e for e in entries}
        env_set = {e["env"] for e in entries}

        for k in sorted(entry_map.keys() - ref_rows.keys()):
            wrong.append(
                f"undocumented setting: {k} ({entry_map[k]['env']}) is in registry.json but missing from docs/ops/config-reference.md"
            )
        for k in sorted(ref_rows.keys() - entry_map.keys()):
            wrong.append(
                f"phantom documented setting: {k} at docs/ops/config-reference.md:{ref_rows[k]['line']} is not in registry.json"
            )

        for env_tok in sorted(set(re.findall(r"\bNRESE_[A-Z0-9_]+\b", ref_text))):
            if env_tok not in env_set and env_tok not in REFERENCE_NON_SETTINGS:
                wrong.append(
                    f"phantom env var in docs/ops/config-reference.md: {env_tok} is not in registry.json"
                )

        for idx, line in enumerate(ref_text.splitlines(), 1):
            if "owl2-dl" in line and "all scope start" in line:
                wrong.append(
                    f"docs/ops/config-reference.md:{idx}: says 'all scope start' though dl.outside_profile is scope repo"
                )

        for entry in entries:
            key = entry["key"]
            row = ref_rows.get(key)
            if not row:
                continue
            rline = row["line"]
            d_cell = row["default_cell"]

            if f"`{key}`" not in row["key_cell"]:
                wrong.append(f"docs/ops/config-reference.md:{rline}: key cell does not name `{key}`")
            if f"`{entry['env']}`" not in row["env_cell"]:
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: env cell {row['env_cell']!r} does not name `{entry['env']}`"
                )
            fb = entry["fallback_env"]
            if fb and fb not in (d_cell + " " + row["meaning_cell"]):
                wrong.append(f"docs/ops/config-reference.md:{rline}: fallback env `{fb}` not documented")

            for older_key in entry["older"]:
                suffix = older_key.rsplit(".", 1)[-1]
                if f"`{older_key}`" not in ref_text and f"`{suffix}`" not in ref_text:
                    wrong.append(f"{key}: older key `{older_key}` not documented in docs/ops/config-reference.md")

            _check_type_cell(entry, row, wrong)

            # Exact bidirectional bounds check.
            t_low = row["type_cell"].lower()
            m_min = re.search(r"at least (\d+)", t_low)
            m_max = re.search(r"at most (\d+)", t_low)
            doc_min = int(m_min.group(1)) if m_min else None
            doc_max = int(m_max.group(1)) if m_max else None
            reg_min = entry["bounds"]["min"]
            reg_max = entry["bounds"]["max"]
            if doc_min is not None and reg_min != doc_min:
                wrong.append(
                    f"{key}: docs/ops/config-reference.md:{rline} says 'at least {doc_min}', registry has min={reg_min!r}"
                )
            if reg_min is not None and reg_min > 0 and doc_min != reg_min:
                wrong.append(
                    f"{key}: registry has min={reg_min}, docs/ops/config-reference.md:{rline} omits 'at least {reg_min}'"
                )
            if doc_max is not None and reg_max != doc_max:
                wrong.append(
                    f"{key}: docs/ops/config-reference.md:{rline} says 'at most {doc_max}', registry has max={reg_max!r}"
                )
            if reg_max is not None and doc_max != reg_max:
                wrong.append(
                    f"{key}: registry has max={reg_max}, docs/ops/config-reference.md:{rline} omits 'at most {reg_max}'"
                )

            # Exact default / required / optional / computed check.
            unset = entry["unset"]
            if unset["kind"] == "default":
                val = unset["value"]
                stated = str(val).lower() if isinstance(val, bool) else str(val)
                if not d_cell.startswith(f"`{stated}`"):
                    wrong.append(
                        f"{key}: registry default is `{stated}`, docs/ops/config-reference.md:{rline} Default cell is {d_cell!r}"
                    )
            elif unset["kind"] == "required":
                if not d_cell.lower().startswith("required"):
                    wrong.append(
                        f"{key}: required in its mode, docs/ops/config-reference.md:{rline} Default cell is {d_cell!r}"
                    )
            elif unset["kind"] == "optional":
                if not d_cell.lower().startswith("none"):
                    wrong.append(
                        f"{key}: optional without a default, docs/ops/config-reference.md:{rline} Default cell is {d_cell!r}"
                    )
            elif unset["kind"] == "computed":
                if not d_cell:
                    wrong.append(f"{key}: computed default has empty Default cell")

            # Exact scope check.
            doc_scope = row["scope_cell"].split()[0].lower()
            if doc_scope != entry["scope"]:
                wrong.append(
                    f"{key}: registry scope is {entry['scope']!r}, docs/ops/config-reference.md:{rline} has {row['scope_cell']!r}"
                )

        # Process-wide settings match the four process settings.
        reg_proc = {e["key"] for e in entries if e["scope"] == "process"}
        doc_proc = {k for k, r in ref_rows.items() if r["scope_cell"].lower().startswith("process")}
        if doc_proc != reg_proc:
            wrong.append(f"process-scoped rows in config-reference.md {sorted(doc_proc)} != {sorted(reg_proc)}")

        self.assertEqual(wrong, [], "\n".join(wrong))

    def test_limits_and_example_files_match_registry_names_and_values(self):
        entries = _load_registry()
        by_key = {e["key"]: e for e in entries}
        by_older = {ok: e for e in entries for ok in e["older"]}
        by_env = {e["env"]: e for e in entries}
        prefixes = tuple(sorted({k.split(".")[0] + "." for k in by_key}))
        wrong: list[str] = []

        # docs/limits.md names
        for idx, line in enumerate((ROOT / "docs/limits.md").read_text(encoding="utf-8").splitlines(), 1):
            for ev in re.findall(r"\bNRESE_[A-Z0-9_]+\b", line):
                if ev not in by_env:
                    wrong.append(f"docs/limits.md:{idx}: unknown env var {ev}")
            for tok in re.findall(r"`([a-z][a-z0-9_.-]+)`", line):
                if tok.startswith(prefixes) and "." in tok and tok not in by_key and tok not in by_older:
                    wrong.append(f"docs/limits.md:{idx}: unknown setting key `{tok}`")

        # .env.example names AND values
        for idx, line in enumerate((ROOT / ".env.example").read_text(encoding="utf-8").splitlines(), 1):
            if "=" in line and not line.lstrip().startswith("#"):
                name, val = line.split("=", 1)
                name, val = name.strip(), val.strip()
                if name in ENV_EXAMPLE_EXTRA:
                    continue
                entry = by_env.get(name)
                if entry is None:
                    wrong.append(f".env.example:{idx}: unknown env var {name}")
                else:
                    _validate_value_against_entry(entry, val, f".env.example:{idx}", wrong)

        # Dockerfile ENV names AND values
        docker_envs = _parse_dockerfile_envs()
        self.assertGreaterEqual(len(docker_envs), 3, "expected Dockerfile ENV entries")
        for idx, name, val in docker_envs:
            if not name.startswith("NRESE_"):
                continue
            entry = by_env.get(name)
            if entry is None:
                wrong.append(f"Dockerfile:{idx}: unknown ENV {name}")
            else:
                _validate_value_against_entry(entry, val, f"Dockerfile:{idx}", wrong)

        # ops/researchspace/docker-compose.yml names AND values / template defaults
        for idx, line in enumerate(
            (ROOT / "ops/researchspace/docker-compose.yml").read_text(encoding="utf-8").splitlines(), 1
        ):
            for ev in re.findall(r"\bNRESE_[A-Z0-9_]+\b", line):
                if ev not in by_env and ev not in COMPOSE_EXTRA:
                    wrong.append(f"ops/researchspace/docker-compose.yml:{idx}: unknown env var {ev}")
            m_env = re.match(r"^\s*(NRESE_[A-Z0-9_]+)\s*:\s*(.+?)\s*$", line)
            if m_env:
                ev, raw_val = m_env.group(1), m_env.group(2).strip().strip('"').strip("'")
                entry = by_env.get(ev)
                if entry is not None:
                    m_tpl = re.fullmatch(r"\$\{[A-Z0-9_]+:-([^}]+)\}", raw_val)
                    concrete = m_tpl.group(1) if m_tpl else (None if "${" in raw_val else raw_val)
                    if concrete is not None:
                        _validate_value_against_entry(
                            entry, concrete, f"ops/researchspace/docker-compose.yml:{idx}", wrong
                        )

        # Minimal TOML example in docs/ops/config-reference.md: names AND values
        ref_text = (ROOT / "docs/ops/config-reference.md").read_text(encoding="utf-8")
        section = ref_text.split("## Minimal example", 1)[1]
        toml_block = section.split("```toml", 1)[1].split("```", 1)[0]
        doc = tomllib.loads(toml_block)

        def walk_toml(d: dict[str, Any], prefix: str = "") -> None:
            for k, v in d.items():
                full = f"{prefix}.{k}" if prefix else k
                if isinstance(v, dict):
                    walk_toml(v, full)
                else:
                    entry = by_key.get(full) or by_older.get(full)
                    if entry is None:
                        wrong.append(f"config-reference.md minimal example: unknown key `{full}`")
                    else:
                        _validate_value_against_entry(
                            entry, v, "config-reference.md minimal example", wrong, from_toml=True
                        )

        walk_toml(doc)
        self.assertEqual(wrong, [], "\n".join(wrong))

    def test_no_untracked_production_env_var_reads(self):
        wrong: list[str] = []
        for p in sorted((ROOT / "crates").rglob("src/**/*.rs")):
            rel = p.relative_to(ROOT).as_posix()
            if rel.endswith(("_tests.rs", "/tests.rs")) or "/tests/" in rel:
                continue
            if rel == ALLOWED_GENERIC_ENV_FILE:
                continue
            lines = p.read_text(encoding="utf-8").splitlines()
            for idx, line in _strip_cfg_test_blocks(lines):
                if "env::var" not in line:
                    continue
                if any(
                    allowed_path == rel and token in line
                    for allowed_path, token in ALLOWED_NAMED_ENV_READS
                ):
                    continue
                wrong.append(
                    f"{rel}:{idx}: ad-hoc env::var outside nrese-server/src/config/source.rs: {line.strip()}"
                )
        self.assertEqual(wrong, [], "\n".join(wrong))


if __name__ == "__main__":
    unittest.main()
