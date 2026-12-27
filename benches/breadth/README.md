# Breadth: each feature's benchmark, each competitor on its home turf

The standards and features beyond core SPARQL and reasoning, for release 1.5: SHACL,
GeoSPARQL, full-text search, RDF 1.2, federation, vector search and data larger than memory.
Each benchmark is the one its competitors publish on, run in their documented best
configuration ([CATALOG.md](../CATALOG.md) §3.7–3.11, §3.13, §3.16–3.17), on equal and fair terms. A win counts only where NRESE beats a system at what that system does best.

The rules are [PROTOCOL.md](../PROTOCOL.md)'s. The families and their order are the
suite's ([suite/workloads.toml](../suite/workloads.toml), [suite/schedule.toml](../suite/schedule.toml));
results go through its one schema
([suitekit/schema.py](../suite/suitekit/schema.py)) to `suite.py report` and `compare`.

## The benchmarks, in order of priority

First this week: the filtered vector search, ann-benchmarks, Geographica 2, ERA-SHACL. Then
the backlog.

| Benchmark | Home turf of | Contenders as run | Published numbers | NRESE's support | State |
|---|---|---|---|---|---|
| Filtered vector search (`vector-recall`) | – (NRESE's own gate) | the fast cases `vector-knn-exact`, `vector-knn-filtered` | – | `SERVICE nrv:search` | **fixed**: recall 0.56 → 0.98 on the timed host (a run record of 12 Oct 2026, kept privately); the checks host's jobs queued |
| [ann-benchmarks](vectors/) | Qdrant, pgvector; hnswlib as the library reference | upstream's harness at 2e081ad, NRESE as a module (its server in the container, SPARQL per query); all at M 16; Qdrant 1.19.2, pgvector v0.8.7 | ann-benchmarks.com | HNSW over vector literals, through SPARQL | images and SIFT, GloVe jobs queued |
| [Geographica 2](geographica2/) | Jena GeoSPARQL, RDF4J; QLever and Virtuoso as far as they go | the suite's adapters, each system's spatial setup when a workload needs `geosparql` | RDF4J 2.4.3, Strabon, uSeekM, Parliament (2019, the paper's Tables 13/14) | GeoSPARQL 1.1 | data pinned; jobs queued |
| [ERA-SHACL](era-shacl/) | Jena, TopBraid, RDF4J, pySHACL; maplib (the Rust rival) | upstream's engines at fe109c9, their versions, prebuilt; one memory cap and heap for all | per engine in upstream's `results/` | SHACL Core and SHACL-SPARQL, in memory | data pinned; jobs queued |
| [StarBench](starbench/) | RDF-star stores; Jena, Oxigraph | the suite's adapters, RDF 1.2 | Jena 4.7.0, Oxigraph 0.3.16 (paper, Table 1) | RDF 1.2, SPARQL 1.2 | backlog: data fetched, workload defined |
| LUBMft (`fulltext-search`) | Jena text, Virtuoso, QLever | – | ESWC 2009 | `bds:`, `text:query`, `luc:` | backlog: the generator and query template are lost |
| FedShop | FedX, CostFed, Semagrow, HeFQUIN, FedUP | – | Zenodo `eval-model.zip` | `SERVICE`; **no source selection** | backlog: data fetched |
| VIBE, big-ann filtered, VectorDBBench | index libraries; filter-aware indexes; the vector databases | – | their sites | as above | backlog |
| Larger than memory | NRESE's budgets against JVM heaps and QLever's sort memory | – | – | load and materialisation budgets | backlog |

## How a benchmark is run

1. Prepare (`prepare.sh`): the sources as their authors publish them, checked against the
   publisher's checksum, into `$NRESE_BREADTH/data/<benchmark>` (default `~/nrese-breadth`);
   each file's SHA-256 is frozen in [datasets.toml](../datasets.toml). Heavy preparation runs
   inside `scripts/quiet-slot.sh`, so no measurement shares the disk with it.
2. Images: each contender as its benchmark builds it, at the pinned commit; NRESE from
   this worktree in the pinned Rust image ([kit.py](kit.py), binaries recorded by SHA-256).
   Builds wait for the quiet slot (at most as long as `cargo-guarded.sh` does).
3. Qualify (the job files `*-qualify.toml`, any window; in the private overlay's
   `jobs/breadth/`): every answer checked against the reference before a time counts.
4. Measure (`*-timed.toml`, the quiet window): three interleaved repetitions, every
   system on one host under one memory cap, then `suite.py report` and `compare` and a run
   record in [runs/](../runs/).

> Superseded on 2 Nov 2026: these job files were written for the measurement queue before the fleet (kept in the private overlay); they name hosts and aren't submitted any more. A run of this kit is a fleet job ([../README.md](../README.md#on-the-fleet)); porting them is a follow-up.

Licensed systems run on our machines only; their rows carry
`publish = permission` and their numbers are never committed ([competitors/README.md](../competitors/README.md)).

## Geographica 2: the form every store is asked in

The real-world data and queries aren't the published files as they stand: those left some stores without an answer.

- **Data:** the archives write each WKT literal with a reference-system prefix as Strabon spells it. RDF4J evaluates no
  such literal, and the paper loaded every store but Strabon without it. [prepare.sh](geographica2/prepare.sh) removes the
  prefix from 123,842 literals and changes nothing else.
- **Queries:** the published lists are one store's dialect of the micro queries (`ext:area`, buffers in degrees), and some of
  their macro queries use prefixes they don't declare. `queries/real` and `queries/census` hold what the benchmark's own
  runtime (commit `8bc1fe1`) sends RDF4J, GeoSPARQL's functions with metres, but for the two radii, the area's unit and
  the two queries left out below. Every store gets the same text. One query keeps Strabon's `strdf:extent`,
  which GeoSPARQL has no function for.

Against the published lists, query by query (prefixes written out, white space aside):

| Queries | Beside the published ones |
|---|---|
| 01 to 03, 07 to 13, 15 to 29 | the same |
| 04, 05 (`Buffer`) | 4,000 metres for 0.04 degrees. The runtime's own text says 4 metres, a thousand times less; the radius here follows its query 14. A store may give no value and still as many rows (Jena does): captured answers only, as for 06 |
| 14 (`Point_Buffer`) | 3,000 metres for 0.03 degrees |
| 06 (`Area_CLC`) | `geof:area` for `ext:area`, with its unit: GeoSPARQL 1.1 asks for one, the runtime's text gives none. A store without that function gives no value but as many rows, so read this query with captured answers only |
| `macro_computestatistics` 00 to 02 | another rectangle: 77 by 53 km around Chios for 9 by 5 km in Athens |
| `macro_rapidmapping` 00 to 05 | another area: the Peloponnese to Attica for most of the mainland; `Get_hotspots` and `Get_coniferous_forests_in_fire` ask for another moment too |
| `macro_mapsearch` 00, `macro_reversegeocoding` 00 and 01, the two of `census` | another place name, point or address |
| `macro_mapsearch` 01 and 02 (`Get_Around_POIs`, `Get_Around_Roads`) | **left out:** both lists compare each geometry with the literal `"null"`, which is no geometry, so they time how a store meets an error |

So the macro queries' times aren't comparable with published ones; between stores run here they are.

## Findings so far

- Vector search, filtered recall (defect, fixed 12 October): `vector-knn-filtered`'s
  0.40–0.60 came from `vector_join`'s probe-first route asking the index for unfiltered
  neighbours with a beam not widened for the filter (`accepted: None`); the candidate route
  widened it by 1/share. 200,000 uniform 64-d vectors, one kind in ten: 0.50 → 0.98
  ([filtered_recall.rs](../../crates/nrese-vector/examples/filtered_recall.rs)); guard
  `a_filtered_search_that_goes_first_finds_the_true_nearest`. On this data the widened beam
  costs about what the exact scan does (a run record of 12 Oct 2026, kept privately: beam 1024
  11.1 ms against 10.7 ms for the five queries): the graph's own recall at the default beam
  (0.44–0.48 unfiltered) is the next cause, for the index's owner.
- Vector search, no index status: the server doesn't say when a vector graph is built
  (only its log does), where Qdrant reports a collection status; the HNSW parameters
  (M 16, ef_construction 200) can't be set.
- Federation: NRESE answers `SERVICE` queries, but has no source selection: FedShop's
  federation engines answer the unannotated queries; NRESE can run only the reference
  source assignments.
- LUBMft: the generator (UBAft), tester and query template are gone (the L3S page answers
  404 since April 2024; the Internet Archive kept only the page and the paper).
- Docs: `docs/ops/http-api.md` says SHACL validation is "SHACL Core only", while
  `systems.toml` and the fast suite's `shacl-lubm` case run SHACL-SPARQL.

## Decisions (12 October 2026)

- LUBMft stays in the backlog with its note: the generator and the query template are lost.
- The interface changes (the tasks `validate` and `index`, `Plan.inputs_for` and
  `Plan.services`, the capabilities `rdf12` and `vector`, a recall field for approximate
  search) are the framework thread's to integrate into `v2/bench`; this kit follows what it
  changes.
- The vector findings (the exact scan chosen by cost; the graph's own recall at the default
  beam) go to the optimisation round.
