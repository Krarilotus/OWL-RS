# HTTP interface

This page says what the server answers on which URL, in the version it comes with. Paths are relative to the server's address (default `http://127.0.0.1:8080`). Which surfaces are switched on depends on the deployment posture ([config-reference.md](config-reference.md)), and a disabled surface answers 404.

## SPARQL

These endpoints follow the [SPARQL 1.1 Protocol](https://www.w3.org/TR/sparql11-protocol/), and `GET /dataset/sparql` without a query answers with a [service description](https://www.w3.org/TR/sparql11-service-description/).

| URL | Methods | What |
|---|---|---|
| `/dataset/sparql`, `/dataset` | GET, POST | Queries and updates on one URL |
| `/dataset/query` | GET, POST | Queries only |
| `/dataset/update` | POST | Updates only |

Use the combined URL for clients that take one endpoint address (RDF4J's SPARQL repository, Fuseki- and Blazegraph-style configurations).

### Endpoint contracts

The examples run against a server started with the defaults (`open-workbench`, no authentication, an empty in-memory store, reasoning off), in this order.

**`/dataset/query`** takes queries only.
- Methods: `GET` with `?query=…`; `POST` with a form (`Content-Type: application/x-www-form-urlencoded`, a `query` field); `POST` with the query as the body (`application/sparql-query`; a body with any other `Content-Type`, or none, is read as the query too, never refused as `415`; `/dataset/sparql` takes `application/sparql-query` and `application/sparql-update` bodies and refuses a missing or unknown media type with `415`) and the other parameters in the URL. The query is in the body or the URL, not both, and only once; with a form, parameters in the URL are ignored.
- Parameters: `query` (required), the dataset and `infer`, `inference-scope`, `explain`, `dl-answers` parameters ([below](#query-parameters)); others are ignored.
- Response: `200` with the results in the format the `Accept` header asks for ([formats](#result-formats); JSON by default) and the `NRESE-Completeness` header.
- Failures: `400` (syntax error: [example](#example-a-sparql-syntax-error); empty or repeated `query`; a parameter value it doesn't take), `401`/`403`, `406` (no acceptable format), `408` (`budgets.query_timeout`, or an operator cancelled it, before the output began; a time limit that runs out later cuts the body under `200`: [limits](../limits.md#memory-and-stopping)), `413` (`budgets.query_text`, or the query's memory past `budgets.query_memory`), `422` (`dl-answers=exact` not provable), `426` (HTTP/1.0 from a reader whose grant doesn't cover every graph: [status codes](#status-codes)), `429`, `501` (`inference-scope=dataset` where this server can't serve it: [below](#inference-scope)), `502`/`504` (a `SERVICE` endpoint failed, or was too late: [status codes](#status-codes)), `503` (`budgets.total_query_memory` taken; try again. A reader of some graphs whose view of the inferred statements has no room, by either budget, is told only that the server's query memory is in use, with no limit).

```bash
curl -sS http://localhost:8080/dataset/query --data-urlencode 'query=ASK {}'
```
```json
{"head":{},"boolean":true}
```

**`/dataset/update`** takes updates only.
- Method: `POST` with a form (an `update` field), or with the update as the body (`application/sparql-update`; `text/plain` or no `Content-Type` are read the same) and the other parameters in the URL. The update is in the body, not the URL, and only once; with a form, parameters in the URL are ignored.
- Parameters: `update` (required), `using-graph-uri`, `using-named-graph-uri` (repeatable; [below](#update-parameters)).
- Response: `204 No Content`, no body; the change is committed and synced.
- Failures: `400` (syntax error; a commit a consistency check or the SHACL gate rejects: problem type `reasoner-reject`, `rule-reject`, `undecided-reject`, `shacl-reject` or `commit-reject`, [below](#status-codes)), `401`/`403`, `404` (the deployment posture disables updates), `408` (`budgets.update_timeout`; nothing committed), `409` (to a writer who can read the shapes graph, the SHACL gate's stored shapes don't compile: `shacl-shapes-unusable`, [below](#shacl-validation)), `413` (`budgets.update_size`), `415` (another `Content-Type`), `429`, `502`/`504` (a `SERVICE` endpoint failed, or was too late; nothing committed: [status codes](#status-codes)), `503` (also, with `Retry-After`, a write stopped at the process's memory limit, `budgets.process_memory`; nothing committed).

```bash
curl -sS -o /dev/null -w '%{http_code}\n' http://localhost:8080/dataset/update \
  --data-urlencode 'update=INSERT DATA { <urn:ex:s> <urn:ex:p> "o" }'
```
```text
204
```

**`/dataset/sparql`** and **`/dataset`** take queries and updates on one URL.
- `GET` with `query`: as `/dataset/query`. `GET` without `query`: the service description (Turtle, `200`).
- `POST`: a form is a query or an update by its field (`query` or `update`; both, or neither, is `400`); a body by its media type (`application/sparql-query` or `application/sparql-update`; any other is `415`).
- Response and failures: those of the endpoint the request is routed to.

```bash
curl -sS http://localhost:8080/dataset/sparql -H 'Content-Type: application/sparql-query' \
  --data-binary 'ASK { <urn:ex:s> <urn:ex:p> "o" }'
```
```json
{"head":{},"boolean":true}
```

### Requests in detail

#### Queries

Queries follow the SPARQL 1.1 Protocol, and the [contracts](#endpoint-contracts) say how to send them.

Where the OWL 2 QL rewriting applies (`reasoner.ql_rewriting`), every answer carries the
header `NRESE-Completeness`: `complete; regime=owl2-ql`, or `sound-only; regime=owl2-ql; reasons="ql: …"` when answers
may be missing (an axiom outside OWL 2 QL could add an answer the query reads, a
pattern reached a bound or runs without the rewriting, or the query reads beyond
[what may be complete](../spec/reasoning-semantics.md#what-may-be-complete); at most five reasons, the rest
counted, non-ASCII characters escaped as `\u{…}`). Each reason starts with its source
(`ql`); the same header carries the DL bounds' status (`lower=…; upper=…; unresolved=…`).
`regime` says what `complete` refers to: `owl2-ql`, `owl2-rl` or `owl2-dl` (every certain
answer under the OWL 2 Direct Semantics; under `owl2-ql` and `owl2-rl` given only where the
rewriting ran on the query), `rdfs` or `custom`
([semantics](../spec/reasoning-semantics.md)).
The answers are never changed for it ([design](../design/ql-rewriting.md) §7). Where such
answers sit under `MINUS`, a negated `EXISTS` or [another such operator](../spec/reasoning-semantics.md#what-may-be-complete),
an answer they miss can make a row wrong, and the status is `unsound`, with the same reasons.

With the OWL 2 QL consistency assessment off (the default), an otherwise complete inference
answer under `owl2-ql` says `sound-only` and includes the reason `consistency-not-assessed`.
The same condition can give `unsound` for the operators above. The query result, plan and
trace use the same answer status. A current rules-clean OWL 2 QL publication reports
`consistency: "not-assessed"` in repository info.

A reader of some graphs with `inferred = "visible"` gets `NRESE-Completeness: not-certified`
wherever the QL rewriting runs, inside a transaction too: the status would be read from the
schema of every graph. Answers may then be missing or wrong, and no regime, reason or count
is given. Its EXPLAIN (`explain=true` or `plan`) says the same and has no `ql`. Other readers get the status as before. Clients warn on `not-certified` and on any
token they don't know; the console's CLI exits 3 under `--require-complete`.

<a id="query-parameters"></a>

| Parameter | Meaning |
|---|---|
| `default-graph-uri`, `named-graph-uri` (repeatable) | The query's dataset; replaces its `FROM` clauses |
| `infer=false` | Asserted statements only (the default reads asserted and inferred) |
| `inference-scope=dataset` | <a id="inference-scope"></a>Inferences from the query's dataset: its inferred statements are those that follow, under the repository's rules, from the graphs its dataset names alone, never from the store's default graph; every `FROM NAMED` graph must also be a `FROM` graph (`FROM :g1 FROM :g2 FROM NAMED :g2` is taken), and the answer is `not-certified`. The dataset is the one in force (`default-graph-uri` and `named-graph-uri` replace `FROM` and `FROM NAMED`); its default graph is the merge of the `FROM` graphs with those inferences, and a graph the reader may not read adds nothing. `400` with `infer=false`, with no graph, with `onto:explicit`, `onto:implicit` or a name of the default graph in the dataset, with a `FROM NAMED` graph that isn't a `FROM` graph, and in a transaction with operations pending; `501`, with a problem type naming the setting, under `reasoner.equality = "compact"` or `reasoner.unnamed_classes = "skip"`, where the rules in force keep no support sets, and for a text, vector or reader-ranked search or a computed spatial relation, wherever it stands in the query (decided before anything is evaluated, and for a pattern an `EXISTS` or a `LATERAL` builds from an outer binding, when it is built; a `SERVICE` body is answered by its endpoint); `422` with `dl-answers=exact`. Its cost and what it can miss: [limits](../limits.md#inference-scoped-to-a-dataset) |
| `explain=true` | Run the query and return how it ran, as JSON: `executor`, `rewrites` (the rewrites that changed the query before it ran, in order: `triple-terms`, `ql-tree-witness`, `ql-limit`, `join-groups`, `filter-pushdown`, `ask-limit`), `rows`, `micros`, `ql` (the OWL 2 QL rewriting, `null` where it doesn't apply: `completeness` (`complete`, `sound-only` or `unsound`: the answer's status), `sound`, `complete`, `reasons` (each `{source, text}`), `patterns`, `witnesses`, `branches`, `atoms`, `limits`; [design](../design/ql-rewriting.md)), `completeness` (the status below), `candidates` (under `owl2-dl`, the candidates of the bounds' gap the exact services decided: `proved`, returned, and `refuted`; `null` otherwise), and `steps` (one per operator: `depth`, `operator`, `detail`, `estimated_rows`, `rows`, `micros`, and `cache`: `"hit"` where the operator's result came from the result cache, `"shared"` where another query computing the same part at the same time gave it, else `null`; an operator from the cache has no steps below it; each request to a `SERVICE` endpoint is a step `called`; a step `not called` names a call that no row needed, though not every such call has one) |
| `explain=plan` | Return the plan the query would run as, without running it, as JSON: `executor`, `rewrites`, `ql`, `completeness`, and `steps` (one per plan node from the top down: `depth`, `operator`, `detail`, `estimated_rows` from the store's statistics, `null` where unknown, as below a `SERVICE`), drawing on the query's memory envelope as its run does |
| `dl-answers` | Under `reasoner.mode = "owl2-dl"`: which answers this query asks for, over `dl.answers`: `certain-where-complete`, `sound` or `exact` (fails with 422 when the answers can't be proven complete, below). Anything else is a 400 |

Under `owl2-dl`, every answer carries its status in the same `NRESE-Completeness` header ([design](../design/owl2-dl.md) §8; [reasoning-semantics.md](../spec/reasoning-semantics.md)). Answers are sound, except inside a transaction whose pending operations may delete statements (below), where an ontology's data ranges leave out every datatype of the OWL 2 datatype map ([limits](../limits.md#outside-datatype-map)), and where a query with `OPTIONAL`, `MINUS`, `NOT EXISTS` or [another such operator](../spec/reasoning-semantics.md#what-may-be-complete) has answers that aren't complete: rows may then be wrong as well as missing, and the status is `unsound`. `complete; regime=owl2-dl`, or `sound-only; regime=owl2-dl; …; reasons="dl: …"`; where the query went through the bounds, with `lower=…; upper=…; unresolved=…` (answers in the lower bound; in the upper bound; candidates of the gap no exact service decided, which are not returned). The counts speak only of the answers and candidates the two evaluations found: where the status isn't `complete` they bound nothing, and `unresolved=0` then says only that every candidate seen was decided, not that none is missing. A query with its status is computed in full before the first byte (the status is a header); one whose predicates are closed streams as usual. Inside a transaction with nothing pending, answers are as outside it; with operations pending (not reasoned over before the commit) they are `sound-only`, or `unsound` where an operation may delete statements whose inferences remain. A read of the inferred statements alone (`FROM onto:implicit`, or it as `default-graph-uri`) reads the rules' closure without the bounds: `sound-only; regime=owl2-dl`, never `complete`. A read that overlaps a commit can find its revision's bounds replaced by that commit's: it is then answered over the rules' closure, `sound-only`, with that reason.

Exact answers asked for (`dl-answers=exact`, or `dl.answers = "exact"`) that can't be proven complete ([some reads are always refused](../spec/reasoning-semantics.md#exact-refusals)) answer 422 with a problem document: `type` `https://nrese.dev/problems/incomplete-answer`, `title`, `status`, `detail`, `regime`, `reasons` (each `{source, text}`), `bounds` (`lower`, `upper`, `unresolved`, or `null`) and `unresolved` (the first 20 candidates neither proved nor refuted, as `?x=<…> ?y=<…>`, `ASK` for a boolean query).

Under a ruleset's closure where the QL rewriting doesn't apply, answers carry `NRESE-Completeness: sound-only; regime=owl2-rl; reasons="rules: …"` (the ruleset's regime): the closure's, not every certain answer under OWL 2 DL. Under `owl2-rl` and `owl2-ql` (with or without the rewriting), a query whose answers may be missing gets `unsound` instead where it has `OPTIONAL`, `MINUS`, `EXISTS`, an aggregate or [another such operator](../spec/reasoning-semantics.md#what-may-be-complete): a row the closure misses can make one it returns wrong. The same holds under `owl2-dl` for a read of the inferred statements alone and inside a transaction with operations pending. Under every mode with reasoning on, a read inside a transaction with operations pending is never `complete`: they aren't reasoned over before the commit. With reasoning disabled, for `infer=false`, and for a reader whose policy hides inferred statements (`inferred = "hidden"`), answers carry `NRESE-Completeness: complete` with no regime: the asserted statements' answers, which no reasoning path can leave out. Every query answer carries the header, except the answer to a `HEAD` request, so a client can read its absence as "not told" (the console and CLI read it as `not-certified`).

A requester who may not read every graph gets `steps` and `rewrites` empty in both: the planner's estimates, the order and the operators it chooses by them, the operators' rows and times, the dictionary work a step reports (string tests' ranges and keys tested) and the rewrites an estimate decides (eager aggregation) come from statistics and scans of every graph, its unreadable ones too. `rows`, `micros`, `ql` and `completeness` are its own query's. A memory refusal, of its EXPLAIN, of the query itself or of an update's `WHERE`, says the limit, not what the query held and asked for (a scan of graphs it may not read can size those). A reader of every graph gets every step, every rewrite and the refusal's amounts.

`explain=true` carries the answer's status as `completeness`, and `explain=plan` the plan's, which [may claim less](../spec/reasoning-semantics.md#a-plans-status) (`null` where no status is sent): `status`, `regime`, `sound`, `complete`, `reasons` (each `{source, text}`), `bounds` (`lower`, `upper`, `unresolved`, or `null`) and `decided_by` (what decided under `owl2-dl`: `closed-predicates`, `skolem-only-gap`, `bounds-equal`, `exact-ground-entailment`, `exact-internalisable-cq`).

Other parameters are ignored, so clients that send their own (`queryLn`, `timeout`) work.

Results that may use RDF 1.2 announce it (RDF 1.2 Concepts §2.1, SPARQL 1.2 Query Results JSON §3.1.3): when the query makes or matches triple terms or directional strings, or a graph the reader may read holds a triple term (inside a transaction, of the committed graphs, not what the transaction adds), JSON results carry `"version": "1.2"` in their head and the media type `; version=1.2`, and CONSTRUCT and DESCRIBE results in Turtle, TriG, N-Triples and N-Quads start with `VERSION "1.2"` and announce it in the media type. Other results announce nothing. Directional strings in the data alone don't count yet (that needs a dictionary statistic).

One extension to the query language, as Jena and QLever have it: `HAVING` may name a `SELECT` alias (`SELECT (COUNT(?x) AS ?n) … HAVING (?n > 1)`), which then means the alias's expression, in a query and in an update's `WHERE` alike. Both are refused alike too: with `400` when the aliases, written out, nest deeper than the parser allows, and with `413` when they need more than the request's memory. Read by the standard, the alias is unbound in `HAVING` and no group passes.

Without dataset parameters and `FROM` clauses, a query reads the default graph, or the merge of all graphs if the server is configured with `store.default_graph = "union"` ([config-reference.md](config-reference.md)). `/version` says which.

A default graph merged from several graphs (`FROM`, `default-graph-uri`, the union default graph, or a restricted user's readable graphs) keeps each blank node's identity across graphs, as Jena, GraphDB and Oxigraph do: a statement that two graphs hold, blank nodes included, counts once, and a blank node that two graphs share is one node of the merge, the same node as in `GRAPH`. This is a deliberate deviation from the RDF merge that SPARQL 1.1 §13.2 asks for, which keeps the blank nodes of different graphs apart.

#### Full-text search

Full-text search uses Blazegraph's vocabulary (what ResearchSpace sends), in any basic graph pattern.

Write a search's options next to it. After `VALUES`, `BIND`, `OPTIONAL` or a property path that repeats, chooses or negates (`:p+`, `:p|:q`, `!:p`), or in a group of its own (`{ … }`), an option stands in another basic graph pattern and is read as an ordinary triple, so the query usually finds nothing. The same holds between two statements where the second has an object whose own `[ … ]` has such a path. A `FILTER` in between does no harm, nor does a path of plain steps (`:p/:q`, `^:p`).

A predicate is a full-text search only where the query names a search predicate itself (`bds:search` and its options, `text:query`, `luc:`…), or where a pre-bound value or a `LATERAL` puts one into a variable predicate. So does an `EXISTS` that puts one in per value: where its pattern holds a subquery with a `LIMIT`, or an `OPTIONAL`, `MINUS`, `FILTER` or `BIND` that reads the outer row. An `EXISTS` over triple patterns, paths, `VALUES`, joins, unions and `GRAPH` (below its filters) is joined, and its variable predicate reads the stored statements; not one that draws a value (`RAND()`, `UUID()`…), which is evaluated per row, nor one that holds a triple term with variables, nor, with the OWL 2 QL rewriting on, any `EXISTS`: the query's preparation may make those evaluated per value, so they count as putting one in. A predicate that is only related to a search predicate (an `owl:sameAs` alias, or a name the OWL 2 QL rewriting infers) is no search: it is read as an ordinary triple pattern, under the query's equality setting. A search predicate the query names stays a search, whatever equality or the rewriting says about it.

```sparql
PREFIX bds: <http://www.bigdata.com/rdf/search#>
SELECT ?s ?o ?score WHERE {
  ?o bds:search "tower bridge" ; bds:relevance ?score ; bds:matchAllTerms "true" .
  ?s rdfs:label ?o .
}
```

| Predicate | Object |
|---|---|
| `bds:search` | the words (a literal); a word ending in `*` matches as a prefix; words in double quotes are a phrase, matching the literals that hold them in sequence (`"\"quick brown\" fox"`); `-word` excludes the literals that have it; `word~` (two edits) or `word~1` matches words within that many insertions, deletions, substitutions or transpositions; case doesn't matter |
| `bds:relevance` | a variable: an `xsd:double` in (0, 1], the best match 1 (BM25, normalised) |
| `bds:rank` | a variable: the rank by relevance, from 1 |
| `bds:matchAllTerms "true"` | every word must occur (else any) |
| `bds:prefixMatch "true"` | every word matches as a prefix |
| `bds:minRelevance`, `bds:minRank`, `bds:maxRank` | limits |
| `bds:stem "en"` | words match by their Snowball stem in that language, phrases too: `"connect"` finds *connected*, *connection*, *connecting* (an NRESE extension; Blazegraph ignores it). Languages: ar, da, de, el, en, es, fi, fr, hu, it, nl, no, pt, ro, ru, sv, ta, tr |

An output that already has a value filters: `bds:rank 2` keeps the match of rank 2, and so does a variable that a pre-bound value, a `LATERAL` or an `EXISTS` put 2 in. The same holds for `bds:relevance`, for the score and the literal of `text:query` below, and for `luc:score`. A variable that stands in two outputs keeps the matches where both have the same value.

Several searches with the same subject in one pattern (`bds:search`, or `luc:`) each have their own options: an option belongs to the search written last before it, and one written before all of them to the first. Where searches stand in a row and options of one kind follow them together, these are given out in the same order; if there are fewer options than searches, the last searches get them, and if there are more, the last search gets the rest. Of two options of one kind a `bds:search` uses the last, and a variable in the first stays unbound; a second `luc:score` is read as a stored statement, so the pattern usually finds nothing.

The matched literal (the subject) is a simple or language-tagged string that is the object of a statement in the graph the pattern reads. Under `GRAPH ?g` the search runs per named graph of the query's dataset (SPARQL 1.1 §18.6): a row per literal and graph that has it, `?g` bound, at the same relevance; `bds:rank`, `bds:minRank` and `bds:maxRank` count within each graph, so there `bds:maxRank` doesn't shorten the search (every match is read), while `bds:minRelevance` does. Words are runs of letters and digits. The index is built in memory at the first search and extended with new literals at later searches; a durable store writes it to `derived/` of its data directory after each checkpoint and reads it back at the first search after a restart, so it isn't built again. Searches start the pattern's joins.

The same index answers Jena's `text:query` (what Fuseki clients send) and GraphDB's legacy `luc:` predicates.

```sparql
PREFIX text: <http://jena.apache.org/text#>
SELECT ?s ?score ?label WHERE {
  (?s ?score ?label) text:query (rdfs:label "tower AND bridge" 10 "lang:en") .
}

PREFIX luc: <http://www.ontotext.com/owlim/lucene#>
SELECT ?x ?score WHERE { ?x luc:myIndex "tower bridge" ; luc:score ?score }
```

`text:query`'s subject is `?s` or a list of `?s`, the score, the matched literal, its graph (which stays unbound) and its property (bound where the object names none); its object is the query string or a list of an optional property, the query string, an optional limit on the matched literals (counted among the objects of the property, if one is given) and `"lang:xx"`. Without a property, a literal matches as the object of any property. `luc:` takes any index name (there is one index, over every string literal) and finds the resources with a matching literal. Query strings are read as Lucene's syntax as far as this index goes: words, phrases, `word*`, fuzzy `word~` and `word~1`, `AND` (every word needed, else any), `NOT` and `-` (the word is excluded; a phrase after them is dropped); `OR`, `+`, field names and boosts (`^`) are dropped ([what to do](../limits.md#sparql)). Scores are the relevance above, not Lucene's.

#### Vector similarity search

Vector similarity search goes through a virtual `SERVICE`. The vectors are literals of the datatype `nrv:vector` (`"[0.12, -0.5, 0.33]"^^nrv:vector`, numbers as in a JSON array, which is what embedding services return), and the search finds the nearest ones.

```sparql
PREFIX nrv: <urn:nrese:vector:>
SELECT ?doc ?score WHERE {
  ?doc ex:embedding ?v .
  SERVICE nrv:search {
    ?v nrv:near "[0.12, -0.5, 0.33]"^^nrv:vector ; nrv:k 10 ; nrv:score ?score .
  }
}
```

| Predicate | Object |
|---|---|
| `nrv:near` | the query vector: a vector literal, or a variable the rest of the query binds to one (`?other ex:embedding ?q`: a search per value) |
| `nrv:k` | how many nearest vectors per query vector (default 10; 1 to 10,000, else a client error) |
| `nrv:score` | a variable: the cosine similarity or dot product (`xsd:double`), or the Euclidean distance with `nrv:metric "l2"` |
| `nrv:rank` | a variable: the rank, from 1 |
| `nrv:metric` | `"cosine"` (the default), `"dot"` or `"l2"` |
| `nrv:exact true` | compare every vector |
| `nrv:searchBudget` | the graph search's beam (default 64; 1 to 1,000,000, else a client error): wider finds more of the true nearest, slower |

The subject is the matched vector literal; only literals the query's dataset uses as objects are found, so a user finds no vector of a graph it may not read. The search returns the `k` nearest vectors that satisfy the patterns joined to it (`?doc ex:embedding ?v` with other conditions on `?doc`). Where those patterns are estimated to bind few rows, they go first and the search is among their values: an exact scan when they are few (under 2% of the vectors of that dimension), the graph with that filter otherwise. Where they bind many, the search goes first, its beam widened by the share of the vectors they are estimated to bind (as for a filter the graph applies itself), and each hit, nearest first, is checked against them through the indexes until `k` pass (100,000 vectors of 384 dimensions: 0.24 ms a query through the graph, recall@10 0.94; 1.3 ms exact). Vectors of each dimension are indexed in memory at the first search and extended with new literals at later ones; up to 20,000 of a dimension are compared exactly, beyond that through an HNSW graph per metric. The graph is built at the first search that needs it, at once up to 50,000 vectors and on a thread of its own beyond (searches scan exactly until it is there); vectors added later are scanned exactly until they pass a tenth of the graph, which is then extended on a thread. A durable store keeps the vectors and graphs in `derived/` (written after each checkpoint), so a restart doesn't rebuild them. Wrong options are client errors that name the option.

#### GeoSPARQL functions

[GeoSPARQL 1.1](https://docs.ogc.org/is/22-047r1/22-047r1.html) functions work over geometry literals (`geo:wktLiteral`, `geo:geoJSONLiteral`, and `geo:gmlLiteral` for the simple features: points, lines, polygons, envelopes and their multi-forms), in any expression: the Simple Features, Egenhofer and RCC8 relations (`geof:sfWithin`, `geof:ehCovers`, `geof:rcc8ntpp`, …), `geof:relate` (DE-9IM), `geof:distance`, `geof:area`, `geof:length` (with an OGC unit such as `uom:metre`), `geof:buffer`, `convexHull`, `envelope`, `centroid`, `intersection`, `union`, `difference`, `symDifference`, `getSRID`, `isEmpty`, `dimension`, `boundary`, `asWKT`, `asGeoJSON`. Constructions answer in their first argument's serialisation (GeoJSON only in CRS84), coordinates rounded to 9 decimal places; `buffer` in metres works on CRS84 too (in a plane about the geometry); an empty literal is the empty geometry. Coordinates are CRS84 (longitude, latitude) unless the literal names another system (GeoJSON is always CRS84; GML names it in `srsName`); EPSG:4326, under any of its names below, is read and written latitude first, and compared and measured as CRS84. In CRS84, metres are geodesic (WGS84), degrees planar. `distance`, `area`, `length` and `buffer` also measure, planar and in metres only, in these projected systems whose axes are in metres (from the EPSG registry): WGS 84 / UTM zones (EPSG:32601–32660, 32701–32760), WGS 84 / Pseudo-Mercator (3857), ETRS89 / UTM zones 28N–38N (25828–25838), ETRS89 / LAEA Europe (3035), RGF93 / Lambert-93 (2154), OSGB36 / British National Grid (27700) and DHDN / Gauss-Krüger zones 2–5 (31466–31469), under any EPSG identifier form (`http://www.opengis.net/def/crs/EPSG/<version>/<code>`, `urn:ogc:def:crs:EPSG:<version>:<code>`, `http://www.opengis.net/gml/srs/epsg.xml#<code>`, GML's `EPSG:<code>`). Another unit there, or a measure in any other system, gives no value (an expression error, as for a unit a measure doesn't know): its coordinates' unit isn't known, so no requested unit can be shown to be its own. A CRS database, with units and conversions for every system, comes in v2.0; until then, convert the coordinates to CRS84 or one of the systems above before loading, and measure those. The other functions work in any system, both geometries in the same one. The relations also work as triple patterns between features and geometries (`?building geo:sfWithin ex:Berlin`, GeoSPARQL's query-rewrite extension): a feature relates through its `geo:hasDefaultGeometry` (else its `geo:hasGeometry`), a geometry through its `geo:asWKT`, `geo:asGeoJSON` or `geo:asGML`; relation statements in the data count as well; an R-tree over the shapes' bounding boxes finds the candidates (built at the first such pattern, kept for the snapshot, and charged to the memory of the query that builds it: a filter whose query has no room for it runs without it, a relation pattern fails with the memory error). Geometries, features and relation statements come from the graph the pattern reads (the dataset's default graph or the `GRAPH`), as the user's access restricts it, so a user gets no relation, candidate or count from a graph it may not read; `GRAPH ?g` relates within each graph. A filter `geof:sfWithin(?wkt, constant)` (any relation but the disjointness ones) over a `geo:asWKT`-style pattern starts the joins from the literals the R-tree finds near the constant, in the same graphs. Not read: GML curves with arcs and 3D solids. Such a literal is no geometry, so every function over it gives no value (an expression error). What to do: store an arc as straight segments (a `LineString`, or a `Polygon`'s ring); for a 3D solid, none known. The GeoSPARQL compliance benchmark runs in CI; its result is under [standards](../what-it-covers.md#standards).

For an area in metres, a side is the shortest line between its two points, not a parallel. Cut a polygon across the 180th meridian in two there, and one wider than 180 degrees of longitude into parts no wider than that (a `MULTIPOLYGON`): such parts are right whichever way their rings are written. Uncut, a wide one needs its outer ring counter-clockwise, its holes clockwise and no side longer than 180 degrees, and a box from -180 to 180 degrees has the area 0. Cut a box along parallels into parts of at most 10 degrees: wider parts can be a quarter off.

#### Updates

The [contracts](#endpoint-contracts) say how to send them.

<a id="update-parameters"></a>

| Parameter | Meaning |
|---|---|
| `using-graph-uri`, `using-named-graph-uri` (repeatable) | The dataset of every `WHERE` clause; replaces `USING` |

`CLEAR GRAPH` and `DROP GRAPH` of a graph that holds nothing succeed: the store doesn't record empty graphs, so there is nothing to miss.

#### Formats

<a id="result-formats"></a>Result formats are chosen from the `Accept` header by weight (`q`), with wildcards, and the first of each list is the default.

| Query form | Media types |
|---|---|
| `SELECT` | `application/sparql-results+json`, `application/sparql-results+xml`, `text/csv`, `text/tab-separated-values` |
| `ASK` | `application/sparql-results+json`, `application/sparql-results+xml` |
| `CONSTRUCT`, `DESCRIBE` | `application/n-triples`, `text/turtle`, `application/rdf+xml`, `application/ld+json`, `application/n-quads`, `application/trig`, `application/x-binary-rdf` (RDF4J's Binary RDF, also accepted as a payload) |

`application/json` and `application/xml` are taken as the SPARQL results formats. Other names RDF4J clients send are taken as the graph formats, in `Accept` and as a payload: `application/x-turtle` as Turtle, `text/x-nquads` and `text/nquads` as N-Quads, `application/x-trig` as TriG. One of these names in `Accept` is answered under that name. `text/plain` is taken as N-Triples in `Accept` only; a payload sent as `text/plain` is refused (415).

## Classification

`GET /dataset/classification` gives the OWL 2 DL class hierarchy of the asserted statements (all graphs), computed on request by the DL engines ([design](../design/owl2-dl.md) §7), by the context core where its Horn stage takes the ontology (EL and Horn ontologies) and else by the hypertableau driver (known and possible subsumers, tests in parallel on `dl.threads` workers, within `dl.timeout`). The result is kept per revision, so a second request on an unchanged store is free. It answers N-Triples when the first `Accept` header holds the text `application/n-triples` or `text/plain`, in any letter case, and JSON for any other `Accept`, never `406`.

- `application/json` (the default): `profile` (`OWL 2 DL`), `subsumptions` (pairs `[sub, super]` of class IRIs, every one, equivalent classes both ways, without `owl:Thing`), `unsatisfiable` (classes that can have no instance), `equivalent_to_thing`, `consistent` (`true`; `false`: the ontology has no model, and nothing is listed; `null`: not decided) with `consistency` (`consistent`, `inconsistent` or `unknown`), `engine` (`context-core`, `tableau`, or `el`: the EL classifier, where role automata (an irregular role hierarchy, or one their construction can't take) are all the DL engines leave out and the ontology has no assertion, no range on a property of a chain and nothing the EL classifier skips, under `dl.outside_profile = proven`, the default), `complete` (nothing left out and the consistency decided) and `incomplete` (why subsumptions may be missing: a budget ran out, a construct the engines lack, or, for `el`, an object-property range; what is listed is entailed either way), `micros`; where a procedure answered past what the DL engines left out (`el`), `outside_profile`: `what` (each cause they left out: `an irregular role hierarchy` where the reader found the input outside OWL 2 DL's global restrictions, *Structural Specification* §11.2, and the engines' own omissions, such as `a role automaton outside the engine's regular class` or `a role automaton the engine could not build`), `by` (the procedure), `guaranteed` and `not_guaranteed` (what its answer guarantees, and what not; only with the reader's finding does it say the input breaks the global restrictions and that reasoners which check them refuse it)
- `application/n-triples`: the same as `rdfs:subClassOf` statements, `owl:Nothing` as the superclass of unsatisfiable classes; an inconsistent ontology as the one statement `owl:Thing rdfs:subClassOf owl:Nothing`; where a procedure answered past what the DL engines leave out, a comment line first: `# The DL engines leave out an irregular role hierarchy, a role automaton the engine could not build; answered by el. Guaranteed: … Not guaranteed: …`

Both forms carry `NRESE-Completeness` (regime `owl2-dl`, as query answers do): `complete`, or `sound-only` with the reasons (`dl: …`), an undecided consistency among them. An answer such a procedure gave names what the DL engines left out and the procedure after the regime: `complete; regime=owl2-dl; outside="an irregular role hierarchy, a role automaton the engine could not build"; by=el` where the reader found the input breaks OWL 2 DL's global restrictions, or `outside="a role automaton the engine could not build"` (or `"a role automaton outside the engine's regular class"`) where it is within them.

`GET /dataset/realisation` gives each named individual's types under OWL 2 DL, by the same engines (a type is tested by whether its negation makes the ontology inconsistent, candidates cut by the models found). JSON: `profile` (`OWL 2 DL`), `types` (individual IRI → every named class it is an instance of; none for an inconsistent ontology), `consistent` and `consistency` (as above), `engine`, `complete`, `incomplete`, `micros`; N-Triples: `rdf:type` statements, or an inconsistency's one statement as above; the format chosen as for `/dataset/classification` (JSON for an `Accept` it can't serve, never `406`); the same `NRESE-Completeness` header.

The hierarchy isn't stored, and the reasoning modes materialise instance-level inferences (see [config-reference.md](config-reference.md)).

## Graph Store Protocol

The [SPARQL 1.1 Graph Store HTTP Protocol](https://www.w3.org/TR/sparql11-http-rdf-update/) works on `/dataset/data?default` or `/dataset/data?graph=<IRI>`.

| Method | Does | Answers |
|---|---|---|
| GET, HEAD | Reads the graph, in the graph formats above | 200; 404 if the named graph doesn't exist |
| PUT | Replaces the graph with the payload | 201 if it created the named graph, 200 if it replaced it, 204 for the default graph |
| POST | Adds the payload to the graph | as PUT |
| DELETE | Removes the graph | 204; 404 if the named graph doesn't exist |

- A named graph exists while it holds statements; the default graph always exists. So an emptied or only created (`CREATE GRAPH`) named graph answers 404 to `GET` and `DELETE`. What to do: read that 404 as an empty graph; to keep an empty graph listed, none known.
- `GET` streams the graph as it is read (HTTP/1.1 and HTTP/2), its output buffered within a fixed bound; for a reader of only some graphs who sees inferred statements, a view of them may be built first. `HEAD` answers whether it exists, without sending its statements. The read's timeout (`budgets.graph_read_timeout`) bounds the wait for the first chunk and then each stall: a client that keeps reading gets all of a large graph unless the read itself stalls that long, and one that stops reading for that long (or disconnects) ends the read. A failure after the first chunk aborts the transfer (no final chunk, or a reset HTTP/2 stream), so a truncated body never looks complete. RDF4J's `GET /statements` streams the same way. HTTP/1.0 can't mark a cut body, so there a reader of every graph gets the answer held whole and sent with its `Content-Length`: it is assembled within the first wait, then each part must be taken within the stall limit, and a stop before it is sent gets its own status. What is held is charged to `budgets.query_memory` (`413` past it) within the memory all queries share (`503` when that has no room). A reader of only some graphs is refused a `GET` there with `426`.
- Writers' named bounds, so a stream's memory doesn't grow with the data: JSON-LD writes a subject with more than 64 KiB of statements as several node objects with the same `@id` (`jsonld-node-flush`; JSON-LD merges them), and Binary RDF refers by id to at most 65,536 values holding at most 4 MiB, writing others in full (`binary-rdf-idtable-bytes`).
- Payloads: any of the seven graph formats, named by `Content-Type`. A payload that names graphs of its own (possible in N-Quads, TriG and JSON-LD) is rejected.
- `Content-Location` gives the base IRI, an absolute one, for relative IRIs in the payload.
- Writing the same content twice leaves the same graph: blank nodes are scoped to the payload, and a `PUT` replaces.

## RDF4J protocol

The server speaks the [RDF4J REST protocol](https://rdf4j.org/documentation/reference/rest-api/), as RDF4J's `HTTPRepository` and the tools built on it speak it. The configured store is repository `nrese` (what `/dataset/…` serves), and `PUT /repositories/{id}` creates another (for administrators; in on-disk mode it is kept under `repositories/<id>/` of the data directory and opened again at start; with the default's store settings). The repository configuration in the body (RDF4J's, Turtle unless `Content-Type` says otherwise) sets its title (`rdfs:label`) and reasoning: GraphDB's `ruleset` (`empty`, `rdfs`, `rdfsplus`, `owl-horst`, `owl2-ql`, `owl2-rl`, also `-optimized`, or an NRESE reasoning mode), else an RDFS inferencer sail (`…RDFSInferencer`) for RDFS and a sail stack without one for none; a configuration naming neither keeps the server's reasoning, and one naming another repository id is refused (400). User rules: a `ruleset` that is the path of a GraphDB ruleset file (`….pie`, read on the server; the whole program), or rules in the configuration (`nrc:rules`, Notation3 unless `nrc:rulesFormat "pie"`, `nrc:` = `https://nrese.dev/ns/config#`; added to the ruleset named beside them, else the whole program); a configuration with both is refused (400), since a repository has one set of rules. What its classifications answer outside OWL 2 DL: `nrc:outsideProfile` (`proven` or `dl-part`; the server's `dl.outside_profile` when absent). Rules are checked when the repository is created (400 with the faulty rule) and kept with its settings and `DELETE /repositories/{id}` removes one with its data. A repository besides the default has no preloaded ontology; its `SERVICE` calls go to the endpoints `federation.allow` names, as the default's do.

| Path | What |
|---|---|
| `GET /protocol` | the protocol version, `12` |
| `GET /repositories` | the repository list (`uri`, `id`, `title`, `readable`, `writable`), as [a list](#rdf4j-lists); the default repository's title is `NRESE` until its settings give one |
| `PUT`, `DELETE /repositories/{id}` | a repository created or removed (admins) |
| `GET`, `POST /repositories/{id}` | a SPARQL query (`query`, `infer`, `inference-scope`, the dataset parameters); a form with `update`, or a body sent as `application/sparql-update`, is an update (`204`) |
| `GET /repositories/{id}/statements` | the statements matching `subj`, `pred`, `obj`, `context` (repeatable), `infer`, in the negotiated RDF format (N-Quads and TriG with their graphs) |
| `POST /repositories/{id}/statements` | an RDF payload added (into each `context` if given, else into the graphs it names), or a SPARQL update (`update=` form, `application/sparql-update`) |
| `PUT /repositories/{id}/statements` | the statements of the `context`s (or all) replaced by the payload |
| `DELETE /repositories/{id}/statements` | the statements matching `subj`, `pred`, `obj`, `context` removed |
| `GET /repositories/{id}/size` | the number of statements (in the `context`s) |
| `GET /repositories/{id}/contexts` | the named graphs (`contextID`), as [a list](#rdf4j-lists) |
| `GET`, `DELETE /repositories/{id}/namespaces`; `GET`, `PUT`, `DELETE /repositories/{id}/namespaces/{prefix}` | namespace prefixes; all of them (`prefix`, `namespace`) as [a list](#rdf4j-lists) |
| `/repositories/{id}/rdf-graphs/service` | the Graph Store protocol, as `/dataset/data` |
| `POST /repositories/{id}/transactions` | begins a transaction: `201` with its URL in `Location` |
| `PUT /…/transactions/{txid}?action=ADD`, `DELETE`, `UPDATE`, `COMMIT`, `PING`, `QUERY`, `GET`, `SIZE`; `DELETE /…/transactions/{txid}` | a transaction's operations; `COMMIT` applies them in one commit, `DELETE` rolls back |

<a id="rdf4j-lists"></a>The three lists (`/repositories`, `/contexts`, `/namespaces`) are SPARQL results in JSON, or in XML when the first `Accept` header holds the text `sparql-results+xml`, in lower case, and not `sparql-results+json`. That is a search in the text, not a full negotiation: weights (`q=`) don't count. Any other `Accept` gets JSON, never `406`. A repository title, a prefix or a namespace with a character XML 1.0 can't carry (U+FFFE, U+FFFF, or one below U+0020 other than tab, line feed and carriage return) is refused with `400` when it is set, on every route that sets one. A store that already holds one still lists everything: the XML form has U+FFFD in that character's place, the JSON form and the stored value keep it. To repair such a value, set the title or the namespace again; delete a prefix, percent-encoded in the path, and bind another.

Terms in `subj`, `pred`, `obj` and `context` are written as in N-Triples (`<iri>`, `_:b`, `"text"@en`, `"1"^^<…#int>`), and `context=null` is the default graph. `preserveNodeId=true` is honoured on `POST`/`PUT /statements` and on a transaction's `ADD` and `DELETE`: a payload's blank-node label names the store's node with that label, nodes loaded at startup included, in this payload and any later one, in every format. The store's label is the one N-Triples and SPARQL results show; an RDF/XML answer writes some labels otherwise (`x_…`), and those name other nodes when they are sent back. A label N-Triples can't write (JSON-LD, RDF/XML and Binary RDF take some) names a node within its payload only, and a node written without a label (`[]`, a JSON-LD object without `@id`) is a new one each time. By default each payload gets fresh blank nodes, one per label across all its graphs and `context`s: a later payload can name such a node by the label the store gave it, with `preserveNodeId=true`, but not by the one it was sent with. A blank node's label stays the same once committed: across later commits, restarts and compaction, image backups, and inference, which adds statements about the same node and makes no new blank nodes; the label isn't retired when the node's last statement is removed, so a later payload with `preserveNodeId=true` and that label names a node with it again. A label changes only where data is parsed again: an N-Quads restore gives fresh labels, and inside a transaction a read (unless it reuses the last read's result) and the `COMMIT` apply the operations anew, so a label a read there shows for a payload sent without `preserveNodeId=true`, for a node written without a label or with one N-Triples can't write, or for an update's template, need not name the committed node. Writes go through the same pipeline as SPARQL updates (validation, reasoning, the SHACL gate) and need the update permission. A transaction keeps its operations as they were sent (an update's text, a payload to add, a removal's patterns), not their effects, and `COMMIT` runs them again, in one commit. A read in it (`QUERY`, `GET`, `SIZE`) applies them, for that read, to the latest commit, in a speculative engine transaction that is never committed and takes no writer slot, so other clients commit meanwhile; the result is kept for the transaction's next read until it or the store changes. A read applies the operations with the reader's rights: one that would change a graph the requester may not read is refused with 403 at the read, as at `COMMIT`; the right to write is checked at `COMMIT`. A read doesn't reason over the pending changes: their inferences follow at the commit, and the answer's status says so. From that:

- An update with a `WHERE`, a `CLEAR` or `DROP`, and a removal by pattern act on the data as it is at the commit, not as it was when the operation was acknowledged: if another client commits in between, they match that client's statements too.
- A value an update generates (`UUID()`, `STRUUID()`, `RAND()`, `NOW()`, `BNODE()`, and the blank nodes of a template, of a payload sent without `preserveNodeId=true`, or written without a label) is generated again each time a read applies the operations, and at the commit, so a value read inside the transaction may differ from the one committed.
- A malformed update is acknowledged (200) and fails at the next read or at `COMMIT`.
- A `COMMIT` that fails has ended the transaction: it can't be retried, and a rollback after it answers 404.

What holds: nothing of a transaction is visible to others before its `COMMIT`, which is one commit, all or nothing; an update's read and write happen together at the commit, so it never loses another writer's change; and an open transaction never blocks other writers. A transaction belongs to whoever began it. A begin may name its isolation level (`transaction-setting__org.eclipse.rdf4j.common.transaction.IsolationLevel`, or the older `isolation-level`, in the URL or the form body): `NONE`, `READ_UNCOMMITTED`, `READ_COMMITTED` and `SNAPSHOT_READ` begin, and `SNAPSHOT`, `SERIALIZABLE` and unknown levels are refused with 400 and the reason as plain text. A transaction that begins does what this section says, whichever level it named (one snapshot for a whole transaction comes in v1.6). Transactions untouched for ten minutes are dropped: any later call on one answers 404. What a transaction keeps until its commit draws on the memory queries share: an operation it has no room for is refused with 503, and the operations collected before it stay as they were (commit or roll back to give the memory back; a read still running keeps what it reads until it ends). Namespaces start as `rdf`, `rdfs`, `owl` and `xsd`; an on-disk store keeps them in `namespaces.json` in its data directory. A query or update may use them without declaring them, as in GraphDB and RDF4J repositories: a prefix it uses but doesn't declare means what the repository binds it to (its own `PREFIX` declarations win; the result cache keeps such queries apart per set of namespaces).

### GraphDB's repository calls

Three of GraphDB's repository calls (its "Managing repositories with the REST API") are served, so that a client which sets up its repository by them can do so here; nothing else of that API is (another method on these paths, or another `/rest/` path, is `404`, or `403` on these paths for a request a browser marks as coming from another site, as below; `HEAD` is answered as HTTP answers it, as `GET` without the body). They answer while the default repository can't serve.

| Path | What |
|---|---|
| `GET /rest/repositories` | every repository of the catalogue, the ones `GET /repositories` lists, to every reader, as JSON: per repository `id`, `title`, `uri` (its RDF4J URL, from `server.public_url` when set, else from the request's host: behind a proxy, set `server.public_url`), `type` and `sesameType` (both `nrese`, this server's own), `location` (`""`), `readable` (it serves), `writable` (it serves and the server takes updates) and `local` (`true`). `readable` and `writable` describe the repository, not the requester's rights |
| `GET /rest/repositories/{id}` | one of them, as in the list; `404` for an id the list doesn't have |
| `POST /rest/repositories` | a repository created (administrators) from the configuration in the `multipart/form-data` part `config`, read as `PUT /repositories/{id}` reads its body, its id from `rep:repositoryID`: `201` with `Location: /rest/repositories/{id}` |

What the creation answers besides `201`:
- `409` only where an open repository has exactly this id; an id taken otherwise (another case of it, a repository of it that can't serve, its creation or removal under way, a directory of its name) is `503` with the reason, as nothing was created. A read replica answers `404`: it takes no administrator's change, its repositories being its primary's.
- `400` for no `config` part, a second one, a part of another name, no `rep:repositoryID`, an id that can't name a repository, a ruleset this server doesn't serve, a `ruleset` naming a ruleset file (this call reads no file on the server; use `PUT /repositories/{id}` or `nrc:rules`), and a `location` parameter or `X-GraphDB-Repository-Location` header (repositories are created on this server only).
- `415` for a body that isn't multipart, or a `config` part of a type the server doesn't read as RDF (an untyped part, or `application/octet-stream`, is Turtle).
- `413` for a `config` part larger than 1 MiB, or a body larger than that and 64 KiB: a repository configuration is kilobytes.
- `403`, before any of its body is read, for a request a browser marks as coming from another site: a `Sec-Fetch-Site` other than `same-origin` or `none` (so `same-site` is refused too), or without it an `Origin` whose host and port aren't the server's own (`server.public_url`'s when set, else the `Host` header's), or the header that decides (`Sec-Fetch-Site` when present, else `Origin`) sent twice; a client that sends neither header, as every client but a browser, is served.

## SHACL validation

[SHACL](https://www.w3.org/TR/shacl/) validation is at `/dataset/shacl`.

| Method | Validates against | Body |
|---|---|---|
| GET | The repository's shapes graph (`shacl.shapes_graph`, by default `http://rdf4j.org/schema/rdf4j#SHACLShapeGraph`) | none |
| POST | The shapes in the request body; they aren't stored | The shapes, in any graph format |

Shapes are stored like any graph, with `PUT /dataset/data?graph=<the shapes graph>`.

| Parameter | Meaning |
|---|---|
| (none) | Validate every graph, except graphs that hold shapes |
| `graph=<IRI>` or `default` | Validate one graph (`urn:x-arq:DefaultGraph` and `urn:x-rdflib:default` name the default graph) |
| `shapes-graph=<IRI>` | `GET` only: shapes stored in another named graph (400 for a name of the default graph) |
| `infer=false` | Validate asserted statements only (the default includes inferred ones) |

The answer is the validation report, with status 200 whether the data conforms or not. A validation changes nothing, and a report that doesn't conform rejects no write. The report comes in two forms.
- `text/turtle` by default, or `application/n-triples`, `application/rdf+xml`, `application/ld+json`, `application/n-quads` or `application/trig`: the `sh:ValidationReport` graph;
- `application/json`: `conforms`, `revision`, `shapes` (how many were used; 0 means no shapes were found) and `results`, each with `focusNode`, `resultPath`, `value`, `sourceShape`, `sourceConstraintComponent`, `resultSeverity`, `resultMessage` (each message's text) and `resultMessageLanguage` (each message's language tag at the same position, `null` for a message without one); and `failures` (the validation failures, as text; with any, `conforms` is false).

Ill-formed shapes are 400, naming the shape and the parameter.

These are its limits.

- SHACL Core and SHACL-SPARQL; SHACL Advanced Features are not supported, nor is `sh:entailment` (a shapes graph that asks for an entailment regime is reported as a failure). Commits are validated where the SHACL gate is on (`shacl.gate`, off by default: [config-reference.md](config-reference.md#shacl.gate), which says when a commit is refused); bulk loads (`nrese-server load`, the import endpoints) skip the gate ([storage](../spec/02-storage-and-transactions.md#bulk-loads)).
- An enforcing gate's [refusal](#example-a-commit-refused-by-shacl) lists the results and validation failures that caused it. The result fields use the same JSON form as this endpoint's report. A refusal sorts each result's `resultMessage` entries.
- With the gate on, a successful write that published unchecked data sends `NRESE-SHACL: unchecked; cause=<cause>` to a writer who can read the shapes graph. Causes include `no-shapes` and `import`. A change of the shapes graph that was checked in full sends no such header, also where the store still holds earlier results. A writer who cannot read that graph always gets `NRESE-SHACL: not-shown` on success in `report` or `enforce` mode. With the gate off, the header is absent.
- `NRESE-SHACL` describes the publication made by this request. The store can still contain unchecked data. In this release, a rebuild's mark appears only in the rebuild's own response.
- <a id="shapes-that-check-nothing"></a>With `shacl.gate = enforce` and `gates.undecided = refuse`, two writes get `undecided-reject` (400): a data write while the shapes check nothing, that is, while no active shape has a target and there is no `sh:entailment` (no shapes at all included), and a change of the shapes graph after which they check nothing where before they checked something. With the default `mark`, both can publish unchecked. A change of shapes that checked nothing before and check nothing after it is admitted under either, marked `no-shapes`. One exception: shapes that can't be compiled for want of memory count as having checked something. A change after which nothing is checked is then refused under `refuse`, whatever the shapes before it were; free or raise the shared query memory (`budgets.total_query_memory`) and send it again. An `sh:entailment` fails every validation, so with one a data write is refused as a SHACL failure, under `mark` too.
- When stored shapes cannot compile, a writer who can read them gets `shacl-shapes-unusable` (409). Repair or clear the shapes graph at `/api/v1/repositories/{id}/shapes`. For a writer who cannot read that graph, a refusal due to unavailable shapes, unusable shapes or SHACL findings returns the same `commit-reject` (400) with no `shacl` member.
- A `POST`'s shapes live in a transaction of its own that is never committed and takes no writer slot, so other writes go on; they count against the request's memory.
- The shapes graph is an ordinary graph: queries see it, and reasoning reads it like any other.

Under `enforce` with `gates.undecided = refuse`, both import routes reject the request before reading RDF. Use `gates.undecided = mark` to allow unchecked imports while imports have no SHACL check. In the synchronous response and the job report, `load_effect` has `kind: "published"` with the load's `revision` and `receipt`, or `kind: "nothing_published"`. An import that fails after loading still gives the load's receipt. Administrators can read all graphs and are the only callers of these routes.

A rebuild that fails after publishing gives its receipt and revision in the problem's `write_effect`. A settings or rules change that rolls back returns its error without a receipt.

## Draft checks (`/api/v1/draft-check`)

A draft check validates, queries or reasons over inputs sent with the request, before they are stored anywhere: data, a schema, SHACL shapes and a query, each pinned by its SHA-256. Each check runs in a throwaway in-memory store, and no repository is read or written. The permission asked is the one to query.

| Method and URL | What |
|---|---|
| `GET /api/v1/draft-check/capabilities` | `protocol` (the protocol's earlier name, until clients read `protocols`), `protocols` (every name a request may give, the preferred first), `operations` (`shacl`, `query`, `reasoning`), `profiles`, `semantics`, `build_id` and `max_seconds`, the longest time limit a request may ask for |
| `POST /api/v1/draft-check` | One check, as JSON, answered as JSON |

A request names:

- `protocol` (`store-check/1`; the protocol's earlier name, which the capabilities' `protocol` gives, is accepted too) and `operation`;
- the check's identity, echoed unchanged in the answer: `request_sha256`, `scope`, `build_id`, `semantics_id`, `profile`, `input_hashes`;
- `limits`: `max_seconds`, `max_results`, `max_triples`;
- `inputs`: `data`, `schema` and `shapes` as N-Triples, and `query` as SPARQL, as the operation needs them.

Every answer is 200, with the identity as asked, `effective_limits` (never lowered without saying so) and the outcome:

- `terminal_status` (`completed`, `failed`, `timeout`, `unsupported`), `complete`, `unsupported` and `detail`;
- SHACL: `shacl_conforms`, `shacl_applicable` (some targeted shape had a focus node and a constraint) and `shacl_meta_validated`;
- a query: `observed_ask`, or `observed_rows` with each term's `kind` (`uri`, `literal`, `bnode`), `value`, `datatype` and `language`;
- reasoning: `logical_consistent` and `unsatisfiable_classes`.

The answer refuses a request for another build, semantics or profile, a time limit above the server's query timeout, and inputs that don't match their pinned SHA-256. A request that isn't a draft check is 400, and one larger than the upload limit is 413.

What a check means, under the semantics `nrese:draft-check/2` and the one profile, `owl2-rl`:

- SHACL checks the data and the schema together, asserted statements only, with SHACL Core. SHACL-SPARQL, SHACL-AF and `sh:entailment` are reported as unsupported.
- A query reads the data alone, asserted statements only, `ASK` and `SELECT`. More rows than `max_results` is a failure, never a cut answer.
- Reasoning gives `logical_consistent: false` where the OWL 2 RL rules or the OWL 2 DL engines find no model, `true` where neither does and both decided, and `null` where it isn't decided, which means the check couldn't run, not that it passed. The OWL 2 DL classification lists the unsatisfiable classes, none for an inconsistent input. Axioms either engine skipped, and an undecided verdict, are reported as unsupported, and the answer is then not complete.

## Engine API (`/api/v1`)

The engine API is one repository-scoped API for what the server does, the same for every repository ([ADR-0007](../adr/0007-one-engine-api.md), and library-only parts, such as Notation3 data and resolving quarantined statements, have none yet). The `/dataset/…` routes are the default repository's (`nrese`) and stay. `GET /api/v1/openapi.json` describes it for generating clients (OpenAPI 3.1, generated from the server's handlers and types, and tests check that every route is in it, that each SPARQL Protocol request form it names is served, and that each answer the tests of a running server get is listed with its status and media type). The same description is committed beside this page as [openapi.json](openapi.json); a test fails when it differs from what the code generates.

| URL | What |
|---|---|
| `GET /api/v1/repositories` | The repositories (JSON: `id`, `title`, `path`, `default`), with those that didn't open at start (their stored settings or files can't be read; one whose settings can't be read or fail their checks is listed with the title `NRESE: <id>`; such settings of the default repository stop the server's start instead): `unavailable` says why, with the file and the repair, to operators (others see only that it is unavailable); such a repository answers 503 until repaired and restarted, or removed |
| `GET`/`PUT`/`PATCH`/`DELETE /api/v1/repositories/{id}` | One repository (`title`, `reasoning` in effect, `settings`); `PUT` creates it with JSON settings (`title`, `reasoning` by mode name, `rules` (format `n3` or `pie`; `custom` runs them alone, without a `reasoning` see [a repository's own rules](#a-repositorys-own-rules)), `query_timeout_ms`: its own query timeout, 1 ms to 1 h, the server's when absent; the default repository always keeps the server's; `outside_profile`: `proven` or `dl-part`, what its classifications answer outside OWL 2 DL, the server's `dl.outside_profile` when absent, changed at once; unknown fields are refused), 201 with its path in `Location`, 409 if it exists or is being created or removed, or if its directory holds something else (an empty folder too) or an earlier try's leftover can't be deleted; it is made in a staging folder and put in place by one rename, so a creation that fails or stops before that leaves no repository (a stop, or a clean-up that fails, leaves the staging folder until the next try or start); one whose rename isn't known to be durable (the folder of repositories couldn't be synced), or that is in place but can't be opened, is answered 500 and listed `unavailable` until the next start, which opens it if it can, or a `DELETE`; 409 too where the folder of repositories isn't this server's to change: another server holds its `~lock`, or this one couldn't take it at its start (then no creation until a restart, and a `DELETE` only while no `~lock` is there); `PATCH` changes the settings given (`null` removes one), a new `reasoning` or `rules` at once: the inferences are recomputed, and writes meanwhile are answered 503 with `Retry-After` (send them again); for the moment between the new inferences' publication and the new rules' taking over, a read of the inferences is told `not-certified`; a change that fails leaves the earlier settings, reasoning and inferences in effect (one stopped at the process's memory limit, `budgets.process_memory`, before its new inferences were published is answered 503 with `Retry-After`: send it again; so is a `PUT` stopped there, which makes nothing), except in the two cases that follow; one whose settings file was written but not made durable leaves the repository unavailable until the server restarts: a restart applies that file if it is still there, but after a machine crash the earlier file may come back (the write wasn't made durable); one that fails after its new inferences were published and can't restore the old ones leaves the repository unavailable until the server restarts (503 to every request to it, the default repository's included; the repository list gives operators the reason, the file and the repair; the other repositories serve); `DELETE` removes it and its data (administrators; 400 for the default repository, which stays): it is removed for good at once (a mark beside its directory), its files deleted then or, while requests hold them, at the next start, and its id is free again once they are gone; a write that hasn't committed by then is refused (503 with `Retry-After`; sent again, 404), but an import under way isn't stopped, and what it loads goes with the repository. The default repository's changed settings are kept in `repository.json` of the data directory and are in effect for it after a restart too, every one of them (its reasoning, `ql_rewriting`, `search_scope`, `reader_corpus_bytes`, `outside_profile`); they are the default repository's alone: a repository that names no reasoning reasons as the configuration says |
| `…/repositories/{id}/query`, `/update`, `/sparql` | SPARQL Protocol, as `/dataset/query`, `/dataset/update`, `/dataset` |
| `…/repositories/{id}/data` | Graph Store Protocol (`?graph=` or `?default`), as `/dataset/data` |
| `…/repositories/{id}/tell`, `/shacl`, `/autocomplete`, `/classification`, `/realisation` | as their `/dataset/…` counterparts (the last two answer JSON for an `Accept` they can't serve) |
| `…/repositories/{id}/info`, `/summary`, `/reasoning`, `/service-description` | readiness and statistics (whole-dataset readers or administrators), operator summary, reasoning diagnostics, the service description |
| `…/repositories/{id}/backup`, `/restore` | N-Quads backup and restore. The backup streams every asserted statement; `x-nrese-source-revision` and `x-nrese-quad-count` lead it, and its SHA-256 closes it as the comment `# nrese-sha256 <hex>` (over every byte before it) and follows it as the trailer `x-nrese-checksum-sha256` (announced in `Trailer`; HTTP/1.1 clients send `TE: trailers`). A restore checks that comment where present (`checksum_verified` in its answer) and refuses a mismatch with 400 before changing anything; a dump without one restores unchecked. Its answer counts the statements `read`, those `merged` into another one, those the repository now holds (`quad_count`) and those `repaired` ([older exports](backups.md#older-exports)). A restore whose `Content-Type` isn't `application/n-quads` is refused with 400. A restore's body is at most the server's body limit ([`budgets.upload_size`](config-reference.md#budgets.upload_size): about 384 MiB by default), held whole while it is parsed; larger answer 413. Store-sized backups restore offline: `nrese-server load --replace` for an export, `nrese-server restore DIR` for an image ([backups](backups.md)) |
| `POST …/repositories/{id}/image` | An image backup into `backups/` of the data directory (administrators) |
| `GET …/repositories/{id}/namespaces`, `PUT`/`DELETE …/namespaces/{prefix}` | The repository's prefixes (JSON object; the IRI as the `PUT` body); RDF4J's `/namespaces` reads the same |
| `POST …/repositories/{id}/sessions` | Opens a client transaction (JSON: `id`, `path`, `idle_seconds`); then `POST {path}/update` (SPARQL update), `POST`/`DELETE {path}/data` (RDF to add or remove, `?graph=` for its graph), `GET`/`POST {path}/query` (reads the session's operations applied to the latest commit), `POST {path}/commit`, `DELETE {path}` (rollback). A session exists for the user who opened it only (its id is random; for anyone else it is 404), and reads in it keep their view of the data until the session or the store changes. Untouched for `idle_seconds`, it is dropped (404 after). Its operations draw on the memory queries share: one with no room is refused with 503, the earlier ones kept. RDF4J transactions use the same sessions, and what one keeps and does is said under [RDF4J protocol](#rdf4j-protocol) |
| `GET …/repositories/{id}/explain?subj=&pred=&obj=` | Why a statement holds (terms in N-Triples syntax). Once admitted to a serving repository, a reader of only some graphs gets 403 with problem type `https://nrese.dev/problems/explanation-needs-every-graph`, decided from the grant before reading the explanation parameters. A reader of every graph gets `{"steps": [...]}`, the statement first, each step with `subject`, `predicate`, `object`, `origin` (`asserted`, `inferred`), `rule` and `premises` (indexes of steps); the shallowest, smallest derivation from asserted statements, the same on every call. 404 if it doesn't hold or reasoning is off. Whether it holds isn't known, and the answer is a 422 with the incomplete-answer problem (above) and the reason, where the data import an ontology that isn't loaded, which may give it (under `owl2-rl`, `owl2-ql` and `owl2-dl`; beside such an import `core`, `union`, `top-k` and `all` aren't `complete` either), and under `owl2-dl` beside [user rules](../spec/reasoning-semantics.md#user-rules-with-owl2-dl). A statement that holds but whose derivation the search doesn't find within its limits (4,096 inferred statements examined, up to 16 ordinary derivations kept of each, plus any axiom candidate) is a 422 with the incomplete-answer problem (above), its reason from `rules`; under `owl2-dl` it is explained by OWL 2 DL instead where OWL 2 DL entails it (as below), and stays that 422 where it doesn't (the rules, user rules included, may hold more). With `justifications=one|core|union|top-k|all` (and `k`, default 3, for `top-k`): instead of one derivation, sets of asserted statements the statement follows from, minimal among the derivations the search collected: `{"mode", "justifications": [[...]], "complete", "verified"}` for `one`, `top-k` and `all` (smallest first, at most 1,000), `{"mode", "statements": [...], "complete"}` for `core` (in every set) and `union` (in some set). `complete` is false when a budget or limit cut the answer short; each set then still suffices but may hold a statement too many, so `core` and `union` are `unsound` in `NRESE-Completeness`; `verified` says a proof from each listed set was checked step by step against the rules. A search that finds no justification within its limits (4,096 distinct statements, the asserted ones too, and up to 256 ordinary derivations of each) is the same 422 as one that finds no derivation. 400 for an unknown mode or `k`. Under `owl2-dl`, a statement the rules don't derive but OWL 2 DL entails is explained by `owl2_dl` (with `steps` empty): `axioms` (a minimal set of the ontology's axioms it follows from, each as `axiom` in the functional-style syntax with its `sources`: `graph` and the `triples` it was read from), `minimal`, `verified` (a fresh entailment test confirmed the set) and `tests`. With `justifications=…` too: `{"mode", "complete", "owl2_dl"}`, where `statements` and `justifications` are absent. One justification is found, so only `one` can be `complete`; if it is `minimal`, what `core` asks for lies within it, and what `union` asks for includes it. Where the rules derive the statement, their justifications are listed, and `one` can be `complete`, by the rules' regime. The other modes ask about every justification, and OWL 2 DL may have others, or need less. They are `complete` only for a membership in a named class of your own where the rules alone decide the ontology (it is in OWL 2 RL and consistent), and not beside user rules, a literal of no value (`"x"^^xsd:integer`) or an `owl:imports` of an ontology that isn't loaded. Nor are they where a justification leaves out a statement that OWL 2 DL needs to read the rest of it: part of a class expression's definition, say, which the rules can do without. The answer doesn't check the data itself: after a bulk load or a start it says that it isn't known yet, until a query or a commit has checked them. Where OWL 2 DL doesn't decide it (a budget stops the first entailment test or the engines can't decide it, or the statement isn't an OWL 2 DL axiom over the store's terms), the answer is 422 with the incomplete-answer problem (above), its `reasons` saying why, not a 404 |
| `POST …/repositories/{id}/import` | Bulk-loads the RDF document in the body (`?graph=`, `?replace=true`, `?invalid=quarantine\|strict`), then recomputes the inferences (administrators); with `?async=true` as a job: 202 with its `path`, in `Location` too. Statements with syntax errors go into the repository's quarantine ([quarantine.md](../design/quarantine.md)) unless `invalid=strict` (or `store.invalid_statements = "strict"`) makes the first a 400 that commits nothing; the report has `quarantined` (also as `skipped`), the statements lost with them, and `quarantined_records`, what holds them: an RDF/XML element, a JSON-LD node object or a Turtle statement with several statements is one record. `quarantined_at_least` is true where there may be more, which it always is for JSON-LD: a node object skipped counts as one statement. It has the `load` id too, and the first `examples` (`id`, `file`, `line`, `column`, `reason`; `line` and `column` from 1, or 0 where the place isn't known, and `reason` then says what is). It also counts the statements `parsed`, those `merged` (the same as another one, in the document or, without `replace`, held before), all the repository holds after it (`quad_count`) and those `repaired`, as RDF/XML, JSON-LD, Binary RDF and, with `replace`, every format are ([older exports](backups.md#older-exports)): `count`, the first `examples` and a `note`. An import doesn't check the shapes it stores: where the stored shapes don't compile when the report is written, whichever write stored them, `shapes_problem` says why, and while the SHACL gate is on data writes are refused until the shapes graph is repaired or cleared (`DELETE …/shapes`). It is absent where they compile, where there are none, and where they weren't counted (the info's `shacl` says why); an import answered with an error, or a job that ended `failed`, doesn't have it, though its load may have stored such shapes. A document the loader can't read past ([which](server-setup.md#loading-data)) is a 400 that loads nothing, its `detail` naming the server's copy of the body (`nrese-import-<n>.<ext>`) with the document's line and reason; as a job, or from the import directory, the job ends `failed` with that message. If the server can't keep the quarantine record and the load published nothing, the upload returns 500, or the job ends `failed`. Follow the error's retry advice. `?skip_errors=true` and `?strict=true` are the older forms |
| `GET`/`POST …/repositories/{id}/import/files` | The files of the server's import directory (`store.import_directory`; 404 without one), and importing some by name (`{"files": [...], "graph", "replace", "invalid"}`, `invalid` `"quarantine"` or `"strict"`) as a job, without upload or size limit; paths can't leave the directory (administrators) |
| `GET /api/v1/jobs`, `GET`/`DELETE /api/v1/jobs/{job}` | Imports running and the latest 100 finished: `state` (`running`, `done`, `failed`, `cancelled`), `phase` (`loading`, `reasoning`), files done, statements parsed, and the report or error (operators). An import that stops unfinished (an internal error, or the server stopping) ends `failed` with what is known: that it never started (safe to send again); that it stopped before its load finished (whether any of it took effect is unknown: check the data and the quarantine list first); or that its load was published (don't send it again) or published no new revision (no need to send it again), with the store's revision in `report.revision` and the count of statements read [repaired](backups.md#older-exports) in `report.repaired.count`. `DELETE` cancels a running import before its next file, committing nothing (administrators); 404 if no such job is running |
| `POST …/repositories/{id}/reasoning/rematerialise` | Recomputes the inferences (administrators); 404 with reasoning off |
| `GET`, `PUT`, `DELETE …/repositories/{id}/rules` | The repository's user rules: `GET` as stored (JSON: `name`, `format`, `text`), 404 without any; `PUT` the file as it is (`?format=n3` or `pie`, else by `?name=`'s extension), administrators only, compiled before it is stored (a mistake is `400` with its line and column) and in effect at once; `DELETE` removes them. What they are added to is [below](#a-repositorys-own-rules) |
| `GET`, `PUT`, `DELETE …/repositories/{id}/shapes` | The repository's SHACL shapes (its shapes graph, `shacl.shapes_graph`), read and written as the Graph Store Protocol does. Shapes are checked before they are stored, by every write to the shapes graph but a bulk load, through any protocol and whether the SHACL gate is on or not: shapes that don't compile are refused (`400`, one message per problem) and the graph stays as it was. A bulk load (an import, `nrese-server load`) stores them unchecked ([limits](../limits.md#shacl)) |
| `GET …/repositories/{id}/graphs` | The graphs with statements the requester may read, each with its number of asserted statements (`graph` absent for the default graph) |
| `GET …/repositories/{id}/queries`, `DELETE …/queries/{query}` | The queries running now (`id`, `query`, `origin`, `started`, `elapsed_ms`; operators), and cancelling one (administrators): it stops at its next check, and its client gets a `408` where no output was sent yet |
| `GET …/repositories/{id}/cache`, `DELETE …/cache` | The result cache ([config-reference.md](config-reference.md), `budgets.result_cache`): `capacity`, `bytes`, `pinned_bytes`, `entries`, `answers` (entries holding a whole answer's bytes in one format), `hits`, `misses`, `shared` (parts taken from a query computing them at the same time), `stored`, `rejected`, `evicted`, and `pins` (operators); `DELETE` drops every result that isn't pinned (administrators) |
| `PUT …/repositories/{id}/cache/pins/{name}`, `DELETE …/cache/pins/{name}` | Runs the query in the body (`application/sparql-query`) with the requester's access and pins its result under `name`, replacing what the name pinned (administrators): `{"name", "query", "revision", "rows", "bytes"}`. The result is never evicted while the store doesn't change; after a commit `revision` is absent until the query runs again and is pinned at the new revision. 400 for a query that can't be cached (`RAND`, `NOW`, `UUID`, `STRUUID`, `BNODE`, `SERVICE`), a result larger than the budget leaves beside the other pins, or with the cache off. `DELETE` unpins (the result stays cached like any other); 404 if nothing is pinned under the name |

### A repository's own rules

| The repository | It reasons with |
|---|---|
| names a mode (`reasoning`) | that mode with the rules added, whatever their format; with `custom` the rules are the whole program. `disabled`, named, takes no rules: the two together are refused (`400`) |
| names none, and the rules are Notation3 | the server's mode with the repository's rules. No mode is written into the repository, so it follows the server when the server's mode changes. On a server without reasoning the rules run alone |
| names none, and the rules are a GraphDB ruleset (`.pie`) | the ruleset alone, as `custom`: it is a whole program. `PUT …/rules` also writes `custom` into the repository, so Notation3 rules sent later run alone too; a ruleset sent among the JSON settings writes no mode |

- **One set of rules.** A repository's rules take the place of the server's own ([`reasoner.rules`](config-reference.md#reasoner.rules)). The answer to the `PUT` says in words what the repository now reasons with (`reasons_with`, also in the repository's own JSON).
- **After `DELETE`** a repository that names no mode, or `custom`, reasons as the server does again, with the server's rules. One that names another mode keeps it.
- **Up to v1.5.1** a `PUT` of Notation3 rules wrote the server's mode into a repository that named none. Such a repository keeps that mode. `PATCH /api/v1/repositories/{id}` with `{"reasoning": null}` gives it back to the server.
- **Going back to v1.5.1 or older:** those versions refuse a repository with rules and no mode, and the default repository then stops the start. Name a mode, or delete the rules, before you go back.

### Users, workspaces and policies (`/api/v1/access`)

Users, workspaces and policies are server-wide ([ADR-0008](../adr/0008-users-workspaces-policies.md)). Every change takes a `reason` (in the JSON body, or `?reason=` for `DELETE` and the import), answers with its history record (`number`, `author`, `time`, `reason`, `summary`, `added`, `removed`) and applies to the next request.

| URL | What | Who |
|---|---|---|
| `GET /api/v1/access/me` | The requester: `user`, `roles`, `admin`, `enforced`, `reads_everything`, `personal_space`, `workspaces` (each with `prefix`, `level`, `members`) | anyone who may read |
| `GET /api/v1/access` | The whole state: `settings`, `roles`, `users` (`local_login`, never a hash), `workspaces` | administrators |
| `PUT /api/v1/access/settings` | `enforced`, `fallback` (`deny`, `allow`), `inferred` (`hidden`, `visible`, `supported`), `users_create_workspaces` | administrators |
| `PUT`/`DELETE /api/v1/access/roles/{name}` | A role's rule: `read`, `write`, `deny` (IRIs or prefixes ending in `*`; in `read` and `write` also `*` alone, every graph: [config](config-reference.md#graph-level-access-control)), `default_graph` (`none`, `read`, `write`, `deny`), `service` (whether its users may call other endpoints with `SERVICE`) | administrators |
| `PUT`/`DELETE /api/v1/access/users/{name}` | A user record: `admin`, `roles` (added to its credentials'), `password` for a local login (empty removes it; at least `min_password_length` characters); removal takes its memberships along | administrators; a user its own `password` |
| `POST /api/v1/access/login` | `{"user", "password"}` of a local login: `{"user", "token", "expires_in_seconds"}`; send `Authorization: Bearer {token}` afterwards. 401 for wrong credentials, 429 after too many failures from the client's address (`auth.trusted_proxies`) | anyone |
| `POST /api/v1/access/logout` | Ends the session of the bearer token sent; 401 without one, 404 for a token the server doesn't know | the session |
| `GET /api/v1/access/workspaces` | The requester's workspaces, its personal space first (administrators: all) | anyone who may read |
| `GET`/`PUT`/`DELETE /api/v1/access/workspaces/{name}` | A workspace: `title`, `repository` (empty: every one), `graphs` taken in besides its prefix (administrators only). Whoever creates one owns it; `~user` is that user's personal space | owners, administrators |
| `PUT`/`DELETE /api/v1/access/workspaces/{name}/members/{user}` | A member's `level`: `owner`, `editor`, `viewer`; a personal space has viewers only; a workspace keeps an owner (409) | owners, administrators |
| `GET /api/v1/access/history?limit=` | The changes, the latest first (100 by default) | administrators |
| `POST /api/v1/access/import?reason=`, `GET /api/v1/access/export` | The role rules and fallbacks as a policy file (TOML); importing turns enforcement on | administrators |
| `GET /api/v1/saved-queries`; `GET`, `PUT`, `DELETE /api/v1/saved-queries/{space}/{name}` | Saved queries (and updates) in a space: a personal space (`~alice`) or a workspace. `PUT` takes `query`, optional `title`, `description` and `repository`; the text must parse (with its repository's namespaces), and the name is letters, digits, `.`, `_`, `-`. Each keeps who changed it last and when | read: whoever reads the space; write: its editors and owners; administrators |

Graph prefixes: a personal space is `{base}space/{user}/`, a workspace `{base}workspace/{name}~{id}/`, with `base` from `auth.workspace_base` (`NRESE_WORKSPACE_BASE`, default `urn:nrese:`); a workspace's or space's `prefix` field gives it. The `id` is the number of the change that created the workspace, or the user record if it was created with a password or its name had a local login before (its space is then `{base}space/{user}~{id}/`); nothing later changes it. A workspace or local user removed and created again under its name starts empty, its predecessor's graphs and saved queries kept for administrators but not passed on. Workspaces and users from before ids keep their prefixes without one, as do users a token names, also once a record gives them roles; a local account an administrator creates under a token user's name gives that name a fresh space ([ADR-0008](../adr/0008-users-workspaces-policies.md)). Whether a name had a local login comes from the access history: an access state with an incomplete history refuses to open (restore the system store from a backup). Going back to a server version from before ids is not supported once a workspace or user with an id exists: that version doesn't know the ids and may keep or lose them unpredictably. User names come from a token's `sub` (or an introspection's `username`) or a client certificate's subject, where they are letters, digits and `. _ @ + | : -`, or from a local login: `Authorization: Basic` with a user's password (Argon2id; a credential verified once is remembered while the password stays), or a session token from `/login`. Local logins work besides any authentication mode (`auth.local_logins`, on by default); a user's sessions end when its password changes or it is removed. Until access is enforced, a local login that isn't an administrator may read but not write: an update and a transaction's begin answer `403`, even where `auth.mode = none` lets a request without credentials write. Once access is enforced, it writes what the access rules allow it ([access state](config-reference.md#graph-level-access-control)).

## Graph-level access control

With access enforced (the access state's `enforced` setting, on once a policy file is imported or an administrator turns it on) each user has its own dataset, the graphs its roles, its workspaces and its personal space let it read. The policy file (`auth.access_policy`, [configuration](config-reference.md#graph-level-access-control)) is imported at the first start, and afterwards the state changes through `/api/v1/access` (a changed file is reported at start and applies only when imported).

- **Queries** evaluate over that dataset, restricted before anything is evaluated: the other graphs are absent, not forbidden. `GRAPH ?g` never binds them, `FROM` and `GRAPH` with their names match nothing, counts don't see them, and a union default graph merges the readable graphs only. The same holds for the `WHERE` clauses of updates, RDF4J's `/statements`, `/size` and `/contexts`, and reads inside RDF4J transactions.
- **Inferred statements** come from statements in any graph; users who may not read every graph see the asserted statements only, unless the policy sets `inferred = "visible"` (all inferred statements, to users who may read the default graph) or `inferred = "supported"` (those one of whose derivations uses graphs the user may read alone; [configuration](config-reference.md)). An assertion in a graph the user can't read hides nothing from them ([graph scope](../spec/reasoning-semantics.md#graph-scope)), and queries, counts and statement reads agree on which stored statements they see in the same scope (a query can add answers by the QL rewriting). Statement explanations are refused to them (`403`, `explanation-needs-every-graph`).
- **Graph Store reads** of an unreadable graph answer 404, as for a graph that doesn't exist.
- **Writes** that would insert or delete a statement in a graph the user may not write are refused as a whole with 403, whether the statement is there or not, so the answer says nothing about graphs the user can't read. `CLEAR`/`DROP ALL` and `NAMED`, and RDF4J deletions without a context, act on the readable graphs only; clearing an unreadable graph does nothing.
- **Rights that change during a write**: a write publishes only with the rights it was evaluated with. One whose user's rights change before it publishes is refused with nothing written (503, `Retry-After: 1`, type `rights-changed`); sent again, it is judged under the new rights. A client transaction's or session's commit so refused answers 409 instead: the commit ended the transaction, so begin a new one. A bulk load (`…/import`, `…/import/files`) started by an administrator completes even if that administrator's rights end during it.
- **Endpoints over the whole dataset** (autocomplete, classification, realisation, SHACL validation, query suggestions) answer 403 to users who may not read every graph.

## Status codes

Nothing of a request refused with a `4xx` status is applied, except that a refused write's new terms can stay in the dictionary and show in search ([limits](../limits.md#storage-and-transactions)). Each row says what to do, and the check is the same request answering `2xx`.

| Code | When | What to do |
|---|---|---|
| 400 | Syntax error, invalid IRI, malformed RDF, an answer the asked format can't hold (RDF/XML a predicate that doesn't end in an XML name; XML a control character), or a commit refused by a consistency check or the [SHACL gate](config-reference.md#shacl.gate) | Fix what `detail` names. A refused commit can also give statements in `reasoner_reject` or validation results and failures in `shacl`. See [syntax](#example-a-sparql-syntax-error), [consistency](#example-a-commit-refused-as-inconsistent) and [SHACL](#example-a-commit-refused-by-shacl) examples. |
| 401, 403 | Authentication or authorisation failed; 403 also for a write to a graph the access policy doesn't let the user write | 401: send credentials the [auth mode](config-reference.md#auth-modes) takes. 403: an administrator grants the role or graph ([graph access](#graph-level-access-control)) |
| 404 | The surface is disabled, or the named graph doesn't exist | Check the URL, and that the [deployment posture](config-reference.md#server) enables the surface; a named graph without statements doesn't exist ([Graph Store Protocol](#graph-store-protocol)) |
| 406 | The client accepts no format the result has. Some endpoints send their default format, JSON, instead (RFC 9110 §12.5.1 allows it): `/dataset/classification` and `/dataset/realisation`, the same two under `/api/v1/repositories/{id}/`, and [RDF4J's lists](#rdf4j-lists) | Send an `Accept` the result has ([formats](#result-formats)); at those endpoints, read the answer's `Content-Type` |
| 408 | The policy timeout passed; a timed-out write was not committed | Narrow the query, or raise its timeout ([timeouts](config-reference.md#timeouts-and-writes)); send a timed-out write again |
| 409 | The resource exists already (a repository; also while one with that id is being created or removed), or the change would leave a workspace without an owner; on the replication routes, a primary under `reasoner.equality = "compact"` that serves no replica; or a client transaction's or session's commit found the requester's rights changed (nothing written; the transaction ended); on a read replica, a write or repository change that reached its store, refused (its content is its primary's; its write routes are off and answer 404 before that). A SHACL gate that is on also refuses data writes when its stored shapes don't compile (`shacl-shapes-unusable`). | A repository: use another id, or the existing one (`GET /api/v1/repositories/{id}`), or `DELETE` it first; while it is being created or removed, send again shortly. A workspace: make another member `owner` first (`PUT …/members/{user}`). A replica: its primary keeps the default `reasoner.equality` ([replication](replication.md#limits-of-this-first-step)); a write or repository change goes to the primary. A commit: begin a new transaction; it is judged under the new rights. For `shacl-shapes-unusable`, repair or clear the shapes graph at `/api/v1/repositories/{id}/shapes`. |
| 413 | The request or the query's memory need exceeds the policy limit | Send less, or a narrower query, or raise the limit that applies ([budgets](config-reference.md#budgets)) |
| 415 | The body's media type isn't one the endpoint reads (`/dataset/query` reads every body that isn't a form as the query, so it never answers 415). A restore answers 400 instead, and the engine API's routes that take JSON, a policy file, rules, a namespace IRI or a query to pin read the body whatever its `Content-Type`, but for `POST /api/v1/ai/query-suggestions` | Send a `Content-Type` the endpoint's contract names ([contracts](#endpoint-contracts)) |
| 422 | Under `owl2-dl`, exact answers asked for (`dl-answers=exact`, `dl.answers = "exact"`) that can't be proven complete; an explanation (`/explain`) not found within its limits: type `incomplete-answer`, with the reasons, the bounds and the unresolved candidates | Ask without `exact` (`dl-answers=certain-where-complete`, the default, or `sound`) and read `NRESE-Completeness`; the `reasons` say what wasn't decided |
| 426 | An HTTP/1.0 request for SPARQL results, EXPLAIN, a Graph Store read or RDF4J statements from a reader whose grant doesn't cover every graph. Type `upgrade-required` | Use HTTP/1.1 or HTTP/2. Set any reverse proxy to speak HTTP/1.1 upstream |
| 429 | Rate limit | Wait for the [rate-limit window](config-reference.md#policy-rate-limits) (`policy.rate_limits.window_secs`, 60 s by default) to pass, then send again |
| 500 | The server's fault | Report it with `request_id`: the server's log has the error under that id. Where the `detail` of a failed write, import, change of a repository's settings or rules, or recomputation of its inferences says only what became of the request, another error line names the cause |
| 502 | An endpoint a `SERVICE` calls failed: it wasn't reached, answered with an error or a redirect, or sent something that can't be read. `detail` names the endpoint and what it said. Nothing of a write was committed. A `SERVICE` this server doesn't call, as one [`federation.allow`](config-reference.md#federation.allow) doesn't name, or whose answer has more rows than [`federation.max_rows`](config-reference.md#federation.max_rows), is a 400 | See to the endpoint, then send the request again; `SERVICE SILENT` does without its answer. A client transaction's or session's commit so answered ended the transaction: begin a new one |
| 503 | Starting; on `/readyz` and `/api/v1/health` only, in quarantine or, on a read replica, out of line with its primary (`diverged`); or the memory queries and client transactions share is taken, so try again later; or a request stopped at the process's memory limit (`budgets.process_memory`): a write, nothing committed, or a read whose view of the data is built at the read, or a repository's creation or the change of its reasoning or rules (`PUT`/`PATCH …/repositories/{id}`, `PUT`/`DELETE …/repositories/{id}/rules`, RDF4J's `PUT /repositories/{id}`), nothing published and the earlier settings in effect (stopped because the process's memory couldn't be read: `500`); or, to a reader of only some graphs who sees inferred statements, the stored inferences aren't known to be the closure of the rules in place (a read, a query's EXPLAIN (`explain=plan` or `explain=true`) or a transaction's read: while a repository's reasoning is changed or an import's inferences are recomputed, after that recomputation failed, and always on a read replica; a statement explanation is refused with `403` first); or (type `rights-changed`) the requester's rights changed while its write waited, and nothing was written | Starting: wait for `/readyz` to answer 200. Diverged: the replica's status says why, to operators ([replication](replication.md#watching)). Memory taken: send again (after `Retry-After`, where sent); if it recurs, raise `budgets.total_query_memory` ([budgets](config-reference.md#budgets)). A reader of only some graphs who sees inferred statements (`inferred = "supported"`, or `"visible"` where a named graph is out of its reach) gets the same answer, naming that setting, wherever its view of them has no room. For a query, its EXPLAIN or an update's `WHERE`, that can also be the request's own limit: sending it again then doesn't help, raising `budgets.query_memory` does. A graph or statement read has no limit of its own, so there `budgets.total_query_memory` is the one to raise. The process's memory limit: send the request again after `Retry-After`; if it recurs, raise `budgets.process_memory`, or send a smaller write. Inferences not known to be the closure: send again; after a failed recomputation an administrator rebuilds them (`POST …/reasoning/rematerialise`, named in the answer); on a read replica, read from the primary ([replication](replication.md#limits-of-this-first-step)). Rights changed: send it again; it is judged under the new rights |
| 504 | An endpoint a `SERVICE` calls didn't answer within [`federation.timeout`](config-reference.md#federation.timeout). Nothing of a write was committed. If the request's own deadline passes first, it is a 408; with the defaults that is so for every query, whose [`budgets.query_timeout`](config-reference.md#budgets.query_timeout) is 30 s as well | Send it again (after a commit, in a new transaction, as for 502), or narrow what the `SERVICE` asks for. To give a query's endpoint more time, raise both timeouts; to see this 504 in place of the 408, set `federation.timeout` below `budgets.query_timeout` |

502 and 504 tell of another server, not of this one. A reverse proxy or load balancer can take them for this server's own failure, and one that counts them as network errors (a circuit breaker) can stop sending requests here while an endpoint is down: leave both out of what it counts. The [metric](#service-and-operations) `nrese_http_responses_total` knows only the class, so its `5xx` counts them too; the log has no error line for them.

Errors use `application/problem+json` ([RFC 9457](https://www.rfc-editor.org/rfc/rfc9457)),
including framework errors such as a missing route or an unsupported method. The body has
`type`, `title`, `status`, `detail` and `request_id`. The response's `x-request-id`
header carries the same id. In an answer with a problem document, a
client's own `x-request-id` holding a byte from 0x80 up, which the document can't carry, is
replaced in the header and in `request_id` alike by an id the server makes; an answer
without one (a `HEAD` request's, or one the route answers as plain text) keeps the client's.
A document the server writes comes with all
its members, however long its `detail`. A body the framework answers with that is over
64 KiB becomes the problem of its status alone: its `type`, `title` and `status`, the title
as `detail`, and `request_id`.

A refused commit answers 400. Its problem type describes the reason visible to the
committer.

- `reasoner-reject` means the data shown is inconsistent.
- `rule-reject` means a user rule refused a write under `owl2-ql`. The response includes the rule's explanation and the candidate's OWL consistency verdict.
- `undecided-reject` means the OWL 2 RL rules found a clash that OWL 2 DL may read as
  consistent, which this release doesn't decide. The detail says so and gives the ways out.
- `shacl-reject` carries the refusing results and validation failures in `shacl`.
- `commit-reject` means the committer's own graphs show no reason for the refusal.

The data shown is the whole data for a committer that may read every graph, else the
graphs it may read. `reasoner_reject` gives the rule or constraint and any statements
shown. The field keeps its name for every kind, so that clients that read it go on working. For
`shacl-reject`, it gives the first result's component and focus node with empty evidence.
See the [SHACL example](#example-a-commit-refused-by-shacl) for the refusal fields.

SPARQL parse errors under the `plain-text` profile and RDF4J transaction isolation refusals
use plain text. The not-ready `503` from `/readyz` or extended health uses the health status
document. The console and CLI print an error as `title: detail (request <id>)`. The CLI
exits non-zero.

A server that doesn't start answers nothing, and its errors are in the log and its exit status ([startup errors](server-setup.md#startup-errors), such as a [locked data directory](server-setup.md#err-data-directory-locked) or an [address that can't be bound](server-setup.md#err-failed-to-bind)).

For a write answered with `500`, follow the response's `detail`.

| Detail | What to do |
|---|---|
| `the requested change was not published; send it again` | Send the write again. |
| `the requested change was not published` | The write can be sent again once the failure is resolved. |
| `the load published nothing` with `It's safe to send it again once the cause is resolved` | Send the document again once the cause is resolved. |
| `whether it was applied is unknown: read the data before sending it again` | Check the data first. Send the write again only if it still needs to be applied. |
| `the write-ahead log failed earlier; reopen the engine to recover` | Nothing of this write was applied. The repository takes no writes until the server restarts, because an earlier write's outcome is unknown. Restart it, check the data, then send the write again. |
| Any other detail of an update, a graph write, a change of `/statements`, a transaction's commit or a restore that names no published revision | Nothing of this write was applied. Send it again once the cause is resolved; for a transaction, begin a new one. |

If the detail names a published revision, do not send the upload again, even if reasoning failed.
If it also names a load ID, that load's quarantined statements are listed under it, or from the next start on where the log says so.
An unknown-outcome import uses the same read-before-resending instruction as a write.

### Example: a SPARQL syntax error

```bash
curl -sS -i http://localhost:8080/dataset/query --data-urlencode 'query=SELECT ?x WHERE { ?x a }'
```
```text
HTTP/1.1 400 Bad Request
content-type: application/problem+json
x-request-id: <id>
…
```
```json
{
  "type": "https://nrese.dev/problems/bad-request",
  "title": "Bad Request",
  "status": 400,
  "detail": "SPARQL syntax error: line 1, column 24: expected a subject or object (a variable, IRI, literal or blank node), found '}'",
  "reasoner_reject": null,
  "request_id": "<id>"
}
```

(The body is shown formatted; the server sends it on one line, its fields possibly in another order.)

- It means the server couldn't parse the query. Nothing ran and nothing changed. `detail` gives the place (line 1, column 24 is the `}`) and what the parser expected there: the pattern `?x a` has no object.
- To fix it, complete the triple pattern, for example `SELECT ?x WHERE { ?x a ?type }`. Other 400s name their cause in `detail` the same way.
- To check the fix, send the corrected query; it answers `200` (on an empty store `{"head":{"vars":["x"]},"results":{"bindings":[]}}`):

  ```bash
  curl -sS -o /dev/null -w '%{http_code}\n' http://localhost:8080/dataset/query \
    --data-urlencode 'query=SELECT ?x WHERE { ?x a ?type }'
  ```

Under `policy.sparql_parse_error_profile = "plain-text"` the same error is `400` with `Content-Type: text/plain` and the `detail` text as the body ([configuration](config-reference.md#sparql-parse-error-profile)).

### Example: a commit refused as inconsistent

On the [quick start](../../README.md#quick-start)'s server, after its first answer, a write that
makes Felix both a cat and a dog, which the same write declares disjoint:

```bash
curl -i http://localhost:8080/dataset/update --data-urlencode 'update=
  PREFIX ex: <http://example.org/>
  PREFIX owl: <http://www.w3.org/2002/07/owl#>
  INSERT DATA { ex:Cat owl:disjointWith ex:Dog . ex:felix a ex:Cat , ex:Dog }'
```
```text
HTTP/1.1 400 Bad Request
content-type: application/problem+json
x-request-id: 4b995dc4-5b73-4ed0-93cf-7e860841ea22
content-length: 2563
date: Sun, 15 Nov 2026 22:45:17 GMT
```
```json
{
  "type": "https://nrese.dev/problems/reasoner-reject",
  "title": "Reasoner Reject",
  "status": 400,
  "detail": "mutation violates 1 consistency check(s); first: cax-dw (an instance of two disjoint classes): http://example.org/Cat http://www.w3.org/2002/07/owl#disjointWith http://example.org/Dog (asserted); http://example.org/felix http://www.w3.org/1999/02/22-rdf-syntax-ns#type http://example.org/Cat (asserted); http://example.org/felix http://www.w3.org/1999/02/22-rdf-syntax-ns#type http://example.org/Dog (asserted) Likely commit-local trigger: <http://example.org/felix> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Cat>.",
  "reasoner_reject": {
    "violated_constraint": "cax-dw",
    "focus_resource": "http://example.org/felix",
    "evidence": [
      {"subject": "http://example.org/Cat", "predicate": "http://www.w3.org/2002/07/owl#disjointWith", "object": "http://example.org/Dog", "origin": "asserted", "role": "premise"},
      {"subject": "http://example.org/felix", "predicate": "http://www.w3.org/1999/02/22-rdf-syntax-ns#type", "object": "http://example.org/Cat", "origin": "asserted", "role": "premise"},
      {"subject": "http://example.org/felix", "predicate": "http://www.w3.org/1999/02/22-rdf-syntax-ns#type", "object": "http://example.org/Dog", "origin": "asserted", "role": "premise"}
    ],
    "likely_commit_trigger": ["http://example.org/felix", "http://www.w3.org/1999/02/22-rdf-syntax-ns#type", "http://example.org/Cat"],
    "summary": "…",
    "commit_attribution": {"candidates": […], "heuristic": "reasoner-evidence-plus-commit-delta-scoring"}
  },
  "request_id": "4b995dc4-5b73-4ed0-93cf-7e860841ea22"
}
```

(Formatted and shortened: `summary` repeats `detail`'s rule and premises, and
`commit_attribution` scores each of the write's statements as the trigger.)

- It means the write would make the data inconsistent: `cax-dw` is the
  [OWL 2 RL rule](https://www.w3.org/TR/owl2-profiles/#Reasoning_in_OWL_2_RL_and_RDF_Graphs_using_Rules)
  for an instance of two disjoint classes, and `evidence` lists its premises, each `asserted` or
  `inferred`. Nothing of the write is committed: `SELECT ?x WHERE { ?x a ex:Dog }` still answers
  no rows.
- To fix it, drop the premise that is wrong (here, one of Felix's two classes) and send the write
  again.

### Example: a commit refused by SHACL

An enforcing gate refuses a write that adds Bob as a person without a name. The response
has status 400 and content type `application/problem+json`.

```json
{
  "type": "https://nrese.dev/problems/shacl-reject",
  "title": "SHACL Reject",
  "status": 400,
  "detail": "the commit introduces 1 SHACL result(s) the gate rejects; first: focus node <http://example.org/bob>, <http://www.w3.org/ns/shacl#MinCountConstraintComponent>, message \"a person needs a name\"",
  "reasoner_reject": {
    "summary": "the commit introduces 1 SHACL result(s) the gate rejects; first: focus node <http://example.org/bob>, <http://www.w3.org/ns/shacl#MinCountConstraintComponent>, message \"a person needs a name\"",
    "violated_constraint": "http://www.w3.org/ns/shacl#MinCountConstraintComponent",
    "focus_resource": "<http://example.org/bob>",
    "likely_commit_trigger": null,
    "commit_attribution": null,
    "evidence": []
  },
  "shacl": {
    "results": [
      {
        "focusNode": "http://example.org/bob",
        "resultPath": "http://example.org/name",
        "value": null,
        "sourceShape": "http://example.org/PersonName",
        "sourceConstraintComponent": "http://www.w3.org/ns/shacl#MinCountConstraintComponent",
        "resultSeverity": "http://www.w3.org/ns/shacl#Violation",
        "resultMessage": ["a person needs a name"],
        "resultMessageLanguage": [null]
      }
    ],
    "results_omitted": 0,
    "failures": [],
    "failures_omitted": 0
  },
  "request_id": "<id>"
}
```

Only results at or above the gate's severity threshold appear in the refusal or its result
count. Their order follows the RDF terms, and failure strings are ordered by text.
`reasoner_reject` gives the first listed result's constraint component and focus node with
empty `evidence`. It is `null` when no result is listed. The
[`shacl.reject_results`](config-reference.md#shacl.reject_results) setting limits each of the
two lists. The write's memory budget can shorten them further, including at `unlimited`.
Add each list's omitted count to its length to get its total. If encoding the lists would
exceed the write's memory budget, the response still says `shacl-reject` and gives just the
counts, with both lists empty: its `detail` gives the counts alone, still framed for a committer
with limited graph access, and `reasoner_reject` is `null`.

A committer with limited graph access gets a report from validation of its own readable
assertions. If it cannot read the shapes graph, or those shapes use SHACL-SPARQL, a
`commit-reject` with no `shacl` member is returned when its view shows no other reason.
Add Bob's missing name to the write and send it again.

## Service and operations

| URL | What |
|---|---|
| `/healthz`, `/readyz` | Public liveness; public readiness with only `status`: `ready` (200), `starting`, `quarantined` or `diverged` (a replica out of line with its primary; 503). Readiness never includes dataset diagnostics, even with credentials |
| `/version` | Public. The build (`service`, `version`, and `build_revision`: the source revision the build was given, `null` without one), the deployment posture, store mode and durability, the reasoning mode, profile and `reasoning_semantics`, `default_graph`, which surfaces are on, and `budgets`: the request budgets in effect (sizes in bytes, `0` unlimited; times in milliseconds), not `process_memory` ([which ones](config-reference.md#budgets)) |
| `/dataset/service-description` | SPARQL service description (Turtle) |
| `/dataset/info` | Alias of `/api/v1/repositories/nrese/info`: detailed readiness, revision, statement and graph counts, consistency (`consistent`, `inconsistent`, `undecided`, `not-assessed` or `unknown`) and violation counts, for `consistent` what it rests on (`consistency_ground`: `rules` or `proven`) and an imported ontology that isn't loaded (`unread_import`; [both](../spec/reasoning-semantics.md#consistency)), and for `undecided` (under `owl2-dl`: the OWL 2 RL rules found a clash in an ontology OWL 2 DL may read as consistent, which this release doesn't decide; quarantined as `inconsistent` is) `consistency_reason`, saying so and the ways out (a write that would bring such a clash is refused with 400 and problem type `undecided-reject`, not `reasoner-reject`); under `owl2-dl`, `dl` includes consistency, reason, engine and checked revision. `shacl` is the SHACL commit gate's state: `gate` (`off`, `report` or `enforce`), `severity` (under `enforce`, the least it refuses), and the shapes in the shapes graph it checks commits against, from the dataset snapshot named by the top-level `revision`. The nested `shacl.revision` names the write that last changed the asserted shapes graph, or the revision at startup. A write that leaves those statements as they were keeps their count and revision. `shapes` is their number, nested ones included. `vacuous` is true when no active shape has a target and there is no `sh:entailment`: the gate then has no validation decision for data writes. So without an `sh:entailment`, shapes that are all deactivated or have no target are counted and are `vacuous`. While the count is unavailable, `shapes` and `vacuous` are `null`. `not_counted` describes a pending count, a stopped or memory-deferred count, or a bounded diagnostic for malformed shapes. A later load, replica batch or restart can retry a deferred count. Health checks (`/api/v1/health`) leave `shacl` out. Only whole-dataset readers or administrators (403 for restricted readers). `degraded` lists unavailable repositories and stopped maintenance workers, including the system store's, while readiness stays 200 for stores that can serve. `compaction`, there where a merge of index runs since the start found [`budgets.compaction_memory`](config-reference.md#budgets.compaction_memory) below its floor, names the latest one's floor and the setting: such a merge built one index order at a time |
| `/dataset/autocomplete?q=…` | Resources whose labels' words or local names' words begin with the words of `q`, best first: `{"suggestions": [{"iri", "label", "score"}]}`. Labels are the values of `rdfs:label`, `skos:prefLabel`, `skos:altLabel`, `foaf:name`, `schema:name`, `dcterms:title` and `dc:title`; local names are split at camel case and punctuation. `limit` (default 10, at most 1000), `infer=false` for asserted statements only. The indexes are built at the first use |
| `/dataset/tell` | Adds an RDF payload to a graph (`POST`) |
| `/metrics` | Prometheus metrics (below) |
| `/console`, `/ops` | User console, operator UI |
| `GET /api/v1/capabilities` | What the server offers: surfaces, endpoints, reasoning modes |
| `GET /api/v1/replication/log?after=N[&max_bytes=M]` | A primary's (`replication.mode = "primary"`), to administrators: the committed records after revision `N`, back to back (`application/vnd.nrese.log`), with `x-nrese-records`, `x-nrese-last-revision`, `x-nrese-latest-revision` and the latest revision's counts (`x-nrese-latest-quads`, `x-nrese-latest-inferred`, `x-nrese-latest-terms`), which a replica checks once it reaches that revision: an answer with none of the three (an older primary's) isn't checked; one with some of them, with one that isn't a number or given twice with different values, or whose dictionary entries its last record contradicts in an answer reaching that revision, is an error of the round, retried (`last_error`); 410 when the log no longer holds them (start from an image); 404 on a server that isn't a primary; 409 from a primary under `reasoner.equality = "compact"` whose rules reason with `owl:sameAs`, which serves no replica ([replication.md](replication.md#limits-of-this-first-step)) |
| `GET /api/v1/replication/image` | A primary's, to administrators: an image of the latest revision, streamed, its manifest (JSON) in `x-nrese-image-manifest`; 409 from a primary that serves no replica, as for the log |
| `GET /api/v1/replication/status` | `{mode, revision, primary, primary_revision, lag_revisions, records_applied, last_contact_unix, last_error, diverged, checked}` (operators; `diverged`: why the replica stopped following, where its counts at its primary's latest revision differ from the primary's, the primary's latest revision is before its own, or the primary's records don't continue its dictionary, and, while it goes on asking and until a round succeeds, where the primary's log doesn't hold its next revision; it is then not ready. `checked`, a replica's: whether a round has come to its verdict since the start, applied or `diverged`. A replica that stopped following and is started again is ready, `checked` false, until its first round, run at once, checks it again) |
| `GET /api/v1/health` | Readiness (`status`, `ready`), `service`, `version`, the default repository's `revision`, `quad_count` and `named_graph_count`, `deployment_posture`, `store_mode`, `durability`, `reasoning_mode`, `reasoning_profile` and `ontology_path`, and the `degraded` list described above; on a replica out of line with its primary, 503 with `status` `diverged`, `ready` false and `replication: …` (why) among `degraded` |
| `GET /api/v1/diagnostics` | A service summary (operators): `service`, `version`, `deployment_posture`, `ready`, the default repository's `revision`, `quad_count` and `named_graph_count`, `store_mode`, `durability`, `reasoning_mode`, `reasoning_profile`, `reasoning_read_model`, and whether graph writes, the admin surface, the operator UI and metrics are on. No memory, cache or budget figures: memory and the result cache are in `/metrics` (below), the cache's counts per repository at `…/repositories/{id}/cache`, the budgets in `/version` |
| `GET /api/v1/ai/status`, `POST /api/v1/ai/query-suggestions` | AI query suggestions, where configured |

Monitoring that needs figures or DL diagnostics should authenticate to `/api/v1/repositories/{id}/info` as a whole-dataset reader or administrator. With access enforcement off, the existing unrestricted access view preserves detailed `/info` responses, including for an unconfigured single-user server without credentials. `/readyz` remains status-only.

Routes of the earlier release answer as before until the next release, with `Deprecation: @1790985600` (RFC 9745, since 3 October 2026) and `Link: <successor>; rel="successor-version"`.

| Earlier | Now |
|---|---|
| `/ops/api/capabilities` | `/api/v1/capabilities` |
| `/ops/api/health/extended` | `/api/v1/health` |
| `/ops/api/diagnostics/runtime` | `/api/v1/diagnostics` |
| `/ops/api/diagnostics/reasoning`, `/ops/api/dataset/summary` | `/api/v1/repositories/{id}/reasoning`, `…/summary` |
| `/ops/api/admin/dataset/backup`, `/restore`, `/image` | `/api/v1/repositories/{id}/backup`, `/restore`, `/image` |
| `/api/ai/status`, `/api/ai/query-suggestions` | `/api/v1/ai/status`, `/api/v1/ai/query-suggestions` |
| `/api/v1/queries…` (saved queries) | `/api/v1/saved-queries…` (the running queries are `/api/v1/repositories/{id}/queries`) |

`/metrics` gives these metrics, in Prometheus' text format.

| Metric | What |
|---|---|
| `nrese_ready`, `nrese_dataset_revision`, `nrese_store_quads`, `nrese_store_inferred`, `nrese_store_named_graphs` | Readiness and the dataset |
| `nrese_reasoner_mode_info`, `nrese_store_mode_info` | Modes, as labels |
| `nrese_query_cache_hits_total`, `nrese_query_cache_misses_total`, `nrese_query_cache_bytes` | The result cache: query parts answered from it, parts computed that could have been, bytes held |
| `nrese_query_cache_entries{kind}` | Entries of the result cache: `parts` (id columns), `answers` (serialised bytes) |
| `nrese_sessions_open`, `nrese_queries_running` | Client transactions open (expired ones until a call or a begin drops them), queries running |
| `nrese_query_memory_bytes`, `nrese_query_memory_peak_bytes`, `nrese_query_memory_limit_bytes` | What running queries have reserved (their intermediate results plus credit and operator spare taken ahead, bounded per query), against `budgets.total_query_memory` |
| `nrese_http_responses_total{kind, status}` | Responses by kind of request (`query`, `update`, `sparql` for the single endpoint, `graph_store`, `shacl`, `other`) and status class (`2xx` … `5xx`) |
| `nrese_http_request_duration_seconds{kind}` | Histogram of the time to the response's start, by kind |
| `nrese_http_requests_in_flight{kind}` | Requests begun and not yet answered (active and queued work), by kind |
| `nrese_index_runs`, `nrese_index_bytes{place}` | Index runs; index data on the heap and mapped from the checkpoint |
| `nrese_dictionary_terms`, `nrese_dictionary_bytes{part}` | Dictionary terms; their text, the heap's index, and what is mapped |
| `nrese_text_index_terms` | Terms the full-text indexes cover (none until a query searches text) |
| `nrese_wal_bytes_since_checkpoint`, `nrese_compactions_total`, `nrese_checkpoints_total` | What a restart would replay; run merges and checkpoints since start |
| `nrese_vector_index_bytes` | The vector index (vectors and HNSW graphs) |
| `nrese_derived_indexes_loaded_total` | Derived indexes (text, IRI text, vectors) read from `derived/` since start instead of built |
| `nrese_support_sets_total{how}`, `nrese_support_views_total{how}`, `nrese_support_seconds_total{phase}` | Support graph sets for `inferred = "supported"`: computed afresh or updated for a commit, readers' views built, patched, or deciding statements past `reasoner.support_sets` by the reader's closure (`how="closure"`), and the time each took |
| `nrese_process_resident_bytes` | Resident memory (Linux; mapped file pages included, which the OS can drop) |
| `nrese_allocator_bytes{kind}` | The allocator: `committed` (what mimalloc holds for the process); `live` and `peak` (what the program holds now and held at most), only in builds with `--cfg alloc_profile`, else 0 ([memory over time](server-setup.md#memory-over-time)) |
| `nrese_backups_total{kind, outcome}` | Backups and restores (`dump`: N-Quads export, `image`, `restore`) that succeeded (`ok`) or `failed` |
| `nrese_backup_last_success_timestamp_seconds{kind}`, `nrese_backup_last_duration_seconds{kind}`, `nrese_backup_last_bytes{kind}` | The last success of each kind: when it ended (0: none since start), how long it took, its size (for alerting on stale backups) |
