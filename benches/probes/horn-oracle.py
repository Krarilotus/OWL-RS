#!/usr/bin/env python3
"""How many subsumptions the Horn classification cases must find, worked out from their data without a reasoner
(`perf_lab generate horn`): what `horn-classify` and `classify-store-horn` pin (benches/cases/core.toml).

    horn-oracle.py DATA.nt [CLOSURE.tsv]        CLOSURE.tsv: a classifier's own (`--out`), compared pair by pair

The generator writes three kinds of axiom and nothing else: A in B; A in some r.B; A in all rInv.B, rInv the inverse
of r. The only step beyond the told classes: an A has an r to some C, and a class above C is in all rInv.B, so the A
is in B. An r-successor is only ever told to be a C, so what holds of it doesn't depend on whose successor it is.
"""
import sys

SUB = "<http://www.w3.org/2000/01/rdf-schema#subClassOf>"
OWL = "<http://www.w3.org/2002/07/owl#"
EX = "<http://example.org/fast/"


def subsumptions(path: str) -> set[tuple[str, str]]:
    told, blank, classes = [], {}, set()
    with open(path, encoding="utf-8") as lines:
        for line in lines:
            s, p, o = line.rstrip(" .\n").split(" ", 2)
            if s.startswith("_:"):
                blank.setdefault(s, {})[p] = o
            elif p == SUB:
                told.append((s, o))
            elif o == f"{OWL}Class>":
                classes.add(s)
    above, some, every = {c: {c} for c in classes}, {}, {}
    for a, b in told:
        if not b.startswith("_:"):
            above[a].add(b)
        elif blank[b][f"{OWL}onProperty>"] == f"{EX}r>":
            some.setdefault(a, set()).add(blank[b][f"{OWL}someValuesFrom>"])
        elif blank[b][f"{OWL}onProperty>"] == f"{EX}rInv>":
            every.setdefault(a, set()).add(blank[b][f"{OWL}allValuesFrom>"])
        else:
            sys.exit(f"an axiom of another kind: {blank[b]}")
    grown = True
    while grown:
        grown = False
        for mine in above.values():
            new = set().union(*(above[b] for b in mine))
            new |= {b for a in mine for c in some.get(a, ()) for d in above[c] for b in every.get(d, ())}
            if not new <= mine:
                mine |= new
                grown = True
    return {(a, b) for a, bs in above.items() for b in bs if a != b}


if __name__ == "__main__":
    found = subsumptions(sys.argv[1])
    print(f"{len(found)} subsumptions")
    if len(sys.argv) > 2:
        with open(sys.argv[2], encoding="utf-8") as lines:
            theirs = {tuple(f"<{name.strip('<>')}>" for name in line.rstrip("\n").split("\t")) for line in lines}
        print(f"in both {len(found & theirs)}, only here {len(found - theirs)}, only there {len(theirs - found)}")
        sys.exit(found != theirs)
