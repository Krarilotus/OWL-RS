"""Bidirectional contract between the single setting registry in
`crates/nrese-server/src/config/settings.rs`, the generated JSON Schema
(`docs/ops/config-schema.json`), the operator reference
(`docs/ops/config-reference.md`), `docs/limits.md`, the example configuration
files, and production environment variable reads under `crates/`.

Every setting has one home in `settings.rs`. A setting read by code without a
documentation row, a setting documented without a code entry, a default or bound
or choice or scope disagreement between code, schema and documentation, or an
ad-hoc `std::env::var` read outside the config layer fails here.

Run: python benches/suite/tests/isolation.py test_settings_reference
"""
from __future__ import annotations

import json
import re
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]

READS = (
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
    ("crates/nrese-server/src/main.rs", '"NRESE_TEST_'),
    ("crates/nrese-store/src/ql_consistency/mod.rs", '"NRESE_TEST_'),
}

# Settings whose mode requires a value when the mode is selected (must say `required`
# in docs/ops/config-reference.md Default column per line 43).
REQUIRED_IN_MODE_FROM_ABSENCES_RE = re.compile(
    r'\(\s*"([^"]+)"\s*,\s*[A-Z_]+\s*,\s*(Holds|Refused)\('
)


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


def _find_matching(text: str, open_pos: int, open_ch: str = "(", close_ch: str = ")") -> int:
    depth = 0
    in_str = False
    esc = False
    for i in range(open_pos, len(text)):
        ch = text[i]
        if in_str:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return i
    raise ValueError(f"unmatched {open_ch!r} at {open_pos}")


def _split_top_level(expr: str) -> list[str]:
    args: list[str] = []
    depth = 0
    in_str = False
    esc = False
    start = 0
    for i, ch in enumerate(expr):
        if in_str:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "," and depth == 0:
            args.append(expr[start:i].strip())
            start = i + 1
    tail = expr[start:].strip()
    if tail:
        args.append(tail)
    return args


def _parse_env_names() -> dict[str, str]:
    path = ROOT / "crates/nrese-server/src/config/env_names.rs"
    out: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        m = re.match(r'^pub(?:\([^)]*\))?\s+const\s+(\w+):\s*&str\s*=\s*"([^"]+)";', line.strip())
        if m:
            out[m.group(1)] = m.group(2)
    return out


def _find_top_level_semi(text: str, start: int) -> int:
    depth = 0
    in_str = False
    esc = False
    for i in range(start, len(text)):
        ch = text[i]
        if in_str:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == ";" and depth == 0:
            return i
    return -1


def _parse_settings_rs() -> list[dict]:
    """Parse every Setting definition registered in SETTINGS in settings.rs."""
    env_names = _parse_env_names()
    path = ROOT / "crates/nrese-server/src/config/settings.rs"
    raw_lines = path.read_text(encoding="utf-8").splitlines()
    prod_text = "\n".join(line for _, line in _strip_cfg_test_blocks(raw_lines))

    # Map named `const IDENT: Setting = ...;` definitions if present.
    named_defs: dict[str, dict] = {}
    for m in re.finditer(
        r'pub(?:\([^)]*\))?\s+const\s+([A-Z0-9_]+)\s*:\s*Setting\s*=\s*', prod_text
    ):
        ident = m.group(1)
        semi = _find_top_level_semi(prod_text, m.end())
        if semi == -1:
            continue
        expr = prod_text[m.end() : semi]
        parsed = _parse_setting_expr(expr, env_names, ident=ident)
        if parsed is not None:
            named_defs[ident] = parsed

    # Extract the SETTINGS slice body.
    m_arr = re.search(r'pub const SETTINGS:\s*&\[Setting\]\s*=\s*&\[', prod_text)
    if not m_arr:
        raise AssertionError("pub const SETTINGS: &[Setting] not found in settings.rs")
    arr_open = m_arr.end() - 1
    arr_close = _find_matching(prod_text, arr_open, "[", "]")
    body = prod_text[arr_open + 1 : arr_close]

    entries: list[dict] = []
    for item in _split_top_level(body):
        # Strip leading comments from each slice element.
        cleaned = "\n".join(
            l for l in item.splitlines() if not l.strip().startswith("//")
        ).strip()
        if not cleaned:
            continue
        if cleaned in named_defs:
            entries.append(named_defs[cleaned])
        else:
            parsed = _parse_setting_expr(cleaned, env_names, ident=None)
            if parsed is None:
                raise AssertionError(f"could not parse SETTINGS item: {cleaned[:120]!r}")
            entries.append(parsed)
    return entries


def _parse_setting_expr(expr: str, env_names: dict[str, str], ident: str | None) -> dict | None:
    m = re.search(r'\bsetting\s*\(', expr)
    if not m:
        return None
    open_pos = m.end() - 1
    close_pos = _find_matching(expr, open_pos)
    args = _split_top_level(expr[open_pos + 1 : close_pos])
    if len(args) != 5:
        return None
    key = args[0].strip().strip('"')
    raw_env = args[1].strip()
    env_const: str | None = None
    if raw_env.startswith('"') and raw_env.endswith('"'):
        env_val = raw_env.strip('"')
    elif raw_env.startswith("names::"):
        env_const = raw_env.removeprefix("names::")
        env_val = env_names[env_const]
    else:
        raise AssertionError(f"unrecognised env expression for {key}: {raw_env!r}")

    kind = " ".join(args[2].split())
    unset = " ".join(args[3].split())
    prefix = expr[: m.start()]
    suffix = expr[close_pos + 1 :]

    is_secret = "secret(" in prefix or ".secret()" in suffix or ".with_secret()" in suffix
    older: list[str] = []
    if "older(" in prefix:
        m_old = re.search(r'&\[\s*("[^"]+"(?:\s*,\s*"[^"]+")*,?)\s*\]', suffix)
        if m_old:
            older = re.findall(r'"([^"]+)"', m_old.group(1))
    m_old_chain = re.search(r'\.(?:with_)?older\(\s*&\[\s*([^\]]+)\]\s*\)', suffix)
    if m_old_chain:
        older = re.findall(r'"([^"]+)"', m_old_chain.group(1))

    fallback_env: str | None = None
    m_fb = re.search(r'\.fallback_env\(\s*"([^"]+)"\s*\)', suffix)
    if m_fb:
        fallback_env = m_fb.group(1)

    scope: str | None = None
    m_sc = re.search(r'\.scope\(\s*Scope::(\w+)', suffix)
    if m_sc:
        scope = m_sc.group(1).lower()

    return {
        "ident": ident,
        "key": key,
        "env_const": env_const,
        "env": env_val,
        "fallback_env": fallback_env,
        "kind": kind,
        "unset": unset,
        "older": older,
        "secret": is_secret,
        "scope": scope,
    }


def _flatten_schema() -> tuple[dict[str, dict], dict[str, dict]]:
    raw = json.loads((ROOT / "docs/ops/config-schema.json").read_text(encoding="utf-8"))
    canonical: dict[str, dict] = {}
    deprecated: dict[str, dict] = {}

    def walk(props: dict, prefix: str = "") -> None:
        for name, prop in props.items():
            full = f"{prefix}.{name}" if prefix else name
            if prop.get("type") == "object" and "properties" in prop:
                walk(prop["properties"], full)
            elif prop.get("deprecated"):
                deprecated[full] = prop
            else:
                canonical[full] = prop

    walk(raw["properties"])
    return canonical, deprecated


def _parse_reference_tables() -> tuple[str, dict[str, dict], list[tuple[int, str]]]:
    """Parse every setting table row in docs/ops/config-reference.md.

    Returns (full_text, rows_by_key, unanchored_setting_rows).
    """
    text = (ROOT / "docs/ops/config-reference.md").read_text(encoding="utf-8")
    lines = text.splitlines()
    rows: dict[str, dict] = {}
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
        if re.match(r'^\|[\s:-]+\|', stripped):
            continue
        cells = [c.strip() for c in stripped.strip("|").split("|")]
        if not headers:
            headers = cells
            continue
        # Skip the two explanatory tables in "Types and scopes".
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
                "layout": "6-col",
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
                "layout": "5-col",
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
            m_env = re.search(r'\(`(NRESE_[A-Z0-9_]+)`\)', c0)
            env_cell = f"`{m_env.group(1)}`" if m_env else ""
            type_part = c0.split("),", 1)[1].strip() if ")," in c0 else ""
            scope_cell = "repo" if "Scope repo" in cells[2] else "start"
            parsed = {
                "line": idx,
                "layout": "3-col",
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


def _required_in_mode_keys() -> dict[str, str]:
    """Return {key: 'Refused' | 'Holds'} from defaults_tests.rs absences()."""
    text = (ROOT / "crates/nrese-server/src/config/defaults_tests.rs").read_text(encoding="utf-8")
    return {m.group(1): m.group(2) for m in REQUIRED_IN_MODE_FROM_ABSENCES_RE.finditer(text)}


class SettingsOneHome(unittest.TestCase):
    maxDiff = None

    def test_registry_matches_schema_and_every_setting_is_read(self):
        entries = _parse_settings_rs()
        canonical, deprecated = _flatten_schema()
        wrong: list[str] = []

        keys = [e["key"] for e in entries]
        self.assertEqual(len(keys), len(set(keys)), "duplicate keys in settings.rs")
        envs = [e["env"] for e in entries]
        self.assertEqual(len(envs), len(set(envs)), "duplicate env names in settings.rs")

        entry_map = {e["key"]: e for e in entries}
        for k in sorted(entry_map.keys() - canonical.keys()):
            wrong.append(f"in settings.rs but missing from docs/ops/config-schema.json: {k}")
        for k in sorted(canonical.keys() - entry_map.keys()):
            wrong.append(f"in docs/ops/config-schema.json but missing from settings.rs: {k}")

        # Every older key matches deprecated schema entries.
        expected_older = {ok: e["key"] for e in entries for ok in e["older"]}
        for ok in sorted(expected_older.keys() - deprecated.keys()):
            wrong.append(f"older key {ok} missing from config-schema.json")
        for ok in sorted(deprecated.keys() - expected_older.keys()):
            wrong.append(f"deprecated schema key {ok} not declared in settings.rs")

        # Every setting in settings.rs is actually read by production code in nrese-server.
        prod_sources = ""
        for p in sorted((ROOT / "crates/nrese-server/src").rglob("*.rs")):
            rel = p.relative_to(ROOT).as_posix()
            if rel.endswith((
                "settings.rs",
                "env_names.rs",
                "defaults_tests.rs",
                "pinning_tests.rs",
                "percent_budget_tests.rs",
                "/tests.rs",
            )) or rel.endswith("_tests.rs"):
                continue
            lines = p.read_text(encoding="utf-8").splitlines()
            prod_sources += "\n".join(line for _, line in _strip_cfg_test_blocks(lines)) + "\n"

        for e in entries:
            tokens = []
            if e["env_const"]:
                tokens.append(f"names::{e['env_const']}")
            if e["ident"]:
                tokens.append(e["ident"])
            if not any(re.search(rf'\b{re.escape(tok)}\b', prod_sources) for tok in tokens):
                wrong.append(
                    f"setting {e['key']} ({e['env']}) in settings.rs is never read by production code"
                )

            # Schema x-env matches settings.rs env.
            prop = canonical.get(e["key"])
            if prop and prop.get("x-env") != e["env"]:
                wrong.append(
                    f"{e['key']}: settings.rs env={e['env']!r} != config-schema.json x-env={prop.get('x-env')!r}"
                )
            # Literal default in settings.rs matches config-schema.json default.
            if prop is not None:
                m_txt = re.fullmatch(r'Unset::Text\("([^"]*)"\)', e["unset"])
                m_num = re.fullmatch(r'Unset::Number\(([0-9_]+)\)', e["unset"])
                m_flg = re.fullmatch(r'Unset::Flag\((true|false)\)', e["unset"])
                if m_txt and prop.get("default") != m_txt.group(1):
                    wrong.append(
                        f"{e['key']}: settings.rs default {m_txt.group(1)!r} != config-schema.json {prop.get('default')!r}"
                    )
                elif m_num and prop.get("default") != int(m_num.group(1).replace("_", "")):
                    wrong.append(
                        f"{e['key']}: settings.rs default {m_num.group(1)} != config-schema.json {prop.get('default')!r}"
                    )
                elif m_flg and prop.get("default") != (m_flg.group(1) == "true"):
                    wrong.append(
                        f"{e['key']}: settings.rs default {m_flg.group(1)} != config-schema.json {prop.get('default')!r}"
                    )

        self.assertEqual(wrong, [], "\n".join(wrong))

    def test_reference_and_registry_agree_bidirectionally(self):
        entries = _parse_settings_rs()
        canonical, _ = _flatten_schema()
        ref_text, ref_rows, unanchored = _parse_reference_tables()
        absences = _required_in_mode_keys()
        wrong: list[str] = []

        for line_no, raw in unanchored:
            wrong.append(
                f"docs/ops/config-reference.md:{line_no}: setting table row has no <a id=\"...\"> anchor: {raw[:80]}"
            )

        entry_map = {e["key"]: e for e in entries}
        env_set = {e["env"] for e in entries}

        # Forward & reverse key completeness.
        for k in sorted(entry_map.keys() - ref_rows.keys()):
            wrong.append(
                f"undocumented setting: {k} ({entry_map[k]['env']}) is in settings.rs but has no row in docs/ops/config-reference.md"
            )
        for k in sorted(ref_rows.keys() - entry_map.keys()):
            wrong.append(
                f"phantom documented setting: {k} at docs/ops/config-reference.md:{ref_rows[k]['line']} is not in settings.rs"
            )

        # Reverse NRESE_* scan in config-reference.md.
        for env_tok in sorted(set(re.findall(r'\bNRESE_[A-Z0-9_]+\b', ref_text))):
            if env_tok not in env_set and env_tok not in REFERENCE_NON_SETTINGS:
                wrong.append(
                    f"phantom env var in docs/ops/config-reference.md: {env_tok} is not a setting"
                )

        # Check dl.* prose does not falsely say "all scope start" when dl.outside_profile is repo.
        for idx, line in enumerate(ref_text.splitlines(), 1):
            if "owl2-dl" in line and "all scope start" in line:
                wrong.append(
                    f"docs/ops/config-reference.md:{idx}: says 'all scope start' though dl.outside_profile is scope repo"
                )

        # Per-row checks.
        for e in entries:
            k = e["key"]
            row = ref_rows.get(k)
            prop = canonical.get(k, {})
            if not row:
                continue
            rline = row["line"]
            t_low = row["type_cell"].lower()
            d_cell = row["default_cell"]

            if f"`{k}`" not in row["key_cell"]:
                wrong.append(f"docs/ops/config-reference.md:{rline}: key cell does not name `{k}`")
            if f"`{e['env']}`" not in row["env_cell"]:
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: env cell {row['env_cell']!r} does not name `{e['env']}`"
                )
            if e["fallback_env"] and e["fallback_env"] not in (d_cell + " " + row["meaning_cell"]):
                wrong.append(
                    f"docs/ops/config-reference.md:{rline}: fallback env `{e['fallback_env']}` not documented"
                )

            # Older keys must be named in config-reference.md (either full key or suffix in older-keys prose).
            for ok in e["older"]:
                suffix = ok.rsplit(".", 1)[-1]
                if f"`{ok}`" not in ref_text and f"`{suffix}`" not in ref_text:
                    wrong.append(f"{k}: older key `{ok}` not documented in docs/ops/config-reference.md")

            # Secret agreement.
            if e["secret"] and "secret" not in t_low:
                wrong.append(f"docs/ops/config-reference.md:{rline}: secret setting {k} missing 'secret' in type")
            if not e["secret"] and "secret" in t_low:
                wrong.append(f"docs/ops/config-reference.md:{rline}: non-secret setting {k} marked 'secret'")

            # Kind / type agreement.
            kind = e["kind"]
            if kind == "Bool":
                if "bool" not in t_low:
                    wrong.append(f"docs/ops/config-reference.md:{rline}: Bool {k} has type {row['type_cell']!r}")
                if row["in_dl_limits_table"]:
                    wrong.append(
                        f"docs/ops/config-reference.md:{rline}: Bool {k} is placed inside the dl.* 'of type limit' table"
                    )
            elif kind == "Integer":
                if "integer" not in t_low:
                    wrong.append(f"docs/ops/config-reference.md:{rline}: Integer {k} has type {row['type_cell']!r}")
            elif kind.startswith("Choice("):
                for ch in re.findall(r'"([^"]+)"', kind):
                    if f"`{ch}`" not in row["type_cell"] and f"`{ch}`" not in row["meaning_cell"]:
                        wrong.append(
                            f"docs/ops/config-reference.md:{rline}: choice `{ch}` of {k} missing from doc"
                        )
            elif kind.startswith("Limit("):
                if not row["in_dl_limits_table"] and "limit" not in t_low:
                    wrong.append(
                        f"docs/ops/config-reference.md:{rline}: Limit setting {k} type {row['type_cell']!r} omits 'limit'"
                    )
            elif kind.startswith("List"):
                dm = re.search(r'delimiter:\s*"([^"]+)"', kind)
                if dm and dm.group(1) not in row["type_cell"]:
                    wrong.append(
                        f"docs/ops/config-reference.md:{rline}: List {k} delimiter {dm.group(1)!r} missing from type"
                    )

            # Bounds agreement (bidirectional between doc and schema/settings).
            m_min = re.search(r'at least (\d+)', t_low)
            m_max = re.search(r'at most (\d+)', t_low)
            doc_min = int(m_min.group(1)) if m_min else None
            doc_max = int(m_max.group(1)) if m_max else None
            schema_min = prop.get("minimum")
            schema_max = prop.get("maximum")
            if doc_min is not None and schema_min != doc_min:
                wrong.append(
                    f"{k}: docs/ops/config-reference.md:{rline} says 'at least {doc_min}', "
                    f"but config-schema.json has minimum={schema_min!r}"
                )
            if schema_min is not None and schema_min > 0 and doc_min != schema_min:
                wrong.append(
                    f"{k}: config-schema.json has minimum={schema_min}, "
                    f"but docs/ops/config-reference.md:{rline} does not state 'at least {schema_min}'"
                )
            if doc_max is not None and schema_max != doc_max:
                wrong.append(
                    f"{k}: docs/ops/config-reference.md:{rline} says 'at most {doc_max}', "
                    f"but config-schema.json has maximum={schema_max!r}"
                )
            if schema_max is not None and doc_max != schema_max:
                wrong.append(
                    f"{k}: config-schema.json has maximum={schema_max}, "
                    f"but docs/ops/config-reference.md:{rline} does not state 'at most {schema_max}'"
                )

            # Default / requiredness agreement.
            if e["unset"] == "Unset::Computed":
                if "default" in prop:
                    wrong.append(f"{k}: Computed setting should have no schema default")
            elif "default" in prop:
                val = prop["default"]
                stated = str(val).lower() if isinstance(val, bool) else str(val)
                if not d_cell.startswith(f"`{stated}`"):
                    wrong.append(
                        f"{k}: schema default is `{stated}`, docs/ops/config-reference.md:{rline} Default cell is {d_cell!r}"
                    )
            else:
                is_required = (
                    e["unset"].startswith("Unset::Required")
                    or absences.get(k) == "Refused"
                )
                if is_required and not d_cell.lower().startswith("required"):
                    wrong.append(
                        f"{k}: required in its mode, but docs/ops/config-reference.md:{rline} Default cell is {d_cell!r} (expected 'required')"
                    )
                if not is_required and not d_cell.lower().startswith("none"):
                    wrong.append(
                        f"{k}: optional setting, but docs/ops/config-reference.md:{rline} Default cell is {d_cell!r} (expected 'none')"
                    )

            # Scope agreement when declared on Setting.
            if e["scope"] is not None:
                doc_scope = row["scope_cell"].split()[0].lower()
                if doc_scope != e["scope"]:
                    wrong.append(
                        f"{k}: settings.rs scope is {e['scope']!r}, docs/ops/config-reference.md:{rline} has {row['scope_cell']!r}"
                    )

        # Process-wide settings must match nrese-store/src/process_settings.rs.
        proc_expected = {
            "store.index_encoding",
            "store.vocabulary",
            "budgets.huge_pages",
            "budgets.reasoning_release",
        }
        doc_proc = {k for k, r in ref_rows.items() if r["scope_cell"].lower().startswith("process")}
        if doc_proc != proc_expected:
            wrong.append(f"process-scoped rows in config-reference.md {sorted(doc_proc)} != {sorted(proc_expected)}")

        self.assertEqual(wrong, [], "\n".join(wrong))

    def test_limits_and_example_files_only_name_real_settings(self):
        entries = _parse_settings_rs()
        keys = {e["key"] for e in entries}
        older = {ok for e in entries for ok in e["older"]}
        envs = {e["env"] for e in entries}
        prefixes = tuple(sorted({k.split(".")[0] + "." for k in keys}))
        wrong: list[str] = []

        # docs/limits.md
        limits_lines = (ROOT / "docs/limits.md").read_text(encoding="utf-8").splitlines()
        for idx, line in enumerate(limits_lines, 1):
            for ev in re.findall(r'\bNRESE_[A-Z0-9_]+\b', line):
                if ev not in envs:
                    wrong.append(f"docs/limits.md:{idx}: unknown env var {ev}")
            for tok in re.findall(r'`([a-z][a-z0-9_.-]+)`', line):
                if tok.startswith(prefixes) and "." in tok and tok not in keys and tok not in older:
                    wrong.append(f"docs/limits.md:{idx}: unknown setting key `{tok}`")

        # .env.example
        for idx, line in enumerate((ROOT / ".env.example").read_text(encoding="utf-8").splitlines(), 1):
            if "=" in line and not line.lstrip().startswith("#"):
                name = line.split("=", 1)[0].strip()
                if name not in envs and name not in ENV_EXAMPLE_EXTRA:
                    wrong.append(f".env.example:{idx}: unknown env var {name}")

        # Dockerfile ENV lines
        in_env = False
        for idx, line in enumerate((ROOT / "Dockerfile").read_text(encoding="utf-8").splitlines(), 1):
            s = line.strip()
            if s.startswith("ENV "):
                in_env = True
            if in_env:
                for ev in re.findall(r'\bNRESE_[A-Z0-9_]+\b', s):
                    if ev not in envs:
                        wrong.append(f"Dockerfile:{idx}: unknown ENV {ev}")
                if not s.endswith("\\"):
                    in_env = False

        # ops/researchspace/docker-compose.yml
        for idx, line in enumerate(
            (ROOT / "ops/researchspace/docker-compose.yml").read_text(encoding="utf-8").splitlines(), 1
        ):
            for ev in re.findall(r'\bNRESE_[A-Z0-9_]+\b', line):
                if ev not in envs and ev not in COMPOSE_EXTRA:
                    wrong.append(f"ops/researchspace/docker-compose.yml:{idx}: unknown env var {ev}")

        # Minimal TOML example in docs/ops/config-reference.md
        ref_text = (ROOT / "docs/ops/config-reference.md").read_text(encoding="utf-8")
        section = ref_text.split("## Minimal example", 1)[1]
        toml_block = section.split("```toml", 1)[1].split("```", 1)[0]
        doc = tomllib.loads(toml_block)

        def walk_toml(d: dict, prefix: str = "") -> None:
            for k, v in d.items():
                full = f"{prefix}.{k}" if prefix else k
                if isinstance(v, dict):
                    walk_toml(v, full)
                elif full not in keys and full not in older:
                    wrong.append(f"config-reference.md minimal example: unknown key `{full}`")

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
