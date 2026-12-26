"""What the candidate answers differently from the last release (README.md): verdict.py ANSWERS ASKED RELEASE

Prints the report; writes every difference to differences.tsv beside ANSWERS. RELEASE is the last release's commit,
whose docs a ground may quote. Exit: 0 alike or listed, 1 a difference without its entry (or an entry without its
difference), 75 no verdict: too little was compared, the last release disagrees with itself, a control wasn't found.
"""
import gzip
import hashlib
import json
import subprocess
import sys
import tomllib
from collections import Counter, defaultdict
from pathlib import Path

# How much a word promises: 1 for one that isn't here, 0 for a refusal, less for no answer at all.
PROMISE = {"accepted": 3, "complete": 3, "explained": 3, "does not hold": 3, "as asked directly": 3, "consistent": 3, "inconsistent": 3,
           "sound-only": 2, "not as asked directly": 2, "unknown": 2, "not-assessed": 2,
           "no answer in time": -1, "the server ended": -1, "the connection was lost": -1}
DIRECTIONS = ("LESS", "OTHER", "MORE")
CONTROLS = "plain/control"


def change(old, new, ordered):
    """None where a user sees no difference, else the worst direction, what differs, and whether it is the word alone."""
    was, now = (0 if a["word"].startswith("refused") else PROMISE.get(a["word"], 1) for a in (old, new))
    found, reworded, answered = [], old["word"] != new["word"], min(was, now) > 0
    if reworded:
        found.append(("LESS" if now < was else "MORE" if now > was else "OTHER", f"{old['word']} -> {new['word']}"))
    if answered:
        a, b = (Counter(map(tuple, x["rows"])) for x in (old, new))
        gone, come = (a - b).total(), (b - a).total()
        if gone or come:
            found.append(("LESS" if gone > come else "OTHER" if gone else "MORE", f"{gone} rows gone, {come} rows new"))
        elif ordered and old["rows"] != new["rows"]:
            found.append(("OTHER", "another order"))
        if "size" in old and "size" in new and old["size"] != new["size"]:
            found.append(("LESS" if new["size"] > old["size"] else "MORE", f"explained by {new['size']} statements for {old['size']}"))
    if found:
        return min((d for d, _ in found), key=DIRECTIONS.index), "; ".join(what for _, what in found), answered and reworded and len(found) == 1


def digest(texts):
    return hashlib.sha256("\n".join(sorted(texts)).encode()).hexdigest()


def checksum(some):
    return digest(f"{d['id']}\t{d['new']}" for d in some)[:16]


def show(answer):
    size = f", {answer['size']} statements" if "size" in answer else ""
    return f"{answer['word']}, {len(answer['rows'])} rows {digest(map(repr, answer['rows']))[:8]}{size}"


def source(name):
    return "/".join(name.split("/")[:2])


def judge(record):
    """`unstable` where the last release disagrees with itself; None; or the difference."""
    (last, again, *candidate), ordered = record["answers"], record["ordered"]
    if change(last, again, ordered):
        return "unstable"
    found = [c for c in (change(last, x, ordered) for x in candidate) if c]
    if not found:
        return None
    direction, what, word_alone = min(found, key=lambda c: DIRECTIONS.index(c[0]))
    new = show(candidate[0])
    if change(*candidate, ordered):
        what, word_alone, new = f"the candidate disagrees with itself: {what}", False, " or ".join(sorted(map(show, candidate)))
    return {"id": record["id"], "input": source(record["id"]), "direction": direction, "what": what, "old": show(last), "new": new, "group": word_alone}


def unlisted(differences, entries, ran, text_of):
    """The differences without an entry, and what is wrong with the entries. `text_of`: a file of the last release."""
    left, wrong, sound = {d["id"]: d for d in differences}, [], []
    for entry in entries:
        ground, _, quoted = entry.get("ground", "").partition(": ")
        if entry.get("says") and (ground.startswith("https://www.w3.org/") or quoted and " ".join(quoted.split()) in " ".join(text_of(ground).split())):
            sound.append(entry)
        else:
            wrong.append(f"no sentence, or no ground in a standard or in the last release's docs: {entry}")
    for entry in sound:
        for name, new in entry.get("cases", {}).items():
            if name in left and left[name]["new"] == new:
                del left[name]
            elif source(name) in ran:
                wrong.append(f"no longer so: {name}: {new}")
    # What is left may stand as a group: the same rows, one word for another, and exactly these questions.
    for entry in (e for e in sound if "word" in e and e["input"] in ran):
        group = [d for d in left.values() if d["group"] and (d["input"], d["what"]) == (entry["input"], entry["word"])]
        if group and (len(group), checksum(group)) == (entry["number"], entry["checksum"]):
            left = {n: d for n, d in left.items() if d not in group}
        else:
            wrong.append(f"no longer so: {entry['input']}: {entry['word']}: {len(group)} questions, {checksum(group)}")
    return list(left.values()), wrong


def premises(known, counts, asked, controls, release):
    """Why there is no verdict: [] where enough was asked and answered, and every control was found."""
    why = []
    for name in sorted(set(asked) - {CONTROLS}):
        want = known["input"].get(name, {})
        if asked[name] != {k: want.get(k) for k in asked[name]} or counts[name]["with rows"] < want["with_rows"]:
            why.append(f"{name}: known.toml has {want}, asked {asked[name]}, with rows {counts[name]['with rows']}")
    unstable = sum(c["unstable"] for c in counts.values())
    if unstable > known["limit"]["unstable"]:
        why.append(f"the last release disagrees with itself on {unstable} questions")
    if all("planted" in c for c in known["control"].values()):
        why.append(f"no known difference from {release} to find")
    return why + [f"control {n}: wanted {c['wants']}, got {controls.get(n)}" for n, c in known["control"].items() if controls.get(n) != c["wants"]]


def main(answers, asked, commit):
    known, asked = tomllib.loads(Path(__file__).with_name("known.toml").read_text(encoding="utf-8")), json.loads(Path(asked).read_text())
    counts, differences, controls, groups = defaultdict(Counter), [], {}, defaultdict(list)
    with gzip.open(answers, "rt", encoding="utf-8") as lines:
        versions = json.loads(next(lines))["versions"]
        known["control"] = {n: c for n, c in known["control"].items() if versions[0] in c.get("against", versions)}
        for record in map(json.loads, lines):
            count = counts[source(record["id"])]
            if None in record.get("answers", []):
                count["not compared"] += 1  # a release refused the store: its `load` is the difference
                continue
            count["compared"] += 1
            count["with rows"] += bool(record["n"] if "same" in record else record["answers"][0]["rows"])
            found = None if "same" in record else judge(record)
            if found == "unstable":
                count["unstable"] += 1
                print(f"left out, the last release disagrees with itself: {record['id']}")
            elif found and (name := record["id"].removeprefix(CONTROLS + "/").removesuffix("#q")) in known["control"]:
                controls[name] = found["direction"]
            elif found:
                count[found["direction"]] += 1
                differences.append(found)
    print(f"the last release {versions[0]}, {commit[:9]}; the candidate {versions[1]}")
    for name, count in sorted(counts.items()):
        print(f"{name}: {asked[name]['questions']} questions: {dict(count)}")
    text_of = lambda path: subprocess.run(["git", "show", f"{commit}:{path}"], capture_output=True, encoding="utf-8").stdout
    left, wrong = unlisted(differences, known.get("entry", []), asked, text_of)
    Path(answers).with_name("differences.tsv").write_text("".join(
        "\t".join([d["direction"], d["id"], d["what"], d["old"], d["new"], "no entry" if d in left else "listed"]) + "\n" for d in differences), encoding="utf-8")
    for d in left:
        groups[DIRECTIONS.index(d["direction"]), d["input"], d["what"], d["group"]].append(d)
    print(f"\n{len(differences)} differences, {len(left)} without an entry")
    for (direction, name, what, group), some in sorted(groups.items()):
        print(f"{DIRECTIONS[direction]} {name}: {what}: {len(some)}" + f' (a group: number = {len(some)}, checksum = "{checksum(some)}")' * group)
        print("".join(f"    {d['id']}: {d['old']} -> {d['new']}\n" for d in some[:4]), end="")
    why = premises(known, counts, asked, controls, versions[0])
    if not (left or wrong or set(known["input"]) <= set(asked)):
        why.append("only a part was asked")
    print("\n".join([f"ENTRY {w}" for w in wrong] + [f"NO VERDICT: {w}" for w in why] or ["DIFFERENT" if left else "ALIKE OR LISTED"]))
    return 75 if why else 1 if left or wrong else 0


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    sys.exit(main(*sys.argv[1:]))
