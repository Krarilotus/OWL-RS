# RDF4J and GraphDB clients on NRESE

How to point a client written for a GraphDB or RDF4J server at NRESE: the settings it needs, how its setup calls map, and where the differences are written down.

NRESE speaks the [RDF4J REST protocol](../ops/http-api.md#rdf4j-protocol), as GraphDB serves it to its clients: queries and updates on `/repositories/{id}`, statements, namespaces, contexts and transactions. A client that sends those calls needs no code change for them.

## Settings

| Setting | Why | Reference |
|---|---|---|
| `store.default_graph = "union"` (`NRESE_DEFAULT_GRAPH=union`) | GraphDB's default dataset is the merge of all graphs. Without this, a query that names no graph reads only the default graph, and data a client keeps in named graphs comes back empty | [config](../ops/config-reference.md#store.default_graph) |
| `server.public_url` (`NRESE_PUBLIC_URL`) | Only behind a reverse proxy that serves NRESE under a path (`https://example.org/rdf`). A transaction's `Location` then carries that path, and a client can follow it as it is | [config](../ops/config-reference.md#server.public_url) |
| `auth.local_logins` (on by default) and `auth.mode` | A client that sends `Basic` credentials logs in as a user of the access state. A refused login is answered `401` with a `WWW-Authenticate` challenge. With `auth.mode = "none"`, the default, a request without credentials is admitted too | [config](../ops/config-reference.md#auth.local_logins) |

## Setting up a repository and a user

What a GraphDB administrator does in its browser workbench, NRESE takes as calls:

| GraphDB | NRESE |
|---|---|
| Create a repository with a ruleset | `PUT /repositories/{id}` with the same repository configuration (Turtle). Its `graphdb:ruleset` is read (`empty`, `rdfs`, `rdfsplus`, `owl-horst`, `owl2-ql`, `owl2-rl`, also with `-optimized`); the other `graphdb:` keys are ignored. `409` if it exists ([HTTP interface](../ops/http-api.md#rdf4j-protocol)) |
| List repositories | `GET /repositories` (SPARQL results) |
| Probe one repository | `GET /repositories/{id}/size`: `404` if there is no such repository |
| Create a user with read and write on one repository | `PUT /api/v1/access/users/{name}` with a `password`, and a role whose rule grants the graphs it may read and write (`PUT /api/v1/access/roles/{name}`) ([users, workspaces and policies](../ops/http-api.md#users-workspaces-and-policies-apiv1access)). A user that isn't an administrator writes only once access is enforced ([graph-level access control](../ops/config-reference.md#graph-level-access-control)); until then, its login reads |

## Where the differences are written

- **Transactions:** what a transaction over several requests guarantees, and what it doesn't, is in the [RDF4J protocol section](../ops/http-api.md#rdf4j-protocol) and under [storage and transactions](../limits.md#storage-and-transactions).
- **Errors:** every error body is an `application/problem+json` document ([HTTP interface](../ops/http-api.md)). Clients that check the status, as RDF4J's own client does, need nothing more.
- **Export:** an export of all statements includes inferred ones by default, on both servers. Export with `infer=false` for a copy that can be loaded back as it was.
