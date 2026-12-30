"""The endpoint's classification as a case (fast.py `endpoint-classify`): GET /dataset/classification
timed alone, its answer in one form for every side's server, and an answer the server didn't give
(refused, incomplete, undecided, not 200) failing as not answered, never as wrong and never as a pass.

    python -m unittest discover benches/suite/tests
"""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "benches/suite"))
sys.path.insert(0, str(ROOT / "benches/fast"))

import compete  # noqa: E402
import fast  # noqa: E402
import release_gate as rg  # noqa: E402

READS = ("benches/datasets.toml", "benches/fast/compete.py", "benches/fast/fast.py",
         "benches/fast/release_gate.py", "benches/hosts.toml", "benches/reasoning/dl/canonical.py",
         "benches/suite/suitekit/*")

E = "http://example.org/"
THING, NOTHING = "http://www.w3.org/2002/07/owl#Thing", "http://www.w3.org/2002/07/owl#Nothing"
CASE = dict(name="ep", data="none", metric="whole_ms", cap_gb=2, tool="endpoint-classify", phases=["request"],
            check={"taxonomy_equal": "true"}, reference="/fast/ref/ep.tax")
# The reference by hand in the DL kit's format (canonical.py): A below B, B below owl:Thing.
REFERENCE = "\n".join(sorted([f"= {THING} {THING}", f"= {NOTHING} {NOTHING}", f"= {E}A {E}A", f"= {E}B {E}B",
                              f"< {E}A {E}B", f"< {E}B {THING}"])) + "\n"
# engine-v2's answer to el-classify-irregular under `dl.outside_profile = dl-part`, in its fields.
REFUSED = {"engine": "tableau", "complete": False,
           "incomplete": ["axioms left out: a role automaton the engine could not build"],
           "consistent": None, "subsumptions": [[f"{E}A", f"{E}B"]], "unsatisfiable": [], "equivalent_to_thing": []}


def measured(answer, http: int = 200, seconds: str = "0.250", runs: list | None = None, expect: dict | None = None, **case) -> dict:
    """The case measured with the server replaced: per process (`runs`: answer, HTTP status, exit,
    anon + kernel peak) the request line curl prints and the answer it saved."""
    runs = runs or [(answer, http, 0, 1000)]
    with tempfile.TemporaryDirectory() as temporary:
        scratch = Path(temporary)
        calls = iter(runs)

        def run(name, _cap, _command, **_):
            body, status, code, peak = next(calls)
            (scratch / f"{name}.json").write_text(json.dumps(body), encoding="utf-8")
            line = "" if status is None else f"fast-endpoint-load 204 1.500\nfast-endpoint-request {status} {seconds}\n"
            return code, "", f"{line}fast-anon-kernel-peak {peak}\n", 9.0

        with patch.object(fast, "SCRATCH", scratch), patch.object(fast, "container", side_effect=run), \
                patch.object(fast, "seed_from_inputs", return_value=True), \
                patch.object(fast, "files", return_value=subprocess.CompletedProcess([], 0, REFERENCE, "")):
            return fast.measure({**CASE, **case, "processes": len(runs)}, "contract", 1, expect or {}, {}, "none")


def side(record: dict) -> dict:
    return rg.evidence([{"n": 1, "report": {"records": [record]}}], record["case"])


class NotAnswered(unittest.TestCase):
    def test_an_answer_marked_incomplete_is_not_answered_with_status_200(self):
        # Spec: engine-v2's sound-only answer, status 200, is refused.
        record = measured(REFUSED)
        self.assertEqual(record["status"], fast.NOT_ANSWERED)
        self.assertEqual([c["ok"] for c in record["checks"]], [None])
        self.assertEqual(fast.not_as_expected([record]), [record])
        self.assertEqual(rg.state(side(record)), "failed")
        self.assertNotIn("wrong", rg.why_not(side(record), "main"))

    def test_main_s_skipped_axioms_a_server_error_and_an_undecided_answer_are_not_answered(self):
        # Spec: main marks what its EL classifier left out as `skipped`; not 200 and `consistent`
        # null say no answer either.
        complete = {"subsumptions": [[f"{E}A", f"{E}B"]], "unsatisfiable": []}
        for answer, http in (({**complete, "skipped": {"ObjectHasSelf": 1}}, 200), (complete, 500),
                             ({**complete, "consistent": None}, 200)):
            with self.subTest(http=http, answer=answer):
                self.assertEqual(measured(answer, http)["status"], fast.NOT_ANSWERED)

    def test_a_failed_request_or_a_payload_that_is_no_answer_is_never_called_wrong(self):
        # Spec: curl's own failure (a timeout: exit 28, HTTP 000; a partial transfer
        # after a 200: exit 18), the case's limit (exit 124) and readable JSON that is no
        # classification ({} or null) give no answer to judge.
        good = {"subsumptions": [[f"{E}A", f"{E}B"]]}
        for runs, status in (([(good, "000", 28, 1)], fast.NOT_ANSWERED), ([(good, 200, 18, 1)], fast.NOT_ANSWERED),
                             ([(good, None, 124, 1)], "timeout"),
                             ([({}, 200, 0, 1)], fast.NOT_ANSWERED), ([(None, 200, 0, 1)], fast.NOT_ANSWERED)):
            with self.subTest(runs=runs):
                record = measured(None, runs=runs)
                self.assertEqual(record["status"], status)
                self.assertEqual([c["ok"] for c in record["checks"]], [None])
                self.assertEqual(rg.state(side(record)), "failed")
                self.assertNotIn("wrong", rg.why_not(side(record), "main"))


class Answered(unittest.TestCase):
    def test_the_series_is_the_request_and_the_answer_is_judged_against_the_reference(self):
        # Spec (point 1): the time is curl's time of the request (250 ms), not the scope's 9 s.
        record = measured({"subsumptions": [[f"{E}A", f"{E}B"]], "unsatisfiable": [], "skipped": {}})
        self.assertEqual(record["status"], "ok", record["notes"])
        self.assertEqual(record["observations"][0]["samples"], {"request": [250.0]})
        self.assertEqual(record["result"]["taxonomy_equal"], "true")
        # B below A instead: a wrong answer, judged so.
        self.assertEqual(measured({"subsumptions": [[f"{E}B", f"{E}A"]], "complete": True})["status"], "wrong")

    def test_the_record_says_which_engine_classified(self):
        # Spec: a case's route can name the engine; the taxonomy is the same whichever answered.
        answer = {"subsumptions": [[f"{E}A", f"{E}B"]], "engine": "context-core"}
        self.assertEqual(measured(answer)["result"]["engine"], "context-core")

    def test_every_process_is_judged(self):
        # Spec: a wrong first answer isn't hidden by a right last one.
        right, wrong = {"subsumptions": [[f"{E}A", f"{E}B"]]}, {"subsumptions": [[f"{E}B", f"{E}A"]]}
        record = measured(None, runs=[(wrong, 200, 0, 1), (right, 200, 0, 1)])
        self.assertEqual(record["status"], "wrong")
        self.assertEqual(rg.state(side(record)), "failed")

    def test_every_process_keeps_its_peak_and_its_request(self):
        # Spec: each process's peak reaches the gate, the larger first one included;
        # one sample per request, none twice.
        right = {"subsumptions": [[f"{E}A", f"{E}B"]]}
        both = measured(None, runs=[(right, 200, 0, 900), (right, 200, 0, 100)])
        self.assertEqual(both["status"], "ok", both["notes"])
        self.assertEqual(side(both)["anon_kernel"], [900])
        self.assertEqual(side(both)["process"], [{"request": [250.0, 250.0]}])

    def test_one_form_for_both_servers(self):
        # Spec (point 3): unsatisfiable classes are below owl:Nothing and engine-v2's classes
        # equivalent to owl:Thing above it; main's answer has no such field and states none.
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "a.json"
            path.write_text(json.dumps({"subsumptions": [["a", "b"]], "unsatisfiable": ["u"],
                                        "equivalent_to_thing": ["t"]}), encoding="utf-8")
            self.assertEqual(fast.endpoint_answer(200, path)[0], [("a", "b"), ("u", NOTHING), (THING, "t")])
            path.write_text(json.dumps({"subsumptions": [["a", "b"]], "unsatisfiable": []}), encoding="utf-8")
            self.assertEqual(fast.endpoint_answer(200, path)[0], [("a", "b")])

    def test_the_pairs_are_closed(self):
        # Spec: neither server says its pairs are closed; a chain gives its ends, a cycle both ways.
        self.assertEqual(sorted(fast.closed([("a", "b"), ("b", "c")])), [("a", "b"), ("a", "c"), ("b", "c")])
        self.assertEqual(sorted(fast.closed([("a", "b"), ("b", "a")])), [("a", "b"), ("b", "a")])


class Questions(unittest.TestCase):
    """What else a user asks such a server, each beside a reference reasoner asked the same."""
    WORD = dict(tool="endpoint-consistency", check={"answer": "expect.answer"}, reference=None)

    def test_a_consistency_is_the_server_s_word_and_its_time_the_load_s(self):
        record = measured({"consistency": "consistent"}, 204, expect={"answer": "consistent"}, **self.WORD)
        self.assertEqual((record["status"], record["result"]["answer"], record["result"]["whole_ms"]), ("ok", "consistent", 250.0))
        self.assertEqual(measured({"consistency": "inconsistent"}, 204, expect={"answer": "consistent"}, **self.WORD)["status"], "wrong")
        for no_word in ({"consistency": "unknown"}, {}, None):
            self.assertEqual(measured(no_word, 204, expect={"answer": "consistent"}, **self.WORD)["status"], fast.NOT_ANSWERED)

    def test_a_classification_without_a_reference_is_judged_by_its_closed_pairs(self):
        counted = dict(reference=None, check={"subsumptions": "expect.subsumptions"}, expect={"subsumptions": 3})
        chain, short = ({"subsumptions": [["a", "b"], *more]} for more in ([["b", "c"]], []))
        self.assertEqual(measured(chain, **counted)["status"], "ok")
        self.assertEqual(measured(None, runs=[(short, 200, 0, 1), (chain, 200, 0, 1)], **counted)["status"], "wrong")

    def test_beside_a_reference_reasoner_the_time_runs_from_the_file_on_and_the_case_s_own_is_its_request(self):
        """A reference reads the file within its time, so NRESE's holds its load too: 1.5 s, and the request's 0.25 s."""
        chain = {"subsumptions": [["a", "b"], ["b", "c"]]}
        classified = measured(chain, reference=None, check={"subsumptions": "expect.subsumptions"}, expect={"subsumptions": 3})
        decided = measured({"consistency": "consistent"}, 204, expect={"answer": "consistent"}, **self.WORD)
        self.assertEqual((classified["metric"], decided["metric"]), (250.0, 250.0))
        for tool, record, ms in (("endpoint-classify", classified, 1750.0), ("endpoint-consistency", decided, 250.0)):
            with self.subTest(tool), patch.object(fast, "run_case", return_value=record):
                self.assertEqual(compete.nrese_reading({"name": "ep", "tool": tool}, 1)["ms"], ms)

    def test_known_answers_of_an_older_generator_are_refused_by_name(self):
        """The data's file is found by its name: without the answer asked for, no right answer may read as a wrong one."""
        case = {**CASE, "data": "ring n=4", "check": {"subsumptions": "expect.subsumptions"}, "reference": None}
        with patch.object(fast, "ensure_data", return_value={"answer": "consistent"}), patch.object(fast, "measure") as measure, \
                self.assertRaisesRegex(RuntimeError, "missing input: .*ring.*expect.json.* subsumptions"):
            fast.run_case(case, "contract", 1)
        measure.assert_not_called()

    def test_the_release_gate_expects_of_a_server_case_the_one_time_it_records(self):
        """A row expected and never measured is an error of the gate's round, whatever the answer was."""
        catalog = rg.cases_registry.load()
        for case in (c for c in catalog if c.get("tool") in fast.ENDPOINT_TOOLS):
            with self.subTest(case["name"]):
                self.assertEqual(case.get("phases"), ["request"])
                expected = {row.split("|", 2)[2] for row in rg.family_of(catalog, [case["name"]])}
                self.assertLessEqual({row for row in expected if row.startswith("time/")}, {"time/request"})

    def test_a_reference_reasoner_is_asked_the_same_question(self):
        for tool, task in (("endpoint-consistency", "consistency"), ("tableau", "consistency"), ("endpoint-classify", "classify")):
            with self.subTest(tool), patch.object(fast, "ensure_data"), \
                    patch.object(compete, "nrese_reading", return_value={"status": "ok", "answer": None, "ms": 1.0, "detail": ""}), \
                    patch.object(compete, "dl_reading", return_value={"status": "failed", "answer": None, "ms": None, "detail": ""}) as reading:
                self.assertEqual(compete.runner({"tool": tool}, "konclude", "dl"), ("dl", ""))
                compete.dl_run({"name": "c", "data": "none", "cap_gb": 4, "tool": tool}, ["konclude"], 1)
                self.assertEqual(reading.call_args.args[2], task)


# A stand-in server: ready, takes the load, answers with the NRESE settings it was started with.
FAKE = """import http.server, json, os
host, port = os.environ["NRESE_BIND_ADDR"].rsplit(":", 1)
seen = {k: v for k, v in os.environ.items() if k.startswith("NRESE_")}
class H(http.server.BaseHTTPRequestHandler):
    def reply(self, code, body=b""):
        self.send_response(code); self.send_header("Content-Length", str(len(body))); self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        self.reply(200, b"" if self.path == "/readyz" else json.dumps({"subsumptions": [], "env": seen}).encode())
    def do_PUT(self):
        self.rfile.read(int(self.headers["Content-Length"])); self.reply(204)
    def log_message(self, *_):
        pass
http.server.HTTPServer((host, int(port)), H).serve_forever()
"""


@unittest.skipUnless(sys.platform.startswith("linux"), "the case's shell, curl and a server on Linux")
class Shell(unittest.TestCase):
    def test_every_side_s_server_gets_the_one_environment_and_one_timed_request(self):
        # Spec (point 4): the server sees ENDPOINT_ENV and its address, no other NRESE setting of
        # the harness's; the shell prints one request line, status 200, and saves the answer. Asked for
        # its consistency, it serves under OWL 2 DL and the one request line is the load's.
        for tool, status, mode in (("endpoint-classify", "200", "disabled"), ("endpoint-consistency", "204", "owl2-dl")):
            with self.subTest(tool):
                self.asked(tool, status, mode)

    def asked(self, tool, status, mode):
        with tempfile.TemporaryDirectory() as temporary:
            where = Path(temporary)
            (where / "server.py").write_text(FAKE, encoding="utf-8")
            (where / "data.nt").write_text("<a> <b> <c> .\n", encoding="utf-8")
            port = fast.free_port()
            script = fast.endpoint_script(str(where / "data.nt"), port, str(where / "ep"), tool).replace(
                "/target/release/nrese-server", f"{sys.executable} {where / 'server.py'}")
            done = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=60,
                                  env={"PATH": "/usr/bin:/bin", "NRESE_HUGE_PAGES": "off", "NRESE_LAYOUT_PAD": "x"})
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual(len(fast.ENDPOINT_REQUEST.findall(done.stderr)), 1, done.stderr)
            self.assertRegex(done.stderr, r"(?m)^fast-endpoint-load 204 \d+\.\d+$")
            self.assertEqual(fast.ENDPOINT_REQUEST.findall(done.stderr)[0][0], status)
            seen = json.loads((where / "ep.json").read_text(encoding="utf-8"))["env"]
            self.assertEqual(seen, {**fast.ENDPOINT_ENV, "NRESE_REASONING_MODE": mode, "NRESE_BIND_ADDR": f"127.0.0.1:{port}", "NRESE_LAYOUT_PAD": "x"})


if __name__ == "__main__":
    unittest.main()
