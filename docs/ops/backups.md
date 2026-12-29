# Backups

NRESE backs up in three ways. No setting schedules them, so take them from your own scheduler,
and prove now and then that they restore, with the [drill](#a-complete-drill) below. The offline
commands run in a container the way an offline load does
([loading data](server-setup.md#loading-data)).

| | Holds | Taken | Restored |
|---|---|---|---|
| [An image](#image-backups) | One repository's statements as stored, inferred ones included, with a manifest. Not its settings, namespaces or quarantine, nor the users and other repositories | While the server runs (`POST …/image`), or offline (`nrese-server backup`) | Offline, with `nrese-server restore`, by an NRESE that reads its checkpoint format |
| [An N-Quads export](#n-quads-exports) | The asserted statements, closed by their checksum | While the server runs (`GET …/backup`) | Over HTTP (`POST …/restore`), or offline with `nrese-server load --replace`. Any RDF store reads it |
| A copy of the data directory | Everything | While the server is stopped | Copy it back, with the server stopped |

An image restores without parsing, and with the archived log it restores to
[any later revision](#point-in-time-restore); with reasoning on, the first start after it
derives the inferences again. An export outlives versions and stores. For a whole server, with
its users and every repository, copy the data directory.

<a id="put-back"></a>**Before you put one repository back** into its folder in `repositories/`, from an image,
an export (`nrese-server load`) or a copied folder: if this repository was deleted before, start the
server once and stop it again. That finishes the removal and clears the folder. Where a file
`~deleted-<id>` is still in `repositories/` after that, the removal waits, and a start deletes
whatever has that name; beside an earlier version's `~removed-<id>`, a start holds the folder and
deletes nothing. So, with the server stopped, any program that has its store open ended, and before
anything is copied: move everything of that name out of `repositories/`, the folder `<id>` and the
file both, then put the repository back.

## Image backups

`POST /api/v1/repositories/{id}/image` (administrators) writes an image of the repository's
current snapshot while writes go on. It goes into `backups/` of the repository's directory, named
by the seconds since 1970: `backups/1794787200/` of the data directory for the default
repository, `repositories/films/backups/films-1794787200/` for the repository `films`, which
`DELETE /repositories/films` removes with it. Beside the store's checkpoint file is
`manifest.json`, with the revision, the statement counts, the size and the SHA-256. The older
`POST /ops/api/admin/dataset/image` still answers; with `?repository=ID` its image goes into
`backups/<id>-<seconds>/` of the data directory. An image in `backups/` is on the same disk as
the data it protects, so copy it elsewhere.

Offline, with `store.mode = "on-disk"`, `nrese-server backup DIR` writes the default
repository's image into `DIR`. A backup claims its directory first with the file `manifest.tmp`,
which becomes `manifest.json` when it is done: a second backup into that directory meanwhile is
refused, the first kept whole. A backup that was cut off (a crash) can leave `manifest.tmp` there,
which refuses the next one until it is deleted; the refusal names it. Give each backup a directory
of its own, as `POST …/image` does.

To restore, stop the server ([a repository that was deleted](#put-back) needs a step first) and run
`nrese-server restore DIR` with the target's configuration.
It checks the image against its manifest and places it in the data directory, which must hold no
store: no checkpoint file (`*.nck`), nothing in `wal/`, and nothing left of a removed
store (`reasoning.state`, `store.hold`, `quarantine/converted-*`). The server then opens at the image's revision. Other files in the directory stay,
except a checkpoint's own temporaries (`checkpoint-*.tmp`), which the next open deletes. Until it is
done, the restore marks the directory with `restore.pending`: a restore that was stopped (a crash, a
killed process) or failed (a full disk, for instance) leaves it, with part of the image as
`checkpoint-*.nck.placing`, and the server refuses to open there as an unfinished restore. Until the
mark is there nothing has been restored, and the directory opens as what it was before; a failure
at the very last step, the mark's removal, leaves the finished store, which may then open without
it. Run the same `nrese-server restore DIR` again: it takes the mark over and finishes, without
copying again an image that is already whole under its name; a restore of another image there is
refused, as is one that would open at another revision than the image's (something else came into
the directory: move out first what you still need). Only to restore something else there, delete
`restore.pending`, `checkpoint-*.nck`, `checkpoint-*.nck.placing` and `wal/` in that directory, and
nothing else: a server's own directory also holds `repositories/`, `system/` and `backups/`, and an
old checkpoint set aside under another ending stays. Before you restore into a server's own directory, move an
old `wal-archive/` out of it: left there, it would come to hold the logs of the old history and the
new one together, and a later restore from it could fail or bring back old commits.

With `--wal`, `--until-revision` or `--until-time` the directory must be
[empty](#point-in-time-restore).

An image doesn't say whether it is a repository's or the server's own store's (a replica knows that
its primary's is a repository's). The restore removes a
`store.role` that says `role repository`, and the next open judges what was restored
([data directories](server-setup.md#store-role)); it refuses a directory whose file says `role system`.
An image that holds only the server's own three graphs is the server's own store's. It is restored,
and then opens as that alone: to open it as a repository, write the line `role repository` into
`store.role`. Restored into a directory with a `repository.json`, it opens as neither until
`store.role` says which it is. A copy of a whole directory carries the file with it.

## N-Quads exports

`GET /api/v1/repositories/{id}/backup` streams every asserted statement as
[N-Quads](https://www.w3.org/TR/n-quads/), named graphs kept, and closes it with its SHA-256 as
the comment `# nrese-sha256 <hex>`, which N-Quads readers skip. Its headers carry the source
revision and the statement count ([HTTP interface](http-api.md#engine-api-apiv1)).

`POST /api/v1/repositories/{id}/restore` replaces the repository's statements with the export's,
as one commit, and derives the inferences again. It checks the checksum first and answers `400`,
changing nothing, when it doesn't match. Like any write, it passes the target's checks, so a
target that reasons or validates may refuse it with `400`, changing nothing. Over HTTP an export of at most about 384 MiB by default restores, held whole while it is
parsed (the server's body limit: [`budgets.upload_size`](config-reference.md#budgets.upload_size)). A larger one restores offline
with `nrese-server load --replace export.nq`, which doesn't check the checksum, so check it
first, as in the drill's first step.

<a id="older-exports"></a>An export of version 1.5.0 or earlier can hold `"x"^^rdf:langString`
or `"x"^^rdf:dirLangString`, which RDF doesn't have: these datatypes need a language tag. The
restore and `load --replace` read the plain string `"x"` instead. They say how many statements
they read so (`repaired`) and show the first five: the byte of the file the reader had reached
after each (JSON-LD has none), its subject, its predicate and the literal, each cut after 100
characters, without its graph and the triple terms around the literal. A blank node has the label
the file gives it, or in a restore the one the repository does. A literal in a reified statement
counts for each statement it is read into. The log gets the count and the file, nothing of the
data. If a later step of the load fails after it was published, the error or the job's report has
the count. The originals stay in the file you sent, so keep it. Two statements can become the same
one this way. The answer has all the counts:

| `POST …/restore` | `load --replace` (its log line) | |
|---|---|---|
| `read` | `parsed` | The statements read from the file, as many as the backup's `x-nrese-quad-count` |
| `merged` | `merged` | Of these, the ones that were the same as another one |
| `quad_count` | `quad_count` | The statements the repository holds now: the first number less the second |
| `repaired.count` | `repaired` | How many were read as plain strings |

The older `/ops/api/admin/dataset/backup` and `/restore` still answer.

## Point-in-time restore

With [`store.wal_archive`](config-reference.md#store.wal_archive) on, checkpoints move the log segments they
cover into `wal-archive/` of the data directory instead of deleting them. An image and the log
after it then restore the store to a later revision, if the log holds every commit between
them. A bulk load or a rematerialisation writes a checkpoint, not a log record, so take a new
image after one:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../img/restore-dark.svg">
  <img src="../img/restore-light.svg" width="480" alt="The log lies in two parts, oldest first: wal-archive/, then wal/. A restore places an image at revision R, at or before the target N, a revision or a time, and replays the commits R+1 to N from the log; the log before the image and after the target is not replayed.">
</picture>

```bash
nrese-server restore DIR --wal DATA/wal-archive --wal DATA/wal --until-revision N
nrese-server restore DIR --wal DATA/wal-archive --wal DATA/wal --until-time 2026-10-02T14:05:00Z
```

- `--until-revision N` replays the commits up to revision `N`, and fails if the log ends
  before it. Every commit is one revision; `GET /api/v1/repositories/{id}/info` gives the
  current one to whole-dataset readers and administrators.
- `--until-time T` replays the commits made up to `T`, an RFC 3339 time with a zone, read by the
  `xsd:dateTime` calendar: no leap second `:60`, offsets within ±14:00, `24:00:00` the next day's
  midnight, and digits past the microsecond cut off. It stops at the first record past `T`,
  and doesn't check that the log reaches `T`. The `restored` log line reports the last
  revision kept and the latest commit time it holds (`latest_commit_micros`), in microseconds
  since 1970, if known. `stopped_at=PastTime` means recovery found a record past `T`, and
  `stopped_at=EndOfLog` means the supplied log ended.
- With both, it stops at `N`, and fails if a commit after `T` comes before `N`.
- Without either, it replays as far as the log goes.

A restore is refused where the log starts again after revisions that may be missing: neither the
image nor the log holds a record of them. The refusal names them. Give the log segments that do,
or accept that with `--until-revision R`, where `R` is the last revision reached, which the
refusal names too. The check reads the names of the log's segments. They tell the most that can be
missing: a store restored over such a gap once can name more than is, or none that is. And they
can't show a bulk load or a rematerialisation made after the image, which leave no gap in them.

The `--wal` directories hold one history of the store: one segment name, one history. A segment
found in two of them is replayed once, from the longer copy, when the shorter is its beginning
(a live segment that grew after it was copied). Copies that differ are refused, and so is a
segment that isn't a regular file; a refusal leaves the target directory as it was.

A restore by time refuses an image holding a commit made after `T` (take an older image). It
also refuses an image with no commit time, or a log record with none that comes before the
first record past `T` (restore by revision).
These images have none:

- images written before 7 November 2026 (checkpoint format 11 and earlier);
- every image, a bulk replacement's included, of a store upgraded from such a checkpoint, or
  created before 2 October 2026;
- images of a replica of one of these.

To get restore by time for such a store, export it as N-Quads and `nrese-server load` the export
into a new, empty data directory. That store's images have commit times.

An image is in the format of the store it was taken of. One from before an
[upgrade](server-setup.md#upgrading) can be restored by the old version and by the new one, whose first
start then brings the store over. Where a GraphDB ruleset [keeps its store as it
is](server-setup.md#upgrading), put the settings back (`repository.json`, or the configured rules)
after the restore and before that start. One from after it can't be opened by the old version. The originals of
the text values an upgrade changed (`quarantine/converted-*.jsonl`) are in no image: copy them too, and
move those of another store out of a directory before an image is placed there.

The target data directory must be empty apart from `LOCK`, an empty `wal/` and a `store.role` that
says `role repository`, which is what a first start that was interrupted leaves. If the store
reports an unfinished restore, delete `restore.pending`, `checkpoint-*.nck`,
`checkpoint-*.nck.placing`, `wal/` and `wal-cut/` (which the last stretch of a point-in-time
restore can leave) in that directory, and restore again; the directory must then be empty as
above, which a server's own directory is not.

`nrese-server prune-archive R` removes the archived segments whose records all come before
revision `R`, so after an image at revision `R - 1` or later. It is safe while the server runs.

## Recovering a server

From an image (`backups/<seconds>/` of the data directory, or a copy elsewhere):

1. Stop the writers.
2. Restore the newest image into an empty staging directory:
   `NRESE_DATA_DIR=/srv/nrese-staging nrese-server restore /srv/nrese-data/backups/<seconds>`,
   with `--wal` to replay the log after it. Exit `0` means the image passed its manifest check
   and is in place.
3. Start a server on it with writes off, on another port:
   `NRESE_STORE_MODE=on-disk NRESE_DATA_DIR=/srv/nrese-staging NRESE_DEPLOYMENT_POSTURE=read-only-demo NRESE_BIND_ADDR=127.0.0.1:8081 nrese-server`.
4. Check that `/readyz` answers `200`, that `GET /api/v1/repositories/{id}/info` gives the
   `revision` and `quad_count` you expect, and that a few known queries answer as before. To
   compare two servers in full, run the drill's third step against both.
5. To promote it, stop the staging server, start the production server with `NRESE_DATA_DIR` on
   the restored directory, check `/readyz` again and switch the traffic. The image brings the
   default repository's statements only: users, other repositories, stored settings and
   namespaces come back from a copy of the data directory, or are set up again.
6. From here on, the restored directory's log is a history of its own. Take an
   [image](#image-backups) of it once it serves. If you copy its log archive elsewhere
   ([`store.wal_archive`](config-reference.md#store.wal_archive)), copy it to a new place, and
   keep the old directory's copy apart. A later restore of this server takes one of its images and
   its own log: its `wal-archive/` and `wal/`, or their copy, without the old directory's.

## A complete drill

This drill is small enough to run against the
[quick start](../../README.md#quick-start)'s server on port 8080. It restores that server's
export into a second, empty server on port 8081 and compares the two. The commands are for Linux
(GNU `head`).

```bash
# 1. Back up: an N-Quads export of every asserted statement, closed by its checksum.
curl -sS -D backup-headers.txt -o export.nq http://localhost:8080/api/v1/repositories/nrese/backup
grep -i '^x-nrese' backup-headers.txt   # its source revision and quad count
tail -n 1 export.nq                     # "# nrese-sha256 <hex>"
head -n -1 export.nq | sha256sum        # the same <hex>

# 2. Restore it into a fresh server.
docker run -d --name nrese-drill -p 127.0.0.1:8081:8080 -v nrese-drill:/var/lib/nrese/data \
  -e NRESE_REASONING_MODE=owl2-rl nrese
until curl -sf http://localhost:8081/readyz; do sleep 1; done
curl -sS -X POST -H 'Content-Type: application/n-quads' --data-binary @export.nq \
  http://localhost:8081/api/v1/repositories/nrese/restore

# 3. Count the asserted statements of every graph on both.
q='query=SELECT (COUNT(*) AS ?n) WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }'
curl -sS --data-urlencode infer=false --data-urlencode "$q" http://localhost:8080/dataset/query
curl -sS --data-urlencode infer=false --data-urlencode "$q" http://localhost:8081/dataset/query

# 4. Remove the drill's server.
docker rm -f nrese-drill && docker volume rm nrese-drill
```

The drill passes when:

- the two checksums of step 1 are the same;
- the restore answers `200` with `"checksum_verified":true` and a `read` equal to the backup's
  `x-nrese-quad-count`;
- the source's count in step 3 is the restore's `read`, and the restored server's count is its
  `quad_count`, which is `read` less `merged`. `merged` is 0 unless the backup is of an [earlier
  version](#older-exports): a source with both `"x"` and `"x"^^rdf:langString` as one property's
  values counts 2, and its restore reads 2, merges 1 and holds 1.

## Scenarios to repeat

| Scenario | Steps | Passes when |
|---|---|---|
| Standard restore | The drill, from the latest backup, into a clean data directory. A store-sized backup restores offline, as above | Step 3's counts match the backup's quad count, and your own check queries return their recorded answers |
| Interrupted write | Stop the server hard (`docker kill nrese`) while updates run, then start it on the same data directory | It becomes ready, and every acknowledged commit is there. Opening replays the log's intact records and cuts a torn last one. Other damage stops the start unless `store.wal_damage` says otherwise ([durability](../spec/02-storage-and-transactions.md#durability-on-disk-mode)) |
| Rollback | Restore the backup taken before a change, then run the queries your clients depend on | They return the answers recorded before the change |

From each run, keep the backup's source revision, quad count and checksum, the restore's answer,
the start and end times, and the counts and answers you compared.
