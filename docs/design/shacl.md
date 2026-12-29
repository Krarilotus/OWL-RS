# SHACL validation: design

Status: design for phase C of the [parity plan](../adr/0010-standing-product-decisions.md) (30 September 2026). Slices C1a, C1b, C2 and C3 are done (C2 and C3 on 2 October 2026); C1c is planned.

## 1. Goal and scope

Validate RDF data against SHACL shapes, natively and fast enough to run on every commit.

- **In scope:**
  - SHACL Core: every constraint component, every property path, all four target kinds, severities, deactivation, messages.
  - The validation report, as RDF and as JSON.
  - A commit gate with incremental validation (C2).
  - SHACL-SPARQL: `sh:sparql` constraints and SPARQL-based constraint components (C3). SPARQL-based targets belong to SHACL Advanced Features.
- **Out of scope for now:** SHACL Advanced Features (rules, functions, node expressions) and SHACL-JS. SHACL rules overlap with the reasoner's rule IR and would be compiled into it, not interpreted here.

## 2. Where it lives

| Part | Owner | Why |
|---|---|---|
| Shape compiler, validator, report | new crate `nrese-shacl` (L2) | SHACL semantics are one concern |
| Reading data and shapes | `nrese_sparql::ReadView` | Already implemented by snapshots and open transactions, so the same validator runs on committed data and inside a commit |
| Value comparison (`sh:minInclusive`, `sh:lessThan`, …) | `nrese_sparql::value` | SHACL defines these through SPARQL's operators; one implementation |
| SPARQL constraints (C3) | `nrese-sparql`, called by `nrese-shacl` | Same reason |
| When to validate, and what a failure means for a commit | `nrese-store` (mutation pipeline) | Gates are store orchestration |
| Endpoints, formats, configuration | `nrese-server` | Transport and policy |

`nrese-shacl` depends on `nrese-sparql` (never the reverse) and on `nrese-engine` for ids and patterns. It adds no external dependency: `nrese-rdf`, `nrese-xsd` and `regex` are already in the workspace.

## 3. Data model

- **Shapes live in the repository,** in one graph. Data and shapes share the dictionary, so a compiled shape holds term ids and most checks compare ids without decoding a term.
- **What is validated** is a graph selection plus a read model:
  - graphs: the default graph, one named graph, or every graph except the shapes graph (the default for the commit gate);
  - read model: asserted and inferred statements (the default, so `sh:class` sees inferred types), or asserted only.
- A shapes graph given with a request (validate-only) is put into a graph of a private transaction (`Engine::speculative`), never committed. Its terms are its own, charged to the request's memory, and none enters the dictionary; the repository's terms keep their ids in it, so stored data and shapes read as they are. It takes no writer slot, so commits go on while it validates, and nothing of it outlives the request.

## 4. Compilation

`compile(view, shapes_graph) -> Shapes` reads the shapes graph once and produces a program:

- **Shapes:** node or property shape (a shape with `sh:path` is a property shape), its targets, constraints, severity, messages and whether it is deactivated.
- **Which nodes are shapes:** subjects of a target predicate, nodes typed `sh:NodeShape` or `sh:PropertyShape`, and every node a shape-valued parameter points to (`sh:node`, `sh:property`, `sh:not`, the members of `sh:and`/`sh:or`/`sh:xone`, `sh:qualifiedValueShape`). Compilation follows those references, so unreferenced untargeted nodes cost nothing.
- **Paths** become a small tree: predicate, inverse, sequence, alternative, zero-or-more, one-or-more, zero-or-one.
- **Parameters are prepared once:** regular expressions compiled, bounds parsed to values, `sh:in` lists turned into id sets, lists walked and checked.
- **Ill-formed shapes are errors,** each naming the shape and the parameter (a path that isn't a path, a non-numeric `sh:minCount`, a broken list). A shapes graph with errors isn't used: validating with half a shape would report conformance that isn't there.

## 5. Validation

1. **Focus nodes** of each targeted, active shape:
   - `sh:targetNode`: the node;
   - `sh:targetClass` and implicit class targets: instances, through `rdf:type/rdfs:subClassOf*` in the data;
   - `sh:targetSubjectsOf`, `sh:targetObjectsOf`: one index scan each.
2. **Value nodes:** the focus node itself (node shape) or the path's values (property shape), as a set of ids.
3. **Constraints** are checked per component; each produces results as the specification says (per value node, or per focus node for cardinality, `sh:hasValue`, `sh:uniqueLang`, qualified counts).
4. **Nested shapes:**
   - `sh:property` reports the nested shape's own results;
   - `sh:node`, `sh:not`, `sh:and`, `sh:or`, `sh:xone` and `sh:qualifiedValueShape` only ask whether the value conforms.
5. **Recursion:** the specification leaves recursive shapes undefined. A node being checked against a shape it is already being checked against is taken to conform. This is a stated choice, not a guarantee.

**Where the time goes, and what the design does about it:**

- **Id-level checks.** `sh:nodeKind`, `sh:hasValue`, `sh:in`, `sh:class`, `sh:equals`, `sh:disjoint` and most of `sh:datatype` read only ids: the engine's id encodes the term kind, and inline literal kinds name their datatype. Terms are decoded only for value-level components (ranges, lengths, patterns, languages).
- **Class membership** uses the subclass closure of each class, computed once per validation.
- **Focus nodes are independent,** so each shape's focus nodes are validated in parallel.
- **Set-at-a-time evaluation (C1c).** For the dominant case, a property shape with a predicate path over a class target, cardinality and value-type checks become one merge of two sorted scans instead of one lookup per focus node. Measured in the perf lab before and after.

**Readings the specification leaves open, as implemented:**

- A boolean parameter (`sh:closed`, `sh:deactivated`, `sh:uniqueLang`, `sh:qualifiedValueShapesDisjoint`) is on only for the literal `true`; `"1"^^xsd:boolean` doesn't switch it on (the W3C suite pins this).
- A path node that is an RDF list is a sequence path, whatever else it says (also pinned by the suite).
- An implicit class target needs the shape to be typed `sh:NodeShape` or `sh:PropertyShape` and `rdfs:Class` or `owl:Class`.
- `sh:datatype` rejects ill-typed literals (SHACL 1.0 §4.1.2 asks it for the types SPARQL 1.1 supports, and allows more). Which lexical forms a datatype has is the engine's one datatype map, nrese-xsd's (`nrese_xsd::owl::Value::is_form`; OWL reads the same map): numbers with their ranges, booleans, binaries, `dateTime`, `dateTimeStamp`, `anyURI`, the string types and `rdf:XMLLiteral` included. A valid form past what the map represents (a number beyond 128 bits, a year past 10^11) is well-typed. The forms of dates, times and durations, which are outside the map, nrese-xsd tells too (`is_ill_typed_outside_map`); every other datatype outside it accepts any lexical form. `rdf:langString` is matched by its datatype IRI alone, until the map's text model holds all of Unicode (RDF 1.1 Concepts §3.3 allows any characters in a language string; the map holds XML's Char only).

## 6. The report

`ValidationReport { conforms, results }`; each result has the focus node, path, value, source shape, source constraint component, severity and messages, as ids and decoded on output.

- `conforms` is false if there is any result, of any severity (as the specification defines it).
- Output: an RDF graph (`sh:ValidationReport`), and JSON for the console and the operator API.

## 7. Commit gate and incremental validation (C2)

- **Position:** after reasoning, before the commit, inside the transaction. A rejected commit changes nothing (the same contract as consistency rejection, [reasoning-semantics.md](../spec/reasoning-semantics.md)).
- **Policy, configurable:**
  - `off`;
  - `report`: validate and log the result count and first result in term order; it rejects no commit for its
    results, only one whose check needs more memory than its budget (below).
  - `enforce`: reject a commit that adds results at or above a severity (default
    `sh:Violation`) or brings a validation failure. A failure at a focus node is the
    commit's where the state before had fewer of the same shape, focus node, constraint and
    parameters. A failure of every validation (`sh:entailment`) is always the commit's.
- **Refusal:** the write reports only results that meet the gate's threshold and any
  validation failures. The count and first result in its detail use the same selection as
  the structured report. Results are ordered by decoded terms, their messages are sorted,
  and failures are ordered by their text.
  Each list has the bound [`shacl.reject_results`](../ops/config-reference.md#shacl.reject_results)
  and a count of items omitted for that bound or the write's memory budget.
  A committer with limited graph access sees the results of
  validating its own readable assertions against the shapes it may read. If the shapes
  graph is unreadable or the shapes use SHACL-SPARQL, this validation supplies no refusal
  details to the restricted committer. See [HTTP problems](../ops/http-api.md#status-codes).
- **Incremental:** the gate finds results introduced by inserted and deleted statements, both asserted and inferred.
  - When equality expansion changes, the validator compares full validation of both views.
  - With shared equality expansion and strict views, the walk starts from the subject and object classes of changed statements and follows each shape's paths backwards. It tests predicates and graph selection by class, including type and subclass predicates. A named-graph assertion involving a class can also change the visibility of a default-graph copy.
  - When equality class seeds pass the affected-node limit, the gate compares both full reports.
  - The validator requires strict views. The store's commit gate and full validation both read strictly under either SPARQL equality answer setting.

  It compares results at those foci before and after the change. A result may also have
  been reported at its source shape and focus through another target in the state before.
  The gate checks backward along the reporting paths, sharing a verdict per candidate
  (shape, focus) and a limit of 100,000 pair visits per call. If the walk exceeds that
  limit, it checks against whole validations in the state before, once per targeted
  ancestor of the candidate shapes. Individual compound property paths can still expand
  before the walk counts the pairs they yield.
- **Memory:** the affected walk charges its seeds, reached sets and returned set to the
  write's memory envelope through the lifetime of each set. It charges path outputs on
  taking ownership. A refused charge stops the commit with `MemoryLimit` in `report` or
  `enforce` mode. The write's envelope has no limit of its own; it draws on the memory all
  running requests share. A commit that used to be accepted while holding more than is left
  there can now be refused. Raise
  [`budgets.total_query_memory`](../ops/config-reference.md#budgets.total_query_memory)
  (`NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES`) to give the write more room.
- **Full validation cases.** Closed and SPARQL constraints, changes to `rdfs:subClassOf`,
  and affected sets over 100,000 nodes can require validating a targeted shape whole. When
  any active target can reach a cycle through active shape references, a nonempty data
  change runs full validation of every target in the state after and, if it has results or
  failures at focus nodes, in the state before. Besides the full validations, it sorts the
  earlier result keys, searches them for each later result, then sorts and deduplicates
  the surviving results. Peak memory can include both raw result sets, the comparison keys
  for the earlier results and the state after's failures, charged to the request. Without
  a cycle too, where a SPARQL constraint fails at a focus node after the change, every
  target that reaches a SPARQL constraint is validated whole in the state before, to tell
  the failures that were there. Without such a failure only this extra run is skipped: a
  target with results is still validated in the state before.
- **Measured** (4 cores, LUBM 10's asserted data: 1,272,868 statements; one `enforce` commit
  inserting a new node that no shape faults; the median of 5 timed commits and of 5
  measured for their peak):
  - With LUBM's shapes and no SPARQL constraint, a commit took 4.8 ms and peaked at 1.7 MB.
  - With one recursive shape added (`ex:Person`, whose `ub:advisor` values must conform to
    `ex:Person` again, through `sh:node`), it
    took 87 ms and peaked at 12.0 MB. The full validation it runs takes 57 ms on that store.
    Before this check, the gate took 4.8 ms there and could miss a result.
  - With LUBM's SPARQL shape too, a commit took 32 s without the recursive shape and 36 s
    with it (peaks 36 MB and 45 MB), since a SPARQL constraint is validated whole.
  - Without cycles, the reverse walk keeps the incremental path's cost. On the same data, a
    one-statement change took 2.6 ms under shallow shapes and 3.5 ms under shapes reached
    from several targets, as before the walk. Comparing whole validations takes 56–83 ms.
- **Existing invalid data** (shapes added later, data loaded in bulk): as with inconsistency, the store reports it and isn't bricked. A commit is rejected for results it introduces, not for ones that were already there.
- **Changing the shapes graph** recompiles the shapes and revalidates the state after in
  full. Where that finds a result or a failure at a focus node, and the shapes before compiled,
  the state before is validated in full too. The difference decides admission, each new result
  counted once, whatever targets reach it. A check that ran to its end is recorded as
  checked, whatever the store still holds from before. Where the new shapes check nothing,
  the receipt says `no-shapes`.
- The receipt is installed with the store's publication basis. An import and its settling
  rebuild each carry their own effect. A reopened store has no recorded gate decision.
- **Cancellation:** the gate polls the same stop check as commit-path reasoning.
- **Gate:** on random deltas the reported results equal the full after report less the
  full before report. Incremental validation limits the affected focus and reverse route
  walks, with the whole validations above when a walk exceeds its limit or a shape
  requires them.

This slice needs the per-repository configuration of D1 first.

## 8. Evidence

- **Conformance:** the W3C SHACL test suite (`w3c/data-shapes`, pinned, fetched by `scripts/fetch-w3c-tests.sh`): 98 Core tests for C1 (all pass), 22 SHACL-SPARQL tests for C3 (all pass). As for SPARQL, every known failure is listed with its reason, and the run fails on a new failure or on a listed test that now passes.
- **Reports are compared** by their result sets: focus node, path (structurally), value, source shape, component and severity. Messages aren't compared (the specification leaves them free).
- **Differential:** incremental against full validation (C2).
- **Licensed references** (GraphDB's SHACL) are compared locally only.

## 9. Slices

| Slice | Scope | Done when |
|---|---|---|
| C1a ✅ | `nrese-shacl`: compiler, all Core components, paths, targets, severities, report | W3C Core suite passes: 98 of 98, no listed failures |
| C1b ✅ | Store operation and server endpoint: validate the repository, or a posted shapes graph, and return the report; configuration | HTTP tests; the report round-trips as RDF |
| C1c 🟡 | Parallel and set-at-a-time evaluation. Parallel done (2 October 2026): focus nodes validated on every core, results in sequential order; DBpedia core with person and settlement shapes (387 k results) 952 ms on one thread, 193 ms on 32 (`perf_lab --shapes`). Set-at-a-time evaluation open | Same reports as C1a on the suite and on random data; perf-lab numbers recorded |
| C2 ✅ | Commit gate (`shacl.gate`: off, report, enforce at a severity), incremental validation (`nrese_shacl::validate_changes`: the focus nodes a change can reach backwards along every path prefix, before and after) | Differential test against full validation (`seeded_incremental_validation_equals_the_difference_of_full_validations`: at least 200 random rounds, by default and in the nightly form, and with more seeds in the tiers ([what each runs](../../CONTRIBUTING.md#checks))); store tests: a rejected commit changes nothing, earlier invalid data doesn't block |
| C3 ✅ | SHACL-SPARQL: `sh:sparql` constraints and SPARQL-based constraint components, pre-binding by substitution (`nrese-shacl/src/sparql.rs`) | W3C SHACL-SPARQL suite passes: 22 of 22 |
