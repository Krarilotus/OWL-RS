"""The night plan: night.toml's rows on the release and on one head (README.md, "The night plan").

    night.py release                      the release's commit and tree (night-job.sh)
    night.py check CRATES                 the rows for CRATES (`all`, or a comma list); exit 2 where one has none
    night.py run CRATES WORK OUT          the data, each row asked once, then its counted runs (night-job.sh)
    fleet results JOB --json | night.py report JOB [--json]

A row is asked once on each side without the counter: its answer, its operators, its whole answer's digest. The
counted runs carry none of that. What makes a job's files whole, and a row's work from its runs, is report.py's.
"""
from __future__ import annotations

import hashlib
import json
import re
import subprocess
import sys
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import report  # noqa: E402

FAST = HERE.parent / "fast"
SIDES = ("before", "after")
RUNS = 5
# Processes at once, the job's cores.
SLOTS = 4
BOUND = 0.005
# What the planted row runs too often, and between which figures the report has to find it.
PLANTED, FOUND = 1.02, (0.015, 0.025)
WORSE = ("more", "gain shrank", "no longer fits")
HEAD = """\
Instruction counts of the catalogue's cases. They can't see time, memory, input and output, or
waiting, so "no more" or "fewer" instructions is not level or faster: what threads share can cost far more
time than instructions. A row marked "needs a time", here {marked}, is level only with a timed run beside it.
A large copy counts byte by byte, though it takes next to no time: such a difference needs a time too. Both
sides run the perf lab, the runner and the build settings (`.cargo/config.toml`) of {tool}."""


def release() -> dict[str, str]:
    return tomllib.loads((HERE / "night.toml").read_text(encoding="utf-8"))["release"]


def listed(crates: str = "all") -> dict[str, dict]:
    """The list's rows for CRATES, with the planted row and its twin in any case."""
    night = tomllib.loads((HERE / "night.toml").read_text(encoding="utf-8"))
    rows = {name: {"data": "social people=5000", "bound": BOUND, **row, "crates": night["crates"][row["crates"]]}
            for name, row in night["row"].items()}
    for row in rows.values():
        if "fits" not in row:
            row["sizes"] = report.CASES[row["landing"]] if "landing" in row else (row["calls"], 2 * row["calls"])
    if crates == "all":
        return rows
    asked = set(crates.split(","))
    if missing := asked - {crate for row in rows.values() for crate in row["crates"]}:
        raise ValueError(f"no row covers {', '.join(sorted(missing))}: leave it out, and say so beside the table")
    planted = {x for name, row in rows.items() if "planted" in row for x in (name, row["planted"])}
    return {name: row for name, row in rows.items() if name in planted or asked & set(row["crates"])}


# The job.

def generate(rows: dict, work: Path, out: Path) -> dict[str, Path]:
    """Every data set of the rows, written once: both sides read the same bytes."""
    files = {}
    for spec in dict.fromkeys(x for row in rows.values() if "landing" not in row for x in (row["data"], row.get("twice")) if x):
        kind, *settings = spec.split()
        files[spec] = work / f"data-{len(files)}.{'ttl' if 'turtle' in kind else 'nt'}"
        with (out / "logs" / f"data-{len(files)}.json").open("w") as expected:  # what the generator knows of it
            subprocess.run([work / "bin/lab-after", "generate", kind, files[spec], *settings], check=True, timeout=900, stdout=expected)
    return files


def command(name: str, row: dict, side: str, calls: int, files: dict, work: Path) -> list[str]:
    """The program of bin/ and its arguments that make CALLS calls of the row."""
    if "landing" in row:
        return [side, row["landing"], str(calls)]
    data = f"{files[row['twice'] if 'twice' in row and calls == row['sizes'][1] else row['data']]}{row.get('beside', '')}"
    if "read" in row:
        return [f"lab-{side}", row["read"], data, "--runs", str(calls)]
    args = [f"lab-{side}", "--load", data, "--threads", str(row.get("threads", 1)), "--timeout-s", "800", *row.get("args", [])]
    if "commits" in row:
        lines = Path(f"{data}{row['commits']}").read_text(encoding="utf-8").splitlines()[:calls]
        if len(lines) != calls:
            raise ValueError(f"{name}: {len(lines)} commits, not {calls}")
        cut = work / f"{side}-{name}-{calls}.ru"
        cut.write_text("\n".join(lines) + "\n", encoding="utf-8")
        args += ["--commits", str(cut)]
    if "query" in row:
        folder, texts = work / "queries" / side / f"{name}-{calls}", [(FAST / "queries" / f"{row['query']}.rq").read_text(encoding="utf-8")]
        folder.mkdir(parents=True, exist_ok=True)
        often = round(calls * PLANTED) if "planted" in row and side == "after" and calls > 1 else calls
        runs = ["--batch", str(often)]
        if "subject" in row:  # one query for each call, each about another subject and run once
            stem = row["subject"].rstrip("0123456789")
            texts, runs = [texts[0].replace(row["subject"], f"{stem}{n}") for n in range(calls)], ["--warmup", "0"]
        for n, text in enumerate(texts):
            (folder / f"{n:05}.rq").write_text(text, encoding="utf-8")
        args += ["--queries", str(folder), "--runs", "1", *runs, *(["--cache-bytes", "default"] if "cache" in row else [])]
        if "after" in row:
            args += ["--then-commits", str(FAST / "updates/after-load" / f"{row['after']}.ru"), "--after-only"]
    return args


def answer(said: dict) -> str:
    """What a perf lab's report says it did, the number to check last; nothing where it holds an error."""
    queries, commits = said.get("queries") or [], said.get("commits") or {}
    if "error" in said or "error" in commits or any("error" in query for query in queries):
        return ""
    if queries:
        hits = ""
        if "cache" in said:  # of the timed runs, where the run asked for them; else of the whole process
            timed = [query["cache_hits"] for query in queries if "cache_hits" in query]
            kept, runs = (sum(timed), len(timed)) if timed else (said["cache"]["hits"], said.get("batch", 1))
            hits = "no hits, " if kept == 0 else "all hits, " if kept >= runs else "some hits, "
        return f"{hits}rows {sum(query['rows'] for query in queries)}"
    if commits:
        return f"commits {commits['commits']}" if said.get("closure_after_commits", {}).get("equal", True) else ""
    read = said.get("read") or said.get("parse_turtle")
    return f"read {read['quads']}" if read else f"loaded {said['loaded']}"


def unexpected(row: dict, said: str) -> str | None:
    """What the row expects in place of the answer SAID, or nothing."""
    rows, hits = row.get("rows", row["calls"] if "commits" in row else None), row.get("cache", "")
    return None if (rows is None or said.split()[-1] == str(rows)) and said.startswith(hits) else f"answered {said}, not {hits} {rows} rows"


def run(argv: list, log: Path, env: dict) -> int:
    with log.open("w", encoding="utf-8") as out:
        try:
            return subprocess.run(argv, stdout=out, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env, timeout=900).returncode
        except subprocess.TimeoutExpired:
            return 124


def said_by(file: Path) -> dict:
    try:
        return json.loads(file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {"error": "no report"}


def ask(name: str, row: dict, side: str, argv: list[str], work: Path, out: Path) -> dict:
    """The row once on SIDE, without the counter: its answer, a count's value, the plan's operators, the index's
    runs after its commits, and a digest of the whole answer."""
    results, log = work / "results" / side / name, out / "logs" / f"{side}-{name}-asked"
    env = {"RAYON_NUM_THREADS": str(row.get("threads", 1))} | ({"NRESE_MAX_QUERY_MEMORY_BYTES": str(row["fits"])} if "fits" in row else {})
    run([work / "bin" / argv[0], *argv[1:], "--routes", *(["--cache-hits"] if "cache" in row else []), "--results", str(results), "--json", f"{log}.json"], Path(f"{log}.log"), env)
    said = said_by(Path(f"{log}.json"))
    found = {"answer": answer(said)}
    if not found["answer"]:
        errors = [said.get("error"), said.get("commits", {}).get("error"), *(query.get("error") for query in said.get("queries", []))]
        return found | {"error": next((error for error in errors if error), "its closure isn't the one computed afresh")}
    if queries := said.get("queries"):
        last = queries[-1]
        lines = [line for query in queries for line in (results / f"{query['name']}.out").read_bytes().splitlines()]
        lines = lines if row["compare"] == "answers" else sorted(lines)
        found |= {"value": last.get("value"), "operators": last["operators"],
                  "digest": hashlib.sha256(b"\n".join(lines)).hexdigest()[:16]}
    if "after" in row:
        found["runs"] = said["states"][row["after"]]["runs"]
    return found


def count(key: tuple, argv: list[str], threads: int, hashes: dict, work: Path, out: Path) -> str:
    """One counted process, of the program whose hash is on record: its line of counts.tsv."""
    log = out / "logs" / f"{'-'.join(map(str, key))}.log"
    program, lab, code = work / "bin" / argv[0], argv[0].startswith("lab-"), 99
    env = {"RAYON_NUM_THREADS": str(threads), "VALGRIND_LIB": str(work / "valgrind/usr/libexec/valgrind")}
    if hashlib.sha256(program.read_bytes()).hexdigest() == hashes[argv[0]]:
        code = run([work / "valgrind/usr/bin/valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null", program, *argv[1:],
                    *(["--json", f"{log}.json"] if lab else [])], log, env)
    text = log.read_text(encoding="utf-8", errors="replace") if log.exists() else ""
    counted, own = re.search(r"Collected : (\d+)", text), re.search(r"(?m)^answer (.*)$", text)
    says = answer(said_by(Path(f"{log}.json"))) if lab else own[1] if own else ""
    return "\t".join(map(str, (*key, counted[1] if counted else 0, code, says)))


def job(crates: str, work: Path, out: Path) -> None:
    rows = listed(crates)
    # What this job counts, for its report: the list may have changed by then.
    (out / "plan.json").write_text(json.dumps({"runs": RUNS, "release": release(), "rows": rows}, indent=1) + "\n", encoding="utf-8")
    hashes = dict(reversed(line.split()) for file in ("sha256.txt", "lab-sha256.txt")
                  for line in (out / file).read_text(encoding="utf-8").splitlines())
    files = generate(rows, work, out)
    with ThreadPoolExecutor(SLOTS) as pool:
        asked = {(name, side): pool.submit(ask, name, row, side, command(name, row, side, 1 if "query" in row and "subject" not in row else row["calls"], files, work), work, out)
                 for name, row in rows.items() if "landing" not in row for side in SIDES}
        found = {name: {side: asked[name, side].result() for side in SIDES} for name, side in asked if side == "before"}
        (out / "asked.json").write_text(json.dumps(found, indent=1) + "\n", encoding="utf-8")
        # Both sides in turns; every command is ready before the first run, as some write its files.
        planned = [((side, name, calls, run), command(name, row, side, calls, files, work), row.get("threads", 1))
                   for run in range(1, RUNS + 1) for name, row in rows.items() if "fits" not in row for calls in row["sizes"] for side in SIDES]
        lines = list(pool.map(lambda one: count(*one, hashes, work, out), planned))
    (out / "counts.tsv").write_text("\n".join(lines) + "\n", encoding="utf-8")


# The report.

def verdict(change: float, spread: float, bound: float) -> tuple[str, list[str]]:
    """What was seen of the instructions, never "level" or "faster", and by what measure."""
    if spread > abs(bound):
        return "unsteady", ["equal runs lie further apart than its bound"]
    if bound < 0:  # the row guards a gain
        return ("gain shrank", [f"it has to stay at {100 * bound:g} %"]) if change > bound else ("fewer", [])
    if abs(change) <= spread:
        return "no more", ["within the spread"]
    if abs(change) <= bound:
        return "no more", [f"within its bound of {100 * bound:g} %"]
    return "more" if change > 0 else "fewer", []


def per_call(counts: dict, side: str, name: str, row: dict, runs: int) -> tuple[float, float, list[str]] | str:
    """A call's instructions at SIDE, how far equal runs lay apart and what both sizes answered, or why there is no count."""
    done = report.work(counts, side, name, {name: row["sizes"]}, runs)
    if isinstance(done, str):
        return done
    total, spread, answers = done
    if other := unexpected(row, answers[0]):
        return f"{side} {other}"
    calls = row["sizes"][1] - row["sizes"][0]
    return total / calls, total * spread / calls, answers


def off_route(row: dict, asked: dict) -> list[str]:
    """What each side did other than the row names."""
    notes = []
    for side, found in asked.items():
        if lacking := [x for x in row.get("route", []) if x not in found.get("operators", [])]:
            notes.append(f"{side} took another route: no {', '.join(lacking)} in {', '.join(found.get('operators', []))}")
        if "after" in row and found.get("runs", 2) < 2:
            notes.append(f"{side} merged the commits into the load")
    return notes


def judge(counts: dict, name: str, plan: dict, asked: dict) -> tuple[bool, dict]:
    """Whether the row was compared, and what the table says of it."""
    row, found = plan["rows"][name], asked.get(name, {})
    refused = {side: once["error"] for side, once in found.items() if "error" in once}
    answered = {side: once for side, once in found.items() if "error" not in once}
    wrong = [f"{side} {other}" for side, once in answered.items() if (other := unexpected(row, once["answer"]) or (
        f"answered {once['value']}, not {row['value']}" if row.get("value", once.get("value")) != once.get("value") else None))]
    apart = ["as many rows on both sides, but not the same ones"] if row.get("compare") != "rows" and len({once.get("digest") for once in answered.values()}) > 1 else []
    if "fits" in row and not wrong and not apart:
        says = {(): "fits", ("after",): "no longer fits"}.get(tuple(refused), "no count")
        return says != "no count", {"says": says, "why": [f"{side} at {row['fits']:,} bytes: {why}" for side, why in refused.items()] + off_route(row, answered)}
    wrong += [f"{side}: {why}" for side, why in refused.items()]
    sides = [] if wrong or "fits" in row else [per_call(counts, side, name, row, plan["runs"]) for side in SIDES]
    if wrong := wrong + [why for why in sides if isinstance(why, str)]:
        return False, {"says": "no count", "why": wrong}
    if sides:
        (old, old_apart, before), (new, new_apart, after) = sides
        apart += [f"before {one}, after {other}" for one, other in zip(before, after) if one != other]
    if apart:
        return False, {"says": "not comparable", "why": apart}
    change, spread = new / old - 1, old_apart / old + new_apart / new
    says, why = verdict(change, spread, row["bound"])
    return says != "unsteady", {"says": says, "change": change, "spread": spread, "before": old, "after": new,
                  "why": why + (["also counts keeping what took a server under 20 microseconds, which it lets go"] if "subject" in row else []) + off_route(row, found)}


def plant(rows: dict, found: dict) -> str | None:
    """Takes the planted row's twin off it and judges the rest as any row: None where it is the loss that was planted."""
    name = next(name for name, row in rows.items() if "planted" in row)
    (here, mine), (there, twin) = found[name], found[rows[name]["planted"]]
    if not (here and there):
        return "the planted loss has no count"
    beyond, spread = (1 + mine["change"]) / (1 + twin["change"]) - 1, mine["spread"] + twin["spread"]
    says, _ = verdict(beyond, spread, rows[name]["bound"])
    mine |= {"says": "planted", "why": [f"{100 * beyond:+.2f} % beyond {rows[name]['planted']}, {100 * (PLANTED - 1):.0f} % planted"]}
    return None if says == "more" and FOUND[0] <= beyond <= FOUND[1] else f"the planted loss came out as {100 * beyond:+.2f} %, {says}"


def night(job_id: str, given: object) -> dict:
    """The report of JOB from the fleet's answer, as data: its pair, tools, and every row in the table's order."""
    said = {"job": job_id, "pair": "", "itself": False, "where": "", "tool": "", "planted": "", "release": release(), "rows": []}
    given, rows = given if isinstance(given, dict) else {}, listed()
    state = (given.get("result") or {}).get("state")
    if state != "done":
        found = report.alike(f"no count: the job is {state or 'not known'}", rows)
    else:
        try:
            out = Path(given["run_path"])
            plan = json.loads((out / "plan.json").read_text(encoding="utf-8"))
            rows, said["release"] = plan["rows"], plan["release"]
            said["tool"] = (out / "tool.txt").read_text(encoding="utf-8")[:9]
            before, after = (out / "pair.txt").read_text(encoding="utf-8").split()
            said["itself"] = before == after
            # A refused job was asked nothing.
            asked = {} if (out / "refused.txt").exists() or (out / "broken.txt").exists() else json.loads((out / "asked.json").read_text(encoding="utf-8"))
            counted = {name: row["sizes"] for name, row in rows.items() if "fits" not in row}
            said["pair"], found, said["where"] = report.finished(
                out, counted, plan["runs"], lambda counts, name: judge(counts, name, plan, asked), said["itself"])
            whole = next(iter(found.values()))
            if isinstance(whole[1], str):  # said of the whole job, the rows that aren't counted too
                found = dict.fromkeys(rows, whole)
            else:
                found |= {name: judge({}, name, plan, asked) for name, row in rows.items() if "fits" in row}
                said["planted"] = plant(rows, found) or "found"
                if said["planted"] != "found":
                    found = report.alike(f"no count: {said['planted']}", rows)
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            found = report.alike("no count: the job's result isn't complete or can't be read", rows)
    order = {**dict.fromkeys(WORSE, 0), "no count": 1, "not comparable": 1, "not compared": 1, "unsteady": 1, "planted": 3}
    for name, (compared, row) in found.items():
        if isinstance(row, str):
            says, _, why = row.partition(": ")
            row = {"says": says, "why": [why]}
        said["rows"].append({"row": name, "case": rows[name].get("case", "landing"), "crates": rows[name]["crates"],
                             "time": f"none: {rows[name]['alone']}" if "alone" in rows[name] else "needs a time", "compared": compared, **row})
    said["rows"].sort(key=lambda row: (order.get(row["says"], 2), -row.get("change", 0)))
    return said


def table(said: dict) -> str:
    short = said["release"]["commit"][:9]
    pair = said["pair"].replace(short, f"{said['release']['name']} ({short})")
    compared, marked = (sum(row[x] == y for row in said["rows"]) for x, y in (("compared", True), ("time", "needs a time")))
    text = [f"**{'A check of the tool, one commit against itself, no comparison: ' if said['itself'] else ''}{pair or 'No pair'}**, "
            f"job {said['job']}: {compared} of {len(said['rows'])} rows compared, {sum(row['says'] == 'unsteady' for row in said['rows'])} unsteady, {sum(row['says'] in WORSE for row in said['rows'])} worse, {marked} need a time, "
            f"{sum('took another route' in ' '.join(row.get('why', [])) for row in said['rows'])} off their route. "
            f"Planted loss: {said['planted'] or 'not looked for'}.", "", HEAD.format(tool=said["tool"] or "one commit", marked="every row" if marked == len(said["rows"]) else f"{marked} of {len(said['rows'])} rows"), "",
            "| row | instructions | change | spread | before, a call | after | time | |", "|---|---|---|---|---|---|---|---|"]
    for row in said["rows"]:
        figures = [f"{100 * row['change']:+.2f} %", f"{100 * row['spread']:.2f} %", f"{row['before']:,.0f}", f"{row['after']:,.0f}"] if "change" in row else ["-"] * 4
        says = f"**{row['says']}**" if row["says"] in WORSE else row["says"]
        text.append(f"| {row['row']} | {says} | {' | '.join(figures)} | {row['time']} | {'; '.join(row.get('why', []))} |")
    return "\n".join([*text, "", said["where"]]).rstrip() + "\n"


def main(argv: list[str]) -> int:
    match argv:
        case ["release"]:
            print(release()["commit"], release()["tree"])
        case ["check", crates]:
            try:
                print(" ".join(listed(crates)))
            except ValueError as why:
                print(f"count: {why}", file=sys.stderr)
                return 2
        case ["run", crates, work, out]:
            job(crates, Path(work), Path(out))
        case ["report", job_id, *form] if form in ([], ["--json"]):
            try:
                given = json.load(sys.stdin)
            except (OSError, ValueError):
                given = None
            said = night(job_id, given)
            sys.stdout.write(json.dumps(said, indent=1) + "\n" if form else table(said))
        case _:
            print(__doc__, file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
