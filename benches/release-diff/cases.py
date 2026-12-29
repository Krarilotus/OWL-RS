"""The cases of the release comparison (README.md): cases.py DUMP ALL_RDF ONTOLOGIES OUT [INPUT,INPUT...]

One JSON line a case: {id, settings: {reasoning, graph}, data: [[target, type, text]], asks: [...]}. An id starts with
its input, MODE/SOURCE. A target `update` is an update; `once` has the same data for one load. An ask has an `id` and one of `query` (with `ordered`, or with `direct`: the question a SERVICE
to the server itself wraps) and `get` (a path of the repository, with `field` of its JSON). @HERE@ is the repository.
"""
import hashlib
import json
import random
import re
import sys
import tomllib
import urllib.parse
import xml.etree.ElementTree as ET
from pathlib import Path

RDF, RDFS = "http://www.w3.org/1999/02/22-rdf-syntax-ns#", "http://www.w3.org/2000/01/rdf-schema#"
OWL, XSD = "http://www.w3.org/2002/07/owl#", "http://www.w3.org/2001/XMLSchema#"
TEST, EX = "{http://www.w3.org/2007/OWL/testOntology#}", "http://example.com/"
PREFIXES = {"xsd": XSD, "rdf": RDF, "rdfs": RDFS, "owl": OWL, "": EX}
TURTLE = "".join(f"@prefix {p}: <{iri}> .\n" for p, iri in PREFIXES.items())
SPARQL = "".join(f"PREFIX {p}: <{iri}> " for p, iri in PREFIXES.items())
STORES = ("owl2-dl", "owl2-rl", "owl2-ql")
NT, TTL, XML = "application/n-triples", "text/turtle", "application/rdf+xml"


def query(name, text, **more):
    return {"id": name, "query": text, **more}


# ---- The random queries of the differential tests (NRESE_ORACLE_DUMP, benches/oracle/README.md).
INVERSE = f"<{EX}p1> <{OWL}inverseOf> <{EX}p2> .\n"
SCHEMA = (f"<{EX}p0> <{RDFS}subPropertyOf> <{EX}p1> .\n{INVERSE}"
          f"<{EX}p2> <{RDFS}domain> <{EX}C> .\n<{EX}C> <{RDFS}subClassOf> <{EX}D> .\n")
MORE = {"owl2-rl": SCHEMA + f"<{EX}p3> <{RDF}type> <{OWL}TransitiveProperty> .\n",
        "owl2-ql": SCHEMA + f"<{EX}C> <{RDFS}subClassOf> _:r .\n_:r <{RDF}type> <{OWL}Restriction> .\n"
                            f"_:r <{OWL}onProperty> <{EX}p3> .\n_:r <{OWL}someValuesFrom> <{EX}C> .\n"}


def writes(text):
    """TEXT's statements by writes: some loaded, the rest inserted beside others of the same terms, which go again with some
    of its own, and those come back."""
    lines = text.splitlines(keepends=True)
    others = {f"{a.split(' ', 1)[0]} {b.split(' ', 1)[1]}" for a, b in zip(lines, lines[1:])} - set(lines)
    loaded, rest, back = lines[::2], lines[1::2], lines[::4]
    return [["default", NT, "".join(loaded)]] + [["update", "application/sparql-update", f"{do} DATA {{\n{''.join(some)}}}"] for do, some in (
        ("INSERT", rest + sorted(others)), ("DELETE", back + sorted(others)), ("INSERT", back))]


def dump(root):
    number = lambda p: int(re.sub(r"\D", "", p.stem) or 0)
    for d in sorted(root.glob("*/d*"), key=lambda d: (d.parent.name, number(d))):
        text, name = (d / "data.nq").read_text(encoding="utf-8"), f"{d.parent.name}/{d.name}"
        asks = [query(q.stem, q.read_text(encoding="utf-8"), ordered=q.with_suffix(".ordered").exists())
                for q in sorted(d.glob("q*.rq"), key=number)]
        for source in ("plain/dump", "plain/replayed", "plain/shipped"):
            yield source, name, [["default", NT, text]], asks
        yield "plain/service", name, [["default", NT, text]], [
            query(a["id"], f"SELECT * {{ SERVICE <@HERE@/query> {{ {a['query']} }} }}", direct=a["query"]) for a in asks]
        # Every statement in one named graph, every second one in another too.
        yield "union/dump", name, [["graph=urn:g:1", NT, text], ["graph=urn:g:2", NT, "".join(text.splitlines(keepends=True)[::2])]], asks
        for mode, schema in MORE.items():
            yield f"{mode}/dump", name, [["default", NT, text + schema]], asks
        # An inverse beside literals gives facts no store holds, so writes and a load may differ (docs/limits.md): not in a replay.
        yield "owl2-rl/replayed", name, [["default", NT, text + MORE["owl2-rl"].replace(INVERSE, "")]], asks


# ---- The datatype grid: datatype|a literal's form|a form it doesn't allow, `~` for a space; `xsd:` where no prefix is.
GRID = """owl:real|1| owl:rational|1/2|1/0 rdf:PlainLiteral|a@en|no~tag~mark rdf:XMLLiteral|<a></a>|<a> rdfs:Literal|x|
 decimal|1.5|x integer|1|x nonNegativeInteger|1|-1 nonPositiveInteger|-1|1 positiveInteger|1|0 negativeInteger|-1|0
 long|1|9223372036854775808 int|1|2147483648 short|1|32768 byte|1|128 unsignedLong|1|18446744073709551616
 unsignedInt|1|4294967296 unsignedShort|1|65536 unsignedByte|1|256 double|1.5E0|x float|1.5E0|x string|x|
 normalizedString|x| token|x| language|en|1 Name|x|1 NCName|x|a:b NMTOKEN|x|a~b boolean|true|x hexBinary|0A|0
 base64Binary|AAAA|A anyURI|http://example.com/x| dateTime|2001-01-01T00:00:00|2001-02-29T00:00:00
 dateTimeStamp|2001-01-01T00:00:00Z|2001-01-01T00:00:00 date|2001-01-01|2001-02-29 time|12:00:00|25:00:00
 gYear|2001|01 gYearMonth|2001-01|2001-13 gMonth|--01|--13 gMonthDay|--01-01|--02-30 gDay|---01|---32 duration|P1Y|P
 yearMonthDuration|P1Y|P1D dayTimeDuration|P1D|P1Y QName|a:b|a:b:c NOTATION|a:b|a:b:c ID|x|1 IDREF|x|1 ENTITY|x|1
 IDREFS|x~y|x~1 NMTOKENS|a~b|a,b ENTITIES|x~y|x~1 error||x anySimpleType|x| anyAtomicType|x| datetime|2001-01-01T00:00:00|
 rdf:HTML|<b>x</b>| rdf:JSON|{}| rdf:dirLangString|| rdf:langString|x| :Undefined|x| :Defined|5|"""
TYPES = {(n if ":" in n else f"xsd:{n}"): (good.replace("~", " "), bad.replace("~", " "))
         for n, good, bad in (cell.split("|") for cell in GRID.split())}
WRITTEN = {"owl:real": "^^xsd:integer", "rdfs:Literal": "^^xsd:string", "rdf:langString": "@en", ":Defined": "^^xsd:integer"}
DEFINED = (":Defined a rdfs:Datatype ; owl:equivalentClass [ a rdfs:Datatype ; owl:onDatatype xsd:integer ; "
           "owl:withRestrictions ( [ xsd:minInclusive 1 ] ) ] . ")
# The named type beside a class hierarchy: :p is a :D only through a union, which no OWL 2 RL rule reads.
HIERARCHY = """ :Person a owl:Class ; rdfs:subClassOf :Agent , [ a owl:Class ; owl:unionOf ( :B :C ) ] . :Thing2 a owl:Class .
 :Agent a owl:Class ; rdfs:subClassOf :Thing2 . :B a owl:Class ; rdfs:subClassOf :D . :C a owl:Class ; rdfs:subClassOf :D . :D a owl:Class ."""
IN_HIERARCHY = ("xsd:date", ":Undefined", "rdf:langString", "xsd:anySimpleType", "xsd:integer")
# GET /explain, of :p's classes: one the rules derive, one only the DL engines do, two that don't follow.
EXPLAINED = [{"id": f"explain {name} {how}".strip(), "get": "explain?" + urllib.parse.urlencode(
    {"subj": f"<{EX}p>", "pred": f"<{RDF}type>", "obj": f"<{EX}{name}>"} | ({"justifications": how} if how else {}))}
    for name, how in (("Agent", ""), ("D", ""), ("Agent", "all"), ("D", "one"), ("Other", ""), ("B", ""))]


def grid():
    for iri, (good, bad) in TYPES.items():
        some = f":Person rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :birth ; owl:someValuesFrom {iri} ] . :p a :Person ."
        shapes = {"none": some, "named": f":birth rdfs:range {iri} . :age a owl:DatatypeProperty . :p a :Person ; :age 5 ."}
        if good:
            literal = f'"{good}"' + WRITTEN.get(iri, f"^^{iri}")
            shapes |= {"one": f"{some} :q :birth {literal} .", "range": f":birth rdfs:range {iri} . :p :birth {literal} .",
                       "stated": f":p a :Person ; :birth {literal} ."}
        if bad:
            shapes |= {"one-impossible": f'{some} :q :birth "{bad}"^^{iri} .', "stated-impossible": f':p a :Person ; :birth "{bad}"^^{iri} .'}
        if iri in IN_HIERARCHY:
            shapes["hierarchy"] = shapes["named"] + HIERARCHY
        for shape, body in shapes.items():
            asks = [query("persons", SPARQL + "SELECT ?x { ?x a :Person }"), query("ask-value", SPARQL + "ASK { :p :birth ?d }"),
                    query("values", SPARQL + "SELECT ?x ?d { ?x :birth ?d }")]
            if shape == "hierarchy":
                asks += [query(f"class {c}", SPARQL + f"SELECT ?x {{ ?x a :{c} }}") for c in ("Agent", "Thing2", "D", "B")] + EXPLAINED
            yield f"{iri}/{shape}", TTL, TURTLE + ":birth a owl:DatatypeProperty . " + DEFINED * (iri == ":Defined") + body, asks


# ---- The W3C OWL 2 test cases' ontologies, as published.
MOST_NAMES = 12
# Minutes each, and v1.5.0's server ends or stays silent: no answer to compare with. 906 passes the memory cap that ask.py
# sets, on both releases, and its server then ends on this store or a later one.
NO_ANSWER = {f"WebOnt-description-logic-{n}" for n in (203, 204, 206, 208, 209, 661, 662, 663, 664, 906)}


def names(text):
    """What an RDF/XML text names outside the vocabularies: its elements, each a class or a property, and its classes."""
    try:
        root = ET.fromstring(text)
    except ET.ParseError:
        return []
    base = root.get("{http://www.w3.org/XML/1998/namespace}base", "http://www.w3.org/2007/OWL/test-base/")
    found = {e.tag.strip("{").replace("}", "") for e in root.iter()}
    for e in root.iter(f"{{{OWL}}}Class"):
        if name := e.get(f"{{{RDF}}}about") or "#" * (f"{{{RDF}}}ID" in e.attrib) + e.get(f"{{{RDF}}}ID", ""):
            found.add(urllib.parse.urljoin(base, name))
    return sorted(n for n in found if not n.startswith((RDF, RDFS, OWL, XSD)))[:MOST_NAMES]


def w3c(path):
    tests = {}
    for e in ET.parse(path).getroot():
        tests[e.findtext(TEST + "identifier")] = e.findtext(TEST + "rdfXmlPremiseOntology") or e.findtext(TEST + "rdfXmlInputOntology")
    for name in sorted(n for n, text in tests.items() if n and text and n not in NO_ANSWER):
        # The server's reader takes an entity in double quotes only.
        text = re.sub(r"<!ENTITY[^>]*>", lambda m: m[0] if '"' in m[0] else m[0].replace("'", '"'), tests[name])
        asks = [query("everything", "SELECT * { ?s ?p ?o }")]
        for n in names(text):
            asks += [query(f"class {n}", f"SELECT ?x {{ ?x a <{n}> }}"), query(f"property {n}", f"SELECT ?x ?y {{ ?x <{n}> ?y }}")]
        yield name, XML, text, asks


# ---- The random ontologies ontologies.rs wrote, each with two to four random patterns over its names.
def ontologies(path):
    texts = path.read_text(encoding="utf-8").split("# ")[1:]
    if len(texts) != 300:
        raise SystemExit(f"{len(texts)} random ontologies, not 300")
    for seed, text in (t.split("\n", 1) for t in texts):
        draw, named = random.Random(int(seed)), lambda kind: sorted(set(re.findall(rf"<[^>]*#{kind}\d+>", text)))
        classes, properties, individuals = map(named, "Cpa")
        asks = []
        for i in range(draw.randrange(2, 5)):
            nodes, atoms = [draw.choice(individuals) if individuals and draw.random() < 0.5 else "?x"], []
            for k in range(draw.randrange(1, 4)):
                at = draw.choice(nodes)
                if draw.random() < 0.5 or not properties:
                    atoms.append(f"{at} a {draw.choice(classes)}")
                else:
                    nodes.append(f"?y{k}")
                    atoms.append(" ".join(draw.choice([(at, draw.choice(properties), nodes[-1]), (nodes[-1], draw.choice(properties), at)])))
            asks.append(query(f"q{i}", f"{'SELECT ?x' if nodes[0] == '?x' else 'ASK'} {{ {' . '.join(atoms)} }}"))
        yield seed, NT, text, asks


def state(mode):
    return {"id": "consistency", "get": "info", "field": "dl.consistency" if mode == "owl2-dl" else "consistency"}


def number(release):
    return [int(n) for n in re.findall(r"\d+", release)]


def every(dumped, all_rdf, written, only, release):
    known = tomllib.loads(Path(__file__).with_name("known.toml").read_text(encoding="utf-8"))
    for name, c in known["control"].items():
        planted = {"planted": SPARQL + c["planted"]} if "planted" in c else {}
        yield "plain/control", name, [["default", TTL, TURTLE + c["data"]]], [query("q", SPARQL + c["query"], ordered="ORDER BY" in c["query"], **planted)]
    for name, w in known["witness"].items():  # their texts bring their own prefixes beside these
        since = w.get("since", "")
        if since and number(release) < number(since):
            continue  # it had the fault: nothing to hold a candidate against
        w = {k: re.sub(r"@(\d+)\*(.*?)@", lambda m: m[2] * int(m[1]), v) if isinstance(v, str) else v for k, v in w.items()}
        asks = [{"id": "write", "update": SPARQL + w["write"]}] if "write" in w else []
        asks += [query("q", SPARQL + w["query"])] if "query" in w else []
        for nth in [f" {n + 1}" for n in range(w["times"])] if "times" in w else [""]:
            yield f"{w['mode']}/witness{since and '-since-' + since}", name + nth, [["default", TTL, TURTLE + w["data"]]], asks + [state(w["mode"])] * w.get("consistency", False)
    yield from dump(dumped)
    for source, stores in (("grid", grid()), ("w3c", w3c(all_rdf)), ("random", ontologies(written))):
        if only != "all" and f"/{source}" not in only:
            continue  # its files needn't be there
        for name, kind, text, asks in stores:
            for mode in STORES:
                more = [state(mode)] + [{"id": tree, "get": tree} for tree in ("classification", "realisation") * (mode == "owl2-dl")]
                yield f"{mode}/{source}", name, [["default", kind, text]], asks + more


def main(dumped, all_rdf, written, out, only="all", release=""):
    asked, cases = {}, []
    for source, name, data, asks in every(Path(dumped), Path(all_rdf), Path(written), only, release):
        if only == "all" or source in ["plain/control", *only.split(",")]:
            mode = source.split("/")[0]
            settings = {"reasoning": mode if mode in STORES else "disabled", "graph": "union" if mode == "union" else "default"}
            if source.endswith("/shipped"):
                settings["shipped"] = True
            replay = {"once": data, "data": writes(data[0][2])} if source.endswith("/replayed") else {"data": data}
            line = json.dumps({"id": f"{source}/{name}", "settings": settings, **replay, "asks": asks}) + "\n"
            cases.append((json.dumps(settings), line))
            count, texts = asked.get(source, (0, ""))
            asked[source] = count + len(asks) + 1, texts + hashlib.sha256(line.encode()).hexdigest()  # 1: are the data taken
    # One server for each settings: its cases stand together.
    Path(out, "cases.jsonl").write_text("".join(line for _, line in sorted(cases, key=lambda c: c[0])), encoding="utf-8", newline="\n")
    Path(out, "asked.json").write_text(json.dumps(
        {source: {"questions": n, "checksum": hashlib.sha256(texts.encode()).hexdigest()[:16]} for source, (n, texts) in asked.items()}))


if __name__ == "__main__":
    main(*sys.argv[1:])
