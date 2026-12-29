"""What the candidate answers differently from the last release (README.md): verdict.py ANSWERS ASKED RELEASE CANDIDATE

Prints the report; writes every difference to differences.tsv beside ANSWERS. RELEASE is the last release's commit,
whose docs a ground may quote. Exit: 1 a loss or another answer without its entry, or an entry or a control without its
difference; else 75 no verdict: too little was asked or answered, or the planted loss wasn't found; else 0.

    verdict.py page REPORT COUNT [LINE...] [--cut]     what a head loses, answers and work, on one page: `page`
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
PROMISE = {"accepted": 3, "complete": 3, "explained": 3, "consistent": 3, "inconsistent": 3,
           "sound-only": 2, "not as asked directly": 2, "unknown": 2, "not-assessed": 2, "does not hold": 0.5,
           "no answer in time": -1, "the server ended": -1, "the connection was lost": -1, "unreadable": -1, "not asked": -1}
# One of these for another, over the same rows, may stand in a group.
GROUPED = ({"complete", "sound-only", "unsound", "not-certified"}, {"consistent", "unknown", "not-assessed"}, {"inconsistent", "unknown", "not-assessed"})
DIRECTIONS = ("LESS", "OTHER", "MORE")
LOSSES = ("LESS", "REFUSED", "SLOWER")
# What a count's row says (night.py), as the page's word; and what says that nothing is lost. Any other is not known.
SAYS = {"more": "SLOWER", "gain shrank": "SLOWER", "no longer fits": "REFUSED", "not comparable": "LESS"}
LEVEL = ("fits", "fewer", "no more", "more, within its bound", "planted")
CONTROLS = "plain/control"
# What neither part asks: the page names it every time, as a silent gap reads as "all is well".
UNASKED = ("time, where a count is blind: threads that wait for each other, many clients, disk, a cold start, several cores",
           "peak and held memory, size on disk", "the number of requests to other servers", "SHACL, access rules, what a write answers, but for one that is refused",
           "a store on disk, and one that the last release wrote and the head opens", "long runs",
           "the library's entailment questions, a /classification stopped early, /explain beyond the hierarchy stores, logs",
           "a change of .cargo/config.toml by count: it takes its own checkout's for both sides")
MOST = 12  # lines the page shows of one word; the files have them all


def promise(word):
    return 0 if word.startswith("refused") else PROMISE.get(word, 1)


def change(old, new, ordered):
    """None where a user sees no difference, else the worst direction, what differs, and whether it may stand in a group."""
    was, now, words = promise(old["word"]), promise(new["word"]), list(dict.fromkeys([old["word"], new["word"]]))
    found, answered, gone, come = [], min(was, now) > 0, 0, 0
    if len(words) > 1:
        found.append(("LESS" if now < was else "MORE" if now > was else "OTHER", ""))
    if answered:
        a, b = (Counter(map(tuple, x["rows"])) for x in (old, new))
        gone, come = (a - b).total(), (b - a).total()
        if gone or come:
            # Only `sound-only` says that rows may be missing: any other answer is contradicted by a row more.
            found.append(("LESS" if gone > come else "MORE" if not gone and old["word"] == "sound-only" else "OTHER", f"; {gone} rows gone, {come} rows new"))
        elif ordered and old["rows"] != new["rows"]:
            found.append(("OTHER", "; another order"))
        if "size" in old and "size" in new and old["size"] != new["size"]:
            found.append(("LESS" if new["size"] > old["size"] else "MORE", f"; explained by {new['size']} statements for {old['size']}"))
    if found:
        direction = min((d for d, _ in found), key=DIRECTIONS.index)
        word_alone = len(found) == 1 and any(set(words) <= some for some in GROUPED) and len(words) > 1
        return direction, " -> ".join(words) + "".join(what for _, what in found), answered and (word_alone or direction == "MORE" or direction == "OTHER" and come > gone == 0)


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
    why = [f"the planted difference wasn't found: {name}" for name in missed]
    for name in sorted(set(asked) - {CONTROLS}):
        want = known["input"].get(name, {})
        if asked[name] != {k: want.get(k) for k in asked[name]} or counts[name]["with rows"] < want["with_rows"]:
            why.append(f"{name}: known.toml has {want}, asked {asked[name]}, with rows {counts[name]['with rows']}")
    many = {what: sum(c[what] for c in counts.values()) for what in known["limit"]}
    return why + [f"{n} questions {what}" for what, n in many.items() if n > known["limit"][what]]


def told(file):
    """What a part is of, the release and the head by nine letters, and what it says: a list of the word, the question or row, how
    it stands now, what a user sees and, of a counted row, the row. FILE: an answers job's differences.tsv, or a count's JSON (night.py)."""
    text = Path(file).read_text(encoding="utf-8")
    if str(file).endswith(".tsv"):
        lines = [line.split("\t") for line in text.splitlines()]
        of = lines.pop(0)[1:] if lines and lines[0][0] == "of" else ["", ""]
        words = ("MORE" if direction == "MORE" else "REFUSED" if new.startswith("refused") else "LESS" for direction, _, _, _, new, _ in lines)
        return [x[:9] for x in of], [(word if entry == "no entry" else "accepted by known.toml", name, new, f"{what}: {old} -> {new}", None)
                                     for word, (_, name, what, old, new, entry) in zip(words, lines)]
    table, found = json.loads(text), []
    for row in table["rows"] if table["planted"] == "found" else []:  # else nothing was compared
        word = SAYS.get(row["says"]) or ("LESS" if row.get("failed") == ["after"] else "not known" if row["says"] not in LEVEL else
                                         "accepted by its bound in night.toml" if row["says"] != "planted" and row.get("change", 0) > table.get("bound", 0) else
                                         "not known" if row.get("doubt") else "")
        sees = "; ".join(dict.fromkeys([*([f"{100 * row['change']:+.2f} % instructions"] if "change" in row else [row["says"], *row["why"]]), *row.get("doubt", [])]))
        if word:  # how it stands: by what the head answered, as the figures in the sentence differ from job to job
            stands = "; ".join([word, *(why for why in row["why"] if why.startswith("after answered") and word != "SLOWER"), f"{row.get('answered')}" * (row["says"] == "not comparable")])
            found.append((word, row["row"], stands, sees, row))
    return table["pair"].split(" to ") if table["pair"] else ["", ""], found


def rose(row, then, bound):
    """Whether a slower row stands above the line's by more than its bound, both spreads taken off."""
    return (1 + row["change"]) / (1 + then["change"]) - 1 - row["spread"] - then["spread"] > (row["bound"] if row["bound"] > 0 else bound)


def page(report, count, *line):
    """The page (README.md, "One page"). LINE: the line's newest results, files as `told` reads them. Exit: 1 a loss that the line
    doesn't have, with --cut any loss; else 75 where a part has no verdict; else 0."""
    report, table, cut = Path(report), json.loads(Path(count).read_text(encoding="utf-8")), "--cut" in line
    says = report.read_text(encoding="utf-8").splitlines() if report.exists() else []
    mine, found, has, others = report.with_name("differences.tsv"), defaultdict(list), {}, []
    (of, asked), (pair, counted) = told(mine) if mine.exists() else (["", ""], []), told(count)
    for file in (file for file in line if file != "--cut"):
        (release, head), some = told(file)
        same = release != "" and release in (of[0], pair[0])
        of_what = f"{head} against {release}{'' if same else ', another release: it excuses nothing'}" if release else "the file doesn't tell what it is of: it excuses nothing"
        others.append(f"The line's {'count' if str(file).endswith('.json') else 'answers'}: {of_what}")
        has |= {(name, new): row for _, name, new, _, row in some} if same else {}
    for word, name, new, sees, row in asked + counted:
        old = word in LOSSES and (name, new) in has and not (word == "SLOWER" and rose(row, has[name, new], table["bound"]))
        found[old, word].append(f"{name}: {sees}")
    lost = {old: [(word, found[old, word]) for word in LOSSES if found[old, word]] for old in (False, True)}
    print("\n".join([f"{table['pair'] or 'no count'}: does this head lose anything against the last release?", *others]))
    for title, some in (("New with this head", lost[False]), ("The line has it already", lost[True]),
                        ("Fails nobody", [(word, some) for (_, word), some in found.items() if word not in LOSSES])):
        print(f"\n{title}{':' if some else ': nothing'}")
        for word, lines in some:
            print("\n".join([f"{word}: {len(lines)}", *(f"    {x}" for x in lines[:MOST]), *["    ..."] * (len(lines) > MOST)]))
    why = [x for x in says if x.startswith(("NO VERDICT", "ENTRY"))]
    # A report that was cut off, or that says more than its list, must not read as "nothing lost".
    if not why and (not mine.exists() or says[-1:] not in (["DIFFERENT"], ["ALIKE, MORE OR LISTED"]) or says[-1] == "DIFFERENT" and not any(x[0] in LOSSES for x in asked)):
        why = ["NO VERDICT: the answers' report isn't whole"]
    why += [f"NO VERDICT: the count: {table['planted'] or 'it has no figures'}"] * (table["planted"] != "found")
    print("\n".join(["", *(x for x in says if x.startswith(("NOT ASKED", "left out", "answered by neither"))), *(f"NOT ASKED: {crate}: no counted row runs it" for crate in table.get("without", [])),
                     *(f"NOT ASKED: {kind}" for kind in UNASKED), "", *why]))
    print("LESS THAN THE RELEASE" if lost[False] or cut and lost[True] else "" if why else "NOTHING LOST in what was asked")
    return 1 if lost[False] or cut and lost[True] else 75 if why else 0


def main(answers, asked, commit, candidate):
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
    controls = {f"{CONTROLS}/{n}#q": c for n, c in known["control"].items()
                if "planted" in c or commit != candidate and versions[0] in c.get("against", versions)}
    missed = [n for n, c in controls.items() if "planted" in c and n not in differences]
    text_of = lambda path: subprocess.run(["git", "show", f"{commit}:{path}"], capture_output=True, encoding="utf-8").stdout
    left, wrong = unlisted(differences.values(), known.get("entry", []) if commit != candidate else [], {n: c["new"] for n, c in controls.items() if n not in missed}, asked, text_of)
    Path(answers).with_name("differences.tsv").write_text(f"of\t{commit}\t{candidate}\n" + "".join("\t".join(
        [d["direction"], d["id"], d["what"], d["old"], d["new"], "no entry" if d in left else "listed"]) + "\n" for d in differences.values()), encoding="utf-8")
    for d in left:
        groups[DIRECTIONS.index(d["direction"]), d["input"], d["what"], d["group"]].append(d)
    print(f"\n{len(differences)} differences, {len(left)} without an entry")
    lost = [d for d in left if d["direction"] != "MORE"]
    for (direction, name, what, group), some in sorted(groups.items()):
        print(f"{DIRECTIONS[direction]} {name}: {what}: {len(some)}" + f' (a group: number = {len(some)}, checksum = "{checksum(some)}")' * group)
        print("".join(f"    {d['id']}: {d['old']} -> {d['new']}\n" for d in some[:4]), end="")
    why = premises(known, counts, asked, missed)
    print("\n".join([f"ENTRY {w}" for w in wrong] + [f"NO VERDICT: {w}" for w in why]
                    + [f"NOT ASKED: {name}" for name in known["input"] if name not in asked]))
    print("DIFFERENT" if lost or wrong else "" if why else "ALIKE, MORE OR LISTED")
    return 1 if lost or wrong else 75 if why else 0


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    sys.exit(page(*sys.argv[2:]) if sys.argv[1] == "page" else main(*sys.argv[1:]))
