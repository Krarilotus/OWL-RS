"""Asks the last release and the candidate every case, each on two servers: ask.py CASES LAST CANDIDATE WORK OUT

OUT, gzipped JSON lines: first the versions, then a line a question with the four answers, or `same` where they are
alike to the letter. An answer: `word` (how good the server says it is, or how it failed), `rows` in their order and,
of an explanation, `size`: the statements its smallest one names, with a row for each explanation.
"""
import concurrent.futures
import gzip
import http.client
import itertools
import json
import re
import sys
import time
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path += [str(ROOT / "scripts/verify"), str(ROOT / "benches/suite")]
from verifykit import server  # noqa: E402

ARMS = ("last", "last again", "candidate", "candidate again")
WAIT_S, MOST_ENDS, ENDED, LATE = 90, 20, "the server ended", "no answer in time"
ENDS = Counter()  # by arm, over the whole run: ends, and waits in vain


class Server(server.Server):
    """One server of one release. Every case gets a repository of its own; after an end the server starts anew."""

    def __init__(self, arm, binary, work, settings):
        ours = {} if settings.get("shipped") else {"store.default_graph": settings["graph"], "federation.allow": "*",
                                                   "budgets.query_timeout": "60s", "budgets.query_memory": "1GiB", "budgets.total_query_memory": "1GiB"}
        super().__init__(["prlimit", f"--data={3 << 30}", binary], {"store.mode": "in-memory", "reasoner.mode": settings["reasoning"], **ours}, {"RUST_LOG": "warn", "NO_COLOR": "1"}, work / f"{arm}.log", start_timeout=60, scratch=work)
        self.arm, self.made = arm, 0
        self.launch()

    def launch(self):
        """Starts it. A candidate that can't start or ended too often stays away, and its answers say so."""
        try:
            if ENDS[self.arm] < MOST_ENDS:
                self.start()
            elif self.arm.startswith("last"):
                raise server.LaunchError(f"{self.arm} ended or hung {MOST_ENDS} times")
        except server.LaunchError as error:
            if self.arm.startswith("last"):
                raise
            print(f"{self.arm}: {error}", flush=True)
            ENDS[self.arm] = MOST_ENDS

    def exited(self):
        return super().exited() if self.process else "never started"

    def revived(self, case, told):
        """Whether the server had ended, and so on its last answer, whatever that said; it runs again then."""
        if self.exited() is None:
            return False
        if ENDS[self.arm] < MOST_ENDS:  # a code below 0 is the signal that ended it
            print(f"{self.arm} ended with {self.exited()} at {case['id']}#{[*told][-1]}; its log ends:\n{self.tail()}", flush=True)
        ENDS[self.arm] += 1
        told[[*told][-1]] = failed(ENDED)
        self.launch()
        return True

    def send(self, method, path, body="", headers={}):
        """Status, headers and body; in place of a status the word for no answer."""
        if self.exited() is not None:
            return ENDED, {}, b""
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=WAIT_S)
        try:
            connection.request(method, path, body.encode(), headers)
            response = connection.getresponse()
            return response.status, response.headers, response.read()
        except TimeoutError:
            ENDS[self.arm] += 1
            if ENDS[self.arm] >= MOST_ENDS:
                self.stop()
            return LATE, {}, b""
        except (OSError, http.client.HTTPException):
            until = time.monotonic() + 10  # an ending process closes its connections first
            while self.exited() is None and time.monotonic() < until:
                time.sleep(0.1)
            return "the connection was lost" if self.exited() is None else ENDED, {}, b""
        finally:
            connection.close()

    def load(self, case):
        """The case's data in a repository of its own; `once`, where it has it, in another one first: `beside`."""
        self.beside = None
        if "once" in case:
            self.load({"settings": case["settings"], "data": case["once"]})
            beside = self.api
        self.made += 1
        self.api = f"/api/v1/repositories/r{self.made}"
        status, _, body = self.send("PUT", self.api, json.dumps({"reasoning": case["settings"]["reasoning"]}), {"Content-Type": "application/json"})
        for target, kind, text in case["data"] if status == 201 else []:
            base = {"Content-Location": "http://www.w3.org/2007/OWL/test-base/"} if "xml" in kind else {}
            status, _, body = self.send("POST", f"{self.api}/{'update' if target == 'update' else f'data?{target}'}", text, {"Content-Type": kind, **base})
            if status not in (200, 201, 204):
                break
        if "once" in case:
            self.beside = beside
        return {"word": "accepted", "rows": []} if status in (200, 201, 204) else failed(status, body)

    def ask(self, ask, text):
        if "update" in ask:
            status, _, body = self.send("POST", f"{self.api}/update", text, {"Content-Type": "application/sparql-update"})
            return {"word": "accepted", "rows": []} if status in (200, 201, 204) else failed(status, body)
        if text:
            status, headers, body = self.send("POST", f"{self.api}/query", text.replace("@HERE@", f"{self.base}{self.api}"), {
                "Content-Type": "application/sparql-query", "Accept": "application/sparql-results+json"})
        else:
            status, headers, body = self.send("GET", f"{self.api}/{ask['get']}")
        if status == 404 and ask.get("get", "").startswith("explain"):
            return {"word": "does not hold", "rows": []}
        if status != 200:
            return failed(status, body)
        try:
            return read(ask, headers.get("NRESE-Completeness", "no word").split(";")[0].strip(), json.loads(body))
        except (AttributeError, KeyError, TypeError, ValueError):
            return failed("unreadable")

    def tell(self, case):
        """This server's answers to a case, by question."""
        told = {"load": self.load(case)}
        taken = self.load(case) if self.revived(case, told) else told["load"]  # it may have ended on the case before
        for ask in case["asks"] if taken["word"] == "accepted" else []:
            if self.revived(case, told) and (again := self.load(case))["word"] != "accepted":
                told[ask["id"]] = again
                break
            planted = ask.get("planted") if self.arm.startswith("candidate") else None
            told[ask["id"]] = answer = self.ask(ask, planted or ask.get("query") or ask.get("update"))
            here, held = self.api, [(self.api, ask["direct"], "not as asked directly")] if "direct" in ask else []
            for api, text, apart in held + ([(self.beside, ask["query"], "not as loaded at once")] if self.beside else []):
                if answer["word"].startswith(("refused", "the ", "no answer", "unreadable")):
                    break
                self.api = api
                other, self.api = self.ask(ask, text), here
                if other["word"] == LATE:  # nothing to hold it against: asked again as any late one is
                    told[ask["id"]] = answer = other
                elif sorted(map(repr, other["rows"])) != sorted(map(repr, answer["rows"])) or api != here and other["word"] != answer["word"]:
                    answer["word"] = apart
        for api in filter(None, (self.api, self.beside)):
            self.send("DELETE", api)
        self.revived(case, told)
        return told

    def tell_late(self, case, told, others):
        """`told` with what was late here, and not on every server, asked once more: a busy host isn't a loss."""
        late = [i for i, a in told.items() if a["word"] == LATE and any(o.get(i) != a for o in others)]
        if "load" in late or late and any("update" in a for a in case["asks"]):  # a write is a part of what comes after it
            if "load" not in late:
                print(f"left out, {self.arm}'s first try of a case with a write, as an answer was late: {case['id']}", flush=True)
            return self.tell(case)
        again = self.tell({**case, "asks": [a for a in case["asks"] if a["id"] in late]}) if late else {}
        return told | {i: a for i, a in again.items() if i in late or a["word"] == ENDED}


def failed(status, body=b""):
    status = LATE if status == 408 else status
    kind = re.search(rb'"type":\s*"[^"]*/([^"/]+)"', body)
    return {"word": status if isinstance(status, str) else f"refused {status} {kind[1].decode() if kind else ''}".strip(), "rows": []}


def read(ask, word, answer):
    """What a 200 says: one form for query results, the store's state, its class tree and an explanation."""
    if "query" in ask:
        return {"word": word, "rows": rows(answer)}
    if "field" in ask:
        for key in ask["field"].split("."):
            answer = (answer or {}).get(key)
        return {"word": str(answer), "rows": []}
    if ask["get"].startswith("explain"):
        axioms = (answer.get("owl2_dl") or {}).get("axioms")
        sets = [axioms] if axioms else answer.get("justifications") or [[s for s in answer.get("steps") or [] if s.get("origin") == "asserted"]]
        if not all(sets):
            raise ValueError("an explanation that names nothing")
        size = min(len({json.dumps(s, sort_keys=True) for s in one}) for one in sets)
        return {"word": "explained" if word == "no word" else word, "rows": [["an explanation"]] * len(sets), "size": size}
    return {"word": word, "rows": [[a, "subClassOf", b] for a, b in answer.get("subsumptions") or []]
            + [[a, member] for member in ("unsatisfiable", "equivalent_to_thing") for a in answer.get(member) or []]
            + [[a, "a", b] for a, types in (answer.get("types") or {}).items() for b in types]}


def cell(term, seen):
    """A blank node's name says nothing, so it is its number in the row: which cells hold the same one."""
    if term is None or term["type"] == "uri":
        return term and f"<{term['value']}>"
    if term["type"] == "bnode":
        return f"_:{seen.setdefault(term['value'], len(seen))}"
    return json.dumps({k: v for k, v in sorted(term.items()) if k != "type"}, ensure_ascii=False)


def rows(answer):
    """The rows, columns by name; ASK's yes is one row."""
    if "boolean" in answer:
        return [["yes"]] if answer["boolean"] else []
    return [[cell(row.get(v), seen) for v in sorted(answer["head"].get("vars", []))] for row in answer["results"]["bindings"] for seen in [{}]]


def main(cases, last, candidate, work, out):
    began = time.monotonic()
    with open(cases, encoding="utf-8") as lines, gzip.open(out, "wt", encoding="utf-8") as file, \
            concurrent.futures.ThreadPoolExecutor(len(ARMS)) as pool:
        write = lambda record: file.write(json.dumps(record) + "\n")
        for n, (settings, some) in enumerate(itertools.groupby(map(json.loads, lines), key=lambda c: c["settings"])):
            servers = []
            try:
                for arm in ARMS:
                    servers.append(Server(arm, candidate if "candidate" in arm else last, Path(work, str(n)), settings))
                if n == 0:
                    write({"versions": [json.loads(s.send("GET", "/version")[2] or "{}").get("version", "not told") for s in servers[::2]]})
                for case in some:
                    told = list(pool.map(lambda s: s.tell(case), servers))
                    told = list(pool.map(lambda s, t: s.tell_late(case, t, told), servers, told))
                    for ask in [{"id": "load"}, *case["asks"]]:
                        first, *others = answers = [t.get(ask["id"]) for t in told]
                        alike = first is not None and all(a == first for a in others)
                        write({"id": f"{case['id']}#{ask['id']}", "ordered": ask.get("ordered", False)}
                              | ({"same": first["word"], "n": len(first["rows"])} if alike else {"answers": answers}))
            finally:
                for s in servers:
                    s.stop()
            print(f"{settings}: done after {time.monotonic() - began:.0f} s; starts {[len(s.attempts) for s in servers]}", flush=True)


if __name__ == "__main__":
    main(*sys.argv[1:])
