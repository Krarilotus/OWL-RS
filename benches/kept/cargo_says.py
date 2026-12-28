"""What kept.sh reads of cargo's answers, and of a questions file.

    cargo_says.py target [NAME] < METADATA   `PACKAGE bin|example TARGET`: the program NAME, or the one program there is
    cargo_says.py pinned OLD NEW             fails, naming them, where the lock file NEW has crates that OLD doesn't
    cargo_says.py built < MESSAGES           the path of the program that was built last
    cargo_says.py inputs QUESTIONS           the data files that the questions name; fails where one wants a count
"""
import json
import sys
import tomllib


def target(metadata: dict, name: str | None) -> str:
    found = [(package["name"], kind, one["name"]) for package in metadata["packages"] for one in package["targets"]
             for kind in one["kind"] if kind in ("bin", "example") and name in (None, one["name"])]
    if len(found) != 1:
        sys.exit(f"kept: no program {name}" if name else f"kept: the folder has {len(found)} programs, not one")
    return " ".join(found[0])


def outside(lock: str) -> set[str]:
    with open(lock, "rb") as file:
        return {f"{one['name']} {one['version']}" for one in tomllib.load(file)["package"] if "source" in one}


def asked(line: str) -> dict:
    """A question; nothing for a line that ask answers with an error."""
    try:
        question = json.loads(line)
    except ValueError:
        return {}
    return question if isinstance(question, dict) else {}


match sys.argv[1:]:
    case ["inputs", questions]:
        with open(questions, encoding="utf-8") as file:
            lines = [asked(line) for line in file]
        if any("count" in (one.get("want") or []) for one in lines):
            sys.exit("kept: a count is not kept: benches/ask/count.sh")
        print("\n".join(sorted({str(one["data"]) for one in lines if one.get("data")})))
    case ["target", *name]:
        print(target(json.load(sys.stdin), *name or [None]))
    case ["pinned", old, new]:
        if more := outside(new) - outside(old):
            sys.exit(f"kept: the version's lock file doesn't pin {', '.join(sorted(more))}: give the folder a Cargo.lock of its own")
    case ["built"]:
        print([path for line in sys.stdin if line.startswith("{") and (path := json.loads(line).get("executable"))][-1])
    case _:
        sys.exit(__doc__)
