"""The suite's one result schema: a CSV row per measured step.

| Field | Meaning |
|---|---|
| date | when the run started (ISO 8601, minutes) |
| host, runtime | the machine and how the system ran (docker, apptainer, process) |
| system, version, publish | the system (systems.toml key), its version where it says, and whether its results may be published (free) or need the vendor's permission |
| workload, tier, regime | the workload (workloads.toml key), its size, and the entailment regime the system ran (none, rdfs, owl-horst, owl2-rl, owl2-ql), or custom: a named rule program (the tier names it), so that its results compare only with the same program's |
| run | the repetition (a fresh store each) |
| task | load, reason, size, restart, count, query, update, serve, conformance, validate (SHACL; item = the shape set, rows = validation results), index (a service index built after the server started) (a skipped pair: load, status skipped) |
| item | the query or test the row is about (task query, conformance); task count: `count:REL`, the facts of one derived relation (empty: the whole closure) |
| repeat | the measured repetition of a query within a run; 0 is its first execution on the fresh server (a warm-up run, not in the medians) |
| status | ok, failed, timeout, wrong (an answer count differs from the expected one), skipped |
| ms | wall time |
| peak_mib | peak resident memory of the step |
| rows | answers (query), statements (load: asserted; reason: inferred; count: all answered, or a relation's facts), checked before any time counts: a count that differs from the known one is `wrong` |
| bytes | store size (task size) |
| note | what else the row needs to be read right |
| cache | the system's result cache while the queries ran: off, on (the system's default), or - (it has none) |
| order | the query order: fixed (each query's runs back to back), or shuffled:SEED (rounds over all queries, each in a new order; the same seed gives every system the same orders), or log (a replayed log: each entry once, as it came) |
| recall | approximate search: the share of the true nearest found (recall@k, k = rows), 0 to 1; its times compare only at equal recall (empty: an exact answer) |
| memory_kind | the kind of peak_mib (suitekit/compare.py, "Memory, by kind"): `anon-kernel` (a container's anonymous plus kernel memory from memory.stat), `unknown` (it couldn't be read: no peak, the note says why); empty in rows written before 11 Nov 2026 and by runtimes that don't say, where readers take the runtime's (docker: `sampled`, `docker stats`) |

results.csv holds what a plain client saw. `prompt.csv` beside it holds the same queries as the same client saw them
acknowledging at once (../prompt_ack.c), by the server's own address: in a file of its own, so that no reader pools
the two. suitekit/versus.py takes its verdict from there.

The results of systems with publish = permission stay in the result files; `suite.py
report` leaves them out unless asked (and they may not leave the machine without the
vendor's written consent: benches/competitors/README.md).
"""
from __future__ import annotations

import csv
from dataclasses import asdict, dataclass, fields
from pathlib import Path

from . import hosts

TASKS = {"load", "reason", "size", "restart", "count", "query", "update", "serve", "conformance", "validate", "index"}
STATUSES = {"ok", "failed", "timeout", "wrong", "skipped"}
REGIMES = {"none", "rdfs", "owl-horst", "owl2-rl", "owl2-ql", "custom", "-"}


@dataclass
class Result:
    date: str
    host: str
    runtime: str
    system: str
    version: str
    publish: str
    workload: str
    tier: str
    regime: str
    run: int
    task: str
    item: str = ""
    repeat: int | str = ""
    status: str = "ok"
    ms: float | str = ""
    peak_mib: int | str = ""
    rows: int | str = ""
    bytes: int | str = ""
    note: str = ""
    cache: str = "-"
    order: str = "-"
    recall: float | str = ""
    memory_kind: str = ""


FIELDS = [f.name for f in fields(Result)]


def problems(result: Result) -> list[str]:
    out = []
    if result.task not in TASKS:
        out.append(f"unknown task {result.task!r}")
    if result.status not in STATUSES:
        out.append(f"unknown status {result.status!r}")
    if result.regime not in REGIMES:
        out.append(f"unknown regime {result.regime!r}")
    if result.publish not in ("free", "permission"):
        out.append(f"publish must be free or permission, not {result.publish!r}")
    if result.task in ("query", "validate") and not result.item:
        out.append(f"a {result.task} row names its query or shape set (item)")
    return out


class Writer:
    """Appends results to a CSV file (with its header when new). A file of an older schema whose
    fields are this one's first (columns are only ever added last) takes rows under its own header
    while they leave the newer columns empty; a row that fills one is refused: readers read
    results.csv only, so it can go nowhere they look. A file of other fields is left alone: the
    rows go to results-2.csv, -3, … instead."""

    def __init__(self, path: Path, echo=None, *, checkout=hosts.ROOT):
        self.private, self.checkout = hosts.private_session(), checkout
        n = 1
        while (path.exists() and path.stat().st_size > 0
               and (not (found := header(path)) or FIELDS[:len(found)] != found)):
            n += 1
            path = path.with_name(f"{path.stem.split('-')[0]}-{n}{path.suffix}")
        self.path = path
        self.echo = echo
        hosts.evidence_path(path, self.private, self.checkout)
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists() or path.stat().st_size == 0:
            with open(hosts.evidence_path(path, self.private, self.checkout), "w", newline="", encoding="utf-8") as f:
                csv.writer(f).writerow(FIELDS)
        self.fields = header(path)

    def write(self, result: Result):
        found = problems(result)
        if found:
            raise ValueError(f"result {result}: {'; '.join(found)}")
        row = asdict(result)
        newer = [k for k in FIELDS[len(self.fields):] if row[k] not in ("", None)]
        if newer:
            raise ValueError(f"{self.path} predates the column(s) {', '.join(newer)}: this row needs a new "
                             "results directory (rows written beside the file are read by nobody)")
        if isinstance(row["ms"], float):
            row["ms"] = f"{row['ms']:.2f}"
        with open(hosts.evidence_path(self.path, self.private, self.checkout), "a", newline="", encoding="utf-8") as f:
            csv.DictWriter(f, self.fields, extrasaction="ignore").writerow(row)
        if self.echo:
            shown = [result.system, result.workload, result.tier, f"run {result.run}", result.task]
            if result.cache != "-":
                shown.append(f"cache {result.cache}")
            if result.item:
                shown.append(result.item)
            if result.task == "query" and result.repeat == 0:
                shown.append("first")
            shown.append(result.status)
            for key, unit in (("ms", " ms"), ("peak_mib", " MiB"), ("rows", " rows"), ("bytes", " bytes")):
                value = row[key]
                if value not in ("", None):
                    shown.append(f"{value}{unit}")
            if result.note:
                shown.append(f"({result.note})")
            self.echo("  " + " ".join(str(s) for s in shown))


def header(path: Path) -> list[str]:
    with open(path, newline="", encoding="utf-8") as f:
        return next(csv.reader(f), [])


def read(path: Path) -> list[dict]:
    with open(path, newline="", encoding="utf-8") as f:
        return list(csv.DictReader(f))


def read_prompt(run: Path) -> list[dict]:
    """The query rows a run's client saw that acknowledges at once (prompt.csv, beside results.csv)."""
    return read(run / "prompt.csv") if (run / "prompt.csv").exists() else []


def one_view(paths: list[Path]) -> str:
    """Whose times the files hold, by their names; both views at once end the program: they're never pooled or compared."""
    views = {"acknowledging at once" if path.name.startswith("prompt") else "plain client" for path in paths}
    if len(views) > 1:
        raise SystemExit("two views of the client (results.csv, prompt.csv): never pooled or compared")
    return views.pop()


def prompt_view(rows: list[dict], prompt: list[dict]) -> list[dict]:
    """A run's rows with those of `prompt` (its queries, and what failed there) in the place of the plain client's queries."""
    return [r for r in rows if r["task"] != "query"] + [r for r in prompt if r["task"] == "query" or r["status"] != "ok"]
