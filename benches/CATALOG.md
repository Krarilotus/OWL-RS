# The benchmark catalogue: what exists, what it costs, what we run

The field of benchmarks per category of NRESE's goals, each with its cost on our machines,
and the choice of which ones to run. It answers three questions:
- what each benchmark measures, who publishes on it, and what it would show about NRESE;
- what it costs: licence, data on disk and in memory, setup, runtime per system;
- which ones we run: **core** (behind a paper headline), **representative** (the most
  important one of its category; every category has at least one), or **later**.

The registries ([suite/workloads.toml](suite/workloads.toml),
[suite/systems.toml](suite/systems.toml)) hold what is chosen and how it runs; this file
holds the reasons and the costs. The rules every run follows are in
[PROTOCOL.md](PROTOCOL.md). Written 5 October 2026 from the research report of that day
(sections "Benchmarks and systems to add" and "Fair benchmark protocol") and further
search.

**Evidence levels.** Sizes and runtimes marked *measured* come from our runs (the checks host,
3 October: run records office-a and office-b). Everything else is *reported* (the
benchmark's paper or site) or *est.* (estimated from the measured rates below); both are
hypotheses until we measure them (PROTOCOL.md).

## 1. The budget

| Resource | Development machine | Checks host | Cluster |
|---|---|---|---|
| Cores, memory | 16 threads; 64 GB, of which Docker's VM has 31 GiB | Ryzen 9 5950X, 31 GiB | cluster nodes (approved per job) |
| Disk for datasets | 277 GB free of 1.9 TB; the volume `nrese-bench-data` holds 63 GB; budget 300 GB (`datasets.toml`), datasets go below 100 GB free | as configured | node-local scratch |
| Use | the fast suite; development tiers; capped runs | queued batches; claim runs on Linux | scale tiers, distribution, claim runs |

**Measured rates** (the checks host, Docker, medians of 3, DBpedia core: 67 M statements, 9.2 GB
of N-Triples). Runtime estimates below are statements ÷ load rate, plus the query or
reasoning work where known.

| System | Load | Rate | Store | Per statement | Load peak | Serving peak |
|---|---:|---:|---:|---:|---:|---:|
| NRESE | 20.5 s | 3.3 M/s | 3.7 GB | 56 B | 6.8 GB | 0.5 GB |
| Oxigraph | 41 s | 1.6 M/s | 8.7 GB | 130 B | 17.8 GB | 0.6 GB |
| QLever | 75 s | 0.9 M/s | 2.8 GB | 42 B | 13.5 GB (8 GB sort memory set) | 0.3 GB |
| Virtuoso | 302 s | 0.22 M/s | 6.3 GB | 95 B | 10.6 GB | 6.7 GB (buffers) |
| Jena TDB2 | 737 s | 0.09 M/s | 11.3 GB | 168 B | 15.8 GB | 4.1 GB |
| RDF4J (entities, 10 M) | 125 s | 0.08 M/s | 1.4 GB | 144 B | 7.7 GB | 4.4 GB |

Reasoning (same runs): LUBM 100 load and OWL 2 RL closure, NRESE 6.5 s, Nemo 411 s,
nemo-sparq 127 s; OWL2Bench RL-1, NRESE 0.9 s, Nemo 31 min, owlrl past its limit; LUBM 1000,
NRESE 82 s at a 21.2 GiB peak, nemo-sparq out of memory.

Rules of thumb from these: N-Triples take 100-190 B per statement on disk; NRESE's store
about 56 B, its load about 100 B at peak (less under a bulk-load budget), its OWL 2 RL
materialisation about 100 B per final statement at peak.

## 2. The choice at a glance

| Category | Core | Representative | Covered now |
|---|---|---|---|
| RDF load and storage | basics mix (5 real datasets), entities load curve | | yes: both ready |
| SPARQL, synthetic | Sparqloscope on our datasets | WatDiv | LUBM materialised, basics mix |
| SPARQL, real logs | | WDBench (Wikidata, from logs): later, on a cluster | basics mix's hand-written mixes only |
| Updates, writes under readers | LDBC SPB; commit latency under 0-64 readers (ours) | BSBM explore and update | write scaling, concurrency scorecard, soak |
| Rule reasoning | LUBM, OWL2Bench RL | real ontologies (DBpedia, YAGO); Datalog graph programs (TC, SG, CSPA) | LUBM, OWL2Bench |
| Incremental maintenance | SSPE, Claros (clique-targeted), LUBM batches | | commit latency on LUBM: `reasoning/maintenance` (0, 1, 8, 64 readers), `local-bulk.sh` (none); on generated data the fast case `commits-readers` (8) |
| OWL 2 DL | ORE 2015 | OWL2Bench EL/DL classification; PAGOdA's test suite (query answering) | W3C DL suite, ORE dev subset, random EL |
| OWL 2 QL / OBDA | | NPD; LUBM∃ | OWL2Bench QL |
| SHACL | | ERA-SHACL | W3C suite |
| GeoSPARQL | | Geographica 2 | compliance suite |
| Full-text | | LUBMft; BEIR (small sets) | string filters in the basics mix |
| RDF 1.2 / RDF-star | | StarBench | W3C RDF 1.2 and SPARQL 1.2 suites |
| Federation | | FedShop | W3C federated query tests |
| Property graphs | | LDBC SNB Interactive v2; openCypher TCK; LDBC Graphalytics | none (G8 not built) |
| Vector search | | VIBE; big-ann filtered track; ann-benchmarks | `vector_search` example only |
| GraphRAG, text-to-SPARQL | | GraphRAG-Bench; data.world chat-with-data; QALD-10 | none |
| KG construction | | Text2KGBench; GTFS-Madrid-Bench / KGCW challenge | none |
| Concurrency and soak | commit latency under readers (as above); the client sweep (1-64 clients, Sparqloscope DBLP and BSBM explore) | SPB's concurrent mode; BSBM multi-client | scorecard, `soak.py`; fast cases `clients-sweep`, `writes-under-readers` |
| Larger than memory | the memory-budget series (16 to 2 GB) on LUBM 1000 | WDBench under a cap | bulk-load budget |
| Distribution | | LUBM 8000 and WatDiv 1 B on a cluster | none (G6 not built) |

The fast suite (§6) takes one small, generated case per bottleneck from this table; it
doesn't replace these benchmarks.

## 3. Benchmarks by category

Each category has two tables: **what and why** (what it measures, who publishes on it, the
check, what it shows about NRESE, the mark) and **cost** (licence, data, setup, runtime,
systems). "Setup" is the days to a first checked run of NRESE and two free systems, given
the suite's driver.

### 3.1 RDF load and storage

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| Basics mix (olympics, YAGO tiny, DBpedia core, Wikidata lexemes 60 M, entities 10 M) | load, store size, restart, a hand-written query mix on real data; ours | row counts across systems | the store's size and serving memory against QLever's, where QLever leads (performance.md §1) | core | ready, run on 3 Oct |
| Entities load curve (harness `generate`, 1 M to 1 B) | load throughput and memory as data grows; ours | statements read back | where the load stops scaling with cores (P5) and when it spills | core | 10 M ready; curve not run |
| Wikidata truthy, full | load and queries at about 8 B statements; QLever, MillenniumDB, Virtuoso publish | row counts | whether the store holds Wikidata on one node | later (a cluster) | – |

| Benchmark | Licence, redistribution | Data: disk / NRESE RAM | Setup | Runtime (est. unless measured) | Systems |
|---|---|---|---|---|---|
| Basics mix | CC-BY-SA (DBpedia), CC-BY (YAGO), CC0 (Wikidata), olympics CC-BY-SA; we don't redistribute, `prepare-datasets.sh` fetches | 22 GB N-Triples in the volume; stores 0.1-3.7 GB; load peaks to 6.8 GB (measured) | 0 | DBpedia core per system above; a full basics run of 6 systems × 5 tiers × 3 runs about 6 h (measured, office batch) | all SPARQL systems |
| Entities curve | ours | 1 B: 110 GB N-Triples (est.), store 56 GB, budgeted load | 0.5 | NRESE 5 min at 1 B, QLever 20 min, Jena 3 h (est.) | all SPARQL systems |
| Wikidata truthy | CC0 | about 1 TB N-Triples (est.), NRESE store 450 GB (est.): beyond the development machine's disk | 2 | NRESE 45 min load (est.), QLever 3 h (reported: hours), Jena days | QLever, Virtuoso, MillenniumDB, NRESE |

### 3.2 SPARQL query: synthetic and from logs

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| Sparqloscope (ISWC 2025) | about 100 queries generated for *any* dataset, one SPARQL feature each (joins, EXISTS, strings, dates, language filters, aggregates); QLever, Virtuoso, MillenniumDB, GraphDB, Blazegraph, Jena published on DBLP and Wikidata | result sizes across systems | feature by feature, where NRESE's planner has no fast path; it runs on the datasets we already hold | core | planned |
| WatDiv (Waterloo) | query shapes: linear, star, snowflake, complex; 20 templates, incremental linear tests; the standard stress test in RDF papers (gStore, RDF-3X successors, TriAD) | row counts across systems | join ordering and WCOJ choice across shapes, at 10 M to 1 B | representative | planned |
| BSBM (Berlin) | e-commerce explore, BI, explore and update; most vendors published | its qualification mode | see 3.3; BI queries stress aggregates | representative (3.3) | probes `bsbm-http.sh`, `bsbm-bi-lab.sh` |
| SP2Bench | DBLP-shaped data, 17 queries (OPTIONAL, negation, long chains) | its reference counts | OPTIONAL and negation at scale | later | – |
| LUBM materialised | the 14 LUBM queries over a closure every engine loads | published answers (LUBM 1), counts | engines on their own turf | covered | ready |
| WDBench (ISWC 2022) | about 2,650 queries (reported) from Wikidata's logs over 1.2 B direct-property statements: BGPs, OPTIONAL, paths, navigational; Jena, Virtuoso, Blazegraph and Neo4j published (MillenniumDB's authors left their own out) | row counts across systems | real query shapes and path queries at scale | representative (real logs); later, a cluster run, not in the fast suite | – |
| FEASIBLE | mixes sampled from real logs (DBpedia, SWDF) by feature coverage | counts | the log mix of a given endpoint, e.g. HisQu's | later | – |
| DBpedia SPARQL Benchmark | the 2011 log-derived DBpedia benchmark | counts | superseded by FEASIBLE and WDBench | later | – |
| LSQ, Wikidata SPARQL logs | query logs as data (sources, not benchmarks) | – | input for FEASIBLE-style mixes; Saleem et al. 2019 justify a mix's features | source | – |
| gMark; BeSEPPI | generated property-path workloads; a property-path correctness and speed suite | the generator's counts; BeSEPPI's expected answers | path evaluation, closures by components | later (fast-suite source) | – |

| Benchmark | Licence, redistribution | Data: disk / NRESE RAM | Setup | Runtime (est.) | Systems |
|---|---|---|---|---|---|
| Sparqloscope | Apache-2.0 | none of its own: our datasets (DBpedia core 9.2 GB); its own tier DBLP, about 500 M statements (to confirm at download) | 1 | DBpedia core: 105 queries × 3 runs, under 10 min per system for the fast engines, an hour or more for Jena; DBLP: NRESE load 3 min, QLever 10 min | all SPARQL systems |
| WatDiv | no licence stated (generator source on GitHub); data generated, not redistributed; internal use only: ask the authors before publishing | 100 M: 15 GB N-Triples, 5.6 GB store; 1 B on a cluster | 1.5 (C++ generator with Boost, in Docker) | 100 M: NRESE load 30 s, QLever 2 min, Jena 20 min; 400 queries: minutes | all SPARQL systems |
| SP2Bench | its site (to check) | generated, 10 M-1 B | 1 | as WatDiv | all |
| WDBench | data CC0 (Wikidata), on Figshare; queries in the repo (no licence stated: to check) | 1.2 B: about 150 GB N-Triples (est.), NRESE store 70 GB; load peak capped by the bulk-load budget | 2 | NRESE load 6-10 min, QLever 25 min, Jena 4 h (est.); queries with a 60 s limit each, about 2 h per system | QLever, Virtuoso, Jena, Oxigraph (slow load), MillenniumDB, NRESE |
| FEASIBLE | AGPL-3.0 (code; we run it, don't ship it) | the log's dataset | 2 | – | all |
| gMark, BeSEPPI | to check | small, generated | 1 each | seconds to minutes | all |

**QLever's published bars for the basics** (from its papers and documentation; hypotheses
until measured here, PROTOCOL.md):

| Bar | QLever's figure | Our run | Mark |
|---|---|---|---|
| Sparqloscope on DBLP (502 M statements) | 0.18 s geometric mean over about 105 queries (penalty 2), the best of six engines (sparqloscope2025 Table 2) | planned (3.2 above) | core |
| Sparqloscope on Wikidata truthy (7.9 B) | 2.43 s geometric mean, 2.0 % of the queries failed (Table 2) | later, on a cluster | core (a cluster) |
| SPARQL with text (`ql:contains-word`, `ql:contains-entity`) | QLever's text search joined with patterns | `text-search` (fast suite) on NRESE's text index; QLever's text index to wire into its adapter | representative |
| Export of large results | streamed results of millions of rows (TSV, CSV, JSON) | `q-large-result`, `http-large-results.sh` | representative |
| Load and serve DBLP, then Wikidata truthy | DBLP index in minutes; full Wikidata (about 21 B) in about 5 h with about 20 GB RAM | DBLP planned; Wikidata truthy on a cluster | core |

Later goals, from QLever's other strengths (catalogue rows only; no work now):

| Goal | QLever's feature | Our goal | Mark |
|---|---|---|---|
| Autocompletion | SPARQL autocompletion while typing (its UI) | G12 exploration (`probes/autocomplete.sh` measures NRESE's) | later (G12) |
| Maps | the result map view over geometries | G12 | later (G12) |
| GeoSPARQL spatial joins on OSM | osm2rdf extracts, spatial joins of large geometry sets | 3.8's osm2rdf row | later (G5/G12) |
| NL to SPARQL (GRASP, GRISP) | question answering over the endpoint | G11 (3.14) | later (G11) |
| Vector search (QUIVER) | `SERVICE`-based vector search inside SPARQL (September 2026) | G5 (3.13) | later (G5) |

### 3.3 Updates and writes under readers

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| LDBC SPB 2.0 (BBC) | editorial updates under an RDFS-to-OWL 2 RL ontology with concurrent aggregation agents; GraphDB publishes audited results | the official validator (query results and inference) | per-commit maintenance under readers against GraphDB's design; also needs full-text and GeoSPARQL in the advanced mix | core | planned |
| Commit latency under readers (ours, report item 20) | commit p50/p99 under 0, 1, 8, 64 readers with the closure complete at every commit; nobody publishes it | committed state equals rematerialisation | the paper's claim | core | partial: `reasoning/maintenance/maintenance.py` (0, 1, 8, 64 readers); 8 readers in the fast case `commits-readers` |
| BSBM explore and update | the explore mix with updates interleaved, multi-client | qualification mode | write throughput without reasoning against others | representative | probes only |
| Write scaling | single and batch writes at 1 M, 10 M | statements read back | P1 gate (< 5 ms at 10 M) | covered | ready |
| Concurrency scorecard | throughput with concurrent clients, writes under read load | counts | | covered | `competitors/scorecard.sh` |
| BEAR; SPBv | versioned graphs: queries at a revision, deltas | the archives' answers | G12 history | later | – |

| Benchmark | Licence, redistribution | Data: disk / NRESE RAM | Setup | Runtime (est.) | Systems |
|---|---|---|---|---|---|
| LDBC SPB | Apache-2.0; unaudited results must say "not an LDBC benchmark result" (LDBC fair-use policy) | 50 M: 7 GB, store 3 GB; 256 M: 36 GB, store 14 GB | 4 (Java generator and driver, validator, adapters) | 50 M: generation 30 min, load and reasoning minutes, a run 20-60 min per system | NRESE, GraphDB, RDFox, Jena (rules), RDF4J (RDFS), Stardog |
| Commit under readers | ours | LUBM 10 and 100 (in the volume) | 2 (harness mode with readers) | 10 min per point; a curve 1 h per system | systems with incremental reasoning: NRESE, GraphDB, RDFox; without reasoning: all |
| BSBM | Apache-2.0 | 100 M: 25 GB N-Triples, store 6 GB | 1.5 (generator and driver in Docker) | 100 M: load as WatDiv; 30 min per system per mix | all SPARQL systems |
| BEAR | to check | 30 M to 1 B versions | 2 | – | NRESE once revisions are queryable |

**LDBC SPB, its rules, its graphs and its validation** (the kit is [reasoning/spb](reasoning/spb/spb.py)):
- **Rules.** SPB's README asks for `owl:sameAs` with its ruleset, whose file has no rule for it: GraphDB, for which
  the file is written, adds it by itself. NRESE runs the file in mode `custom` with the five rules of equality
  written out beside it, and stores every statement they give; GraphDB needn't. The generated data are made with
  SPB's file alone, because SPB counts its entities without `owl:sameAs`.
- **Graphs.** SPB loads its creative works into named graphs and asks the default graph, so NRESE runs it with
  `store.default_graph = union`, the setting the configuration reference documents for that client pattern. GraphDB
  reads all graphs by itself. The `load` row of each system that is timed names its rules and its default graph.
- **Validation.** No system is timed before it passes the 15 checks of the benchmark's own validation. That looks
  for missing rows: a system that passes gave every expected row. Rows too many are no error to it; the kit
  shows their number. SPB's standard query 6 selects a column that it never binds, so it is judged by the others,
  for every system alike, and by its number of rows: the places and dates of the works it found are checked, not
  which works they are.

### 3.4 Rule reasoning and incremental maintenance

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| LUBM | materialisation and 14 queries; RDFox, GraphDB, VLog, Nemo, RDFox's papers | inferred set against owlrl or Nemo; published answers (LUBM 1) | the headline speed and memory (item 1-6 of the report) | core | ready, 1 to 1000 |
| OWL2Bench RL, QL | one TBox per profile, 22 queries; ISWC 2020; extends UOBM | inferred set; counts across systems | symmetric-transitive cliques (RL-1); QL's existentials | core | ready; QL-1 right since a83724c (rechecked on 16c3bfb, 12 Oct: q01 5,104 as adjudicated, the other 21 as every system) |
| UOBM | LUBM with richer OWL (cycles, sameAs) | counts | covered by OWL2Bench | later | – |
| Real ontologies: DBpedia and YAGO with their schemas | materialisation over large real hierarchies | inferred set against Nemo | whether the 96 % schema share of LUBM holds (merge checklist item 1) | representative | planned |
| Claros (L, LE), Reactome, UniProt | RDFox's and GLog's datasets: Claros-LE's rules build huge cliques; the programs (L, LE, also for LUBM, DBpedia, UOBM) in VLog's syntax and the authors' own run logs are in GLog's VLDB 2021 package | facts per relation across the engines; GLog's totals (Claros-L 89.1 M, LE 548.7 M derived) | the worst case for proof-based deletion; GLog's single-thread result (Claros-L 119 s vs RDFox 2,512 s, reported; its package's logs: GLog 134 s, VLog 537 s) | core (Claros) | Claros L/LE and LUBM L/LE in `reasoning/datalog` (RDFox waits for a licence); Reactome, UniProt backlog |
| SSPE (Hu, Motik, Horrocks) | single-source path graphs where one deletion invalidates long derivations; counting beat B/F (10.5 s vs 253 s for 1,000 deletions, reported) | incremental equals rematerialised | whether proofs or counts should handle a deletion (report item 9) | core | blocked as published: its rules add path lengths over a ternary relation, NRESE's user rules have neither arithmetic nor relations beyond triples; no RDFox licence |
| LUBM insert and delete batches (RT2) | 1, 100, 10 k ABox changes and TBox changes after the closure | incremental equals rematerialised | the common case | core | `reasoning/maintenance` (with commit latency under readers): NRESE and GraphDB over SPARQL Update |
| Datalog graph programs: TC, same generation, CSPA | recursive joins on graphs; RecStep, FlowLog, DCDatalog, Soufflé papers; FlowLog's suite (VLDB 2026) has the programs, the data and Soufflé's times at 4 and 64 threads | counts against Soufflé's published counts | the batch executor beyond OWL: plain Datalog in N3 rules | representative | `reasoning/datalog`: NRESE, Soufflé, Nemo, VLog, GLog |
| Doop on DaCapo (batik, xalan, …) | Java points-to analysis, Soufflé's own workload: 136 rules, relations up to arity 7, stratified negation; in FlowLog's suite | Soufflé's published counts | not expressible in NRESE's user rules today (arity, negation): a capability gap, not a time | backlog | programs vendored, batik prepared |
| ChaseBench | existential rules (Doctors, STB-128, ONT-256); Nemo, VLog, RDFox | counts across chase engines | only if existential rules come; NRESE has none | later | – |
| Injected contradictions (RT4) | detection and explanation of each contradiction kind | all found, none on clean data | the consistency gate and explanations | representative | planned |

| Benchmark | Licence, redistribution | Data: disk / NRESE RAM | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| LUBM | generator GPL-2.0; data generated | 1000: 24.7 GB N-Triples, 21.2 GiB peak, 5.2 GiB store (measured) | 0 | 100: NRESE 6.5 s, Nemo 411 s; 1000: NRESE 82 s (measured) | NRESE, Nemo, owlrl, Jena, GraphDB, RDFox, RDF4J (RDFS) |
| OWL2Bench | generator Apache-2.0, queries CC-BY-4.0 | RL-1: 7.7 MB, 1.0 GiB serving (measured, an anomaly, P2) | 0 | RL-1: NRESE 0.9 s, Nemo 31 min (measured) | as LUBM |
| Real ontologies | as the basics mix | DBpedia core + ontology: 9.2 GB; closure est. 100-150 M statements, 15 GB peak | 1 | NRESE minutes; Nemo hours (est. from LUBM) | NRESE, Nemo, Jena, GraphDB, RDFox |
| Claros, Reactome, UniProt | Claros: research data from RDFox's test sets, licence unstated (ask Oxford); Reactome CC-BY 4.0; UniProt CC-BY 4.0 | Claros: about 19 M facts in (reported); LE's closure is many times that: size it on a cluster first | 2 | Claros-L minutes; LE hours | NRESE, Nemo, VLog, RDFox, GraphDB |
| SSPE | ours to generate, from the paper's description | small: millions of edges | 1 | seconds to minutes per batch | NRESE, RDFox, GraphDB |
| TC, SG, CSPA | FlowLog's datasets (Hugging Face, no licence stated: fetched, never committed); programs Apache-2.0 | TC/SG on G10K: 100 M facts each; CSPA httpd: 324.5 M facts, NRESE 22.9 GB, Soufflé 9.8 GB (measured, 4 CPUs) | 0 (built) | CSPA httpd at 4 CPUs (measured, one run): Soufflé 56.5 s, NRESE 195 s, Nemo 612 s | NRESE, Nemo, Soufflé (UPL-1.0), VLog, GLog |
| Doop | as FlowLog's datasets | batik: 106 MB zipped | 0 (vendored) | Soufflé 651 s at 4 threads (reported) | Soufflé, Nemo |
| ChaseBench | no licence stated; internal use only: ask the authors before publishing | to 1 GB | 3 | – | Nemo, VLog, RDFox |

### 3.5 OWL 2 DL: consistency, classification, realisation

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| W3C OWL 2 DL tests | 411 tasks of 311 tests | the test types; 2009 published results; differences settled by hand | correctness (403 right, 0 wrong on 5 Oct) | covered | ready |
| ORE 2015 | classification, consistency, realisation of 1,920 real ontologies × 3 tasks; Konclude, HermiT, ELK, FaCT++, Pellet and others published | canonical taxonomies by hash across reference reasoners; adjudication | the DL engine against Konclude and HermiT; the paper's DL section | core | dev subset (80 + 100 tasks) |
| OWL2Bench EL and DL | classification and consistency at 1 and 10 universities (ABox-heavy); Konclude times out on DL (reported) | taxonomies across reasoners | realisation at ABox scale | representative | planned |
| PAGOdA's test suite (LUBM, UOBM, FLY, NPD, DBpedia+, ChEMBL, Reactome, UniProt with queries) | query answering beyond RL by bounds; PAGOdA, HermiT, Konclude published | answers against a complete reasoner | the bounds made store state (report item 7, paper contribution 3) | representative | – |
| Release-pinned real ontologies: GO, ChEBI, NCIt, GALEN; SNOMED CT | classification of large EL and near-EL ontologies; ELK, Snorocket, Konclude | taxonomies against ELK and Konclude | EL speed against ELK | later (SNOMED internal only) | random EL kit |

| Benchmark | Licence, redistribution | Data: disk / RAM | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| W3C DL | W3C | small | 0 | minutes (development machine, 20 s budget per test) | NRESE, HermiT, Openllet, Konclude |
| ORE 2015 | per ontology (Zenodo corpus; we fetch, don't ship) | about 5 GB corpus (reported); up to a few GB RAM per task | 0 (kit), a cluster for full | full: 1,920 × 3 tasks × 1,800 s worst case: a cluster only; dev: under 1 h per reasoner (measured) | NRESE, HermiT, Openllet, Konclude, ELK |
| OWL2Bench EL/DL | as above | DL-10: tens of MB | 0.5 | Konclude past the limit (reported) | as above |
| PAGOdA suite | per dataset (PAGOdA's site); PAGOdA's own code: to check | to 10 M facts | 2 | minutes to hours | NRESE, PAGOdA, HermiT |
| GO, ChEBI, NCIt, GALEN; SNOMED | CC-BY 4.0 (GO, ChEBI); NCIt CC-BY 4.0; GALEN free; SNOMED CT affiliate licence: never redistributed, results internal | 50-500 MB | 1 | seconds (ELK) to minutes | as above |

### 3.6 OWL 2 QL and OBDA

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| NPD | 30 real user queries over the Norwegian petroleum directorate's data and a QL ontology; Ontop, Stardog | certain answers across QL systems | QL rewriting over the RL closure (report item 7); an RDF variant labelled as such | representative | – |
| LUBM∃ (LUBM with existential axioms) | the tree-witness papers' benchmark | answers against a DL reasoner | that the existential part stays one or two CQs per query | representative | – |
| OWL2Bench QL | as 3.4 | | | covered | WRONG today |
| BSBM-OBDA, GTFS-Madrid-Bench (virtual) | SQL-backed virtual graphs | | G10 virtual graphs | later (3.15) | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| NPD | Apache-2.0 (kit); data NLOD (Norwegian open licence) | NPD ×1 to ×1500 via VIG (reported), 1-100 GB in SQL | 3 (PostgreSQL, mappings; an RDF dump for NRESE) | minutes per scale | Ontop (Apache-2.0), Stardog, GraphDB, NRESE (materialised RDF variant) |
| LUBM∃ | from the papers; data as LUBM | as LUBM | 1 | as LUBM | NRESE, Ontop, Stardog, PAGOdA |

### 3.7 SHACL

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| W3C SHACL tests | Core and SHACL-SPARQL conformance | expected reports | 98/98, 22/22 | covered | ready |
| ERA-SHACL (2025) | validation time and memory on the European railway KG: 55 M statements in three sizes, three shape sets (Core and SPARQL); engines run in memory, each in its own Docker image (the repository's `engines/`) | validation reports across engines | validation at scale against the Java engines | representative | planned |
| LUBM with generated shapes (Trav-SHACL's design) | scalable synthetic validation | reports across engines | shape scheduling, targets by index | later (fast-suite source) | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| ERA-SHACL | none stated in the repository (ERA's data terms); internal use only: ask the authors before publishing | 55 M statements: 8 GB N-Triples (est.), NRESE store 3 GB | 1.5 | minutes per engine for NRESE and RDF4J; pySHACL hours (reported scale) | NRESE, Jena, RDF4J, TopBraid SHACL, pySHACL |

### 3.8 GeoSPARQL

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| GeoSPARQL compliance benchmark | 206 queries, conformance | expected answers | 194 of 212 match, 18 disputed (5 Oct) | covered | ready |
| Geographica 2 | spatial selections, joins, aggregates on real data (OSM, CORINE land cover, GADM) and a synthetic scalable set; Strabon, uSeekM, Parliament and a proprietary store published | answers across systems | the spatial index and joins | representative | planned |
| OSM extracts via osm2rdf | QLever's geo queries on country-sized OpenStreetMap | counts across systems | large geometry sets against QLever, which is strong here | later | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| Geographica 2 | not stated (Mercurial repo at strabon.di.uoa.gr); internal use only: ask the authors before publishing | real set a few GB; synthetic scalable | 2 (Java runner) | minutes to an hour per system | NRESE, Jena (GeoSPARQL), RDF4J, QLever (subset), GraphDB, Stardog |
| osm2rdf extracts | ODbL (redistribution with attribution, share-alike) | a country: 100 M-1 B statements | 1 | as WatDiv by size | NRESE, QLever, Virtuoso |

### 3.9 Full-text search

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| LUBMft | keyword search combined with structure, on LUBM with generated text | result sets across systems | text index joined with patterns | representative | planned |
| BEIR, small sets (SciFact, NFCorpus, FiQA) | ranking quality (nDCG@10) and speed; every IR paper reports BM25 on it | nDCG against the published BM25 baseline | ranking quality, and hybrid ranking with vectors (3.13) | representative | – |
| ResearchSpace's search queries | the consumer's real keyword queries | result sets | the product case | later | planned |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| LUBMft | none stated (l3s.de); internal use only: ask the authors before publishing | as LUBM | 1.5 | minutes | NRESE, Jena (text), Virtuoso, QLever, RDF4J, GraphDB |
| BEIR | Apache-2.0 code; per set (SciFact CC-BY-NC, NFCorpus and FiQA see BEIR's table: internal results until checked) | 5 k-60 k documents: MBs | 1 | seconds per set | NRESE, Lucene/Pyserini BM25 as reference |

### 3.10 RDF 1.2 and RDF-star

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| W3C RDF 1.2 and SPARQL 1.2 tests | conformance | expected results | all pass | covered | ready |
| StarBench (QuWeDa 2023) | 56 SPARQL-star queries on annotated data; Jena, Oxigraph, Stardog and GraphDB published (AnzoGraph and Blazegraph failed to load) | counts across systems | triple-term ids and annotation lookups (report item 11) | representative | – |
| The REF benchmark (Orlandi et al. 2021) | reification, singleton properties and RDF-star compared on BKR (biomedical) | counts | which representation queries fastest in NRESE | later | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| StarBench | data CC-BY 4.0, code Apache-2.0 | about 61 M statements (BKR, as the report has it; to confirm) | 1.5 (RDF-star to RDF 1.2 syntax) | minutes per system | NRESE, Jena, Oxigraph, GraphDB, Stardog |

### 3.11 Federation

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| W3C federated query tests | SERVICE conformance | expected results | | covered | ready |
| FedShop (ISWC 2023) | federation as members grow (20 to 200 BSBM-like shops); FedX, CostFed, Semagrow, HeFQUIN, FedUP | answers against the single-store run | source selection and bind joins over SERVICE | representative | planned |
| FedBench; LargeRDFBench | the classic federation sets (9 and 13 datasets, LargeRDFBench to 1 B) | answers | | later | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| FedShop | GPL-3.0 (run, not shipped) | 200 members: a few GB generated | 3 (many endpoints: one NRESE with many repositories, or many containers under one cap) | hours for the full grid; the 20-member point in minutes | NRESE, Jena, Virtuoso, the federation engines |
| LargeRDFBench | AGPL-3.0 | 1 B statements | 3 | hours | – |

### 3.12 Property graphs (G8)

NRESE has no GQL or openCypher yet; these wait for G8, except that SNB's data loads as RDF
today and its interactive reads can be written in SPARQL (labelled as a SPARQL variant).

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| LDBC SNB Interactive v2 | transactional reads and updates on a social network; audited results (TuGraph, TigerGraph and others) | the reference answers of the validation set | the property-graph view over RDF 1.2 against native engines (report item 15) | representative | – |
| openCypher TCK | conformance of the Cypher subset | the TCK's expected results | the subset we claim | representative | – |
| LDBC Graphalytics | BFS, PageRank, WCC, CDLP, LCC, SSSP; audited results | reference outputs | graph algorithms (G8) | representative | – |
| GAP benchmark suite | the same kernels on generated Kronecker and uniform graphs; the standard kernel reference | its verifiers | a fast source for algorithm cases | later (fast-suite source) | – |
| LDBC SNB BI; FinBench | analytical graph queries; financial transactions | reference answers | | later | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| SNB Interactive v2 | Apache-2.0; the LDBC fair-use rule (unaudited = "not an LDBC benchmark result") | SF1 1 GB CSV (about 30 M edges), SF10 10 GB, SF100 on a cluster | 5 (datagen in Spark, driver, a SPARQL or GQL implementation) | SF10: an hour per system | NRESE, Neo4j Community, Memgraph, DuckPGQ, froGQL; Kùzu archived in Oct 2025 |
| openCypher TCK | Apache-2.0 | none | 1 once a parser exists | minutes | as above |
| Graphalytics | Apache-2.0; datasets per graph | XS to L graphs, 0.1-10 GB | 3 | minutes per algorithm and graph | NRESE, Neo4j GDS (licence check), DuckPGQ, GAP reference |
| GAP | BSD-3-Clause | generated, 2^20-2^26 vertices | 0.5 | seconds | as above |

### 3.13 Vector search

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| VIBE (2025) | recall against throughput on modern embeddings (11 in-distribution, 8 out-of-distribution sets), 22 indexes | recall@k against exact k-NN | the index on today's embeddings, not SIFT | representative | – |
| big-ann-benchmarks, filtered track | k-NN with tag filters (YFCC-10M); NeurIPS'23 results | recall@10 | filtered search: SPARQL filters with k-NN, our own advantage to show | representative | – |
| ann-benchmarks | the long-running recall/QPS curves (SIFT-1M, GloVe, Fashion-MNIST) | recall | comparability with every published index | representative | – |
| Hybrid: BEIR with embeddings | keyword plus vector ranking | nDCG | hybrid search in one query | later (3.9) | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| VIBE | MIT; datasets downloadable, some need a GPU to regenerate | 1 M × 768-1024 floats: 3-4 GB per set | 2 | the authors: under 24 h per dataset for all indexes; one index, one set: under 1 h | NRESE, Qdrant, LanceDB, Milvus, pgvector, DuckDB VSS, Faiss |
| big-ann filtered | MIT; YFCC data CC-BY variants | 10 M × 192 bytes: 2 GB | 2 | an hour per system | as above |
| ann-benchmarks | MIT; set licences vary | 0.1-1 GB | 1 | minutes per set and index | as above |

### 3.14 GraphRAG and text-to-SPARQL question answering (G11)

These measure answer quality, not engine speed. Each run costs LLM calls: they need a pinned
model, temperature 0, a token budget, and the API cost recorded per run.

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| GraphRAG-Bench (Xiang et al. 2025) | when graph retrieval helps RAG, by task type; MS GraphRAG, LightRAG, HippoRAG published | answer accuracy against gold | retrieval through the reasoned graph | representative | – |
| data.world chat-with-data (Sequeda et al.) | text-to-SPARQL on an insurance schema, with and without an ontology (54 → 72 % reported) | execution accuracy | whether NRESE's reasoning lifts LLM accuracy (the ontology effect) | representative | – |
| QALD-10 | text-to-SPARQL over Wikidata, GERBIL-scored | F1 against gold answers | the NL-to-SPARQL path on a public KG | representative | – |
| LC-QuAD 2.0; DBLP-QuAD; Spider4SPARQL | larger text-to-SPARQL sets | gold queries' answers | | later | – |
| MultiHop-RAG; STaRK; CRAG; HippoRAG 2's sets | multi-hop and semi-structured retrieval | accuracy | | later | – |
| Transactional semantic verifier (ours, report's paper idea) | invalid commits, repair iterations, latency of LLM-proposed updates checked by OWL and SHACL before commit | the gold KG | a measurement nobody has | later | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| GraphRAG-Bench | MIT | MBs of text | 3 (an embedding model, a pinned LLM) | hours of LLM calls per configuration | NRESE + LLM, MS GraphRAG, LightRAG, HippoRAG 2, Neo4j GraphRAG |
| chat-with-data | Apache-2.0 | tiny (43 questions, a small schema) | 1 | minutes | NRESE + LLM against the published numbers |
| QALD-10 | MIT | Wikidata endpoint (a Wikidata subset or our truthy load) | 2 | an hour | as above |
| CRAG | CC-BY-NC 4.0: research use, results internal until checked | – | – | – | – |
| MultiHop-RAG | ODC-BY | small | 1 | | |

### 3.15 Knowledge graph construction (G10, G11)

| Benchmark | Measures; who publishes | Check | Shows about NRESE | Mark | Now |
|---|---|---|---|---|---|
| Text2KGBench | LLM extraction of triples conforming to an ontology (Wikidata-TekGen, DBpedia-WebNLG) | precision, recall, ontology conformance | SHACL and OWL checks as the conformance oracle | representative | – |
| GTFS-Madrid-Bench; the KGCW challenge (ESWC) | R2RML/RML mapping engines: materialisation from CSV, SQL, JSON, and virtual KGs | the reference KG | mappings and virtual graphs (G10) | representative | – |
| Re-DocRED; BioRED | document-level relation extraction | F1 | extraction feeding the store | later | – |
| Document revisions (ours) | insert and retract facts as documents change | the gold KG per revision | per-commit maintenance driven by extraction | later | – |

| Benchmark | Licence | Data | Setup | Runtime | Systems |
|---|---|---|---|---|---|
| Text2KGBench | Apache-2.0 | small | 2 (LLM) | hours of LLM calls | NRESE + LLM |
| GTFS-Madrid-Bench | Apache-2.0; generated data under the Madrid transport consortium's licence | scales 1-1000 | 2 | minutes per engine | RMLMapper, Morph-KGC, Ontop (virtual), NRESE once G10 lands |
| Re-DocRED | MIT | small | 1 | | |
| BioRED | NCBI release (US government work; check the terms) | small | 1 | | |

### 3.16 Concurrency and soak

| Benchmark | Measures | Check | Mark | Now |
|---|---|---|---|---|
| Commit latency under 0-64 readers (3.3) | p50/p99 per commit, closure complete each time | equals rematerialisation | core | partial |
| SPB's concurrent mode (3.3) | editorial and aggregation agents together | official validator | core | planned |
| BSBM multi-client | query mixes per hour with 1-64 clients | qualification | representative | probes |
| Soak (`probes/soak.py`) | errors, memory slope, handles over hours | the soak graph holds exactly what was committed | covered | ready |
| **The client sweep** (merge checklist §3; measured for no system yet) | `query-mix` with 1, 2, 4, 8, 16, 32 and 64 clients on Sparqloscope's DBLP queries and BSBM explore, and write latency under that read load: throughput against p99, peak memory per concurrent client, throughput per GB. QLever answers one query at a time by default (`--num-simultaneous-queries` 1) and Virtuoso has its `ServerThreads`: both run with their defaults on the defaults track and raised on the best-configuration track (`QLEVER_SIMULTANEOUS_QUERIES` to 16; Virtuoso's threads and kept connections by the number of clients) | answer counts as in the sequential run | core | the fast case `clients-sweep` (social network, lookups) and `writes-under-readers`; the full case planned (needs Sparqloscope and BSBM) |
| Caching on a repeating log | a realistic query log replayed in order, caches off and on: QLever caches every plan subtree, NRESE whole results (the caching work package) | answers as without the cache | representative | the fast case `cache-replay` (a power-law log over the social network); a real log (HisQu, Wikidata's) planned |

Costs: our own data (LUBM 10 and 100 in the volume); a curve of 5 reader counts × 10 min
per system; the clients on separate cores (`--cpuset-cpus` on Linux). The client sweep on
DBLP: the load (NRESE 3 min, QLever 10 min, est.) plus 7 levels × 60 s × 2 tracks per system,
about 30 min per system. This is QLever's and Virtuoso's home turf.

### 3.17 Larger than memory

| Benchmark | Measures | Check | Mark | Now |
|---|---|---|---|---|
| Memory-budget series (report item 20): LUBM 1000 load, reasoning and queries under 16, 12, 8, 6, 4, 2 GB caps | the slowdown curve, or where it stops | the same closure and answers as uncapped | core | a bulk load under its budget only: the fast cases `mem-load-2g-spill` and `mem-load-20m-2g-spill` |
| WDBench under a cap | real queries on 1.2 B statements with less RAM than the data | counts | representative; later, on a cluster | – |
| Wikidata truthy | 8 B statements on one node | counts | later (a cluster) | – |

Costs: LUBM 1000 is in the volume (24.7 GB); six points × (82 s to a few times that) per
run: about 1 h per system and repetition. Only systems with a memory limit of their own
(NRESE's budgets, QLever's sort memory, JVM heaps) degrade; the others are killed at the
cap, which is a result too (`failed`, never a time).

### 3.18 Distribution (G6)

No published protocol exists for distributed maintenance with deletions (report item 12).
The candidates are the scale tiers above, run on a cluster once tier 1 (leader reasons,
replicas serve) exists: LUBM 8000 (about 1.1 B asserted, 0.7 B inferred, est.), WatDiv 1 B,
WDBench; replica read modes measured as staleness and latency. Mark: representative (LUBM
8000 and WatDiv 1 B), later; setup 3 days on top of the kits; data 200-300 GB on node-local
scratch.

## 4. Systems

Licensed systems (GraphDB, RDFox, Stardog, AnzoGraph, AllegroGraph) run on our machines
only; their results stay local (`publish = permission`) until the vendor agrees in writing
([competitors/README.md](competitors/README.md)). "Setup" is days to a first checked run
through an adapter.

| System | Licence | Publish | Covers | Setup | Resources, notes | Now |
|---|---|---|---|---|---|---|
| QLever | Apache-2.0 | free | SPARQL, text, geo | 0 | index build needs sort memory (8 GB set); smallest stores measured | in suite |
| Oxigraph 0.5 | MIT/Apache-2.0 | free | SPARQL, RDF 1.2 | 0 | RocksDB; 17.8 GB load peak on DBpedia core | in suite |
| Virtuoso 7 OS | GPL-2.0 | free | SPARQL, text, geo | 0 | 16 GB buffers set | in suite |
| Jena 6.2 (TDB2, Fuseki, rules, SHACL, GeoSPARQL, text) | Apache-2.0 | free | SPARQL, rules, SHACL, geo, text | 0 | 16 GB heap; slowest loader | in suite |
| RDF4J native store | EDL-1.0 | free | SPARQL, RDFS, SHACL | 0 | | in suite |
| Nemo | Apache-2.0 | free | Datalog | 0 | single-threaded (both papers) | in suite |
| owlrl | W3C | free | reference closure | 0 | correctness only | in suite |
| HermiT, Openllet, Konclude, ELK | LGPL-3.0 / Apache-2.0; AGPL-3.0 or commercial (dual); LGPL-3.0 (reported); Apache-2.0 | free | DL | 0 | DL kit image | in kit |
| MillenniumDB | GPL-2.0 | free | SPARQL, paths (WDBench's authors) | 1 | | to add (WDBench) |
| Tentris | Apache-2.0 | free | SPARQL (WCOJ, hypertries) | 1 | in-memory | to add (WatDiv) |
| Ontop | Apache-2.0 | free | OWL 2 QL, OBDA | 2 | needs PostgreSQL | to add (NPD) |
| VLog / GLog | Apache-2.0 | free | Datalog | done | GLog's single-thread lead (reported); images from pinned commits (`reasoning/datalog/vlog`) | in the Datalog kit |
| Soufflé | UPL-1.0 | free | Datalog | done | compiled programs; 2.5 from the checksummed release (`reasoning/datalog/souffle`) | in the Datalog kit |
| PAGOdA | to check | free | QA beyond RL | 1.5 | JVM | to add |
| Rust rivals: maplib, whelk-rs, horned-owl, froGQL; sparq | Apache-2.0; MIT; LGPL-3.0; MIT; MIT (vendored encoding) | free | SPARQL/Datalog; EL; OWL I/O; GQL | 1 each | | sparq's encoding in Nemo |
| Neo4j Community | GPL-3.0 | free | Cypher | 1 | JVM | to add (SNB) |
| Memgraph | BSL 1.1 and Memgraph Enterprise Licence | check the terms | Cypher | 1 | in-memory | to add |
| FalkorDB | SSPL 1 | check the terms | Cypher | 1 | | later |
| DuckPGQ | MIT | free | SQL/PGQ | 1 | | to add |
| Kùzu | MIT | free | Cypher | – | repository archived 10 Oct 2025 | skip |
| Qdrant, LanceDB, Milvus | Apache-2.0 | free | vectors | 1 each | Milvus needs etcd and MinIO | to add (two of them) |
| pgvector / pgvectorscale | PostgreSQL | free | vectors in SQL | 1 | | to add |
| DuckDB VSS, Faiss, cuVS | MIT; MIT; Apache-2.0 | free | vectors (library baselines) | 0.5 each | cuVS needs the GPU | Faiss to add |
| MS GraphRAG, LightRAG, HippoRAG 2, Neo4j GraphRAG, AWS GraphRAG Toolkit | MIT; MIT; MIT; Apache-2.0; Apache-2.0 | free | GraphRAG stacks | 2 each | LLM costs | later |
| Morph-KGC, RMLMapper | Apache-2.0; MIT | free | KG construction | 1 | | later |
| GraphDB 11.5 | Ontotext Free licence | permission | everything SPARQL, rules, SHACL | 0 (adapter exists) | needs the licence file | in suite |
| RDFox 7.6 | evaluation licence | permission; papers reported to OST | rules, maintenance | 0.5 | no licence yet | adapter, never run |
| Stardog | commercial | permission | QL rewriting, rules | 2 | no adapter | – |
| AnzoGraph 3.5 | CSI EULA | permission | SPARQL, RDFS-plus | 0.5 | 8 GB RAM unregistered | scorecard only |
| AllegroGraph | commercial (free tier, 5 M statements) | permission | SPARQL, rules | 2 | the free tier caps size | – |
| Oracle RDF, Amazon Neptune, Spanner Graph | commercial cloud | permission | SPARQL, openCypher, GQL | 3 | cloud cost per hour; never on our machines | later |

## 5. What it costs in total

| Set | Setup | Disk (new) | One full run on the development machine or the checks host |
|---|---|---|---|
| Already ready (basics, LUBM, OWL2Bench, write scaling, DL kit) | 0 | 0 (63 GB present) | about 8-10 h for all systems, 3 repetitions |
| Core additions: Sparqloscope, SPB, commit under readers, SSPE, Claros-L, LUBM batches, memory-budget series | 12 days | 60 GB (SPB 256 M, Claros) | about 10 h |
| Representatives without a G8/G10/G11 dependency: WatDiv, WDBench, BSBM, real ontologies, TC/SG/CSPA, OWL2Bench EL/DL, PAGOdA, NPD, LUBM∃, ERA-SHACL, Geographica 2, LUBMft, BEIR, StarBench, FedShop, VIBE, big-ann filtered, ann-benchmarks | 30 days | 230 GB (WDBench 150, WatDiv 15, BSBM 25, rest small): above the 300 GB budget with the present 63 GB, so WDBench lives on a cluster or replaces Wikidata lexemes | 20-30 h |
| Representatives waiting on capabilities: SNB, openCypher TCK, Graphalytics (G8); GTFS/KGCW (G10); GraphRAG-Bench, chat-with-data, QALD-10, Text2KGBench (G11) | 20 days | 20 GB | plus LLM costs |

## 6. The fast suite (built; benches/fast)

The benchmarks above take hours and run in bulk. The fast suite is the opposite: many small
cases, each 10-300 s, all of them in under an hour on the development machine, run like unit tests for
performance ([fast/README.md](fast/README.md)). Each case is one bottleneck, on generated
data with a fixed seed or a pinned file, checked before its time counts, with time and
peak memory under a memory cap and, where a plan or engine path should handle it, that
path asserted. Results go to `baselines/fast/` (our hosts' to the private overlay's) and are
compared beyond a confidence interval.

**Who runs a case**:
- **NRESE runs every case:** every reasoning profile (rdfs, rdfs-full, rdfs-plus,
  owl-horst, owl2-ql, owl2-rl, N3 rules, compact equality, EL, DL), every feature,
  operator and route. Each case keeps its own NRESE baseline.
- **Competitors run only what they support, under the same semantics,** and their times
  count only when their answers equal NRESE's. The stores without reasoning (QLever,
  Oxigraph, Virtuoso) run the plain cases, and the reasoning cases' queries on NRESE's
  exported closure (`closure`): the query side on equal terms, and what reasoning buys.
  Beside that, they run the reasoning cases' queries rewritten by NRESE's own OWL 2 QL
  rewriter and printed as SPARQL (`rewritten`; never by hand): property paths as the
  headline form, `VALUES` lists of NRESE's hierarchy as the second; NRESE runs the path form
  with reasoning off as well. Answer counts equal NRESE's before a time is compared. RDFS,
  OWL 2 QL and property axioms between named individuals are expressible this way; RL and EL
  only per query; `sameAs`, DL and recursive RL/EL rules are not, and are reported per system
  as "not expressible" (QLever has no reasoning, per its maintainers on 1 February 2026; three
  RDFS/RL pull requests, #2904, #2905 and #2907, are open and unmerged).
- **Each case declares its comparators** (`system: semantics`) in its group's file under `cases/`; the
  table below is generated from it (`fast.py table --write`), and `fast.py compete` picks
  the comparators from it. A case only NRESE can run has no comparator: its own column.
- **Home turf:** a win counts only where NRESE beats each competitor on what that
  competitor does best. Each open competitor has at least one case on its own turf,
  chosen from what the literature wiki documents (QLever: large read-only data, large
  results and text; Konclude: DL classification; ELK: EL classification; Openllet: DL
  consistency; Nemo: Datalog; HermiT: hypertableau classification) or, where the wiki is
  thin (Jena, Virtuoso, Oxigraph, RDF4J, GLog/VLog), from these examples: Jena's bulk
  load and rules, Virtuoso's many small concurrent requests, Oxigraph's small embedded store
  opened for a first query, RDF4J's small transactions, GLog/VLog's single-threaded
  materialisation (no runner yet: Nemo stands in).

Frontier cases expect a known limit (`outcome`): they show the gap until it closes, and a
fix shows as a changed status.

**The performance phase**: every level it optimises has cases that
show a gain or a regression there, deciding by deterministic counts and routes where they
can and by times where they must ([fast/README.md](fast/README.md), "a case per level"):
kernels (128-bit sorts, intersections of skewed lengths), layout (bytes per statement under
each encoding), allocation and peak per phase, operators, plans (q-error), parsing and
rewriting of large and nested queries, rule work (bindings, probes, candidates and new facts
per materialisation), equality (cascades, giant classes, merges and splits), deletion tails
(p99), the DL pipeline's phases and subsumption checks, loads by thread count and reopening.
The micro-benchmarks follow what the fastest systems publish (research notes R3-S4, R3-S1,
R3-S2, R3-S3, R3-G1, Store-2, DL-D, DL-F of the literature wiki) and the investigation of 6
October (its §5, all nine items).

**QL rewriting and the DL mode**: `ql-owl2bench` asserts the
tree-witness rewrite on the OWL2Bench queries that need it and its absence on the others.
The `dlmode-*` cases run the `owl2-dl` mode: LUBM 1's queries with each answer's status and
the path that decided it, commits under it, and the consistency gate on commit (the RL check
in `dlmode-reject`, the hypertableau in `dlmode-reject-dl`). The `classify-store-*` cases
time the store's classification (`/classification`) and assert its engine (the context core,
the tableau). Pairs that hang are recorded in their case (`hangs`) and not run again.

<!-- fast-cases:start (fast.py table --write) -->
| Case | Area | NRESE runs | Comparators (system: semantics) | Home turf of | Measures |
|---|---|---|---|---|---|
| `rl-hierarchy` | reasoning | owl2-rl | nemo: owl2-rl, graphdb: owl2-rl, qlever: closure, oxigraph: closure, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | a 5,461-class tree and a 1,000-class spine over 1 M typed instances: deep hierarchies cost the rule joins far more than LUBM's (67 s for 9.7 M inherited types with a 1,500 spine, 6 Oct 2026, against 5 s for LUBM 100's 8.7 M) |
| `rdfs-hierarchy` | reasoning | rdfs | jena: rdfs, rdf4j: rdfs, graphdb: rdfs, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | the same hierarchy under RDFS |
| `rl-hierarchy-small` | reasoning | owl2-rl | none: NRESE's own column |  | a 15-class tree and a 1,000-class spine over 1,000 typed instances: the rule joins' fixed costs where the data is small (PR #34's guard timing) |
| `ql-hierarchy-small` | reasoning | owl2-ql | none: NRESE's own column |  | the same small hierarchy answered by OWL 2 QL rewriting: the rewriting's cost per query over a 1,000-class spine (PR #48's timing) |
| `rl-clique` | reasoning | owl2-rl | nemo: owl2-rl, jena: owl-horst (hangs), graphdb: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | a symmetric and transitive property closing 40 random trees of 300 to cliques (3.6 M pairs) |
| `rl-sameas` | reasoning | owl2-rl | nemo: owl2-rl, graphdb: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | owl:sameAs chains: 20,000 groups of 10, a value each, spread to the group (equality by representatives, expanded in the stack) |
| `rl-sameas-compact` | reasoning | owl2-rl | qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | the same sameAs groups with the stack kept over representatives (equality = compact) |
| `rl-sameas-replicate` | reasoning | owl2-rl | none: NRESE's own column |  | the same sameAs groups with equality by replication (Equality::run): every fact copied to each member (PR #91's timing) |
| `rl-chain` | reasoning | owl2-rl | nemo: owl2-rl, jena: owl-horst (hangs), graphdb: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | two chains of 2,500 nodes along a transitive property (6.2 M pairs) |
| `rl-lubm100` | reasoning | owl2-rl | nemo: owl2-rl, jena: owl-horst, graphdb: owl2-rl, qlever: closure, oxigraph: closure, virtuoso: closure, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | LUBM 100 (13.4 M asserted, 8.7 M inferred) and its 14 queries: the headline materialisation |
| `rl-owl2bench` | reasoning | owl2-rl | nemo: owl2-rl, jena: owl-horst (hangs), graphdb: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | OWL2Bench RL-1: a 1.3 M-pair symmetric-transitive clique from a real TBox, 22 queries |
| `rl-single-thread` | reasoning | owl2-rl | nemo: owl2-rl | GLog/VLog (no runner: Nemo stands in) | LUBM 10 on one thread: materialisation without parallelism |
| `rdfs-full-lubm10` | reasoning | rdfs-full | qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | LUBM 10 under every RDFS rule and the axiomatic triples |
| `rdfs-plus-lubm10` | reasoning | rdfs-plus | graphdb: rdfs-plus, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | LUBM 10 under RDFS-Plus |
| `horst-lubm10` | reasoning | owl-horst | jena: owl-horst, graphdb: owl-horst, anzograph: owl-horst, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten | Jena | LUBM 10 under OWL-Horst (pD*) |
| `ql-lubm10` | reasoning | owl2-ql | graphdb: owl2-ql, stardog: owl2-ql, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | LUBM 10 under OWL 2 QL, materialised |
| `ql-memberships-reuse` | reasoning | owl2-ql | none: NRESE's own column |  | 100 restrictions with 100 individuals asserted to be in each, queried with the OWL 2 QL rewriting on one snapshot: the compiled schema reused |
| `ql-memberships-data-commits` | reasoning | owl2-ql | none: NRESE's own column |  | the same with 400 commits of an ordinary edge (added, then removed) and a reader running the queries meanwhile: each new snapshot's first query reads the schema again |
| `ql-memberships-type-commits-wide` | reasoning | owl2-ql | none: NRESE's own column |  | 1,000 restrictions with 10 members each, and 400 commits of memberships (each adds one to every restriction on S0, then removes it) with a reader: the schema read and compiled again per membership revision |
| `ql-memberships-type-commits-deep` | reasoning | owl2-ql | none: NRESE's own column |  | 10 restrictions with 1,000 members each, and the same membership commits with a reader: few expressions, many memberships per expression |
| `custom-tc` | reasoning | custom | nemo: custom, jena: custom, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten | Nemo | transitive closure of a random graph (2,000 nodes, 3,000 edges) as Notation3 user rules |
| `custom-two-classes` | reasoning | custom | none: NRESE's own column |  | one Notation3 user rule over 20,000 people and 4,000 courses: a person who takes a course is a student. Its two class conditions meet only through the statement between them, so the order in which the rule's conditions are joined is what the case measures: read one after the other, the classes pair every person with every course |
| `commits-readers` | maintenance | owl2-rl | graphdb: owl2-rl |  | 4,000 one-person commits added then removed under OWL 2 RL, with 8 readers running queries |
| `commits-rdfs` | maintenance | rdfs | graphdb: rdfs |  | the same commits under RDFS, without readers |
| `commits-first-read-rdfs` | maintenance | rdfs | none: NRESE's own column |  | a reader's first query after each of 2,000 one-statement commits under RDFS, run by the thread that committed as soon as its commit returns. The time is that whole read, its query's own cost included (first_reads.again_p50_ms has that cost, from the same query run once more). The query asks for the inferred statements the commits change and always finds some, 21 at most |
| `commits-first-read-rl` | maintenance | owl2-rl | none: NRESE's own column |  | the same first reads under OWL 2 RL, each timed whole |
| `commits-plain` | maintenance | none | rdf4j: plain, oxigraph: plain, jena: plain | RDF4J | 20,000 commits without reasoning: the store's own write path, 4 readers alongside |
| `commits-disk` | maintenance | none | none: NRESE's own column |  | 4,000 commits of three statements, first added, then removed, by one writer: in memory, and on a store on disk, which syncs its log at each commit. disk.probe_p50_ms, taken between the commits, is the disk's own share at the same time: as many bytes appended to a file and synced. Two versions are compared commit against commit, in turns, on one host with a quiet disk |
| `commits-disk-rdfs` | maintenance | rdfs | none: NRESE's own column |  | commits-disk with an RDFS closure that each commit maintains. Beside it, a small file replaced durably (disk.marker_write_ms, and disk.marker_write_many_ms in a directory of 10,000 files): what the product's own write of such a file, as it stands, costs the disk, the syncs of the directories above included. It moves with the disk, so only a range over several runs says something |
| `commits-large-schema` | maintenance | owl2-rl | none: NRESE's own column |  | 5,000 one-person inserts under OWL 2 RL over 30,000 classes that no commit touches: a commit's cost follows its change, not the schema's size |
| `deletes-layered` | maintenance | owl2-rl | graphdb: owl2-rl |  | 6 deletions in a layered graph whose facts have many derivations (after SSPE): 4-10 s each on 6 Oct 2026 |
| `deletes-clique` | maintenance | owl2-rl | graphdb: owl2-rl |  | 4 edge deletions splitting a 300-node symmetric-transitive clique (the worst case for proofs) |
| `support-copies-8` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, each target derivable from 8 graphs alone (8 sets), capped at 16 (all kept) and every set kept |
| `support-copies-8-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, each target derivable from 8 graphs alone (8 sets), capped at 4 |
| `support-copies-16` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, each target derivable from 16 graphs alone (16 sets: the default cap), capped at 16 (all kept) and every set kept |
| `support-copies-16-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, each target derivable from 16 graphs alone (16 sets: the default cap), capped at 4 |
| `support-copies-17` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, each target derivable from 17 graphs alone (one past the default cap), every set kept |
| `support-copies-17-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, each target derivable from 17 graphs alone (one past the default cap), capped at 4 and 16 |
| `support-update-committed` | access | owl2-rl | none: NRESE's own column |  | a supported reader's own INSERT … WHERE on the committed state (u1: every ex:D it derives, read through its view), applied through the pipeline |
| `support-update-pending` | access | owl2-rl | none: NRESE's own column |  | a supported reader's own two-operation request (u2): its second WHERE reads the state the first left, through its view, applied through the pipeline |
| `support-pending-read` | access | owl2-rl | none: NRESE's own column |  | a supported reader's tally of ex:D and its markers in a client transaction with u2 pending: its operations replayed on its view, the tally on the state they leave |
| `support-copies-256` | access | owl2-rl | none: NRESE's own column |  | support sets: 1,000 subjects, each target derivable from 256 graphs alone (256 sets), every set kept |
| `support-copies-256-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 1,000 subjects, each target derivable from 256 graphs alone (256 sets), capped at 4 and 16 |
| `support-product-64` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, the schema in 8 graphs and each subject's type in 8 others (64 sets), every set kept |
| `support-product-64-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 5,000 subjects, the schema in 8 graphs and each subject's type in 8 others (64 sets), capped at 4 and 16 |
| `support-product-256` | access | owl2-rl | none: NRESE's own column |  | support sets: 2,000 subjects, the schema in 16 graphs and each subject's type in 16 others (256 sets), every set kept |
| `support-product-256-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 2,000 subjects, the schema in 16 graphs and each subject's type in 16 others (256 sets), capped at 4 and 16 |
| `support-product-1024` | access | owl2-rl | none: NRESE's own column |  | support sets: 1,000 subjects, the schema in 32 graphs and each subject's type in 32 others (1,024 sets), every set kept |
| `support-product-1024-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 1,000 subjects, the schema in 32 graphs and each subject's type in 32 others (1,024 sets), capped at 4 and 16 |
| `support-product-4096` | access | owl2-rl | none: NRESE's own column |  | support sets: 500 subjects, the schema in 64 graphs and each subject's type in 64 others (4,096 sets), every set kept |
| `support-product-4096-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 500 subjects, the schema in 64 graphs and each subject's type in 64 others (4,096 sets), capped at 4 and 16 |
| `support-product-4096-limit` | access | owl2-rl | none: NRESE's own column |  | support sets: 8,000 subjects with 4,096 sets each under a 3 GB cap: where keeping every set passes the memory limit, every set kept |
| `support-product-4096-limit-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 8,000 subjects with 4,096 sets each under a 3 GB cap: where keeping every set passes the memory limit, capped at 16 |
| `support-ladder-16` | access | owl2-rl | none: NRESE's own column |  | support sets: 2,000 sameAs chains of 4 links, each link in 2 graphs (16 sets), capped at 16 (all kept) and every set kept |
| `support-ladder-16-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 2,000 sameAs chains of 4 links, each link in 2 graphs (16 sets), capped at 4 |
| `support-ladder-256` | access | owl2-rl | none: NRESE's own column |  | support sets: 500 sameAs chains of 8 links, each link in 2 graphs (256 sets), every set kept |
| `support-ladder-256-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 500 sameAs chains of 8 links, each link in 2 graphs (256 sets), capped at 4 and 16 |
| `support-ladder-4096` | access | owl2-rl | none: NRESE's own column |  | support sets: 100 sameAs chains of 12 links, each link in 2 graphs (4,096 sets), every set kept |
| `support-ladder-4096-capped` | access | owl2-rl | none: NRESE's own column |  | support sets: 100 sameAs chains of 12 links, each link in 2 graphs (4,096 sets), capped at 4 and 16 |
| `dl-transitive` | dl | dl | hermit: dl, openllet: dl, konclude: dl | Openllet | 18 definitions C ≡ ∃hasPart.D over a transitive hasPart in a cycle (ore_ont_10212's shape): time grows exponentially with their number |
| `dl-transitive-400` | dl | dl | none: NRESE's own column |  | the same shape with 400 definitions, asked of the tableau's search alone, without the parts of the server that decide before it: the search's frontier. What a user gets is dl-transitive-400-consistency |
| `dl-transitive-200-consistency` | dl | dl | konclude: dl | Konclude | dl-transitive's shape with 200 definitions, asked as a user asks: loaded into a fresh server under OWL 2 DL as one write, in which it decides the ontology's consistency; then its word. The time is that write |
| `dl-transitive-400-consistency` | dl | dl | konclude: dl | Konclude | dl-transitive's shape with 400 definitions, asked as a user asks: loaded into a fresh server under OWL 2 DL as one write, in which it decides the ontology's consistency; then its word. The time is that write |
| `dl-transitive-200-classify` | dl | dl | konclude: dl | Konclude | dl-transitive's shape with 200 definitions, classified as a user asks for it: loaded into a fresh server, then GET /dataset/classification. The time is that request alone; the memory holds the load |
| `dl-transitive-400-classify` | dl | dl | konclude: dl | Konclude | dl-transitive's shape with 400 definitions, classified as a user asks for it: loaded into a fresh server, then GET /dataset/classification. The time is that request alone; the memory holds the load |
| `dl-number` | dl | dl | hermit: dl, openllet: dl, konclude: dl |  | qualified number restrictions met exactly: ≥ 40 R.(B1 ⊔ B2) with ≤ 20 of each, on 200 individuals |
| `dl-nominals` | dl | dl | hermit: dl, openllet: dl, konclude: dl |  | nominals: a ring of 10,000 nodes coloured from {colour0, colour1, colour2}, neighbours different |
| `dl-datatypes` | dl | dl | hermit: dl, openllet: dl, konclude: dl |  | at least 256 values of xsd:byte (consistent) and 257 (inconsistent): the datatype theory's clique check; a comparison with another system times the first file alone |
| `dl-roles` | dl | dl | hermit: dl, openllet: dl, konclude: dl |  | 5,000 universals over the automaton of a transitive role with 200 subroles (ore_ont_1066's shape): about 6 clauses each |
| `dl-keys-100` | dl | dl | none: NRESE's own column |  | HasKey over one transitive property, 100 named members: inconsistent by the key and one difference |
| `dl-keys-400` | dl | dl | none: NRESE's own column |  | the same key, 400 members |
| `dl-keys-1200` | dl | dl | none: NRESE's own column |  | the same key, 1,200 members |
| `dl-keys-2400` | dl | dl | none: NRESE's own column |  | the same key, 2,400 members |
| `dl-keys-8x3` | dl | dl | none: NRESE's own column |  | a key over three transitive properties, 8 members |
| `dl-keys-128x3` | dl | dl | none: NRESE's own column |  | a key over three transitive properties, 128 members |
| `dl-number-fragment` | dl | dl | none: NRESE's own column |  | the number shortcut's supported fragment: D = {d} with exactly two p-predecessors, each with exactly three q-predecessors (PR #38's timing) |
| `el-shallow-existentials` | dl | el | none: NRESE's own column |  | OWL 2 EL reading of 50,000 existential restrictions (A_i disjoint from ∃partOf.B_i under a 60-role hierarchy): saturation is small, so normalisation shows (#78's timing) |
| `el-classify` | dl | el | elk: el, konclude: dl, hermit: dl, openllet: dl | ELK | OWL 2 EL classification of 20,000 random classes with existentials, definitions, a role hierarchy, a transitive role and a chain |
| `el-classify-endpoint` | dl | el | none: NRESE's own column |  | el-classify's ontology classified as a user asks for it: loaded into a fresh server (PUT /dataset/data?default), then GET /dataset/classification. The time is that request alone; the memory is the server's scope's peak, the load included, not the classification's alone |
| `el-classify-irregular` | dl | el | elk: el, konclude: dl | ELK | the same EL ontology with an irregular role chain (r1 ∘ r2 ⊑ r3, r3 ⊑ r1): outside OWL 2 DL and OWL 2 EL, which keeps the regularity of Structural Specification §11.2 (Profiles §2.2.6) |
| `horn-classify` | dl | dl | hermit: dl, konclude: dl, openllet: dl | Konclude | classification of 1,500 Horn classes beyond EL (inverse roles, universals) by the context core |
| `canon-twins` | dl | canonical | none: NRESE's own column |  | blank-node canonicalisation: 3,000 equal children and 200 rings of 12, under two labellings (time grows with the square of the twins: 2,000 0.6 s, 8,000 12.7 s on 6 Oct 2026) |
| `mem-load-2g` | memory | none | none: NRESE's own column |  | a 10 M-statement bulk load into memory in a 2 GiB container: its 256 MiB budget has no effect without a store on disk, so nothing spills (mem-load-2g-spill spills) |
| `mem-load-20m-2g` | memory | none | none: NRESE's own column |  | a 20 M-statement load into memory in 2 GiB: its 512 MiB budget has no effect without a store on disk, so nothing spills (mem-load-20m-2g-spill spills) |
| `mem-load-2g-spill` | memory | none | none: NRESE's own column |  | a 10 M-statement bulk load into a new store on disk in a 2 GiB container, spilling past a 256 MiB budget |
| `mem-load-2g-disk` | memory | none | none: NRESE's own column |  | mem-load-2g-spill's load without a budget: a 10 M-statement bulk load into a new store on disk in a 2 GiB container, nothing spilled |
| `mem-load-20m-2g-spill` | memory | none | none: NRESE's own column |  | a 20 M-statement bulk load into a new store on disk in 2 GiB, spilling past a 512 MiB budget |
| `mem-reason-2g` | memory | owl2-rl | none: NRESE's own column |  | LUBM 10 materialised (OWL 2 RL) and queried in a 2 GiB container |
| `mem-reason-lubm100-2g` | memory | owl2-rl | none: NRESE's own column |  | LUBM 100 materialised in a 2 GiB container: the frontier until reasoning spills |
| `load-entities` | load | none | jena: plain, qlever: plain, oxigraph: plain, virtuoso: plain | Jena | bulk load of 20 M statements (the harness's entity shape) into memory |
| `upload-graph-nt` | load | none | none: NRESE's own column |  | a Graph Store PUT of 1 M N-Triples statements (the harness's entity shape) into a fresh store, through the mutation pipeline as the server applies it |
| `upload-graph-ttl` | load | none | none: NRESE's own column |  | the same 1 M statements as Turtle with compact prefixed names, sent as a Graph Store PUT: an upload whose terms are written once and expanded per statement |
| `upload-statements-contexts` | load | none | none: NRESE's own column |  | RDF4J's statements Add of 1 M N-Triples statements with three context parameters: each statement into three graphs, 3 M quads |
| `upload-transaction-delete` | load | none | none: NRESE's own column |  | an RDF4J transaction's DELETE of 1 M statements from their graph: the body's arrival, a read inside the transaction, the commit |
| `open-first-query` | load | none | oxigraph: plain | Oxigraph | a 1 M-statement store on disk: open it in a fresh process and answer four point lookups (open plus first executions) |
| `reopen-killed` | load | none | none: NRESE's own column |  | a store of 600,000 statements whose process was killed after 20,000 commits of three: open it in a fresh process, which replays the log, and answer for the last person committed. The log ends whole: a crash in the middle of a write, which leaves a torn end, isn't in it. The machine kept running: cold_ms is a new process's open and first answer, but the files are read from memory, so a restart after a crash of the machine isn't what is timed |
| `reopen-killed-rdfs` | load | rdfs | none: NRESE's own column |  | reopen-killed with an RDFS closure that each commit maintained, whose changes the log holds too: the answer needs an inferred type and an inferred link. Whether the inferences are current is asked after the open, as the server does, and timed apart (reopen.settle_ms); a rebuild fails the case. The machine kept running: cold_ms is a new process's open and first answer, but the files are read from memory, so a restart after a crash of the machine isn't what is timed |
| `q-star` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | 5-way stars: a selective one and a count over all people |
| `q-chain` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | 4-hop chains from one person, and a chain through posts and likes |
| `q-cycles` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | counts of directed triangles and 4-cycles in the follows graph |
| `q-snowflake` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | a snowflake: posts with author, tag and likes, each joined further and filtered |
| `q-paths` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | property paths: a tag's ancestors, the people one reaches, the closure's size, a tag's descendants |
| `q-path-ends` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | is there a path from one person to another, asked among 300 k people who all reach each other: to a direct neighbour, to the one a breadth-first search finds last, and to one that others follow but this person never reaches; beside them the whole search from the same person, counted. The time is the four medians' sum |
| `q-path-teams` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | everyone whom each member of a team reaches, counted: from 100, 4,000 and 4,500 of 5,000 people who all reach each other. Today the product searches from each alone up to 4,096 starting values, and above that it reads the edges once: 4,000 and 4,500 ask nearly the same in the two ways. The time is the three medians' sum |
| `q-construct` | query | none | none: NRESE's own column |  | a CONSTRUCT over a million rows, written whole as N-Triples: once every row gives a triple of its own, once eight rows on average give the same one (125,000 triples); beside them the same million rows as a SELECT. The time is the three medians' sum; the time to the first byte is not in it, it needs a server |
| `update-where-1` | maintenance | none | none: NRESE's own column |  | one `DELETE/INSERT ... WHERE` that matches one person, without reasoning, in memory: 20,000 updates, one commit each, move the person from stage to stage, never back. The time is the median commit, its WHERE included; the commits' own peak is phase_peaks.commits |
| `update-where-1k` | maintenance | none | none: NRESE's own column |  | one `DELETE/INSERT ... WHERE` that matches 1,000 people, without reasoning, in memory: 200 updates, one commit each, move the same people from stage to stage, never back. The time is the median commit, its WHERE included; the commits' own peak is phase_peaks.commits |
| `update-where-100k` | maintenance | none | none: NRESE's own column |  | one `DELETE/INSERT ... WHERE` that matches 100,000 people, without reasoning, in memory: 20 updates in each of five processes, one commit each, move the same people from stage to stage, never back. A commit this large leaves its merge to the background, where it can overlap the next commit, for longer or shorter. The time is the median commit, its WHERE included; the commits' own peak is phase_peaks.commits |
| `q-sideways` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | LIMIT pushed into a join, a VALUES-seeded star, EXISTS as a set |
| `q-large-result` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain | QLever | large results serialised: 2.4 M follows edges, 600 k dated posts |
| `q-topk` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | ORDER BY with LIMIT over 600 k scores and 300 k dates |
| `q-topk-shapes` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | what a top-k's shape costs, over q-topk's data: OFFSET, heavy ties, k = 1, the top 20 of 259 k groups by count (counting them included), a LIMIT above the input; and k = 100 over 7 k, 55 k and 600 k rows (n1 to n3) |
| `q-topk-computed-key` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | ORDER BY with LIMIT 100 on a key computed for every row, over q-topk's data: a key of mixed terms, one of integers and decimals, and a number cut from an IRI, up and down. The time is the key's computation with its ordering, and nearly all of it the computation: q-topk-shapes times the ordering |
| `q-after-commits` | query | none | none: NRESE's own column |  | ordinary queries on a store as loaded (1 index run) and again after 1 small commit (@one: 2 runs), 100 (@hundred: only 4 runs today, since small commits merge among themselves), and 2 more that replace a loaded title (@edited: 5 runs today, a deletion among them). No commit changes an answer, so a query's time against its own on the loaded store is the state's cost. Two groups, by name: untouched-* read only predicates that no commit writes, touched-* read some that each of the first 100 writes, a new post's. The edit writes titles alone: only touched-untitled reads the range with the deletion, the others meet one more run |
| `q-exists-few-rows` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | does EXISTS, NOT EXISTS or MINUS cost by its few outer rows or by the store? From 1 and 15 people, over one pattern (600 k posts) and, from 15, over a join of two; beside each the same question as an OPTIONAL (*-as-optional), which starts from the rows. The control-heavy-* queries are the control: one outer row whose key has very many matches (a tag on 55 k posts, the class of 300 k people), where starting from the row and reading them all is the dear way |
| `q-limit-shapes` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | do LIMIT 10 and ASK stop once they have their rows? LIMIT 10 over an expression in the SELECT, a UNION of 600 k and 1.2 M rows, an OPTIONAL and a join of three patterns, and ASK over the UNION; limit-pattern and ask-pattern, the first pattern alone, are the forms that do stop |
| `q-distinct-selective` | query | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | does DISTINCT make a query with a selective start read more? A person's follows with an OPTIONAL, the posts of 15 people over two patterns, and posts counted per followed person over an OPTIONAL, each without DISTINCT and with it (*-distinct). No row repeats, so both forms have one answer and the difference is the way there |
| `op-group` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | COUNT … GROUP BY on one pattern, NOT EXISTS by a group walk, COUNT DISTINCT |
| `op-aggregates` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | AVG, MAX, SUM and HAVING over a join; a grouped count ordered and cut |
| `op-group-concat` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | GROUP_CONCAT of 300 k names into 1,000 groups, aggregated in parallel, each query within the server's default limits: the workers' grants refill at the request's envelope |
| `op-optional` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | OPTIONAL-heavy: two optionals over 600 k posts, nested optionals |
| `op-negation` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | MINUS and NOT EXISTS over all people |
| `op-strings` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | CONTAINS, STRSTARTS and LANG over 300 k names |
| `lazy-text-order` | operator | none | none: NRESE's own column |  | the first STRSTARTS over 180 k people's names in a fresh process: the text order sorted then, every entry's key borrowed (O2's timing) |
| `op-dates` | operator | none | qlever: plain, oxigraph: plain, jena: plain, virtuoso: plain |  | YEAR ranges, integer and dateTime comparisons as index ranges on inline literals |
| `clients-lookups` | query | none | virtuoso: plain, qlever: plain, oxigraph: plain, jena: plain | Virtuoso | 32 concurrent clients doing point lookups for 20 s: throughput and p99 |
| `shacl-gate-commit` | maintenance | none | none: NRESE's own column |  | a small commit with the SHACL commit gate off and on, on 20,000 people: 50 commits a process, each adding one string to a student, a note that no shape reads (unread.ru) or a nickname that one does (read.ru); with the gate on also under 150 shapes, 149 of them on classes without instances (the data's .active.ttl), and under 5 shapes on the same students (gate-5-people). The time is the median commit alone, its update's parsing included. On minus off is the whole gate, compiling the shapes at each commit included |
| `shacl-gate-commit-10x` | maintenance | none | none: NRESE's own column |  | shacl-gate-commit's six rows on ten times the people, 200,000: whether the gate's cost follows the commit or the store, by each row against the same one there |
| `shacl-gate-shapes-change` | maintenance | none | none: NRESE's own column |  | one commit that changes the shapes, with the SHACL commit gate off and on, on 20,000 people: a constraint added to the one of 1,000 active shapes that has instances (add-constraint), and the last active shape switched off beside 10,000 inactive ones on the same students (switch-off). A process makes one commit, its first, so the time is that commit alone, its update's parsing included. With the gate off the store still compiles the changed shapes once, so on minus off is the rest: compiling the shapes before the commit too, and validating; after switch-off no shape is active and nothing is validated, so there it is nearly the second compilation alone. The gate must use the new shapes afterwards: it refuses two notes on a student, which only the new constraint forbids, and lets a second advisor through, which only the shape switched off forbade |
| `shacl-gate-refused` | maintenance | none | none: NRESE's own column |  | a commit that the SHACL commit gate refuses, timed, on 200,000 people: after 20 commits that it accepts, each a nickname, one gives a student a second advisor, whom nobody else has (refused.ru). One refusal a process; the commits before it are shacl-gate-commit-10x's row with the gate on, read.ru and one shape |
| `shacl-gate-old-violation` | maintenance | none | none: NRESE's own column |  | a small commit with the SHACL commit gate off and on, on 200,000 people of whom one violated the shape before (a second advisor, loaded with the data): 20 commits a process, each a new membership of that student (touch-violator) or of another (touch-another), in a department that nobody else is in. All are accepted, since they introduce nothing. The two rows with the gate on differ by what the old violation costs a commit that touches it |
| `shacl-gate-hard-shapes` | maintenance | none | none: NRESE's own column |  | commits whose reach the SHACL commit gate finds hard to bound, the gate on, on 200,000 people, 20 commits a process: a new student with an advisor and a department of their own (new-student), a student joining a group of 100, 10,000 or 150,000 (hub-100, hub-10000, hub-150000; the last is past the gate's limit of 100,000 affected nodes), a new subclass of the students' class (new-subclass), and a note that the shape ignores, under a closed shape (unread-20, gate-closed). The base of them all is the first row, that note under the open shape on the same data (unread-20 alone) |
| `shacl-lubm` | service | none | jena: shacl, rdf4j: shacl |  | SHACL Core and SHACL-SPARQL over LUBM 10's asserted data |
| `geo-within` | service | none | jena: geosparql, qlever: geosparql, virtuoso: geosparql |  | GeoSPARQL sfWithin over 1 M points in four squares |
| `geo4` | geo | none | none: NRESE's own column |  | GeoSPARQL filters over four named graphs (1 M points, each in one graph; four squares in each): GRAPH <g>, GRAPH ?g, FROM two graphs, FROM with a join (the access paths of geo-within over several graphs) |
| `geo4-relations` | geo | none | none: NRESE's own column |  | GeoSPARQL relation patterns (the spatial index) over four named graphs: GRAPH <g>, GRAPH ?g, FROM two graphs |
| `graphs4` | query | none | none: NRESE's own column |  | the social network over four named graphs (every third statement in two): merged default graphs of two and four listed graphs (a lookup, a star, a chain, a count), FROM NAMED, GRAPH <g> and GRAPH ?g |
| `graphs4-reader` | query | none | none: NRESE's own column |  | graphs4's data read by a reader restricted to two of the four graphs (graph-level access control): GRAPH ?g and FROM all four graphs, each limited to the readable two (a perf lab older than --read-graphs can't run it) |
| `text-search` | service | none | qlever: text, jena: text, virtuoso: text | QLever | full-text search over 1 M short documents: four words and a prefix |
| `search-in-transaction` | text | none | none: NRESE's own column |  | what a user waits for at the first full-text search inside an open transaction that changed a few of 200,000 short documents, or 10,000: the search, and before it the changes, which this first read parses and applies and whose texts it indexes. One search is for a word, one for a phrase, and the time is their sum; so is transaction.again_p50_ms, for the next searches in the unchanged transaction. transaction.word and transaction.phrase have each alone, beside q.word and q.phrase on the published data. Every answer is checked document by document: the ones added are found, the ones removed aren't, and the rollback leaves the published answer as it was |
| `listed-graphs` | query | none | none: NRESE's own column |  | two of 512 named graphs listed by FROM: a join of two patterns over them, 200 rows, and the first ten rows of a pattern that has 51,000 in the other graphs, of which only the number is checked. What the graphs that aren't listed cost |
| `vector-first` | service | none | none: NRESE's own column |  | the ten nearest of 1,000 embeddings, searched one by one, and the kind of each: a vector search joined with two patterns |
| `vector-knn-exact` | service | none | none: NRESE's own column |  | exact k-NN (k = 10, cosine) over 200 k 64-dimensional embeddings, filtered to one kind in ten |
| `vector-exact-4095` | service | none | none: NRESE's own column |  | exact k-NN over 4,095 embeddings, one kind in ten: a corpus one short of a whole chunk |
| `vector-exact-4096` | service | none | none: NRESE's own column |  | exact k-NN over 4,096 embeddings: exactly one chunk |
| `vector-exact-4097` | service | none | none: NRESE's own column |  | exact k-NN over 4,097 embeddings: one vector into a second chunk |
| `vector-knn-filtered` | service | none | none: NRESE's own column |  | approximate k-NN (k = 10) with the same one-in-ten filter: the index's recall under a filter |
| `rdf12-annotations` | service | none | oxigraph: plain, jena: plain |  | RDF 1.2: 1 M reifiers of triple terms with a source and a confidence; a triple term with a constant subject |
| `rdf12-join-2g` | service | none | oxigraph: plain, jena: plain |  | asserted statements joined to the reifiers of their own triple terms, in 2 GiB |
| `kernel-sort-u128` | kernel | none | none: NRESE's own column |  | 20 M random 128-bit keys (two id columns) sorted by the executor's IdTable::sort_by; std's unstable sort of the same keys as u128 beside it for scale |
| `kernel-intersect` | kernel | none | qlever: plain, oxigraph: plain, jena: plain |  | directed triangles in two graphs of 50,000 nodes and 12 edges each: uniform targets, and targets skewed to hubs (intersections of very different lengths) |
| `layout-plain` | layout | none | none: NRESE's own column |  | the social network's store as laid out by default: index and dictionary bytes per statement, and star queries reading it |
| `layout-compact` | layout | none | none: NRESE's own column |  | the same with the compact index encoding (NRESE_INDEX_ENCODING = compact) |
| `layout-fsst` | layout | none | none: NRESE's own column |  | the same with the FSST-compressed vocabulary (NRESE_VOCABULARY = fsst) |
| `rule-delta-sweep` | rules | owl2-rl | none: NRESE's own column |  | commits of 1, 10, 100, 1,000, 10,000 and 100,000 people under OWL 2 RL, added then removed: maintenance cost against the delta's size |
| `alloc-lubm10` | memory | owl2-rl | none: NRESE's own column |  | LUBM 10 loaded, materialised (OWL 2 RL) and queried, with allocations and peak memory counted per phase |
| `alloc-load` | memory | none | none: NRESE's own column |  | a 10 M-statement bulk load with allocations and peak memory counted |
| `eq-giant-split` | reasoning | owl2-rl | nemo: owl2-rl, graphdb: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | a 300-member owl:sameAs class (two chains and a bridge link) beside 5,000 small ones; one commit deletes the bridge and the class splits (6 Oct 2026: a 500-member split took 68 s in one commit, 1,000 failed after 242 s, while materialising took 0.2-0.8 s) |
| `first-load-chain` | maintenance | owl2-rl | none: NRESE's own column |  | a first commit into an empty store: a 250-class subclass chain and 400 members of its last class, as one INSERT DATA (an application's A/B chain; 21 Oct 2026: the repository route held 854-862 MiB VmHWM, main 518-558) |
| `first-load-chain-ranged` | maintenance | owl2-rl | none: NRESE's own column |  | first-load-chain plus a ranged property with one literal value, whose conclusion (the literal's type) no store holds (PR #46 review r1 F1: such a load ran the batch, dropped it and ran the delta executor) |
| `deletes-tail` | maintenance | owl2-rl | graphdb: owl2-rl |  | 3,000 people of the data deleted one per commit under OWL 2 RL: the tail of deletion latency (p99) |
| `dl-pipeline` | dl | dl | hermit: dl, openllet: dl, konclude: dl |  | a 60,000-class Horn ontology through the DL pipeline: reading, normalisation and the tableau's phases timed apart |
| `parse-large` | parse | none | none: NRESE's own column |  | parsing and planning without running: 5,000 VALUES, a 1,000-pattern BGP, 500 UNIONs, 120 nested OPTIONALs, 50 nested subqueries, 2,000 ORs, 300 path alternatives, an expression 120 deep (the parser stops at 128 levels); and one text per parser check: 40 nested groups each with a BIND and a LATERAL, VALUES over 500 names, a projection and GROUP BY over 300 names, one aggregate used 300 times, 300 variables with leading underscores, 60 nested OPTIONALs with three BINDs after each |
| `read-brf` | parse | none | none: NRESE's own column |  | the Binary RDF reader alone, one thread, as a bulk load reads it (recovering, from a reader, each statement its own copy), nothing stored: 20,000 typed literals |
| `read-rdfxml` | parse | none | none: NRESE's own column |  | the RDF/XML reader alone, as read-brf: 5,000 nodes of ten statements each, with languages, an entity, relative IRIs and nested nodes. A watch: no other case reads RDF/XML |
| `load-brf` | load | none | none: NRESE's own column |  | 150,000 typed literals loaded from Binary RDF, which a bulk load reads on one thread and interns on the pool; read-brf is the reader's part |
| `limit-join-deep` | query | none | none: NRESE's own column |  | a page of ten rows behind OFFSET 110 over a join of two patterns of 100,000 and 106,000 rows, where every third row has a partner: the page ends at row 120 and is filled from the first rows of the first pattern, whose scan is most of the cost |
| `lookup-limit` | query | none | none: NRESE's own column |  | one subject's name with a LIMIT: so short that a query's set-up shows, its rewriting and planning, which longer queries hide. lookup-ask shows the set-up more clearly |
| `lookup-ask` | query | none | none: NRESE's own column |  | lookup-limit's question as an ASK, the shortest query there is |
| `inferred-whole` | query | rdfs | none: NRESE's own column |  | every row of one pattern read, filtered and counted, 100,000 stated and 2,000 inferred. It holds three things: the scan, the merge of both kinds and the filter, which compares the row's two terms so that no index knows the count, and keeps every row. The filter is most of it; what stands above stated-whole is the merge and its 2,000 more rows |
| `stated-whole` | query | none | none: NRESE's own column |  | inferred-whole's query without reasoning, over its 100,000 stated rows: the scan and the filter alone, with nothing to merge |
| `filter-regex` | operator | none | none: NRESE's own column |  | a FILTER of ten regular expressions, negated, over 5,000 short texts, of which 50 match, five each expression: the cost of a search that finds nothing |
| `replace-short` | operator | none | none: NRESE's own column |  | REPLACE with a short pattern over 5,000 short texts. It guards a large gain over v1.5.0 |
| `fits` | memory | rdfs | none: NRESE's own column |  | 131,072 rows of one pattern, half stated and half inferred, read after a commit elsewhere under a memory limit of 2.76 MB: the least that v1.5.0 answers under, and 5 %. The case passes where the query is answered; its time says little. The loaded store isn't asked, as it needs 4.2 MB |
| `room` | memory | none | none: NRESE's own column |  | five queries that hold much of a small store at once: a text search, sorted and joined; a LATERAL after a GROUP BY; a CONSTRUCT and a GROUP BY beside a name of 20,000 characters. The night count asks each on its own data under a memory limit |
| `classed` | query | none | none: NRESE's own column |  | whole answers of thousands of rows over 4,000 things in a tree of 39 classes: a class with a property that none of it has, an EXISTS, its rows counted, each thing's classes by a path, all of them and one named, a class, an OPTIONAL, and the things counted for each class |
| `classed-ql` | query | owl2-ql | none: NRESE's own column |  | the same questions as classed under OWL 2 QL, whose one axiom reaches nothing that they name. The night count asks for the class on data where a second axiom reaches it |
| `ten-patterns` | query | none | none: NRESE's own column |  | one query of ten triple patterns around one subject, one row, repeated with the result cache on. What is timed is the key of a query of ten patterns and its lookup, without parsing and planning. A watch |
| `filter-ids` | operator | none | none: NRESE's own column |  | a FILTER with an OR that is decided on ids, without a term's text, over 100,000 rows of which it keeps one in a hundred: its cost a row |
| `filter-arithmetic` | operator | none | none: NRESE's own column |  | a FILTER that computes with each of 5,000 numbers before it compares: the cost of reading an integer and of the arithmetic, a row |
| `exists-tiny` | query | none | none: NRESE's own column |  | FILTER EXISTS over 20 outer rows, of which ten have what it asks for, beside 200,000 statements that it doesn't touch, without reasoning: what preparing a tiny one costs in a store like a user's |
| `vector-nobody` | service | none | none: NRESE's own column |  | a vector search joined with 10,000 rows under a FILTER outside that none passes |
| `exists-ql` | query | owl2-ql | none: NRESE's own column |  | FILTER EXISTS over 20 outer rows, half of them without a value, and 20 rows inside, under OWL 2 QL, beside 200,000 statements that it doesn't touch: what preparing a tiny one costs in a store like a user's. Five rows have a value that isn't inside, and fail |
| `exists-ql-large` | query | owl2-ql | none: NRESE's own column |  | FILTER NOT EXISTS over 300 outer rows and two patterns of 100,000 rows each, of which three join, under OWL 2 QL: the walk over the inner patterns' groups. The rows without a value and three others fail |
| `tiny-ql` | query | owl2-ql | none: NRESE's own column |  | three questions of 2 to 20 rows under OWL 2 QL over a property that an axiom generates: a join, a join with a text search, and a FILTER EXISTS with a text search inside. So short that preparing one shows, which longer queries hide. In each some rows fail |
| `search-forms-ql` | query | owl2-ql | none: NRESE's own column |  | a text search in five forms under OWL 2 QL, over a property that an axiom generates: alone; joined with that property, written as a list with one output and with three; beside a join that shares nothing with it; and with three outputs beside every statement of the property. 2 to 60 rows, and 3,060 for the last |
| `two-searches` | query | none | none: NRESE's own column |  | two text searches in one query, each in a group of its own, joined with three patterns over the same text and its subject, one row: what a second search adds to preparing and joining |
| `tiny-ql-axioms` | query | owl2-ql | none: NRESE's own column |  | tiny-ql's three questions beside 900 more axioms that none of them asks about: whether preparing a tiny one costs by the size of the ontology |
| `filter-pattern` | operator | none | none: NRESE's own column |  | a FILTER with one regular expression, a word in ing and a word in small letters after it, over 65,536 short texts, one thread. Read by time, not by count: what a search costs here lies in memory and shared tables, which instructions don't show |
| `shacl-pattern` | service | none | none: NRESE's own column |  | the validation of sh:pattern "@" on 65,536 short texts, of which one has no @ and is the one result, one thread, the shape compiled each time. Read by time, not by count: what a search costs here lies in memory and shared tables, which instructions don't show |
| `load-turtle` | load | none | none: NRESE's own column |  | a bulk load of Turtle, 200,000 statements with prefixed names, into memory. A watch: no other case loads Turtle in bulk (they upload, parse or split it) |
| `parse-turtle-flat` | parse | none | none: NRESE's own column |  | the Turtle parser alone, one thread, from memory: 1 M flat IRI triples (250,000 subjects, four each, no brackets), the parser's per-token cost |
| `split-turtle-flat` | parse | none | none: NRESE's own column |  | the Turtle splitter alone (bulk load's skim before its parallel parse), one thread, from memory: the parse-turtle-flat file cut into 16 chunks, recovering, nothing parsed |
| `split-turtle-nested` | parse | none | none: NRESE's own column |  | the Turtle splitter alone, one thread, from memory: the parse-turtle-nested file (every bracket) cut into 16 chunks, recovering, nothing parsed |
| `parse-turtle-nested` | parse | none | none: NRESE's own column |  | the Turtle parser alone, one thread, from memory: 1.3 M triples from 100,000 statements each using every bracket ([ ], ( ), <<( )>>, << >>, {| |}), the parser's cost per nested span |
| `plan-estimates` | plan | none | none: NRESE's own column |  | the planner's estimates on nine query shapes: q-errors per operator (counts), beside the queries' times |
| `rule-work-lubm10` | rules | owl2-rl | none: NRESE's own column |  | LUBM 10 under OWL 2 RL: rule bindings, membership probes, candidates and new facts per materialisation (§5.1; 6.74 M bindings for 0.83 M new facts on 6 Oct 2026) |
| `rule-work-owl2bench` | rules | owl2-rl | none: NRESE's own column |  | OWL2Bench RL-1 under OWL 2 RL: the same work counters on a clique-heavy closure (§5.1) |
| `eq-lubm10-one` | reasoning | owl2-rl | none: NRESE's own column |  | LUBM 10 with one asserted owl:sameAs between two students (§5.2a): the cost of equality appearing at all, against rule-work-lubm10 |
| `eq-cascade-4` | reasoning | owl2-rl | nemo: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | LUBM 10 with 1,000 functional-property cascades of depth 4 (§5.2b): each merge triggers the next |
| `eq-cascade-16` | reasoning | owl2-rl | nemo: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | the same with cascades of depth 16 (§5.2b) |
| `eq-merge-compact` | maintenance | owl2-rl | none: NRESE's own column |  | 20 commits that each merge two owl:sameAs groups, the stack kept over representatives (compact), 4 readers alongside (§5.7): the maintained closure must equal a fresh one |
| `rl-fed-chain` | reasoning | owl2-rl | nemo: owl2-rl, qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | a transitive property fed over several rounds through an inverse, a subproperty and a property chain: two chains of 1,500 (§5.9) |
| `index-join-keys` | operator | none | qlever: plain, oxigraph: plain |  | index joins driven by sorted keys: 25 k and 2.5 M keys into a 2.5 M link pattern, allocations counted (§5.3) |
| `reopen-dbpedia` | load | none | none: NRESE's own column |  | DBpedia core (67 M) on disk, reopened in fresh processes: open, the first and the repeated executions of its 13 queries, page faults, resident after open (§5.4) |
| `load-threads` | load | none | none: NRESE's own column |  | a 10 M-statement bulk load on 1, 2, 4, 8 and 16 threads: the load's scaling curve (§5.5) |
| `ctx-ore-9724` | dl | dl | hermit: dl, konclude: dl |  | the context core's classification of ORE 2015's ore_ont_9724: subsumption checks per generated clause (§5.6) |
| `ctx-ore-2738` | dl | dl | hermit: dl, konclude: dl |  | the same on ore_ont_2738 (§5.6) |
| `ctx-ore-9835` | dl | dl | hermit: dl, konclude: dl |  | the same on ore_ont_9835 (§5.6) |
| `ctx-ore-7914` | dl | dl | hermit: dl, konclude: dl |  | the same on ore_ont_7914 (§5.6) |
| `dl-abox-lubm1` | dl | dl | hermit: dl, openllet: dl, konclude: dl |  | LUBM 1's ontology and ABox through the hypertableau: individuals with many edges, each Extend firing over them (§5.8) |
| `clients-sweep` | concurrency | none | qlever: plain, virtuoso: plain, oxigraph: plain, jena: plain | QLever | 1 to 64 concurrent clients on point lookups and small joins, 4 s per level: throughput against p99, peak memory per level, throughput per GB (NRESE's snapshot reads) |
| `writes-under-readers` | concurrency | none | none: NRESE's own column | Virtuoso | 10,000 commits without reasoning under 0, 8 and 32 readers: write latency (p99) under read load |
| `snapshot-private-cost` | concurrency | none | none: NRESE's own column |  | a 1 M-statement store on disk, 0, 1 and 8 views held at one revision: snapshot acquisition, 50 commits of a 100-statement delta, reads of the current data (first after the commits, then warm), private reads in a transaction and their rollback, and the live bytes dropping the views frees on the dropping thread (other threads' allocations and frees excluded; a lower bound of what they retain); then 8 views held at staggered revisions, one before each of 8 commits replacing 100,000 statements: each commit's time and the live bytes each view's drop frees, oldest first (shared retention: it depends on the views still held). Commits as SPARQL UPDATE with durable sync and the engine's default background maintenance (settled before each retention reading); every answer checked against its declared delta |
| `recovery-catchup-cost` | service | none | none: NRESE's own column |  | a 1 M-statement store's image and 100 commits x 100 statements of retained log: restore to the 50th commit, open, first correct query; an image of the latest (restored apart and checked after timing); a follower's feed/apply catch-up in process, fed in batches of up to 8 MiB, with the store's defaults (durable sync per commit, background maintenance on, not settled in the timed window); no network or Kafka lag. Contents checked against the fixture as parsed plus the generated commits |
| `checkpoint-under-readers` | concurrency | none | none: NRESE's own column |  | 5,000 commits on a durable store under 8 readers, background checkpoints every 128 KiB of log, the host's pool width: read latency (p99) while checkpoints are written |
| `checkpoint-under-readers-commits` | concurrency | none | none: NRESE's own column |  | checkpoint-under-readers timed by its commits: write latency (p99) while background checkpoints are written, the host's pool width |
| `checkpoint-under-readers-w1` | concurrency | none | none: NRESE's own column |  | checkpoint-under-readers on a pool of one thread: the checkpoint's thread is the pool's only one |
| `cache-replay` | cache | none | qlever: plain | QLever | a repeating query log (1,000 entries: a few queries recurring by a power law, a long tail of lookups) replayed in order with NRESE's result cache off and on (256 MiB) |
| `cache-never-repeated` | cache | none | none: NRESE's own column |  | what the result cache costs queries that never repeat: two stars, an OPTIONAL chain and two aggregates, each timed once per process, with the cache off and at the size a store has by default. The time is the sum of the five first runs; a run's observations name each query's own. No timed run is answered from the cache (cache_hits). A difference is what filling it costs, and with it the effect of the untimed runs between the queries: each query runs again once its time is taken, for its answer and its plan, in full with the cache off and mostly from the cache with it on |
| `kept-answers` | cache | none | none: NRESE's own column |  | a query that hasn't been asked, computed and its answer kept: 2,000 rows with a computed text in each, the same rows without it, and 10,000 points in time. The cache has the size a store has by default and is emptied before each execution |
| `cache-replay-cached` | cache | none | none: NRESE's own column |  | the same query log with the result cache on (256 MiB) alone, checked: a recurring query is answered from the cache (N11's timing) |
| `ql-owl2bench` | reasoning | owl2-ql | qlever: rewritten, oxigraph: rewritten, virtuoso: rewritten |  | OWL2Bench's QL profile under owl2-ql at the default settings: tree-witness rewriting and sound-only answers |
| `dlmode-lubm1` | dl | owl2-dl | none: NRESE's own column |  | LUBM 1 under owl2-dl: the 14 queries over the bounds, each answer's status (sound, complete) and the path that decided it |
| `dlmode-commits` | maintenance | owl2-dl | none: NRESE's own column |  | 4,000 commits under owl2-dl: the RL closure maintained and each commit's consistency checked under OWL 2 DL (the gate inline) |
| `dlmode-commits-readers` | maintenance | owl2-dl | none: NRESE's own column |  | 4,000 owl2-dl commits over a schema outside OWL 2 RL (a union on the right), 8 readers alongside, each read taking the bounds' view of the latest revision: U1's change and install against its reads; the last commit, inconsistent only under OWL 2 DL, is rejected |
| `dlmode-commits-first-read` | maintenance | owl2-dl | none: NRESE's own column |  | commits-first-read-rl's reads under owl2-dl, over a schema outside OWL 2 RL (a union on the right): a first read that finds rows, timed whole, its answer from the bounds' view of the revision just committed |
| `dlmode-commits-first-read-unknown` | maintenance | owl2-dl | none: NRESE's own column |  | a first read under owl2-dl that finds nothing because it asks for a term no statement has: dlmode-commits-first-read's schema and people, 40 one-statement commits, and after each a query for the members of a club mentioned nowhere, timed whole |
| `dlmode-commits-small` | maintenance | owl2-dl | none: NRESE's own column |  | 400 commits under owl2-dl on a tenth of dlmode-commits' data: a commit's fixed cost of the DL check (PR #30's and #37's timing) |
| `dlmode-reject` | maintenance | owl2-dl | none: NRESE's own column |  | under owl2-dl, 200 commits and then one that makes a student a professor where the two are disjoint: the OWL 2 RL gate rejects it (cax-dw) |
| `dlmode-refused-20k` | maintenance | owl2-dl | none: NRESE's own column |  | the refusal itself, timed: dlmode-reject's last commit, which the OWL 2 RL gate rejects, over 20,000 people. One refusal a process, and the store afterwards holds what it held before |
| `dlmode-refused-200k` | maintenance | owl2-dl | none: NRESE's own column |  | dlmode-refused-20k's refusal over ten times the people: whether a refused write's cost follows the write or the store |
| `dlmode-refused-dl-20k` | maintenance | owl2-dl | none: NRESE's own column |  | the refusal itself, timed: dlmode-reject-dl's last commit, which only the OWL 2 DL gate can reject, over 20,000 people. One refusal a process, and the store afterwards holds what it held before |
| `dlmode-refused-dl-200k` | maintenance | owl2-dl | none: NRESE's own column |  | dlmode-refused-dl-20k's refusal over ten times the people: whether a refused write's cost follows the write or the store |
| `classify-store-horn` | dl | dl | hermit: dl, konclude: dl |  | the store's /classification of 3,000 Horn classes in a fresh process each time (the store keeps a classification per revision): the context core must take it |
| `classify-store-tableau` | dl | dl | hermit: dl, konclude: dl |  | the store's /classification of qualified number restrictions with a union (beyond the Horn stage), in a fresh process each time: the hypertableau driver must take it |
| `dlmode-reject-dl` | maintenance | owl2-dl | none: NRESE's own column |  | under owl2-dl, 200 commits and then one that adds a visitor, who must be faculty or a professor and is disjoint from both: inconsistent only under OWL 2 DL, so only the DL gate can reject it |
| `lab-olympics` | query | none | none: NRESE's own column |  | the Olympics dataset (1.8 M triples) loaded in memory, its 13 queries of the basics mix: lookups, stars, aggregates, text, a hierarchy, negation |
| `lab-yago-tiny` | query | none | none: NRESE's own column |  | YAGO tiny (23 M triples) in memory, its 10 queries: lookups, paths through the taxonomy, counts, all English labels |
| `lab-dbpedia-core` | query | none | none: NRESE's own column |  | DBpedia core (67 M triples) in memory, its 13 queries: lookups, joins, date ranges, a property path, an optional over 100,000 rows, counts |
| `lab-entities-10m` | query | none | none: NRESE's own column |  | 10 M generated entity statements in memory, 9 queries: lookups, a two-hop join, counts, a date range, a group, label prefixes, a 100,000-row scan |
| `sparqloscope-dblp` | query | none | qlever: plain, virtuoso: plain, millenniumdb: plain, jena: plain | QLever | Sparqloscope on DBLP's knowledge graph (dblp_KG_with_associated_data, release of 11 Oct 2026): 105 queries, one SPARQL feature each; QLever's published geometric mean 0.18 s is the bar once NRESE loads it (until then checked for its declared outcome, not timed or compared) |
| `watdiv-10m` | query | none | oxigraph: plain, jena: plain, qlever: plain, virtuoso: plain | Oxigraph | WatDiv's basic testing workload on its authors' 10 M dataset: 20 templates (linear, star, snowflake, complex), instantiated from the generator's saved state |
| `bsbm-explore-100m` | concurrency | none | virtuoso: plain, qlever: plain, oxigraph: plain, jena: plain | Virtuoso | BSBM V3.1 explore mix at 100 M triples with BIBM's driver: 1, 4, 8 and 64 clients by the published procedure; Virtuoso 7's 47179 to 216119 QMpH are the bar |
| `bsbm-bi-100m` | concurrency | none | virtuoso: plain, qlever: plain, oxigraph: plain, jena: plain | Virtuoso | BSBM V3.1 business-intelligence mix at 100 M triples with BIBM's driver: 1, 4, 8 and 64 clients by the published procedure; Virtuoso 7's 997 to 7132 QMpH are the bar |
| `watdiv-100m` | query | none | jena: plain, oxigraph: plain, qlever: plain, virtuoso: plain | Jena | WatDiv's basic testing workload on its authors' 100 M dataset: 20 templates instantiated from the generator's saved state (196 distinct queries) |
<!-- fast-cases:end -->

## 7. Sources

Benchmarks and code, as checked on 5 October 2026 (licences from the repositories' metadata
or READMEs; "none stated" means neither had one):
- LDBC SPB 2.0: https://github.com/ldbc/ldbc_spb_bm_2.0 (Apache-2.0); LDBC fair-use policy: https://ldbcouncil.org/benchmarks/fair-use-policies/
- Sparqloscope: https://github.com/ad-freiburg/sparqloscope (Apache-2.0); paper: https://ad-publications.cs.uni-freiburg.de/ISWC_sparqloscope_BKTU_2025.pdf
- WatDiv: https://github.com/dsg-uwaterloo/watdiv (none stated)
- WDBench: https://github.com/MillenniumDB/WDBench (data on Figshare, from Wikidata truthy 2021-06-23)
- FEASIBLE: https://github.com/AKSW/FEASIBLE (AGPL-3.0); LSQ: https://github.com/AKSW/LSQ (Apache-2.0)
- OWL2Bench: https://github.com/kracr/owl2bench (Apache-2.0); NPD: https://github.com/ontop/npd-benchmark (Apache-2.0)
- ChaseBench: https://github.com/dbunibas/chasebench (none stated)
- ERA-SHACL: https://github.com/oeg-upm/ERA-SHACL-Benchmark (none stated)
- GeoSPARQL compliance: https://github.com/OpenLinkSoftware/GeoSPARQLBenchmark (GPL-2.0); Geographica 2: https://geographica2.di.uoa.gr/
- StarBench: https://github.com/dkw-aau/SPARQL-star-Benchmark (data CC-BY 4.0, code Apache-2.0)
- FedShop: https://github.com/GDD-Nantes/FedShop (GPL-3.0); LargeRDFBench: https://github.com/AKSW/LargeRDFBench (AGPL-3.0)
- LDBC SNB: https://github.com/ldbc/ldbc_snb_datagen_spark, ldbc_snb_interactive_v2_impls, ldbc_snb_bi; Graphalytics: https://github.com/ldbc/ldbc_graphalytics; FinBench: ldbc_finbench_datagen (all Apache-2.0)
- openCypher TCK: https://github.com/opencypher/openCypher (Apache-2.0); GAP: https://github.com/sbeamer/gapbs
- VIBE: https://github.com/vector-index-bench/vibe (MIT); big-ann-benchmarks: https://github.com/harsha-simhadri/big-ann-benchmarks (MIT); ann-benchmarks: https://github.com/erikbern/ann-benchmarks (MIT); BEIR: https://github.com/beir-cellar/beir (Apache-2.0)
- GraphRAG-Bench: https://github.com/GraphRAG-Bench/GraphRAG-Benchmark (MIT); MultiHop-RAG: https://github.com/yixuantt/MultiHop-RAG (ODC-BY); STaRK: https://github.com/snap-stanford/stark (MIT); CRAG: https://github.com/facebookresearch/CRAG (CC-BY-NC 4.0)
- Text-to-SPARQL: QALD-10 https://github.com/KGQA/QALD-10 (MIT); LC-QuAD 2.0 https://github.com/AskNowQA/LC-QuAD2.0 (none stated in the repository); chat-with-data https://github.com/datadotworld/cwd-benchmark-data (Apache-2.0)
- KG construction: Text2KGBench https://github.com/cenguix/Text2KGBench (Apache-2.0); Re-DocRED https://github.com/tonytan48/Re-DocRED (MIT); BioRED https://github.com/ncbi/BioRED; GTFS-Madrid-Bench https://github.com/oeg-upm/gtfs-bench (Apache-2.0)
- Systems: repository licences as listed in §4 (Kùzu archived; Memgraph, FalkorDB, Openllet and pgvector have no SPDX identifier in GitHub's metadata, their licence files say BSL 1.1 with the Memgraph Enterprise Licence, SSPL 1, a dual AGPL/commercial licence, and the PostgreSQL licence).
