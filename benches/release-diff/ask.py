"""Asks the last release and the candidate every case, each on two servers: ask.py CASES LAST CANDIDATE WORK OUT

OUT, gzipped JSON lines: first the versions, then a line a question with the four answers, or `same` where they are
alike to the letter. An answer: `word` (how good the server says it is, or how it failed), `rows` in their order and,
of an explanation, `size`: the statements its smallest one names.
"""
import concurrent.futures
import gzip
import http.client
import itertools
import json
import os
import re
import socket
import subprocess
import sys
import time
from pathlib import Path

ARMS = ("last", "last again", "candidate", "candidate again")
QUERY_LIMIT_S, WAIT_S, MOST_STARTS = 60, 90, 20


class Server:
    """One server of one release. Every case gets a repository of its own; after an end the server starts anew."""

    def __init__(self, arm, binary, work, settings):
        self.arm, self.binary, self.settings, self.starts, self.made = arm, binary, settings, 0, 0
        self.work = Path(work, arm.replace(" ", "-"))
        self.work.mkdir(parents=True)
        self.start()

    def start(self):
        self.starts += 1
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        config = self.work / "server.toml"
        config.write_text(f'[server]\nbind_address = "127.0.0.1:{self.port}"\n[store]\nmode = "in-memory"\n'
                          f'default_graph = "{self.settings["graph"]}"\n[reasoner]\nmode = "{self.settings["reasoning"]}"\n'
                          f'[budgets]\nquery_timeout = "{QUERY_LIMIT_S}s"\nquery_memory = "1GiB"\ntotal_query_memory = "1GiB"\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith("NRESE_")}
        env |= {"NRESE_FEDERATION_ALLOW": f"http://127.0.0.1:{self.port}/", "RUST_LOG": "warn", "NO_COLOR": "1"}
        with open(self.work / "server.log", "ab") as log:
            self.process = subprocess.Popen(["prlimit", f"--data={3 << 30}", self.binary, "--config", config], cwd=self.work, env=env,
                                            stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        until = time.monotonic() + 60
        while self.starts <= MOST_STARTS and self.process.poll() is None and time.monotonic() < until:
            if self.send("GET", "/readyz")[0] == 200:
                return
            time.sleep(0.05)
        raise RuntimeError(f"{self.arm} doesn't get ready, or ended {MOST_STARTS} times")

    def send(self, method, path, body="", headers={}):
        """Status, headers and body; in place of a status the word for no answer."""
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=WAIT_S)
        try:
            connection.request(method, path, body.encode(), headers)
            response = connection.getresponse()
            return response.status, response.headers, response.read()
        except TimeoutError:
            return "no answer in time", {}, b""
        except (OSError, http.client.HTTPException):
            time.sleep(0.5)  # an ending process closes its connections first
            return "the connection was lost" if self.process.poll() is None else "the server ended", {}, b""
        finally:
            connection.close()

    def load(self, case):
        self.made += 1
        self.api = f"/api/v1/repositories/r{self.made}"
        made = self.send("PUT", self.api, json.dumps({"reasoning": case["settings"]["reasoning"]}), {"Content-Type": "application/json"})
        if made[0] != 201:
            raise RuntimeError(f"{self.arm} makes no repository: {made}")
        for target, kind, text in case["data"]:
            base = {"Content-Location": "http://www.w3.org/2007/OWL/test-base/"} if "xml" in kind else {}
            status, _, body = self.send("POST", f"{self.api}/data?{target}", text, {"Content-Type": kind, **base})
            if status not in (200, 201, 204):
                return failed(status, body)
        return {"word": "accepted", "rows": []}

    def ask(self, ask, text):
        if text:
            status, headers, body = self.send("POST", f"{self.api}/query", text.replace("@HERE@", f"http://127.0.0.1:{self.port}{self.api}"), {
                "Content-Type": "application/sparql-query", "Accept": "application/sparql-results+json"})
        else:
            status, headers, body = self.send("GET", f"{self.api}/{ask['get']}")
        if status == 404 and ask.get("get", "").startswith("explain"):
            return {"word": "does not hold", "rows": []}
        if status != 200:
            return failed(status, body)
        return read(ask, headers.get("NRESE-Completeness", "no word").split(";")[0].strip(), json.loads(body))

    def tell(self, case):
        """This server's answers to a case, by question."""
        told = {"load": self.load(case)}
        for ask in case["asks"] if told["load"]["word"] == "accepted" else []:
            if self.process.poll() is not None:
                self.start()
                self.load(case)
            planted = ask.get("planted") if self.arm.startswith("candidate") else None
            told[ask["id"]] = answer = self.ask(ask, planted or ask.get("query"))
            if "direct" in ask and not answer["word"].startswith(("refused", "the ", "no answer")):
                alike = sorted(map(repr, answer["rows"])) == sorted(map(repr, self.ask(ask, ask["direct"])["rows"]))
                answer["word"] = "as asked directly" if alike else "not as asked directly"
        if self.process.poll() is not None:
            self.start()
        self.send("DELETE", self.api)
        return told


def failed(status, body):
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
        return {"word": "explained", "rows": [], "size": min(len({json.dumps(s, sort_keys=True) for s in one}) for one in sets)}
    return {"word": word, "rows": [[a, "subClassOf", b] for a, b in answer.get("subsumptions") or []]
            + [[a, "unsatisfiable"] for a in answer.get("unsatisfiable") or []]
            + [[a, "a", b] for a, types in (answer.get("types") or {}).items() for b in types]}


def cell(term):
    if term is None or term["type"] in ("bnode", "uri"):  # a blank node's name says nothing, so it isn't compared
        return term and (f"<{term['value']}>" if term["type"] == "uri" else "a blank node")
    return json.dumps({k: v for k, v in sorted(term.items()) if k != "type"}, ensure_ascii=False)


def rows(answer):
    """The rows, columns by name; ASK's yes is one row."""
    if "boolean" in answer:
        return [["yes"]] if answer["boolean"] else []
    return [[cell(row.get(v)) for v in sorted(answer["head"].get("vars", []))] for row in answer["results"]["bindings"]]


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
                    write({"versions": [json.loads(s.send("GET", "/version")[2])["version"] for s in servers[::2]]})
                for case in some:
                    told = list(pool.map(lambda s: s.tell(case), servers))
                    for ask in [{"id": "load"}, *case["asks"]]:
                        first, *others = answers = [t.get(ask["id"]) for t in told]
                        alike = first is not None and all(a == first for a in others)
                        write({"id": f"{case['id']}#{ask['id']}", "ordered": ask.get("ordered", False)}
                              | ({"same": first["word"], "n": len(first["rows"])} if alike else {"answers": answers}))
            finally:
                for server in servers:
                    server.process.kill()
                    server.process.wait()
            print(f"{settings}: done after {time.monotonic() - began:.0f} s; starts {[s.starts for s in servers]}", flush=True)


if __name__ == "__main__":
    main(*sys.argv[1:])
