#!/usr/bin/env python3
"""Reads beside individuals without a name, with the rows that are certain (README.md).

    python3 benches/oracle/unnamed/reads.py > crates/nrese-store/tests/fixtures/unnamed-reads.jsonl

A line has an ontology and reads of it. The evaluator doesn't know the store's rule, which variable
stands for a name: it lets individuals without one run through the whole query, and keeps whether a
row, or a value, hangs on what nobody says of them.
"""

import collections
import itertools
import json
import random
import sys

CLASSES, PROPERTIES, NAMES = "ABDF", "pq", "abde"
ONTOLOGIES, READS, LEAST = 110, 13, 15  # LEAST: reads of each shape
SHAPES = """OPTIONAL|MINUS|BIND|GROUP BY|OFFSET|{ SELECT|MINUS { SELECT|OPTIONAL { { SELECT|/
EXISTS { SELECT|!(EXISTS|(EXISTS|COUNT(*) AS|COUNT(DISTINCT|ORDER BY (|ORDER BY COUNT(*)|!((
 && | || |IN (|IF(|COALESCE(|BOUND(|STR(|isLITERAL(|isIRI(""".replace("\n", "|").split("|")

# A value is a name ("a"), an individual without one ("_7"), a string ('"a'), a number, a truth
# value, or UNKNOWN: it hangs on what an individual without a name is. So does whether a row that
# has MAYBE is one.
UNKNOWN, MAYBE = "_?", "maybe"
Term = collections.namedtuple("Term", "text value")  # value(row, facts): None for an error
Pattern = collections.namedtuple("Pattern", "text rows")  # rows(facts)


def made(value):
    return isinstance(value, str) and value.startswith("_")


def verb(p):
    return p if p == "a" else f":{p}"


def ontology(rng):
    """Subclasses, "every C has some p that is a D", and stated facts."""
    few, pairs = rng.random() < 0.6, list(itertools.combinations(CLASSES, 2))
    subclasses = [pair for pair in pairs if rng.random() < 0.25]
    some = [(c, rng.choice(PROPERTIES), d) for c, d in pairs if rng.random() < (0.6 if few else 0.35)]
    facts = {(n, "a", c) for n in NAMES for c in CLASSES if rng.random() < 0.3}
    edges = itertools.product(NAMES, PROPERTIES, NAMES)
    facts |= {edge for edge in edges if rng.random() < (0.04 if few else 0.15)}
    on = "[ a owl:Restriction ; owl:onProperty"
    data = [f":{c} rdfs:subClassOf :{d} ." for c, d in subclasses]
    data += [f":{c} rdfs:subClassOf {on} :{p} ; owl:someValuesFrom :{d} ] ." for c, p, d in some]
    data += [f":{s} {verb(p)} :{o} ." for s, p, o in sorted(facts)]
    return " ".join(data), model(subclasses, some, facts)


def model(subclasses, some, facts):
    """What holds in every model, with an individual without a name wherever a class asks for one
    that no name is known to be."""
    serial = itertools.count(1)
    while True:
        types = [(s, c) for s, p, c in facts if p == "a"]
        above = {(s, "a", d) for s, x in types for c, d in subclasses if c == x} - facts
        has = lambda s, p, d: any(f[:2] == (s, p) and (f[2], "a", d) in facts for f in facts)
        asked = {(s, p, d) for s, x in types for c, p, d in some if c == x and not has(s, p, d)}
        if not above and not asked:
            return facts
        facts = facts | above
        for s, p, d in sorted(asked if not above else ()):
            one = f"_{next(serial)}"
            facts |= {(s, p, one), (one, "a", d)}


# Expressions


def var(v):
    return Term(v, lambda row, _: row.get(v))


def asked(function, v, of):
    """`of` a value; an individual without a name is bound and no literal, and that is all."""

    def value(row, _):
        x, known = row.get(v), {"BOUND": True, "isLITERAL": False}
        if x is None:
            return False if function == "BOUND" else None
        return of(x) if not made(x) else UNKNOWN if x == UNKNOWN else known.get(function, UNKNOWN)

    return Term(f"{function}({v})", value)


def string(x):
    return f'"{str(x).lower()}' if isinstance(x, int) else x if x[0] == '"' else f'"{x}'


def equal(a, b, sign="="):
    def value(row, facts):
        x, y = a.value(row, facts), b.value(row, facts)
        return None if None in (x, y) else UNKNOWN if made(x) or made(y) else (x == y) == (sign == "=")

    return Term(f"{a.text} {sign} {b.text}", value)


def negated(a):
    turned = {True: False, False: True, UNKNOWN: UNKNOWN, None: None}
    return Term(f"!({a.text})", lambda row, facts: turned[a.value(row, facts)])


def sides(sign, terms, text=None):
    """One side can decide beside an error (SPARQL 1.1, 17.2), and so beside what is unknown."""

    def value(row, facts):
        each = [t.value(row, facts) for t in terms]
        if (sign == "||") in each:
            return sign == "||"
        return UNKNOWN if UNKNOWN in each else None if None in each else sign == "&&"

    return Term(text or f"({f' {sign} '.join(t.text for t in terms)})", value)


def among(a, terms):
    text = f"{a.text} IN ({', '.join(t.text for t in terms)})"
    return sides("||", [equal(a, t) for t in terms], text)


def choice(test, a, b):
    def value(row, facts):
        x = test.value(row, facts)
        return x if x in (None, UNKNOWN) else (a if x else b).value(row, facts)

    return Term(f"IF({test.text}, {a.text}, {b.text})", value)


def coalesce(a, b):
    def value(row, facts):
        x = a.value(row, facts)
        return b.value(row, facts) if x is None else x

    return Term(f"COALESCE({a.text}, {b.text})", value)


def exists(p):
    return Term(f"EXISTS {{ {p.text} }}", lambda row, facts: fits(row, p.rows(facts)))


# Patterns


def triples(*each, text=None):
    """`each` triple; a path is its steps, with a `text` of its own."""

    def rows(facts):
        rows = [{}]
        for s, p, o in each:
            found = []
            for row, fact in itertools.product(rows, [f for f in facts if f[1] == p]):
                new, ends = dict(row), [(s, fact[0]), (o, fact[2])]
                same = all(new.setdefault(t, f) == f if t[0] == "?" else t == f for t, f in ends)
                found += [new] if same else []
            rows = found
        return rows

    term = lambda t: t if t[0] == "?" else f":{t}"
    return Pattern(text or " . ".join(f"{term(s)} {verb(p)} {term(o)}" for s, p, o in each), rows)


def together(row, right):
    """`row` with each of `right` it fits. An individual without a name may be any other."""
    out = []
    for b in right:
        differ = [v for v in (row.keys() & b.keys()) - {MAYBE} if row[v] != b[v] or row[v] == UNKNOWN]
        if all(made(row[v]) or made(b[v]) for v in differ):
            out.append({**row, **b, **({MAYBE: True} if differ else {})})
    return out


def fits(row, right):
    each = together({v: x for v, x in row.items() if v != MAYBE}, right)
    return any(MAYBE not in b for b in each) or (UNKNOWN if each else False)


def kept(row, holds):
    return [row] if holds is True else [{**row, MAYBE: True}] if holds == UNKNOWN else []


def join(a, b):
    rows = lambda facts: [new for row in a.rows(facts) for new in together(row, b.rows(facts))]
    return Pattern(f"{{ {a.text} }} {{ {b.text} }}", rows)


def minus(a, b):
    def rows(facts):
        right, turned = b.rows(facts), {True: False, False: True, UNKNOWN: UNKNOWN}
        shares = lambda row: [r for r in right if (row.keys() & r.keys()) - {MAYBE}]
        return [r for row in a.rows(facts) for r in kept(row, turned[fits(row, shares(row))])]

    return Pattern(f"{{ {a.text} }} MINUS {{ {b.text} }}", rows)


def optional(a, b, test=None):
    def rows(facts):
        out, right = [], b.rows(facts)
        for row in a.rows(facts):
            hits = together(row, right)
            hits = [r for h in hits for r in kept(h, test.value(h, facts) if test else True)]
            sure = any(MAYBE not in h or MAYBE in row for h in hits)
            out += hits + ([] if sure else kept(row, UNKNOWN if hits else True))
        return out

    condition = f" FILTER({test.text})" if test else ""
    return Pattern(f"{{ {a.text} }} OPTIONAL {{ {{ {b.text} }}{condition} }}", rows)


def where(test, a):
    rows = lambda facts: [r for row in a.rows(facts) for r in kept(row, test.value(row, facts))]
    return Pattern(f"{{ {a.text} }} FILTER({test.text})", rows)


def bind(v, term, a):
    new = lambda row, x: row if x is None else {**row, v: x}
    rows = lambda facts: [new(row, term.value(row, facts)) for row in a.rows(facts)]
    return Pattern(f"{{ {a.text} }} BIND({term.text} AS {v})", rows)


def grouped(rows, keys):
    groups = collections.defaultdict(list)
    for row in rows:
        groups[tuple(row.get(v) for v in keys)].append(row)
    return groups


def count(what, v, new, keys, a):
    def rows(facts):
        groups, out = grouped(a.rows(facts), keys), []
        for at, group in (groups or ({} if keys else {(): []})).items():
            each = [row[v] for row in group if v in row]
            # How many there are without a name is nowhere said, nor whose group one is in.
            seen = each if "DISTINCT" in what else [x for row in group for x in row.values()]
            unknown = any(map(made, [*seen, *itertools.chain(*groups)]))
            number = len(group) if what == "*" else len(set(each) if "DISTINCT" in what else each)
            row = {k: x for k, x in zip(keys, at) if x is not None}
            row[new] = UNKNOWN if unknown or any(MAYBE in r for r in group) else number
            out += kept(row, not keys or any(MAYBE not in r for r in group) or UNKNOWN)
        return out

    head, tail = " ".join([*keys, f"(COUNT({what}) AS {new})"]), f" GROUP BY {' '.join(keys)}"
    return Pattern(f"SELECT {head} {{ {a.text} }}{tail if keys else ''}", rows)


def select(variables, a, keys=(), order=""):
    def rows(facts):
        rows = a.rows(facts)
        if keys:
            rows = [min(g, key=lambda row: MAYBE in row) for g in grouped(rows, keys).values()]
        return [{v: row[v] for v in [*variables, MAYBE] if v in row} for row in rows]

    tail = (f" GROUP BY {' '.join(keys)}" if keys else "") + (f" ORDER BY {order}" if order else "")
    return Pattern(f"SELECT {' '.join(variables)} {{ {a.text} }}{tail}", rows)


def named(row):
    return MAYBE not in row and not any(map(made, row.values()))


def limited(variables, a, limit, offset, own=False):
    """Distinct rows in order. The query's `own` limit counts answers, which have names."""
    inner = select(variables, a, variables, " ".join(variables))

    def rows(facts):
        each = [row for row in inner.rows(facts) if named(row) or not own]
        if not offset and len(each) <= limit:
            return each
        # Where one without a name stands in the order is nowhere said, so neither what is cut.
        if not all(map(named, each)):
            return [{**row, MAYBE: True} for row in each]
        each.sort(key=lambda row: [(v in row, row.get(v, "")) for v in variables])
        return each[offset : offset + limit]

    return Pattern(f"{inner.text} LIMIT {limit} OFFSET {offset}", rows)


def draw(rng):
    """A query about ?z and one more variable, which may stand for one without a name; what it
    returns."""
    one, v, serial = lambda *choices: rng.choice(choices), "?" + rng.choice("xyh"), itertools.count()
    both, fresh = ["?z", v], lambda: f"?n{next(serial)}"
    member = lambda: ("?z", "a", one(*CLASSES))
    edge, name = ("?z", one(*PROPERTIES), v), lambda: (lambda n: Term(f":{n}", lambda *_: n))(one(*NAMES))
    is_iri, is_literal = lambda x: str(x)[0] in NAMES, lambda x: str(x)[0] not in NAMES

    def test(depth=1):
        a, b = rng.sample(both, 2)
        plain = lambda v: equal(var(v), name(), one("=", "=", "!="))
        halves = sides(one("&&", "&&", "||"), [plain(a), plain(b)])
        leaf = one(plain(a), equal(var(a), var(b), "!="), asked("BOUND", a, lambda _: True))
        leaf = one(leaf, asked("isLITERAL", a, is_literal), asked("isIRI", a, is_iri))
        some = one(among(var(a), [name(), name()]), among(name(), [var(a), var(b)]))
        deep = choice(test(0), plain(a), plain(b)) if depth else leaf
        return one(halves, negated(halves), negated(halves), leaf, negated(leaf), some, deep)

    def term():
        a, b = rng.sample(both, 2)
        text = asked("STR", a, string)
        return one(text, text, coalesce(one(var(a), text), var(b)), choice(test(), var(a), var(b)), test())

    def subquery(p, limits=True):
        what = one("*", v, f"DISTINCT {v}")
        cut = limited(both, p, one(1, 1, 2, 3), one(0, 0, 1)) if limits else select(both, p)
        return one(select(both, p), select(both, p, both), cut, count(what, v, fresh(), ["?z"], p))

    def right(limits=True):
        return one(triples(edge), where(test(), triples(edge)), subquery(triples(edge), limits))

    def wrap(p):
        # An EXISTS puts the row's values in before a LIMIT counts (SPARQL 1.1, 18.6): not done here.
        left, there = one(p, triples(member())), exists(right(limits=False))
        beside = right()  # as a subquery: a filter alone in its group is taken for the OPTIONAL's
        beside = beside if beside.text.startswith("SELECT") else select(both, beside)
        found = where(one(there, negated(there)), left)
        maybe = one(optional(left, beside), optional(left, triples(edge), test()))
        bound, sub = bind(fresh(), term(), p), subquery(p)
        return one(where(test(), p), where(test(), p), bound, bound, minus(left, right()), found, maybe, sub)

    path = triples(edge[:2] + ("?m",), ("?m", "a", "D"), text=f"?z :{edge[1]}/a :D")
    p = one(*[triples(edge)] * 3, triples(edge, (v, "a", one(*CLASSES))), optional(triples(member()), triples(edge)), path)
    for _ in range(one(0, 1, 1, 2, 2, 3)):
        p = wrap(p)
    returned, new = one(["?z"], ["?z"], both), fresh()
    kinds = {
        "plain": lambda: select(returned, p),
        "key": lambda: select(returned, p, both, one("", "COUNT(*)")),
        "order": lambda: select(returned, p, order=f"({term().text})"),
        "limit": lambda: limited(returned, p, one(1, 2, 3), one(0, 0, 1), own=True),
        "count": lambda: count(one("*", "?z", "DISTINCT ?z"), "?z", new, [], p),
    }
    kind = one("plain", "plain", "plain", *kinds)
    return kinds[kind](), [new] if kind == "count" else returned


def main():
    rng, seen = random.Random(2189), collections.Counter()
    sys.stdout.reconfigure(newline="\n")
    # As the test writes a value: a local name, `-` where unbound.
    shown = lambda x: "-" if x is None else str(x).lstrip('"').replace("True", "true").replace("False", "false")
    for _ in range(ONTOLOGIES):
        (data, facts), reads = ontology(rng), {}
        while len(reads) < READS:
            query, returned = draw(rng)
            rows = query.rows(facts)
            certain = {" ".join(shown(row.get(v)) for v in returned) for row in rows if named(row)}
            # A count that hangs on individuals without a name the store counts by names.
            exact = not any(UNKNOWN in row.values() for row in rows)
            if exact or certain:
                reads[query.text] = {"query": query.text, "rows": sorted(certain), "exact": exact}
        seen.update(shape for text in reads for shape in SHAPES if shape in text)
        print(json.dumps({"data": data, "reads": list(reads.values())}, separators=(",", ":")))
    few = {shape: seen[shape] for shape in SHAPES if seen[shape] < LEAST}
    sys.exit(f"fewer than {LEAST} reads of: {few}" if few else 0)


if __name__ == "__main__":
    main()
