# Questions from a file

One program that answers a file of questions, so that a new question needs no new build. Over a released version it is kept
([benches/kept](../kept/README.md)):

    ask=$(bash benches/kept/kept.sh v1.5.1 ask) || exit 1
    "$ask" questions.jsonl --threads 4 > answers.jsonl

Over a head, build it in the head's own job:

    cp -r benches/ask ask && cp Cargo.lock ask && echo '[workspace]' >> ask/Cargo.toml && (cd ask && CARGO_TARGET_DIR=target cargo test --release)

Its tests run first, as the keeper has them run, and the program is `ask/target/release/ask`.

## A question, one a line

    {"id": "bind-07", "data": "small.ttl", "mode": "owl2-ql", "query": "SELECT ...", "want": ["rows"]}

| Field | Meaning |
|---|---|
| `id`, `query` | its name and the SPARQL text |
| `data` | a file beside the questions, in any RDF format, by its extension; loaded once for all questions that name it and `then` alike |
| `then` | a list of updates after the data, each a commit of its own; `SERVICE` in one has no endpoint |
| `mode` | `none` (the default), `owl2-ql`, `owl2-rl`, `owl2-dl`, and `owl2-ql+lists`: OWL 2 QL's rewriting over a closure under OWL 2 RL, with its list rules and equality |
| `reader` | who asks, at the store's level: a role as an access policy has it, `{"read": ["urn:g:1", "urn:h:*"], "deny": [], "default_graph": "read", "inferred": "supported"}`. What it leaves out is the policy's default: no graph, not the default graph, `inferred` `hidden`. Without a reader everything is read |
| `endpoints` | who answers `SERVICE`: `{"http://a/sparql": "other.ttl", "http://b/sparql": "down"}`. Each answers the request it gets from its file, which it reads each time; the requests come back as `requests`. An IRI that isn't named here, also where a question has no `endpoints`, and a file that doesn't answer are the question's error, under `SERVICE SILENT` too. A reader calls them only with `"service": true` in its role |
| `settings` | `{"memory": BYTES}`: the query's memory limit |
| `want` | `rows`: the answer itself; `count`: instructions, through `count.sh` |
| `rounds` | how often a count runs the query (5) |
| `level` | `engine` (the default): `evaluate_query` without a store, so without a text index or a result cache. It closes nothing: its two modes, `owl2-ql` and `owl2-ql+lists`, are the rewriting over data that is closed as it is. `store`: a store in memory that closes its data under the mode, as the server does, with its text index; its result cache is emptied before each query |

## An answer, one a line, in the questions' order

    {"id": "bind-07", "rows": 3, "hash": "…", "status": "complete", "reasons": [], "variables": ["x"], "answer": [["<urn:e:x1>"], …]}

- `hash` is of the rows in any order. **It can't see which blank node stands in a row:** one counts as any other, as its
  label isn't the same in two versions. So two answers that differ only in that hash alike; compare the `rows` where it
  matters. A blank node inside a triple term keeps its label, so there equal answers can hash apart.
- `status`, `regime` and `reasons` say whether the answer is complete, of what and why not; at the engine's level they are the
  rewriting's. `null` where nobody vouches for it. A store here doesn't assess its data's consistency, the server's default too:
  from v1.5.1 on it therefore says `sound-only` with `consistency: consistency-not-assessed` where v1.5.0 said `complete`.
- A question that can't be answered has an `error` instead, and the others go on: `question:` (a field or value this program
  doesn't have), `data:`, `refused:` (the query's text), `memory:`, `endpoint:`, `failed:`, `panicked:`, `count:`.
- Each question runs on one thread, so an answer doesn't depend on `--threads`. But with more than one, two questions over one
  store can run at once, and one may be served what the other just cached: ask with `--threads 1` where the cache is in question.

## Counts

`bash benches/ask/count.sh "$ask" questions.jsonl` runs the file under callgrind. `count` is the instructions of one round, from the
query's text to its last row (at the store's level, to its last byte as TSV), after as many rounds that aren't counted. One thread; split a long file.
Of `ask` itself it holds a call for each row and, at the store's level, emptying the result cache and a scan of the TSV for its line ends.
It takes one exact valgrind, as `benches/count` does, and refuses on a host whose Ubuntu doesn't offer it (24.04 does).

**Compare counts of `ask` with counts of `ask` only.** They lie a little off those of a program with one query in it, over v1.5.1 up
to 0.7 % above on small queries at the engine's level and 0.1 to 1.0 % below at the store's. Both do the same work, by function:
`ask` holds more callers of the engine, so the compiler folds fewer functions into each other, and at the store's level its
memory allocator takes its longer way less often. Two runs lay within 0.1 % of each other, but for one of 34 pairs at 0.5 %:
where a small difference decides, run it more than once.

## What it can't ask

The consistency assessment (`reasoner.ql_consistency`, which v1.5.0 doesn't have), peak memory, canonical answers under compact
equality, a question inside a transaction, and the engine's inner calls: for these, a program of your own through
[benches/kept](../kept/README.md).
