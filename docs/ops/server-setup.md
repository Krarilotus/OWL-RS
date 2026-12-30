# Running a server

How to run `nrese-server` for other people: in a container or under systemd, behind a TLS proxy,
with your data loaded, and how to stop and upgrade it. Every setting is in the
[configuration reference](config-reference.md), every endpoint in the
[HTTP interface](http-api.md). Backups have [their own page](backups.md), and so do
[read replicas](replication.md). To build from source, see [getting started](../dev/getting-started.md).

## What runs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../img/deployment-dark.svg">
  <img src="../img/deployment-light.svg" width="480" alt="Clients reach your TLS proxy over HTTPS, and the proxy reaches nrese-server over HTTP, over loopback or a private network. On the server's machine, nrese-server is one process: the HTTP APIs, /ops, and /console when the console is built in. It reads and writes its data directory, on disk only. For the default repository: checkpoint-*.nck, the saved state; wal/, the writes since then; wal-archive/, the older log, if kept; and repositories/&lt;id&gt;/ holds each other repository, laid out alike. The directory is locked: one process at a time. On another machine, if you want one, a read replica, a second nrese-server that answers queries from its own data directory on disk, both servers set up for replication, pulls the server's log over HTTP.">
</picture>

- One process serves one data directory. It holds the default repository, and each repository
  created over the API in its `repositories/<id>/` ([repositories](http-api.md#rdf4j-protocol)).
- The store is in memory unless `store.mode` is `on-disk` (`NRESE_STORE_MODE`, which the image
  sets). On disk, every commit is synced to the write-ahead log before it is acknowledged, and
  checkpoints run in the background and remove the log segments they cover (or move them to
  `wal-archive/`, with [`store.wal_archive`](config-reference.md#store.wal_archive) on).
- One process at a time opens a data directory. A second server or offline command on it fails
  at start ([data directory locked](#err-data-directory-locked)). Don't put a data directory on
  NFS, where Linux emulates the lock in a way any other close of the file releases. Its folder
  `repositories/` has a lock of its own, `~lock`, so two data directories that share that folder
  (by a link, say) aren't served twice: the second server doesn't start, or, where the folder
  came after its start, can't create a repository there; its message names the folder. Where
  `~lock` can't be taken at the start (a full disk, a folder the server may read but not write),
  the server still starts, but that start deletes nothing there and finishes no removal (such a
  repository is listed unavailable until a start takes the lock). Until a restart it creates no
  repository there, and a `DELETE` works only while no `~lock` is in the folder. Give each
  server a folder `repositories/` of its own: the lock is a safeguard, not a way for two servers
  to share one.
- Opening a store creates the data directory and any missing directory above it, and syncs
  each one's name. If a holding directory can't be synced (one this process can't read, for
  example), the open is refused, so create the data directory beforehand.
- <a id="store-role"></a>A directory opens only as what it is: a repository, or the server's own store
  (`system/` in the server's data directory: users, rights, their history, saved queries). Its file
  `store.role` says which, in one line, `role repository` or `role system`. The first open writes
  it. A directory without it, from an earlier version, is judged by what it holds:
  - One with a `repository.json` never opens as the server's own store.
  - One that never had a commit, and has no `repository.json`, is what it is opened as.
  - One with any statement outside the server's own three graphs (`urn:nrese:system:access`,
    `:history` and `:queries`) is a repository. So is one without statements that has a
    `repository.json`, or that never knew one of these three names.
  - One with statements in these graphs alone isn't opened as a repository, since it may be the
    server's own store. Nor is one without statements and `repository.json` that ever knew one of
    the names. Any use of a name counts then, also as a term in another graph.

  A refusal changes nothing in the directory but its lock file, and its message names the line to
  write into `store.role` if the directory is the other after all. A server judges its own store
  before it changes the default repository or, as a replica, asks for an image: if one of the two is
  refused, it doesn't start, and what was refused is as it was. (Its own store may have its
  `store.role` by then.) Another repository that is refused is listed as unavailable with the
  message, or left out where its file says `role system`, and the server runs on. A folder
  `repositories/` that is there but can't be listed, whole or one of its entries, stops the start
  with the folder's path and the reason: a repository that can't be seen would be neither served
  nor listed. A link at that path whose target is missing (a share not mounted) stops it too; only
  where nothing is at the path are there no other repositories. An entry with a repository's name
  of which it can't be told whether it is a folder (a link whose target is missing, or every entry
  of a folder the server's user may list but not search) is listed as unavailable, with its path
  and the reason. So is a repository's folder that holds nothing at all, a volume not mounted there
  for instance: nothing is written into it; mount the volume and start again, or delete the
  repository. An empty `repositories/` can't be told from "no repositories": where that folder
  itself is a mount point, make the server's start depend on the mount.
- The same process serves the SPARQL endpoints, the console at `/console` (`/` redirects there)
  and the operator page at `/ops` (also at `/ui`).
- For more queries, [read replicas](replication.md) follow a primary's log. Nothing partitions
  the data across machines.

## In a container

The image is built from this repository (`docker build -t nrese .`, as in the
[quick start](../../README.md#quick-start)). Add
`--build-arg NRESE_BUILD_REVISION=$(git rev-parse HEAD)` to name its source revision on `/version`
(`build_revision`) and in `nrese-server --version`; an image built without it names none
(`null`). It runs as the user `nrese` (uid 10001), who must
own a data directory mounted from the host, and sets
`NRESE_BIND_ADDR=0.0.0.0:8080`, `NRESE_STORE_MODE=on-disk` and
`NRESE_DATA_DIR=/var/lib/nrese/data`, the volume. Everything else keeps the server's defaults.

```bash
docker run -d --name nrese --read-only --tmpfs /tmp \
  -p 127.0.0.1:8080:8080 \
  -v /var/lib/nrese/data:/var/lib/nrese/data \
  --env-file /etc/nrese/nrese.env \
  nrese
```

`/etc/nrese/nrese.env` holds your settings as environment variables, the secrets among them, so
that none is in the image or the command line ([auth modes](config-reference.md#auth-modes)):

```bash
NRESE_DEPLOYMENT_POSTURE=internal-authenticated
NRESE_AUTH_MODE=bearer-jwt
NRESE_AUTH_JWT_SECRET=...
NRESE_AUTH_JWT_ISSUER=https://login.example.org/
```

The image's entrypoint is `nrese-server`, so a [command](#commands) runs as
`docker run --rm nrese check-config`. On Kubernetes, use `/readyz` as the readiness probe,
`/healthz` as the liveness probe and a persistent volume for the data.

A start that has to derive a repository's inferences (there is no usable record of them, or the
recorded ones don't fit its rules or their settings) says so first, once, in the log at `INFO`:
the data directory (for a store on disk), the number of stated statements, the rules and the
reason. The store serves nothing until that is done, and the port opens only after every
repository has been opened or listed as unavailable, one after another, so give the liveness
probe a start-up time longer than all their derivations together. A start whose inferences are
current says nothing of it. Where the derivation ends in quarantine, the log line that says so
names the first contradiction, where it has one: the rule's, where the rules decide, else the
OWL 2 QL clash, and the statements or terms it is about, where the rule keeps them, at most
2,000 bytes of it. It is only in the log, since a reader may not see every graph.

## Under systemd

There is no published binary yet: `cargo build --release -p nrese-server` builds it as
`target/release/nrese-server` ([building](../dev/getting-started.md#build), with the browser
console [built first](../dev/getting-started.md#build-the-user-frontend) if you want it).
Put the binary in `/opt/nrese/bin/`, the settings in `/etc/nrese/` and the data in
`/var/lib/nrese/data`, owned by a non-login user `nrese`. The server logs to standard output, so
the journal has its log. `nrese-server serve` writes its log to standard output; a program that
runs it as a child process and takes that output through a pipe must read it for as long as the
server runs, or the server can stop answering once the pipe is full. Output left to the parent's
own, or sent to a file, needs no reader. `/etc/nrese/nrese.env` is as above, with `NRESE_STORE_MODE=on-disk` and
`NRESE_DATA_DIR=/var/lib/nrese/data`, readable by `nrese` alone.

```ini
# /etc/systemd/system/nrese.service
[Unit]
Description=NRESE
After=network-online.target
Wants=network-online.target

[Service]
User=nrese
Group=nrese
EnvironmentFile=/etc/nrese/nrese.env
ExecStart=/opt/nrese/bin/nrese-server
Restart=on-failure
RestartSec=3
LimitNOFILE=65536
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/nrese
CapabilityBoundingSet=

[Install]
WantedBy=multi-user.target
```

```bash
systemctl daemon-reload
systemctl enable --now nrese
journalctl -u nrese -f
curl -fsS http://127.0.0.1:8080/readyz
```

## Settings to choose first

A setting comes from the command line (`--set KEY=VALUE`), the environment, the file or the
default, in that order ([precedence](config-reference.md#precedence)).
`nrese-server check-config` shows what a configuration comes to without starting a server.

- **What the server exposes:** [`server.deployment_posture`](config-reference.md#server.deployment_posture),
  one of `open-workbench` (the default, which exposes everything), `read-only-demo`,
  `internal-authenticated` and `replacement-grade`. The server refuses to start on a posture
  whose requirements the other settings don't meet, such as `internal-authenticated` without
  authentication.
- **Who may do what:** [`auth.mode`](config-reference.md#auth-modes) and, for access per graph,
  an [access policy](http-api.md#graph-level-access-control).
- **Where it listens:** `server.bind_address`, `127.0.0.1:8080` by default. For other machines,
  `0.0.0.0:8080` behind a TLS proxy.
- **How it reasons:** [`reasoner.mode`](config-reference.md#reasoner) and the
  [SHACL gate](config-reference.md#shacl).
- **An ontology at start:** [`store.ontology_path`](config-reference.md#store.ontology_path)
  loads a file at every start.

## Behind a TLS proxy

TLS ends at the proxy, and NRESE listens on localhost or a private network only. The proxy passes
on `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Request-Id`, and the server believes
`X-Forwarded-For` only from the proxies in
[`auth.trusted_proxies`](config-reference.md#auth.trusted_proxies), loopback by default. With
the server in a container, as above, a proxy on the host reaches it through Docker's bridge, so
the server sees the bridge's gateway address (`docker network inspect bridge`): list that
address. The console, the operator page
and the API go through the same host and the same access rules, unless you split user and
operator access on purpose.

```nginx
server {
    listen 443 ssl http2;
    server_name sparql.example.org;

    ssl_certificate     /etc/letsencrypt/live/sparql.example.org/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/sparql.example.org/privkey.pem;
    add_header Strict-Transport-Security "max-age=31536000; includeSubDomains" always;

    client_max_body_size 385m;  # the server's own body limit, with the default budgets
    proxy_read_timeout 120s;
    proxy_send_timeout 120s;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Request-Id $request_id;
    }
}
```

With `auth.mode = "mtls"` the proxy also checks the client certificates and passes the subject
on in a header. NRESE doesn't check certificates itself, and takes that header only from
[`auth.mtls.trusted_proxies`](config-reference.md#auth.mtls.trusted_proxies), which needs the
same address. Without it, no request authenticates.

## Before others use it

- The posture and the authentication are set, and each role was tried, and a request without
  credentials.
- The server listens only where the proxy reaches it, and the proxy's TLS passes a scanner.
- Backups are scheduled, and a [restore was drilled](backups.md#a-complete-drill).
- `/metrics` is scraped and the log collected, with alerts on `5xx` answers
  (`nrese_http_responses_total`) and on the data volume's free space. The metric's `5xx` counts the
  502 and 504 of a failing [`SERVICE` endpoint](http-api.md#status-codes) too; the log tells of each 500.
- The ontology preload, if any, was tried on a copy.

## Loading data

Large files load offline, while no server has the data directory open:

```bash
NRESE_STORE_MODE=on-disk NRESE_DATA_DIR=/var/lib/nrese/data \
  nrese-server load [--replace] [--graph IRI] [--strict | --quarantine] data.nt more.nq ...
```

With the quick start's container, stop it and load in a second container on the same volume,
with your files mounted. The image runs as uid 10001, which must be able to read them:

```bash
docker stop nrese
docker run --rm -v nrese-data:/var/lib/nrese/data -v "$PWD":/in:ro nrese load /in/data.nt
docker start nrese
```

- Each file's format comes from its extension: `.nt`, `.nq`, `.ttl`, `.trig`, `.rdf`, `.owl`,
  `.xml`, `.jsonld`, `.json`, `.n3` or `.brf`. A compressed file (`.gz`) isn't read, so unpack
  it first. Triple formats load into the default graph, or into `--graph`, and quad formats keep
  their graphs. Blank nodes are fresh for each load.
- `--replace` replaces the dataset instead of adding to it. An export of an earlier version loads
  whole this way ([older exports](backups.md#older-exports)).
- A statement that can't be read goes to the repository's [quarantine](../design/quarantine.md),
  and the load goes on (`store.invalid_statements = "quarantine"`, the default), where the loader
  can read past it: a line in N-Triples and N-Quads, a statement up to its `.` in Turtle and
  TriG, a node element below `rdf:RDF` in RDF/XML, a top-level node object in JSON-LD. There it
  is kept with its file and reason, and its text and line where known, out of queries, reasoning
  and exports, until it is fixed and admitted through the usual checks, or discarded. The load
  prints the count and the first few.
- An error the loader can't read past stops the load, and nothing of it is loaded or
  quarantined: a file that ends inside a statement or a directive (cut off, say), malformed XML
  or JSON, any error in N3 or Binary RDF, a file that can't be read, and in Turtle and TriG a
  string that never closes, or a short one (`"…"`, `'…'`) broken by a line break that doesn't
  close within 1 MiB. With `--strict` the first error of any kind stops it. The message names
  the file and, where it can, the line the open statement starts on, says what is still open (a
  statement, an element, a string), and ends with `nothing was loaded`.
  Check that the file is complete (download it again, or compare its size or checksum with the
  source's); if only its last statement is broken, fix or delete it and load again. A file cut
  exactly at a statement's end can't be told from a complete one, and loads.
- A load or import that stops changes no answer, in the running server and after a restart:
  queries, `/readyz` and the consistency report stay as they were. A disk error is the
  exception: if writing the load's result fails, the data stays unchanged, but the reasoning has
  to be run again; if it fails while the reasoning's marker file is being removed, nothing is
  loaded and the server answers as before, but a restart may find the marker gone and derive the
  inferences again. While a load that commits writes its result, queries still see the old data,
  but without the answers that need its inferences to be current (OWL 2 QL's answers through
  existentials, say).
- A load isn't refused the way a write is: the SHACL gate doesn't run, and a load that leaves
  the data inconsistent under the ruleset exits `1` with the count of violations, the data stays
  loaded, and the server starts in quarantine.
- N-Triples, N-Quads, Turtle and TriG are split and read in parallel: a file up to
  512 MiB in 8 parts, a larger one in a part per 64 MiB, on at most one thread per core. N-Triples loads about 2.7 million
  statements a second on our reference machine (100 million in 37 s,
  [baselines](../../benches/baselines/README.md)). The other formats are read on one thread, and
  `nrese-server convert data.rdf data.nt` turns them into N-Triples first.

### From another store

Export the dataset as N-Quads, named graphs kept, load it, and check these before you move the
clients:

- the statement count of each graph on both sides
  (`SELECT ?g (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g`, and the default graph);
- the application's own queries and updates, on both sides;
- with reasoning on, that the old store's ruleset is the [mode](../spec/reasoning-semantics.md#modes)
  you configured, since another ruleset gives other answers.

Keep the old store until the comparison passes. Moving back is changing the clients' endpoint.

## Commands

`nrese-server [COMMAND] [OPTIONS]`. Every command takes `--config FILE` (also `-c`) and
`--set KEY=VALUE` (repeatable). `convert`, `config-schema` and `print-query --schema` read no
configuration. An unknown option is an error. Commands log to standard error, and the server to
standard output.

The exit status is `0` on success and `1` on any error, with `Error: <message>` and its causes on
standard error, and `2` from `print-query` for a query it can't write exactly. A binary built for
a CPU feature this machine lacks exits `1` before anything runs, naming the feature.

Commands marked *store* open the configured store. With `store.mode = "on-disk"` (the image's
setting) they lock its data directory, so they fail while another process has it open. In the
default in-memory mode they open an empty store and read nothing of the directory, so set the
mode for them as for the server.

With an on-disk store, the server and every command that reads the configuration also check the
default repository's stored settings (`repository.json` in the data directory) before they open
or change the store. Settings that can't be read or fail their checks stop them, `backup` and
`restore` too, with an error that names the file and the reason.

<a id="what-an-open-writes"></a>Each of them can write to the directory as it opens it, also one that only reads:

- The file [`store.role`](#store-role), where there is none.
- The statements of the file in `store.ontology_path`, if one is set, that the store doesn't hold
  yet. The next start or `query` then derives the inferences again.
- `load` and `query`, like the server, bring a store of an earlier version to the new format. **So the
  first `query` on such a store upgrades it, and earlier versions can't open it after that**
  ([upgrading](#upgrading)). `backup` and `print-query` leave a store in the format it has.

A read replica's store gets neither the ontology nor the new format.

| Command | Arguments and options (defaults) | What it does | Fails when |
|---|---|---|---|
| (none) | | *store*. Opens the store, brings the inferred statements up to date, then serves HTTP on `server.bind_address` until SIGTERM or SIGINT ([stopping](#stopping)) | the configuration is invalid; the directory is locked; the address can't be bound ([`failed to bind`](#err-failed-to-bind)); reasoning at start fails; the folder `repositories/` is there but can't be listed, a link there whose target is missing too, or another server holds its `~lock` ([what runs](#what-runs)) |
| `load` | `FILE...` (format by extension); `--replace` (default: add); `--graph IRI` (triple formats; default: the default graph); `--strict` or `--quarantine` (older `--skip-errors`; default: `store.invalid_statements`) | *store*. Commits the files' statements, then, with reasoning on, derives the inferences again, and prepares the planner's statistics ([loading data](#loading-data)) | no file; a file can't be read or parsed (with `--strict`: any bad statement); the data is inconsistent under the ruleset (exit `1`, the data stays loaded, and the server starts in quarantine); the record of the statements it couldn't read can't be kept (exit `1`; where the message names a published revision, the data stays loaded and the inferences are derived) |
| `query` | `QUERY` or `--file FILE`; `--format` `json`, `xml`, `csv`, `tsv`, or for CONSTRUCT and DESCRIBE `nt`, `ttl`, `nq`, `trig`, `rdf`, `jsonld` (default JSON, N-Triples) | *store*. Answers one query over every graph, to standard output. The first one on a store of an earlier version [upgrades](#upgrading) it, with no way back | both or neither of `QUERY` and `--file`; an unknown format; the query doesn't parse or fails |
| `print-query` | `QUERY` or `--file FILE`; `--form paths\|values` (default `paths`); `--schema FILE` (repeatable; default: the configured store) | *store* without `--schema`. Prints the query as plain SPARQL 1.1. Upgrades no store, but [opening it can write](#what-an-open-writes) | exit `2`: it can't be written exactly, with the reasons on standard error. Exit `1`: both or neither of `QUERY` and `--file`; another `--form`; the query doesn't parse; without `--schema`, the directory is locked |
| `convert` | `INPUT OUTPUT` (formats by extension) | Writes `OUTPUT` from `INPUT`, without a store | not two files; an unknown extension; a named graph in a format without graphs; a triple term in N3 ([limits](../limits.md#rdf-syntaxes)) |
| `check-config` | | Validates the configuration and prints the main settings in effect, a `cpu:` line and `configuration is valid` ([what it prints](config-reference.md#validation)) | the configuration is invalid: it names the setting and the reason |
| `config-schema` | | Prints the JSON Schema of the configuration file | |
| `--version` | (alone, first) | Prints `nrese-server VERSION`, and the source revision the build was given (`NRESE_BUILD_REVISION`) after it, then exits | |
| `backup` | `DIR` | *store*. Writes an [image](backups.md#image-backups) of the default repository's store into `DIR` | the directory is locked; `DIR` already holds a backup; another backup is being written into `DIR`, or one was cut off there: its `manifest.tmp` is in `DIR` ([image backups](backups.md#image-backups)); writing fails |
| `restore` | `DIR`; `--wal LOGDIR` (repeatable; default: no replay); `--until-revision N`, `--until-time T`, or both | Places the image in `DIR` in the configured data directory, then replays the log ([point-in-time restore](backups.md#point-in-time-restore)) | the data directory holds a store, or something of a removed one (`reasoning.state`, `store.hold`, `quarantine/converted-*`), or, with `--wal`, `--until-revision` or `--until-time`, anything but `LOCK`, `store.role` and an empty `wal/`; its `store.role` says that it is the server's own store; the directory is locked, or holds an unfinished restore of another image or a point-in-time restore (the same restore again finishes one of its own); the image fails its manifest check; the image is newer than `N`, or the log ends before `N`; `T` comes before the image's last commit, or the image has no commit times |
| `prune-archive` | `REVISION` | Removes the segments in `wal-archive/` whose records all come before `REVISION`. Safe while the server runs | no revision, or not a number |

`query` first brings the inferred statements up to date, as a start does, and derives them again
if the rules changed since. It writes them, so it may change the store's files. The stored
statements change only by [what the open writes](#what-an-open-writes).
`print-query` reads the asserted statements alone and brings nothing up to date.

`print-query` writes a query that a store without reasoning, holding the same statements,
answers as NRESE does under `owl2-rl` with the QL rewriting on. `--form paths` reaches the class
and property hierarchy with property paths over the schema, and `values` lists it. Its first line,
`# NRESE completeness: …`, is the [status](../spec/reasoning-semantics.md) NRESE gives the answers. It is never `complete` where
the store holds named graphs: the text lacks what follows from their statements.

`convert` goes statement by statement, so a file can be larger than memory. It keeps blank node
labels, and writes the output only when it is complete.

## Startup errors

A server that fails to start writes `Error: <message>` and its causes to standard error (the
journal, `docker logs`) and exits `1`. A configuration error names the setting, and
`nrese-server check-config` with the same configuration shows it without starting.

<a id="err-data-directory-locked"></a>
#### Data directory locked

```text
Error: storage engine error: data directory ./data is locked by another process

Caused by:
    data directory ./data is locked by another process
```

- **Cause:** another process has the store in `store.data_dir` (the path shown) open, a running
  server or an offline command (`load`, `query`, `print-query`, `backup`). The lock is that
  process's hold on the directory's `LOCK` file, released when it closes the store.
- **Fix:** stop the other process (`systemctl stop nrese`, `docker stop nrese`), wait for the
  offline command to end, or give this one another data directory. On Linux,
  `fuser DATA_DIR/LOCK` names the process. Don't delete `LOCK`: the file isn't the lock, the
  other process's hold on it is.
- **Check:** start the server again. Once it is ready, `curl -fsS http://127.0.0.1:8080/readyz`
  answers `{"status":"ready"}`.

<a id="err-failed-to-bind"></a>
#### Address can't be bound

```text
Error: failed to bind 0.0.0.0:8080

Caused by:
    Address already in use (os error 98)
```

- **Cause:** the last line says which. `Address already in use`: another process listens on
  that port. `Cannot assign requested address`: the address isn't one of this machine's.
  `Permission denied`: a port below 1024, without the right to bind it.
- **Fix:** stop the other listener (on Linux, `ss -ltnp 'sport = :8080'` names it), or choose
  another address or port in `server.bind_address` (`NRESE_BIND_ADDR`), such as
  `127.0.0.1:8081`. In Docker the server binds inside the container, and a busy port on the
  machine shows as `docker run`'s own error, `port is already allocated`: publish another one
  (`-p 127.0.0.1:8081:8080`).
- **Check:** start the server again, and `curl -fsS http://127.0.0.1:8080/readyz` (with your
  port) answers `{"status":"ready"}`.

## Stopping

SIGTERM (`systemctl stop`, `docker stop`, Kubernetes) or SIGINT (ctrl-c, also in the server's
console on Windows) ends the server cleanly, in this order:

1. It takes no new connections, closes idle ones and lets the requests in flight finish, for up
   to 5 s. A request still running then is cut: its client sees the connection drop, and
   doesn't know whether a commit it sent was made, as on any kill.
2. A replica stops following, and the store closes, after the maintenance in progress. The
   longest is a background checkpoint, which rewrites the whole store.
3. It logs `nrese-server stopped`, with the signal, how long the stop took and whether requests
   were cut, and exits `0`.

The stop has 8 s from the signal. A stop not done by then logs `nrese-server stop deadline
reached`, with what it still waited for, and 200 ms later ends the process with `0`, as a kill
would. The tests check that a server has ended within 9 s, so give the supervisor more than that
before it kills (`docker stop` waits 10 s unless `-t` says otherwise). On disk, nothing
acknowledged is lost either way: every commit is in the log before it is acknowledged, and the next start
recovers from the checkpoint and the log ([durability](../spec/02-storage-and-transactions.md#durability-on-disk-mode)).
In memory, every stop loses the data.

A signal during the start, while the store opens and reasons, acts as a kill. On Windows a
service stop or `taskkill /F` ends the process without letting requests finish.

## Memory over time

A server under steady load grows in memory for a while, then levels off. What the program
holds stops growing once its working set is in place, and what grows with the data does so by
design. Each part has a gauge in `/metrics`:

| What | Grows with | Stops at | Gauge |
|---|---|---|---|
| The data and its indexes | the statements | the data | `nrese_index_bytes`, `nrese_store_quads` |
| The dictionary | every distinct term ever written (a deleted term keeps its entry) | the distinct terms, so a store that keeps receiving new terms keeps growing | `nrese_dictionary_terms`, `nrese_dictionary_bytes` |
| The full-text index | the dictionary's literals, from the first text search on | as the dictionary | `nrese_text_index_terms` |
| The result cache | repeated queries on an unchanged store (after a commit, the first result stored drops the older revisions' entries) | `budgets.result_cache`, and the room for the keys of running queries beside it, an eighth more, at least 1 MiB and at most 64 MiB ([the result cache](config-reference.md#the-result-cache)) | `nrese_query_cache_bytes`, without that room |
| The write-ahead log (on disk) | writes | `store.checkpoint_after_wal`, then a checkpoint | `nrese_wal_bytes_since_checkpoint` |
| A checkpoint's working memory, outside every memory limit ([limits](../limits.md#memory-and-stopping)) | the dictionary's terms | the checkpoint's end | |
| The log archive (`store.wal_archive` on) | every checkpoint | `nrese-server prune-archive` | |
| Sessions, running queries | open client transactions, queries | their end (an idle session after ten minutes) | `nrese_sessions_open`, `nrese_queries_running` |
| The allocator | the most the program held at once, across its threads | what it reserved, within minutes | `nrese_allocator_bytes{kind="committed"}` |

The allocator is most of a serving process's memory. With
[`budgets.huge_pages`](config-reference.md#budgets.huge_pages) at its default, `on`, transparent
huge pages back it on Linux, where one touched byte makes 2 MiB resident. In a soak of 16 clients
(inserts, deletes, queries, transactions, Graph Store calls; 7 October 2026) the program held about
2 MiB once warm and never more than 15 MiB, while the process held about 250 to 310 MiB, within the
about 600 MiB the allocator reserved in the first minutes. That is not a leak: the program's own
memory stays level, and `crates/nrese-store/tests/memory_churn.rs` checks it. With `off` the same
soak held about 100 MiB.

`benches/probes/soak.py` reads every gauge above beside the resident memory and prints each
one's slope.

## Upgrading

A data directory written by an earlier NRESE, [the earlier `main`](../releases/v1.5.md) included, opens as it is, with no
step of yours. Checkpoints of formats 4 to 12 are read, and the log is replayed (also after a
crash or a kill). **The first start of a version after 1.5.2 brings the store to a new format, once,
and versions up to 1.5.2 can't open it after that:** take the copy in step 1 before it.

- Text values stored as `rdf:langString` or `rdf:dirLangString` without a language, which RDF
  doesn't have, become plain strings. The log says how many, how many
  statements became the same as another one, so that the count of statements can fall, and
  what the shapes say against it. The originals are kept in
  `quarantine/converted-<revision>-<time>.jsonl` of the store's directory; image backups and
  replicas don't carry these files ([limits](../limits.md#language-datatypes)).
  A store whose GraphDB ruleset or the server's configured one names such a value keeps its values
  and its format, so that the rules match as before, also while its own reasoning doesn't use them.
  The log says so at each start. Once neither names one, the next start converts the store. So does
  any open for writing without these rules: a start with the configured ones taken out, or a `load`
  or `query` with another configuration. That can't be undone, and the rules match none of the
  converted values.
- Each directory gets its file `store.role` ([data directories](#store-role)). One that holds only the
  server's own records, or their remains, no longer opens as a repository until that file says so.
- With reasoning on, a store of v1.5.0 derives its inferences again once. One of v1.5.1 does so only
  where the upgrade changes what they rest on, as when it converts text values.
- Each repository is brought over when it opens, `load` and `query` do it too, and `backup` and
  `print-query` leave a store in the format it has.
- If the memory doesn't hold the change, or the disk its originals, the store opens as it was and
  the log says why; the next start tries again. A conversion too large for one commit is made in
  several. Once one of them is made, the store opens only when the rest is too: until then the
  server doesn't start, or, for a repository other than the default one, runs on without it. The log
  names the cause, and the next start goes on from there.
- A store with a checkpoint of a format before 9, which only development builds wrote, opens as it
  is and is brought over by the first start after its next checkpoint.

With read replicas, upgrade the replicas first ([replication](replication.md#upgrading)).

The repositories, their settings and rules, the namespaces, the access state
(users, local logins, roles, workspaces, saved queries) and the image backups carry over. Sessions
and the result cache start empty, as at every start.

1. Stop the server, and keep a copy of the data directory (or an image backup) and the old
   binary.
2. Start the new binary with the same configuration. The first start brings each repository's
   inferred statements in line with the new rules: they are kept where the rules didn't change
   (the fingerprint in `reasoning.state`), and derived again before the server reports ready
   where they did, which takes about as long as reasoning after a bulk load. From the earlier `main`, every
   repository with reasoning on is derived again: the version of the rules' semantics is part of
   every fingerprint, and it changed.
3. Check `/readyz`, read `revision` and `quad_count` from `GET /api/v1/repositories/{id}/info`,
   and compare a few known queries with the old server's answers.

What changes on purpose:

- Under `owl2-rl` and `owl2-dl`, a literal outside its datatype under a range is an
  inconsistency: `"abc"^^xsd:integer` where the range is `xsd:integer`, or any literal
  typed `rdfs:Literal`. The earlier `main` accepted
  them. A commit that adds one is now refused, and a store from the earlier `main` that holds one starts
  in quarantine: `/readyz` answers 503 `quarantined`, and
  `GET /api/v1/repositories/{id}/info` says `inconsistent` with the number of violations.
  Reads are still answered, never `complete`, and so are writes. The start that derives the
  inferences names the first contradiction in its log, such a literal's value where that is the
  first, in the line that tells the quarantine ([above](#in-a-container)); look for such
  literals before you upgrade, or after, among the values of properties that have a range, and
  delete them: the store is ready again at once, and stays so across restarts.
- Under `owl2-ql`, answers come through existentials. The QL rewriting is on by default there
  (`reasoner.ql_rewriting = "auto"`), so a query can find individuals that only an existential
  axiom makes match: with `Employee ⊑ ∃worksFor`, an employee with no stated employer now works
  for something. `reasoner.ql_rewriting = "off"`, or a repository's own `ql_rewriting`, keeps the
  earlier answers. Under `owl2-rl` nothing changes.
- The N-Quads export's checksum moves from a leading header to the end, since the export streams
  ([N-Quads exports](backups.md#n-quads-exports)); over HTTP it follows as the trailer
  `x-nrese-checksum-sha256` (HTTP/1.1 clients ask for trailers with `TE: trailers`). The
  Graph Store's `GET` and the export stream too, and their timeout
  (`budgets.graph_read_timeout`) bounds the first piece and each stall, not the whole transfer.
- A new repository's id can't start or end with `.` or be a Windows device name (`CON`, `NUL`,
  `COM1`, …). Existing ones keep working and are named in the log at start. To move the data
  directory to another system, first copy such a repository into one with another id.

Both versions lock a data directory the same way, so an old and a new process never have it
open at once.

To roll back: earlier versions don't open a store in the new format. They stop with "… uses an
unsupported storage format; reload the data into a new directory" and change no data. The way
back is the copy of the data directory, or the image backup, taken before the first start of the
new version; one taken later is in the new format too. An N-Quads export can be loaded into any
version at any time, but it holds only the stated statements of one repository: not its settings,
rules, namespaces and quarantine, nor the users, rights and other repositories. An older version
doesn't open a repository switched to a mode it lacks (`owl2-dl`), so switch that back first.
It ignores settings it doesn't know
(`ql_rewriting`, `query_timeout_ms`), and reads `inferred = "supported"` as `hidden`.

The upgrade is tested: `crates/nrese-server/tests/it/upgrade_tests.rs` opens a data directory
written by the earlier `main`'s server (`crates/nrese-server/tests/fixtures/main-store`, with the script that
writes it) and finds the same data and answers in every repository (but the QL rewriting's one),
every setting, the local logins, current inferences, writes surviving a restart, and the earlier `main`'s
image backup restoring.
