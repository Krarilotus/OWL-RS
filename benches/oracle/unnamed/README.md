# Reads beside individuals without a name

**What a green test doesn't show.** The evaluator knows ontologies whose individuals follow without
cases: subclasses and `someValuesFrom`, no unions, no keys, no equality. It shares one choice with
the store: a count counts names. And it doesn't ask `LATERAL`, `GRAPH`, `SERVICE`, `VALUES`,
`UNION`, a `LIMIT` without an order or one inside an `EXISTS`.

Under `owl2-dl` an ontology can say that every course has some teacher, and not who. A read is told
`complete` only if such a teacher can't change it ([the rule](../../../docs/spec/reasoning-semantics.md),
"For queries"). Which reads those are is asked variable by variable, and a variable too many is a
wrong `complete`. So the reads here come with the rows that are certain, from an evaluator that
doesn't know the rule.

```sh
python3 benches/oracle/unnamed/reads.py > crates/nrese-store/tests/fixtures/unnamed-reads.jsonl
```

| Part | What |
|---|---|
| [reads.py](reads.py) | draws small ontologies and queries of them by a fixed seed, and works out the certain rows: the individuals without a name run through the whole query, and a row or value that hangs on what nobody says of them is marked |
| the file | 110 ontologies, 13 reads of each; `exact`: a complete answer has no other row (not where a count hangs on an individual without a name) |
| the test | `named_rows.rs` in the store's tests under `owl2-dl`, all of them at every landing (about 3 s). Red at a wrong `complete`, and when another number of reads is told `complete` |

**A new shape** goes into `draw` and `SHAPES` (at least 15 reads of each), and the file is made again.
It is worth something only if it sees: break the rule in `crates/nrese-store/src/dl/query/names.rs`
where the shape matters, and the test has to be red. Every arm of that file was broken so once.
