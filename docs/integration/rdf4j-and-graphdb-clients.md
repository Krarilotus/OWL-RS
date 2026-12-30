# RDF4J and GraphDB clients on NRESE

How to point a client written for a GraphDB or RDF4J server at NRESE: the settings it needs, how its setup calls map, and where the differences are written down.

NRESE speaks the [RDF4J REST protocol](../ops/http-api.md#rdf4j-protocol), as GraphDB serves it to its clients: queries and updates on `/repositories/{id}`, statements, namespaces, contexts and transactions. It also serves [three of GraphDB's repository calls](../ops/http-api.md#graphdbs-repository-calls): the list, the probe and the creation under `/rest/repositories`. A client that sends those calls needs no code change for them.

## Settings

| Setting | Why | Reference |
|---|---|---|
| `store.default_graph = "union"` (`NRESE_DEFAULT_GRAPH=union`) | GraphDB's default dataset is the merge of all graphs. Without this, a query that names no graph reads only the default graph, and data a client keeps in named graphs comes back empty | [config](../ops/config-reference.md#store.default_graph) |
| `server.public_url` (`NRESE_PUBLIC_URL`) | Only behind a reverse proxy that serves NRESE under a path (`https://example.org/rdf`). A transaction's `Location` then carries that path, and a client can follow it as it is | [config](../ops/config-reference.md#server.public_url) |
| `auth.local_logins` (on by default) and `auth.mode` | A client that sends `Basic` credentials logs in as a user of the access state. A refused login is answered `401` with a `WWW-Authenticate` challenge. With `auth.mode = "none"`, the default, a request without credentials is admitted too | [config](../ops/config-reference.md#auth.local_logins) |

## Setting up a repository and a user

What a GraphDB administrator does in its browser workbench, NRESE takes as calls. A client that already makes GraphDB's own calls keeps them. Either form works:

| GraphDB | NRESE, GraphDB's call | NRESE, the RDF4J call |
|---|---|---|
| Create a repository with a ruleset | `POST /rest/repositories` with the repository configuration (Turtle) as the `multipart/form-data` part `config`: `201`, or `409` if an open repository has that id ([GraphDB's repository calls](../ops/http-api.md#graphdbs-repository-calls)). Administrators only. A request a browser marks as coming from another site is refused with `403` | `PUT /repositories/{id}` with the same configuration as the body: `204`, or `409` if it exists ([HTTP interface](../ops/http-api.md#rdf4j-protocol)) |
| List repositories | `GET /rest/repositories` (JSON). Its `readable` and `writable` describe the repository, not the requester's rights | `GET /repositories` (SPARQL results) |
| Probe one repository | `GET /rest/repositories/{id}`: `404` if there is no such repository | `GET /repositories/{id}/size`: `404` likewise |

Both read the configuration's `graphdb:ruleset` (`empty`, `rdfs`, `rdfsplus`, `owl-horst`, `owl2-ql`, `owl2-rl`, also with `-optimized`) and ignore the other `graphdb:` keys.

**A user with read and write.** NRESE has no workbench page for users; it has calls ([users, workspaces and policies](../ops/http-api.md#users-workspaces-and-policies-apiv1access)):
1. `PUT /api/v1/access/roles/{name}` with the graphs the role may read and write.
2. `PUT /api/v1/access/users/{name}` with a `password` and that role.
3. `PUT /api/v1/access/settings` with `enforced: true`.

**Two rules for these calls:**
- **Every change takes a `reason`** in its JSON body.
- **Graphs are IRIs, or prefixes ending in `*`.** "Every graph" is `*`: in `read` and `write` it gives every graph, the default graph and the inferred statements too, and the user then reads as an administrator does. A deny in any of the user's roles makes it every graph named by an IRI but the denied ones. A role of prefixes (`http:*`, `https:*`, `urn:*`) is not every graph: it hides graphs of other schemes, and, unless the access settings say otherwise, the inferred statements.

**How rights differ from GraphDB's.** Rights are per graph, not per repository: a role that may write every graph may write them in every repository of the server. A user that isn't an administrator writes only once access is enforced ([graph-level access control](../ops/config-reference.md#graph-level-access-control)); until then, its login reads.

## Where the differences are written

- **Transactions:** what a transaction over several requests guarantees, and what it doesn't, is in the [RDF4J protocol section](../ops/http-api.md#rdf4j-protocol) and under [storage and transactions](../limits.md#storage-and-transactions).
- **Errors:** an error body is usually an `application/problem+json` document ([HTTP interface](../ops/http-api.md)). A few answer plain text, as RDF4J clients expect: an unsupported transaction isolation level, and SPARQL parse errors under `policy.sparql_parse_error_profile = "plain-text"`. Read the status first, then the body by its `Content-Type`, as RDF4J's own client does.
- **Export:** an export of all statements includes inferred ones by default, on both servers. Export with `infer=false` for a copy that can be loaded back as it was.
