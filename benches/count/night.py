"""The night plan: night.toml's rows on the release and on one head (README.md, "The night plan").

    night.py release                      the release's commit and tree (night-job.sh)
    night.py named COMMIT                 COMMIT, or the release's with the same tree (night.sh)
    night.py released VERSION             name, commit and tree of the release that VERSION is, else nothing (benches/kept)
    night.py check CRATES                 the rows for CRATES (`all`, or a comma list); exit 2 where one has none
    night.py run CRATES WORK OUT          the data, each row asked once, then its counted runs (night-job.sh)
    night.py report JOB [--json] [--best TABLE...]   its table; stdin: the fleet's answer for JOB; TABLE: earlier --json

A row is asked once on each side without the counter: its answer, its operators, its whole answer's digest. The
counted runs carry none of that. What makes a job's files whole, and a row's work from its runs, is report.py's.
"""
from __future__ import annotations

import hashlib
import json
import re
import shutil
import statistics
import string
import subprocess
import sys
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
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
# How a counted process is started: in its side's directory, with relative arguments and a fixed environment, as the length of a
# path moved the shortest rows by about 1 % from job to job. A table of another START, or of none, is no best for any row.
START = f"same, {report.COPIES}"
# The rows that stand first, and those of which nothing is known.
MORE, UNKNOWN = ("more", "gain shrank", "no longer fits"), ("no count", "not comparable", "not compared", "unsteady")
# Why an earlier table is left out after the tool has changed.
OTHERWISE = "started its processes otherwise"
# What a row says against the first release where that is no figure: its count at the last release's tag isn't there, or no longer
# holds, or the answers differ. And of a figure above the bound that isn't shown to be.
MISSING, AGAIN, OTHER, LIMIT = "not counted", "to be counted again", "answers otherwise", "at its limit"
# What stands in place of "no time here".
TIMED = "to be timed: it mispredicts more branches"
# What of a row's definition changes nothing of its count.
BESIDE = ("bound", "case", "code", "compare", "crates", "route")
HEAD = """\
**One thread, in memory, small data, after warm-up, no HTTP.** And instructions alone: what threads share, trips to memory
and waiting can cost far more time, so "no more" and "fewer" are not level or faster, and only a time clears a row. A copy of
memory counts about a tenth of an instruction a byte, so a change that mostly copies more can read "no more". Both sides run the
perf lab, the runner and the build settings (`.cargo/config.toml`) of {tool}."""


def release(which: str = "release") -> dict[str, str] | None:
    return tomllib.loads((HERE / "night.toml").read_text(encoding="utf-8")).get(which)


def named(commit: str) -> str:
    """COMMIT, or the one that night.toml names for a release with its tree: a table is known by the commits it is of."""
    return one["commit"] if (one := released(commit)) else commit


def released(version: str) -> dict[str, str] | None:
    """The release that VERSION is: its name, or a commit with its tree."""
    tree = (git("rev-parse", f"{version}^{{tree}}") or "").strip()
    earlier = tomllib.loads((HERE / "night.toml").read_text(encoding="utf-8")).get("released", {}).values()
    return next((one for one in (release(), release("first"), *earlier) if one and (one["tree"] == tree or one.get("name") == version)), None)


def simulated() -> dict:
    return tomllib.loads((HERE / "night.toml").read_text(encoding="utf-8"))["code"]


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
    known = {file.parent.name for file in (HERE.parents[1] / "crates").glob("**/Cargo.toml")}
    if unknown := asked - known:
        full = [f"nrese-{crate}" for crate in sorted(unknown) if f"nrese-{crate}" in known]
        raise ValueError(f"no such crate: {', '.join(sorted(unknown))}{f': the name is ' * bool(full)}{', '.join(full)}")
    planted = {x for name, row in rows.items() if "planted" in row for x in (name, row["planted"])}
    return {name: row for name, row in rows.items() if name in planted or asked & set(row["crates"])}


# The job.

def generate(rows: dict, work: Path) -> dict[str, Path]:
    """Every data set of the rows, written once: both sides read the same bytes."""
    # Here and not above: who asks this file for a release's name needs no suite beside it.
    sys.path.insert(1, str(HERE.parent / "suite"))
    from suitekit.workloads import fast_data_name

    files = {}
    for spec in dict.fromkeys(x for row in rows.values() if "landing" not in row for x in (row["data"], row.get("twice")) if x):
        kind, *settings = spec.split()
        # One character each: a name's length is a part of what a process sees at its start.
        files[spec] = work / f"data-{(string.digits + string.ascii_letters)[len(files)]}{Path(fast_data_name(spec)).suffix}"
        subprocess.run([work / "bin/lab-after", "generate", kind, files[spec], *settings], check=True, timeout=900, stdout=subprocess.DEVNULL)
    return files


def command(name: str, row: dict, side: str, calls: int, files: dict, work: Path) -> list[str]:
    """The program and its arguments that make CALLS calls of the row, as seen from SIDE's directory in WORK (START)."""
    if "landing" in row:
        return ["./runner", row["landing"], str(calls)]
    source = files[row["twice"] if "twice" in row and calls == row["sizes"][1] else row["data"]]
    data = f"../{source.name}{row.get('beside', '')}"
    if "read" in row:
        return ["./lab", row["read"], data, "--runs", str(calls)]
    args = ["./lab", "--load", data, "--threads", "1", "--timeout-s", "800", *row.get("args", [])]
    if "rules" in row:
        args += ["--rules", f"../rules/{row['rules']}.n3"]
    if "quarantined" in row:
        args += ["--quarantined", str(row["quarantined"] * calls)]
    if "commits" in row:
        lines = Path(f"{source}{row['commits']}").read_text(encoding="utf-8").splitlines()[:calls]
        if len(lines) != calls:
            raise ValueError(f"{name}: {len(lines)} commits, not {calls}")
        cut = work / side / f"{name}-{calls}.ru"
        cut.write_text("\n".join(lines) + "\n", encoding="utf-8")
        args += ["--commits", cut.name]
    if "query" in row:
        folder, texts = work / side / f"{name}-{calls}", [(FAST / "queries" / f"{row['query']}.rq").read_text(encoding="utf-8")]
        folder.mkdir(parents=True, exist_ok=True)
        often = round(calls * PLANTED) if "planted" in row and side == "after" and calls > 1 else calls
        runs = ["--batch", str(often)]
        if "subject" in row:  # one query for each call, each about another subject and run once
            stem = row["subject"].rstrip("0123456789")
            texts, runs = [texts[0].replace(row["subject"], f"{stem}{n}") for n in range(calls)], ["--warmup", "0"]
        for n, text in enumerate(texts):
            (folder / f"{n:05}.rq").write_text(text, encoding="utf-8")
        args += ["--queries", folder.name, "--runs", "1", *runs, *(["--cache-bytes", "default"] if "cache" in row else []),
                 *(["--empty-cache"] if emptied(row) else [])]
        if "after" in row:
            args += ["--then-commits", f"../after-load/{row['after']}.ru", "--after-only"]
    return args


def emptied(row: dict) -> bool:
    """Whether the cache is emptied before each call of ROW: none may hit, and no subject makes each another query."""
    return row.get("cache") == "no hits" and "subject" not in row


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
        hits += "".join(f"{query['cache_entries']} kept, " for query in queries if "cache_entries" in query)
        return f"{hits}rows {sum(query['rows'] for query in queries)}"
    if commits:
        return f"commits {commits['commits']}" if said.get("closure_after_commits", {}).get("equal", True) else ""
    read = said.get("read") or said.get("parse_turtle")
    if read:
        return f"read {read['quads']}"
    return (f"inferred {said['reason']['inferred']}, " if "reason" in said else "") + f"loaded {said['loaded']}"


def unexpected(row: dict, said: str) -> str | None:
    """What the row expects in place of the answer SAID, or nothing."""
    rows = row.get("rows", row["calls"] if "commits" in row else None)
    first = f"inferred {row['inferred']}, " if "inferred" in row else f"{row['cache']}, " if "cache" in row else ""
    # An answer that is no longer kept takes fewer instructions, and is no gain.
    kept = not emptied(row) or re.match(r"no hits, [1-9]\d* kept, ", said)
    first += "some kept, " if emptied(row) and not kept else ""
    return None if (rows is None or said.split()[-1] == str(rows)) and said.startswith(first) and kept else f"answered {said}, not {first}{rows}"


def run(argv: list, log: Path, env: dict, place: Path) -> int:
    with log.open("w", encoding="utf-8") as out:
        try:
            return subprocess.run(argv, stdout=out, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env, cwd=place, timeout=900).returncode
        except subprocess.TimeoutExpired:
            return 124


def said_by(file: Path) -> dict:
    try:
        return json.loads(file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {"error": "no report"}


def unnamed(line: bytes) -> bytes:
    """A line of an answer with its blank nodes alike: each load names them anew."""
    return re.sub(rb"(?:^|(?<=\t))_:[^\t]+", b"_:b", line)


def ask(name: str, row: dict, side: str, argv: list[str], work: Path, out: Path) -> dict:
    """The row once on SIDE, without the counter: its answer, a count's value, the plan's operators, the index's
    runs after its commits, and a digest of the whole answer."""
    results, log = work / "results" / side / name, out / "logs" / f"{side}-{name}-asked"
    env = {"RAYON_NUM_THREADS": "1"} | ({"NRESE_MAX_QUERY_MEMORY_BYTES": str(row["fits"])} if "fits" in row else {})
    run([*argv, "--routes", *(["--cache-hits"] if "cache" in row else []), "--results", str(results), "--json", f"{log}.json"], Path(f"{log}.log"), env, work / side)
    said = said_by(Path(f"{log}.json"))
    found = {"answer": answer(said)}
    if not found["answer"]:
        errors = [said.get("error"), said.get("commits", {}).get("error"), *(query.get("error") for query in said.get("queries", []))]
        return found | {"error": next((error for error in errors if error), "its closure isn't the one computed afresh")}
    if queries := said.get("queries"):
        last = queries[-1]
        lines = [unnamed(line) for query in queries for line in (results / f"{query['name']}.out").read_bytes().splitlines()]
        lines = lines if row["compare"] == "answers" else sorted(lines)
        found |= {"value": last.get("value"), "operators": last["operators"],
                  "digest": hashlib.sha256(b"\n".join(lines)).hexdigest()[:16]}
    if "after" in row:
        found["runs"] = said["states"][row["after"]]["runs"]
    return found


def count(key: tuple, argv: list[str], flags: list[str], hashes: dict, work: Path, out: Path) -> str:
    """One counted process, of the program whose hash is on record: its line of counts.tsv."""
    (side, *what), lab, code = key, argv[0] == "./lab", 99
    log, said, place = out / "logs" / f"{'-'.join(map(str, key))}.log", f"{'-'.join(map(str, what))}.json", work / side
    env = {"RAYON_NUM_THREADS": "1", "GLIBC_TUNABLES": report.COPIES, "VALGRIND_LIB": "../valgrind/usr/libexec/valgrind"}
    if hashlib.sha256((place / argv[0]).read_bytes()).hexdigest() == hashes[f"lab-{side}" if lab else side]:
        code = run(["../valgrind/usr/bin/valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null", *flags, *argv, *(["--json", said] if lab else [])], log, env, place)
    if (place / said).exists():
        shutil.move(place / said, f"{log}.json")
    text = log.read_text(encoding="utf-8", errors="replace") if log.exists() else ""
    counted, own = re.search(r"Collected : (\d+)", text), re.search(r"(?m)^answer (.*)$", text)
    says = answer(said_by(Path(f"{log}.json"))) if lab else own[1] if own else ""
    return "\t".join(map(str, (*key, counted[1] if counted else 0, code, says)))


def without(crates: str) -> list[str]:
    """Those of CRATES that no row runs: the table names them, as nothing was counted for them."""
    return [] if crates == "all" else sorted(set(crates.split(",")) - {crate for row in listed().values() for crate in row["crates"]})


def plan(crates: str) -> dict:
    """What a job counts, for its report: the list may have changed by then."""
    return {"start": START, "code": simulated(), "runs": RUNS, "release": release(), "first": release("first"), "crates": crates, "without": without(crates), "of": len(listed()), "rows": listed(crates)}


def job(crates: str, work: Path, out: Path) -> None:
    rows = listed(crates)
    (out / "plan.json").write_text(json.dumps(plan(crates), indent=1) + "\n", encoding="utf-8")
    hashes = dict(reversed(line.split()) for file in ("sha256.txt", "lab-sha256.txt")
                  for line in (out / file).read_text(encoding="utf-8").splitlines())
    files = generate(rows, work)
    shutil.copytree(FAST / "updates/after-load", work / "after-load")
    shutil.copytree(FAST / "rules", work / "rules")
    for side in SIDES:
        (work / side).mkdir()
        (work / side / "lab").hardlink_to(work / f"bin/lab-{side}")
        (work / side / "runner").hardlink_to(work / f"bin/{side}")
    with ThreadPoolExecutor(SLOTS) as pool:
        asked = {(name, side): pool.submit(ask, name, row, side, command(name, row, side, 1 if "query" in row and "subject" not in row else row["calls"], files, work), work, out)
                 for name, row in rows.items() if "landing" not in row for side in SIDES}
        found = {name: {side: asked[name, side].result() for side in SIDES} for name, side in asked if side == "before"}
        (out / "asked.json").write_text(json.dumps(found, indent=1) + "\n", encoding="utf-8")
        # Both sides in turns; every command is ready before the first run, as some write its files.
        # The simulated runs stand beside the plain ones, never for them: they count more, point-each by 0.5 % a call (why isn't
        # known), and mixed with plain ones they took its spread from 0.4 to 3.3 %.
        planned = [((side, name, calls, run), command(name, row, side, calls, files, work), simulated()["flags"] if run > RUNS else [])
                   for run in range(1, RUNS + simulated()["runs"] + 1) for name, row in rows.items() if "fits" not in row and (run <= RUNS or "code" in row)
                   for calls in row["sizes"] for side in SIDES]
        lines = list(pool.map(lambda one: count(*one, hashes, work, out), planned))
    for file, plain in (("counts.tsv", True), ("simulated.tsv", False)):
        (out / file).write_text("".join(f"{line}\n" for line, (key, *_) in zip(lines, planned) if (key[3] <= RUNS) == plain), encoding="utf-8")


# The report.

def verdict(change: float, spread: float, bound: float) -> tuple[str, str]:
    """What was seen of the instructions, never "level" or "faster", and by what measure. A bound below 0 guards a gain."""
    if change - spread > bound:
        return ("more" if bound > 0 else "gain shrank"), "" if bound > 0 else f"it has to stay at {100 * bound:g} %"
    if change + spread > bound:
        return "unsteady", f"equal runs lie too far apart to say whether it is beyond {100 * bound:g} %"
    if bound > 0 and change > spread:
        return "more, within its bound", f"of {100 * bound:g} %"
    return ("fewer" if bound < 0 or change < -max(spread, bound) else "no more"), ""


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


def judge(counts: dict, name: str, plan: dict, asked: dict, last: bool = False) -> tuple[bool, dict]:
    """Whether the row was compared, and what the table says of it. Its `ratio` stands wherever both sides were counted. Against the LAST
    of two releases a gain that has to stay is a row like any other: it was made over the first one."""
    row, found = plan["rows"][name], asked.get(name, {})
    if unasked := [f"{side} wasn't asked" for side in SIDES if "landing" not in row and side not in found]:
        return False, {"says": "no count", "why": unasked}
    refused = {side: once["error"] for side, once in found.items() if "error" in once}
    answered = {side: once for side, once in found.items() if "error" not in once}
    wrong = [f"{side} {other}" for side, once in answered.items() if (other := unexpected(row, once["answer"]) or (
        f"answered {once['value']}, not {row['value']}" if row.get("value", once.get("value")) != once.get("value") else None))]
    apart = ["as many rows on both sides, but not the same ones"] if row.get("compare") != "rows" and len({once.get("digest") for once in answered.values()}) > 1 else []
    if "fits" in row and not wrong and not apart:
        says = {(): "fits", ("after",): "no longer fits"}.get(tuple(refused), "no count")
        doubt = off_route(row, answered)
        return says != "no count", {"says": says, "doubt": doubt, "why": [f"{side} at {row['fits']:,} bytes: {why}" for side, why in refused.items()] + doubt}
    wrong += [f"{side}: {why}" for side, why in refused.items()]
    sides = [] if wrong or "fits" in row else [per_call(counts, side, name, row, plan["runs"]) for side in SIDES]
    if wrong := wrong + [why for why in sides if isinstance(why, str)]:
        return False, {"says": "no count", "why": wrong, "failed": [side for side in SIDES if any(one.startswith(side) for one in wrong)]}
    if not sides:
        return False, {"says": "not comparable", "why": apart}
    (old, old_apart, before), (new, new_apart, after) = sides
    apart += dict.fromkeys(f"before {one}, after {other}" for one, other in zip(before, after) if one != other)
    change, spread = new / old - 1, old_apart / old + new_apart / new
    says, why = verdict(change, spread, BOUND if last and row["bound"] < 0 else row["bound"])
    whole = [] if row.get("compare", "rows") == "rows" else [found["after"]["digest"]]
    counted = {"ratio": new / old, "spread": spread, "answered": after + whole}
    if apart:
        return False, {"says": "not comparable", "why": apart, **counted}
    doubt = off_route(row, found)
    return says != "unsteady", {**counted, "says": says, "change": change, "before": old, "after": new, "doubt": doubt, "why": [why] * bool(why) + doubt}


def plant(rows: dict, found: dict) -> str | None:
    """Takes the planted row's twin off it and judges the rest as any row: None where it is the loss that was planted."""
    name = next(name for name, row in rows.items() if "planted" in row)
    (_, mine), (_, twin) = found[name], found[rows[name]["planted"]]
    if not ("change" in mine and "change" in twin):
        return "the planted loss has no count, " + "; ".join(f"{x}: {y}" for x, y in ((name, mine), (rows[name]["planted"], twin)) for y in y["why"])
    beyond, spread = (1 + mine["change"]) / (1 + twin["change"]) - 1, mine["spread"] + twin["spread"]
    says, _ = verdict(beyond, spread, rows[name]["bound"])
    mine |= {"says": "planted", "why": [f"{100 * beyond:+.2f} % beyond {rows[name]['planted']}, {100 * (PLANTED - 1):.0f} % planted"]}
    return None if says == "more" and FOUND[0] <= beyond <= FOUND[1] else f"the planted loss came out as {100 * beyond:+.2f} %, {says}"


def missed(out: Path, name: str, row: dict, plan: dict) -> dict:
    """The code lines a call of the row misses in the last level and the branches it mispredicts, on both sides, by its simulated
    runs; None where one of them is missing, or didn't end and answer as the row's first plain one did."""
    each, code, plain = [], plan["code"], plan["runs"]
    try:
        ended = {tuple(line.split("\t")[:4]): line.split("\t")[5:] for file in ("counts.tsv", "simulated.tsv") for line in (out / file).read_text(encoding="utf-8").splitlines()}
        for side in SIDES:
            medians = []
            for calls in row["sizes"]:
                runs = [f"{run}" for run in range(plain + 1, plain + code["runs"] + 1)]
                if any(ended[side, name, f"{calls}", run] != ended[side, name, f"{calls}", "1"] for run in runs):
                    raise ValueError(name)
                texts = [(out / f"logs/{side}-{name}-{calls}-{run}.log").read_text(encoding="utf-8", errors="replace") for run in runs]
                seen = [dict(zip(*(re.search(rf"{line}\s*: (.+)", text)[1].split() for line in ("Events", "Collected")))) for text in texts]
                medians.append([statistics.median(sum(int(x[event]) for event in events) for x in seen) for events in (("ILmr",), ("Bcm", "Bim"), ("Ir",))])
            each.append([(large - small) / (row["sizes"][1] - row["sizes"][0]) for small, large in zip(*medians)])
    except (OSError, ValueError, KeyError, TypeError):
        return {"lines": None, "branches": None}
    lines, branches, work = map(list, zip(*each))
    least = min(code["least"], code.get("per_thousand", float("inf")) * work[0] / 1000)
    timed = branches[1] - branches[0] >= max(least, code["more"] * branches[0])
    return {"lines": lines, "branches": branches} | ({"time": TIMED} if timed else {})


def git(*args: str) -> str | None:
    done = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, encoding="utf-8", timeout=60)
    return done.stdout if done.returncode == 0 else None


def texts(tool: str) -> dict[str, str]:
    """What makes a row's work beside its definition, as the commit TOOL has it: the queries, the updates, the rules and the runner, each file's blob."""
    said = git("ls-tree", "-r", tool, "benches/fast/queries", "benches/fast/updates/after-load", "benches/fast/rules", "benches/count/src") or ""
    return {path: entry.split()[2] for entry, path in (line.split("\t") for line in said.splitlines())}


def made_of(row: dict, files: dict[str, str]) -> list[str] | None:
    """The blobs of the row's own texts, or nothing where one isn't known."""
    own = [f"benches/fast/queries/{row['query']}.rq"] if "query" in row else []
    own += [f"benches/fast/updates/after-load/{row['after']}.ru"] if "after" in row else []
    own += [f"benches/fast/rules/{row['rules']}.n3"] if "rules" in row else []
    own += [path for path in files if path.startswith("benches/count/src/")] if "landing" in row else []
    return [files[path] for path in own] if files and set(own) <= files.keys() else None


def stands_for(rows: dict, tool: str) -> str:
    said = git("grep", "-c", "-e", r"^\[\[case\]\]", tool, "--", "benches/cases/*.toml") or ""
    of = sum(int(line.rpartition(":")[2]) for line in said.splitlines())
    return f"{len({row['case'] for row in rows.values() if 'case' in row})} of {of or 'an unknown number of'} catalogued cases"


def earlier(files: list[str], pair: str, start: str, first: str) -> tuple[list[dict], list[str]]:
    """The tables of FILES that PAIR, its processes started as START says, can be held against, with that of its release against
    the FIRST one, and why each of the others can't. ValueError for a file that is no table."""
    tables, left, (release, _, head) = [], [], pair.partition(" to ")
    for file in files:
        try:
            table = json.loads(Path(file).read_text(encoding="utf-8"))
            then, _, counted = table["pair"].partition(" to ")
            name, _, _, _ = (table[x] for x in ("job", "lab", "crates", "rows"))
        except (OSError, ValueError, KeyError, TypeError) as why:
            raise ValueError(f"{file} isn't a table that --json left: {why!r}") from why
        if not counted or then != release and (then, counted) != (first, release):
            left.append(f"{name} is against another release: {then or 'none'}, not {release}")
        elif git("merge-base", "--is-ancestor", counted, head) is None and not re.search(r"(?m)^v\d+\.\d+\.\d+$", git("tag", "--points-at", counted) or ""):
            left.append(f"{name} counted {counted}, which isn't in this head's history and has no release's tag here")
        elif table.get("start", "") != start:
            left.append(f"{name} {OTHERWISE}")
        else:
            tables.append(table)
    return tables, left


def holds(then: dict, row: dict) -> bool:
    """Whether THEN, the same row in an earlier table, can be ROW's best. A row that isn't comparable with the release, as its head
    rightly answers otherwise, is held against such a night: nothing else shows its rise."""
    return then["says"] not in UNKNOWN or then["says"] == row["says"] == "not comparable"


def against_first(row: dict, tag: dict[str, dict], nights: list[dict]) -> dict:
    """ROW against the first release: its ratio to the last one times that one's own, counted at its tag (the rows of TAG)."""
    then = tag.get(row["row"], {})
    if row["says"] == "planted" or "fits" in row["definition"]:
        return {"says": "-"}
    if "not comparable" in (row["says"], then.get("says")):
        return {"says": OTHER}
    if not ("ratio" in row and "ratio" in then) or row["definition"]["texts"] is None or row["definition"] != then["definition"]:
        return {"says": MISSING}
    width, apart = row["bound"] if row["bound"] > 0 else BOUND, row["spread"] + then["spread"]
    # The last release is one program, counted at its tag and every night. Where it counts otherwise now, the row's work has
    # changed: other data, or another perf lab. Equal runs of a classification differ by about its whole bound from job to job.
    if abs(row["before"] / then["after"] - 1) - apart > (width if row["definition"].get("landing", "").startswith("classify") else width / 2):
        return {"says": AGAIN}
    # Once open, there or in one of NIGHTS, a row is open until it is within its bound.
    was = then["says"] == "more" or any(one["row"] == row["row"] and one.get("first", {}).get("says") == "open" for table in nights for one in table["rows"])
    ratio = row["ratio"] * then["ratio"]
    over = ratio - 1 - row["bound"]
    says = "open" if over > (0 if was else max(width / 2, apart)) else LIMIT if over > 0 and ratio > 1 else "no more"
    return {"says": says, "change": ratio - 1, "new": says == "open" and not was}


def above_best(row: dict, tables: list[dict], lab: str) -> dict:
    """How far the row's ratio to the release stands above its lowest in TABLES, and whose that was; and whether it rose against
    any of them by more than the bound, both spreads taken off: a noisy lowest one hides nothing. Nothing where no table has
    the same row with the same answer of the head, or none that `holds`."""
    same = [(then["ratio"], then["spread"], table) for table in tables for then in table["rows"]
            if "ratio" in row and "ratio" in then and row["definition"]["texts"] is not None
            and all(row[x] == then.get(x) for x in ("row", "definition", "answered")) and holds(then, row)]
    if not same or row["says"] == "planted":
        return {}
    lowest, apart, table = min(same, key=lambda one: one[0])
    bound = row["bound"] if row["bound"] > 0 else BOUND
    above, rose = row["ratio"] / lowest - 1, any(row["ratio"] / ratio - 1 - row["spread"] - spread > bound for ratio, spread, _ in same)
    # What a wider bound lets through, a reader has to see.
    why = f"within its own bound of {100 * bound:g} %" if above <= bound else f"beyond its own bound of {100 * bound:g} %, but equal runs lie {100 * (row['spread'] + apart):.2f} % apart"
    let = [f"{100 * above:+.2f} % above its best, {why}"] if above > BOUND and bound > BOUND and not rose else []
    return {"above": above, "rose": rose, "why": row["why"] + let,
            "best": table["pair"].partition(" to ")[2] + ("" if table["lab"] == lab else ", another perf lab")}


def labs(out: Path) -> str:
    """What one side's perf lab turns on of our crates' features and the other's doesn't: that code is counted too."""
    files = [out / f"lab-features-{side}.txt" for side in SIDES]
    if not all(file.exists() for file in files):
        return "The perf labs' features weren't recorded."
    before, after = (set(file.read_text(encoding="utf-8").splitlines()) for file in files)
    alone = [f"{side} alone {', '.join(sorted(lines))}" for side, lines in zip(SIDES, (before - after, after - before)) if lines]
    return f"The perf labs don't have the same features: {'; '.join(alone)}." if alone else "The perf labs have the same features on both sides; the server is built with fewer."


def unpacked(given: dict) -> Path | None:
    """The run's files: its own folder, else the job's where the fleet says that it holds this very run; nothing where neither does."""
    same = (given.get("run") or {}).get("incarnation", "") == given["result"].get("id", "").partition("#")[2] != ""
    where = given.get("run_path") or (given.get("path") if same else None)
    return where and Path(where)


def night(job_id: str, given: object, best: list[str] = ()) -> dict:
    """The report of JOB from the fleet's answer, as data: its pair, tools, and every row in the table's order, each held
    against its best in the files BEST, earlier reports."""
    said = {"job": job_id, "pair": "", "itself": False, "where": "", "tool": "", "lab": "", "labs": "", "planted": "", "crates": "all", "without": [], "bound": BOUND, "start": "", "release": release(), "first": None, "rows": []}
    given, rows, tool = given if isinstance(given, dict) else {}, listed(), ""
    said["of"] = len(rows)
    state = (given.get("result") or {}).get("state")
    if state != "done":
        found = report.alike(f"no count: the job is {state or 'not known'}", rows)
    elif not (out := unpacked(given)):
        found = report.alike("no count: this run's files aren't unpacked here", rows)
    else:
        try:
            # A refused job was asked nothing, and has no plan and no programs.
            ended = (out / "refused.txt").exists() or (out / "broken.txt").exists()
            plan = {"runs": RUNS, "release": release(), "rows": rows} if ended else json.loads((out / "plan.json").read_text(encoding="utf-8"))
            rows, said["release"], said["crates"] = plan["rows"], plan["release"], plan.get("crates", "all")
            said["of"], said["start"], said["first"], said["without"] = plan.get("of", len(rows)), plan.get("start", ""), plan.get("first"), plan.get("without", [])
            (tool, said["lab"]), said["labs"] = ((out / "tool.txt").read_text(encoding="utf-8").split() + [""])[:2], labs(out)
            said["tool"] = tool[:9]
            before, after = (out / "pair.txt").read_text(encoding="utf-8").split()
            said["itself"], last = before == after, bool(said["first"]) and before != said["first"]["commit"]
            asked = {} if ended else json.loads((out / "asked.json").read_text(encoding="utf-8"))
            # Both sides are one program where their runners are one and their labs too.
            other_labs = not ended and len({line.split()[0] for line in (out / "lab-sha256.txt").read_text(encoding="utf-8").splitlines()}) > 1
            counted = {name: row["sizes"] for name, row in rows.items() if "fits" not in row}
            said["pair"], found, said["where"] = report.finished(
                out, counted, plan["runs"], lambda counts, name: judge(counts, name, plan, asked, last), said["itself"] or other_labs)
            whole = next(iter(found.values()))
            if isinstance(whole[1], str):  # said of the whole job, the rows that aren't counted too
                found = dict.fromkeys(rows, whole)
            else:
                found |= {name: judge({}, name, plan, asked) for name, row in rows.items() if "fits" in row}
                said["planted"] = plant(rows, found) or "found"
                for name in (name for name, row in rows.items() if "code" in row):
                    found[name][1].update(missed(out, name, rows[name], plan) if "ratio" in found[name][1] else {"lines": None, "branches": None})
                if said["planted"] != "found":
                    found = report.alike(f"no count: {said['planted']}", rows)
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            found = report.alike("no count: the job's result isn't complete or can't be read", rows)
    said["cases"], files = stands_for(rows, tool), texts(tool)
    before, first = said["pair"].partition(" to ")[0], said["first"]["commit"][:9] if said["first"] else ""
    if first in ("", before) or not before:  # the first release itself is counted here, or there is but one
        said["first"] = None
    tables, left = earlier(best, said["pair"], said["start"], first)
    nights = [table for table in tables if table["pair"].startswith(before)]
    tags = [table for table in tables if table not in nights]
    tag = {row["row"]: row for table in tags for row in table["rows"]}
    if said["first"] and not tag:
        left.append(f"no table of {first} to {before} was given, so nothing is known against {said['first']['name']}")
    if len(tags) > 1:
        left.append(f"{len(tags)} tables of {first} to {before} were given: {', '.join(table['job'] for table in tags)}; the last one with a row counts")
    for name, (compared, row) in found.items():
        if isinstance(row, str):
            says, _, why = row.partition(": ")
            row = {"says": says, "why": [why]}
        row = {"row": name, "case": rows[name].get("case", "landing"), "crates": rows[name]["crates"], "bound": rows[name]["bound"],
               "definition": {x: y for x, y in rows[name].items() if x not in BESIDE} | {"texts": made_of(rows[name], files)}, "time": "no time here", "compared": compared, **row}
        row |= {"first": against_first(row, tag, nights)} if said["first"] else {}
        row["doubt"] = row.get("doubt", []) + [TIMED] * (row["time"] == TIMED)  # why a level figure may say nothing
        said["rows"].append(row | above_best(row, nights, said["lab"]))
    said["changed"] = not nights and any(why.endswith(OTHERWISE) for why in left) and any("ratio" in row for row in said["rows"])
    said["best"] = "; ".join([f"{sum('best' in row for row in said['rows'])} of {len(rows)} rows have a best to compare with, from {len(nights)} earlier tables",
                              *(f"{table['job']} has only the rows for {table['crates']}" for table in tables if table["crates"] != "all"), *left])
    said["rows"].sort(key=lambda row: (0 if row["says"] in MORE or row.get("rose") or row.get("first", {}).get("new") else 1 if row["time"] == TIMED else 2 if row["says"] in UNKNOWN
                                       else 3 if row.get("first", {}).get("says") in ("open", LIMIT, AGAIN, MISSING) else 5 if row["says"] == "planted" else 4,
                                       -max(row.get("change", 0), row.get("above", 0))))
    return said


def table(said: dict) -> str:
    short, rows = said["release"]["commit"][:9], said["rows"]
    pair = said["pair"].replace(short, f"{said['release']['name']} ({short})")
    more, within, unknown = (sum(row["says"] in says for row in rows) for says in (MORE, ("more, within its bound",), UNKNOWN))
    astray = sum("took another route" in " ".join(row["doubt"]) for row in rows)
    part = "" if said["crates"] == "all" else f"Only {said['crates']}{f', no row runs ' * bool(said['without'])}{', '.join(said['without'])}: "
    of = f" of {said['of']}" if part else ""
    held = [row["rose"] for row in rows if "rose" in row]
    best = f"{sum(held)} of the {len(held)} rows with a best rose above it" if held else f"{'the tool has changed since the earlier tables, so ' if said['changed'] else ''}no row has a best to compare with"
    timed = [row["row"] for row in rows if row["time"] == TIMED]
    known, lost = ([row["row"] for row in rows if "branches" in row and bool(row["branches"]) == there] for there in (True, False))
    waits = f"{len(timed)} of {len(known)} simulated rows to be timed{': ' * bool(timed)}{', '.join(timed)}{', not known: ' * bool(lost)}{', '.join(lost)}; " if known or lost else ""
    if first := said["first"] and said["first"]["name"]:
        told = {says: [row["row"] for row in rows if row["first"]["says"] == says] for says in ("open", LIMIT, AGAIN, MISSING, OTHER)}
        known = ", ".join(f"{len(names)} {says}" + (f" ({', '.join(names)})" if names else "") for says, names in told.items() if names or says == "open")
        waits = f"against {first}: {known if any(row['first']['says'] not in (MISSING, OTHER, '-') for row in rows) else 'nothing is known'}; {waits}"
    text = [f"**{'A check of the tool, one commit against itself, no comparison: ' if said['itself'] else ''}{pair or 'No pair'}. "
            f"{part}{len(rows)}{of} rows for {said['cases']}. {more} counted more than their bound against {pair.partition(' to ')[0] or 'the release'}, "
            f"{best}; {waits}{within} more, within their bound; {unknown} not known{f'; {astray} off their route' if astray else ''}.** "
            f"Planted loss: {said['planted'] or 'not looked for'}. Job {said['job']}.", "", HEAD.format(tool=said["tool"] or "one commit"), "",
            f"| row | instructions | change |{f' against {first} |' if first else ''} above its best | spread | before, a call | after | code lines missed | branches mispredicted | time | |", "|---|---|---|---|---|---|---|---|---|---|---|" + "---|" * bool(first)]
    for row in rows:
        above = f"{100 * row['above']:+.2f} % ({row['best']})" if "above" in row else "not known"
        above = f"**{above}**" if row.get("rose") else above
        figures = [f"{100 * row['change']:+.2f} %", above, f"{100 * row['spread']:.2f} %", f"{row['before']:,.0f}", f"{row['after']:,.0f}"] if "change" in row else ["-", above, "-", "-", "-"]
        if first:
            one = row["first"]
            word = {"open": ", open, new" if one.get("new") else ", open", LIMIT: f", {LIMIT}"}.get(one["says"], "")
            figure = f"{100 * one['change']:+.2f} %{word}" if "change" in one else one["says"]
            figures.insert(1, f"**{figure}**" if one.get("new") else figure)
        says = f"**{row['says']}**" if row["says"] in MORE + UNKNOWN else row["says"]
        figures += [f"{round(row[x][0]):,} to {round(row[x][1]):,}" if row.get(x) else "not known" if x in row else "-" for x in ("lines", "branches")]
        time = f"**{TIMED}**" if row["time"] == TIMED else row["time"]
        text.append(f"| {row['row']} | {says} | {' | '.join(figures)} | {time} | {'; '.join(row.get('why', []))} |")
    return "\n".join([*text, "", f"{said['best']}. {said['labs']}", "", said["where"]]).rstrip() + "\n"


def main(argv: list[str]) -> int:
    match argv:
        case ["release"]:
            print(release()["commit"], release()["tree"])
        case ["named", commit]:
            print(named(commit))
        case ["released", version]:
            if not (one := released(version)):
                return 1
            print(one["name"], one["commit"], one["tree"])
        case ["check", crates]:
            try:
                print(" ".join(listed(crates)))
            except ValueError as why:
                print(f"count: {why}", file=sys.stderr)
                return 2
        case ["run", crates, work, out]:
            job(crates, Path(work), Path(out))
        case ["report", job_id, *form] if (tables := [x for x in form if x != "--json"])[:1] in ([], ["--best"]) and len(tables) != 1:
            try:
                given = json.load(sys.stdin)
            except (OSError, ValueError):
                given = None
            sys.stdout.reconfigure(encoding="utf-8")  # an error's text may hold anything
            try:
                said = night(job_id, given, tables[1:])
            except ValueError as why:
                print(f"count: {why}", file=sys.stderr)
                return 2
            sys.stdout.write(json.dumps(said, indent=1) + "\n" if "--json" in form else table(said))
        case _:
            print(__doc__, file=sys.stderr)
            return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
