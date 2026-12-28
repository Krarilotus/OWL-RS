# Questions from a file

One program that answers a file of questions, so that a new question needs no new build. Over a released version it is kept
([benches/kept](../kept/README.md)):

    ask=$(bash benches/kept/kept.sh v1.5.1 ask) || exit 1
    "$ask" questions.jsonl --threads 4 > answers.jsonl

Over a head, build it in the head's own job:

    cp -r benches/ask ask && cp Cargo.lock ask && echo '[workspace]' >> ask/Cargo.toml && (cd ask && cargo build --release)

## A question, one a line

    {"id": "bind-07", "data": "small.ttl", "mode": "owl2-ql", "query": "SELECT ...", "want": ["rows"]}

| Field | Meaning |
|---|---|
| `id`, `query` | its name and the SPARQL text |
| `data` | a file beside the questions, in any RDF format, by its extension; loaded once for all questions that name it and `then` alike |
| `then` | a list of updates after the data, each a commit of its own |
| `mode` | `none` (the default); `owl2-ql`: the rewriting, over data that is closed as it is; `owl2-ql+lists`: the same where the closure has OWL 2 RL's list rules and equality |
| `settings` | `{"memory": BYTES}`: the query's memory limit |
| `want` | `rows`: the answer itself |
| `level` | `engine`, the only one yet: `evaluate_query` without a store, so without its text index and result cache |

## An answer, one a line, in the questions' order

    {"id": "bind-07", "rows": 3, "hash": "…", "status": "complete", "reasons": [], "variables": ["x"], "answer": [["<urn:e:x1>"], …]}

- `hash` is of the rows in any order. **It can't see which blank node stands in a row:** one counts as any other, as its
  label isn't the same in two versions. So two answers that differ only in that hash alike; compare the `rows` where it
  matters. A blank node inside a triple term keeps its label, so there equal answers can hash apart.
- `status` and `reasons` are the rewriting's; `null` where it has no part in the answer.
- A question that can't be answered has an `error` instead, and the others go on: `question:` (a field or value this program
  doesn't have), `data:`, `refused:` (the query's text), `memory:`, `failed:`, `panicked:`.
- Each question runs on one thread, so an answer doesn't depend on `--threads`.
