# Nemo encodings

Nemo (TU Dresden's Rust datalog engine, pinned in the [Dockerfile](Dockerfile)) runs three
encodings. The suite treats each one as a system of its own (`benches/suite/systems.toml`),
so every Nemo number names the rules it ran. The image holds only the binary. The suite
mounts the rules from this directory at run time and records each file's SHA-256 in the
step's note.

| System | File | What it is | Paper label |
|---|---|---|---|
| `nemo` | [owl2rl.rls](owl2rl.rls) | Our translation of the W3C OWL 2 RL/RDF rule tables (Tables 4–7, 9), schema atoms written inline | general |
| `nemo-schemafirst` | [owl2rl-schemafirst.rls](owl2rl-schemafirst.rls) | The same rules; each rule's schema atoms are folded into a small relation first (sparq's technique, applied to the full rule set) | general |
| `nemo-sparq` | [sparq/owl-rl.rls](sparq/) | sparq's encoding, vendored unchanged (MIT, commit `674f50b`): RDFS plus the OWL rules the LUBM TBox uses | LUBM-tailored |

`nemo-sparq` runs only on LUBM: the suite skips it on inputs without `univ-bench.nt`.
Elsewhere its closure is incomplete by design and wouldn't be a result.

## Closure checks (3 October 2026, development machine)

These are set-for-set comparisons of the inferred statements, without timing.
- Blank nodes are compared up to renaming (`../compare_blank_nodes.py`): each blank
  node gets a name from its statements with IRIs and literals.
- owlrl comparisons use the benchmark's normalisation (`../compare_inferred.py`).
- NRESE's set comes from `reason_query --inferred-out` (nrese-store example), and
  each Nemo set from the encoding run exactly as the suite runs it.

| Tier | NRESE | `nemo` | `nemo-schemafirst` | `nemo-sparq` |
|---|---|---|---|---|
| LUBM 1 | 67,253 | 67,221 | 67,221 | 49,751 |
| LUBM 10 | 830,003 | 829,971 | 829,971 | 622,249 |
| OWL2Bench RL-1 | 1,399,563 | 1,399,531 | 1,399,531 | not run (LUBM only) |

### NRESE against the general encodings

The sets are identical, blank nodes included,
except for exactly 32 statements on every tier. These are `dt rdf:type rdfs:Datatype`
for the 32 datatypes of the OWL 2 RL datatype map (`rdf:PlainLiteral`, `rdf:XMLLiteral`,
`rdfs:Literal` and 29 XSD types). Rule dt-type1 (Table 8) derives them. Both general
encodings leave out Table 8 and the axiomatic triples, as their headers state.
`compare_inferred.py` drops statements about RDF/RDFS/XSD vocabulary, so the normalised
comparison shows no difference.

NRESE has since added 15 statements that no rule's premise gives: `prp-ap`'s nine annotation
properties, `cls-thing` and `cls-nothing1` (`owl:Thing` and `owl:Nothing` are classes), and
`scm-cls` for these two, each its own subclass and equivalent class. The encodings leave those
out too (axiomatic triples). The difference on LUBM 1 and 10 is now exactly these 47: 830,018
against 829,971 on LUBM 10. Both sides leave out `eq-ref`, `x sameAs x` for every term.

### NRESE's full RDFS against [rdfs-full.rls](rdfs-full.rls)

A check only, no system of the suite: every pattern of W3C's RDF 1.1 Semantics (sections 8.1.1
and 9.2.1, without `rdfD1`) on its axiomatic triples. Statement by statement, the ontology's
blank nodes under fixed names:

| Tier | NRESE | `rdfs-full.rls` | Only in NRESE | Only in the encoding |
|---|---|---|---|---|
| LUBM 1 | 43,566 | 43,554 | 12 | 0 |
| LUBM 10 | 526,325 | 526,313 | 12 | 0 |

- **The 12** are six statements each about `rdf:HTML` and `rdf:XMLLiteral`. NRESE recognises
  both as datatypes, the encoding only `rdf:langString` and `xsd:string`, which RDF 1.1
  requires; it leaves the others open.
- **Both sides leave out** `rdfD1`, a new blank node for each typed literal, and the infinitely
  many axioms of `rdf:_1`, `rdf:_2`, ....
- Whoever wrote the encoding had read NRESE's own rules before, so its check is owlrl, the
  reference implementation by other authors.
- **Against owlrl on LUBM 1** (its RDFS closure with axiomatic triples; literal subjects, which
  are no RDF, dropped): 43,542 the same. owlrl recognises `rdf:XMLLiteral` and not the two that
  RDF 1.1 requires: six statements only in owlrl, twelve only in the encoding.

### `nemo` against `nemo-schemafirst`

The two are identical on LUBM 1 and 10 and OWL2Bench RL-1, blank
nodes included, with the same violations.

### Against the owlrl reference (LUBM 1, normalised)

NRESE, `nemo-schemafirst` and
`nemo-sparq` all have instance precision and recall 1.0 (37,935 statements each).

### `nemo-sparq`'s schema extras

Its schema precision is 0.91: on LUBM 1 and 10 it
derives 6 statements that OWL 2 RL/RDF doesn't:
- `memberOf`, `worksFor` and `headOf` each get an `rdfs:domain Person` and an
  `rdfs:range Organization`;
- the source is lines 118–120 of `sparq/owl-rl.rls`, which swap domain and range across
  `owl:inverseOf` (`member` has domain Organization and range Person);
- the file labels them "scm-dom2/scm-rng2", but those rules propagate along
  `rdfs:subPropertyOf`, and no OWL 2 RL rule swaps across an inverse;
- they are sound under the OWL semantics, and every instance-level statement still
  matches.

## Times so far

These are single runs on the development machine, which was also building at the time: indicative
only. The benchmark runs on the checks host (batch B) decide.

| Tier | `nemo` | `nemo-schemafirst` | `nemo-sparq` | NRESE (closure) |
|---|---|---|---|---|
| LUBM 1 | 3.5 s | 2.9–3.5 s | 0.9 s | 0.04 s |
| LUBM 10 | 37.1 s | 40.0 s | 11.3 s | 0.32 s |
| OWL2Bench RL-1 | 1,881 s | 3,074 s | – | 0.59 s |

So far, folding the schema first doesn't make the general encoding faster. sparq's
encoding also does less work: it has no equality, cardinality, union, oneOf, hasValue,
chain or key rules, and no consistency rules. How much of the time difference each
omission accounts for hasn't been measured.

sparq's 55.1 s is Nemo v0.9.1's self-reported `Reasoning:` time with this encoding on
LUBM(100) (13,880,276 input triples, TBox included), on a dedicated AWS box, best of 3
(sparq `bench/canonical-competitor-results/2026-07-10/materialize-lubm100-*.json`). Batch
B measures the same encoding on our LUBM(100), under these conditions:
- Nemo version: v0.10.1 (theirs v0.9.1);
- Input: 13,405,674 triples (another generator run, so different data);
- Hardware: the checks host (Ryzen 9 5950X, 31 GiB, Linux);
- Recorded time: the step's `reason_ms`, Nemo's self-reported reasoning time.
