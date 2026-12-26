"""What the candidate answers differently from the last release (README.md): verdict.py ANSWERS ASKED RELEASE

Prints the report; writes every difference to differences.tsv beside ANSWERS. RELEASE is the last release's commit,
whose docs a ground may quote. Exit: 1 a difference without its entry, or an entry or a control without its
difference; else 75 no verdict: too little was asked or answered, or the planted loss wasn't found; else 0.
"""
import gzip
import hashlib
import json
import re
import subprocess
import sys
import tomllib
from collections import Counter, defaultdict
from pathlib import Path

# How much a word promises: 1 for one that isn't here, 0 for a refusal, less for no answer at all.
PROMISE = {"accepted": 3, "complete": 3, "explained": 3, "as asked directly": 3, "consistent": 3, "inconsistent": 3,
           "sound-only": 2, "not as asked directly": 2, "unknown": 2, "not-assessed": 2, "does not hold": 0.5,
           "no answer in time": -1, "the server ended": -1, "the connection was lost": -1, "unreadable": -1, "not asked": -1}
# One of these for another, over the same rows, may stand in a group.
GROUPED = ({"complete", "sound-only", "unsound", "not-certified"}, {"consistent", "unknown", "not-assessed"}, {"inconsistent", "unknown", "not-assessed"})
DIRECTIONS = ("LESS", "OTHER", "MORE")
CONTROLS = "plain/control"


def promise(word):
    return 0 if word.startswith("refused") else PROMISE.get(word, 1)


def change(old, new, ordered):
    """None where a user sees no difference, else the worst direction, what differs, and whether it may stand in a group."""
    was, now, words = promise(old["word"]), promise(new["word"]), list(dict.fromkeys([old["word"], new["word"]]))
    found, answered = [], min(was, now) > 0
    if len(words) > 1:
        found.append(("LESS" if now < was else "MORE" if now > was else "OTHER", ""))
    if answered:
        a, b = (Counter(map(tuple, x["rows"])) for x in (old, new))
        gone, come = (a - b).total(), (b - a).total()
        if gone or come:
            found.append(("LESS" if gone > come else "OTHER" if gone else "MORE", f"; {gone} rows gone, {come} rows new"))
        elif ordered and old["rows"] != new["rows"]:
            found.append(("OTHER", "; another order"))
        if "size" in old and "size" in new and old["size"] != new["size"]:
            found.append(("LESS" if new["size"] > old["size"] else "MORE", f"; explained by {new['size']} statements for {old['size']}"))
    if found:
        direction = min((d for d, _ in found), key=DIRECTIONS.index)
        word_alone = len(found) == 1 and any(set(words) <= some for some in GROUPED) and len(words) > 1
        return direction, " -> ".join(words) + "".join(what for _, what in found), answered and (word_alone or direction == "MORE")


def digest(texts):
    return hashlib.sha256("\n".join(texts).encode()).hexdigest()


def checksum(some):
    return digest(sorted(f"{d['id']}\t{d['new']}" for d in some))[:16]


def show(answers, ordered):
    """Answers as an entry has them; more than one where a release disagrees with itself."""
    told = set()
    for a in answers:
        rows = list(map(repr, a["rows"]))
        told.add(f"{a['word']}, {len(rows)} rows {digest(rows if ordered else sorted(rows))[:8]}" + (f", {a['size']} statements" if "size" in a else ""))
    return " or ".join(sorted(told))


def source(name):
    return "/".join(name.split("/")[:2])


def judge(record):
    """None, or the difference; `unstable` where the last release disagrees with itself and the candidate says one of the two."""
    answers, ordered = [a or {"word": "not asked", "rows": []} for a in record["answers"]], record["ordered"]
    last, candidate = answers[:2], answers[2:]
    lost = max(promise(a["word"]) for a in candidate) <= 0 < max(promise(a["word"]) for a in last)
    odd = [new for new in candidate if lost or all(change(old, new, ordered) for old in last)]
    if not odd:
        return "unstable" if change(*last, ordered) else None
    direction, what, group = min((c for old in last for new in odd if (c := change(old, new, ordered))), key=lambda c: DIRECTIONS.index(c[0]))
    if change(*candidate, ordered) or change(*last, ordered):
        what, group = f"a release disagrees with itself: {what}", False
    return {"id": record["id"], "input": source(record["id"]), "direction": direction, "what": what,
            "old": show(last, ordered), "new": show(candidate, ordered), "group": group}


def grounded(ground, text_of):
    """Whether it is a page of the W3C's, or a passage of at least 20 characters in a file of the last release."""
    path, _, quoted = ground.partition(": ")
    quoted = " ".join(quoted.split())
    return bool(re.match(r"https://www\.w3\.org/\w", ground) or len(quoted) >= 20 and quoted in " ".join(text_of(path).split()))


def unlisted(differences, entries, expected, ran, text_of):
    """The differences without an entry, and what is wrong with the entries. `expected`: the controls' answers; `text_of`: a file of the last release."""
    left, sound = {d["id"]: d for d in differences}, [e for e in entries if e.get("says") and grounded(e.get("ground", ""), text_of)]
    wrong = [f"no sentence, or no ground in a standard or in the last release's docs: {e}" for e in entries if e not in sound]
    for name, new in [case for cases in [expected, *(e.get("cases", {}) for e in sound)] for case in cases.items()]:
        if name in left and left[name]["new"] == new:
            del left[name]
        elif source(name) in ran:
            wrong.append(f"no longer so: {name}: {new}")
    # What is left may stand as a group: exactly these questions, no row gone, one change of word or one number of new rows.
    for entry in (e for e in sound if "word" in e and e["input"] in ran):
        group = [d for d in left.values() if d["group"] and (d["input"], d["what"]) == (entry["input"], entry["word"])]
        if group and (len(group), checksum(group)) == (entry["number"], entry["checksum"]):
            left = {n: d for n, d in left.items() if d not in group}
        else:
            wrong.append(f"no longer so: {entry['input']}: {entry['word']}: {len(group)} questions, {checksum(group)}")
    return list(left.values()), wrong


def premises(known, counts, asked, missed):
    """Why the run can't say that all is well: [] where enough was asked and answered, and the planted loss was found."""
    why = [f"{name}: not asked" for name in known["input"] if name not in asked] + [f"the planted difference wasn't found: {name}" for name in missed]
    for name in sorted(set(asked) - {CONTROLS}):
        want = known["input"].get(name, {})
        if asked[name] != {k: want.get(k) for k in asked[name]} or counts[name]["with rows"] < want["with_rows"]:
            why.append(f"{name}: known.toml has {want}, asked {asked[name]}, with rows {counts[name]['with rows']}")
    many = {what: sum(c[what] for c in counts.values()) for what in known["limit"]}
    return why + [f"{n} questions {what}" for what, n in many.items() if n > known["limit"][what]]


def main(answers, asked, commit):
    known, asked = tomllib.loads(Path(__file__).with_name("known.toml").read_text(encoding="utf-8")), json.loads(Path(asked).read_text())
    counts, differences, groups = defaultdict(Counter), {}, defaultdict(list)
    with gzip.open(answers, "rt", encoding="utf-8") as lines:
        versions = json.loads(next(lines))["versions"]
        for record in map(json.loads, lines):
            count, told = counts[source(record["id"])], record.get("answers") or [{"word": record["same"], "rows": record["n"]}] * 4
            if not (any(told[:2]) and any(told[2:])):
                count["not compared"] += 1  # a release took the store on neither server: its `load` is the difference
                continue
            count["compared"] += 1
            old = told[0] or told[1]
            count["with rows"] += any(a and a["rows"] for a in told[:2])
            found = None if "same" in record else judge(record)
            if found == "unstable":
                count["unstable"] += 1
                print(f"left out, the last release disagrees with itself: {record['id']}")
            elif found:
                count[found["direction"]] += 1
                differences[found["id"]] = found
            elif promise(old["word"]) < 0:
                count["unanswered"] += 1
                print(f"answered by neither release: {record['id']}: {old['word']}")
    print(f"the last release {versions[0]}, {commit[:9]}; the candidate {versions[1]}")
    for name, count in sorted(counts.items()):
        print(f"{name}: {asked[name]['questions']} questions: {dict(count)}")
    controls = {f"{CONTROLS}/{n}#q": c for n, c in known["control"].items() if versions[0] in c.get("against", versions)}
    missed = [n for n, c in controls.items() if "planted" in c and n not in differences]
    text_of = lambda path: subprocess.run(["git", "show", f"{commit}:{path}"], capture_output=True, encoding="utf-8").stdout
    left, wrong = unlisted(differences.values(), known.get("entry", []), {n: c["new"] for n, c in controls.items() if n not in missed}, asked, text_of)
    Path(answers).with_name("differences.tsv").write_text("".join("\t".join(
        [d["direction"], d["id"], d["what"], d["old"], d["new"], "no entry" if d in left else "listed"]) + "\n" for d in differences.values()), encoding="utf-8")
    for d in left:
        groups[DIRECTIONS.index(d["direction"]), d["input"], d["what"], d["group"]].append(d)
    print(f"\n{len(differences)} differences, {len(left)} without an entry")
    for (direction, name, what, group), some in sorted(groups.items()):
        print(f"{DIRECTIONS[direction]} {name}: {what}: {len(some)}" + f' (a group: number = {len(some)}, checksum = "{checksum(some)}")' * group)
        print("".join(f"    {d['id']}: {d['old']} -> {d['new']}\n" for d in some[:4]), end="")
    why = premises(known, counts, asked, missed)
    print("\n".join([f"ENTRY {w}" for w in wrong] + [f"NO VERDICT: {w}" for w in why]))
    print("DIFFERENT" if left or wrong else "" if why else "ALIKE OR LISTED")
    return 1 if left or wrong else 75 if why else 0


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    sys.exit(main(*sys.argv[1:]))
