# Read replicas

One server takes the writes and ships its write-ahead log. Other servers apply it and answer
queries. This gives more query throughput and availability. The
data must still fit one machine; partitioning across machines is a later step.

## How it works

- **The primary** (`replication.mode = "primary"`) serves, to administrators:
  - `GET /api/v1/replication/log?after=N` (the committed records after revision `N`, as they
    stand in its log);
  - `GET /api/v1/replication/image` (an image of its latest revision, streamed, with its
    manifest).
- **A replica** (`replication.mode = "replica"`) starts from the primary's image when its
  data directory holds no store, so start one from an empty data directory. (One whose
  [`store.role`](server-setup.md#store-role) says that it is the server's own store is refused before the
  primary is asked. With the image the
  directory gets the role of a repository, which is what a primary serves.) Over a directory
  that holds a store (a copy of another server's, say) it takes no image and logs no warning,
  and serves what that directory holds. It then follows the log: it asks for the records after its
  revision, applies them, and asks again at once while records come, and after
  `replication.poll` once it has caught up, until it stops following (below).
  - Each record becomes a commit with the primary's revision and term ids, in the replica's
    own log too, so a replica restarts where it stopped.
  - A replica takes no writes (its write surfaces are off, as in the read-only posture) and
    doesn't reason: the records carry the inferences.
  - Every exchange with the primary has
    [deadlines](config-reference.md#replication). A log answer must say how many records it carries
    and up to which revision; one that doesn't, or whose records don't reach that revision,
    is an error. Errors are retried with a growing pause and shown in the status.
  - A replica stops following where a well-formed answer says the primary's latest revision
    is before its own, where the first record it hasn't applied doesn't start the dictionary
    where its own ends, or where, at the primary's latest revision, the counts the primary
    reports differ from its own. It logs why, asks no more and isn't ready (`diverged` in its
    status). A restart clears this: it follows again at once, and its
    rounds check it again.
- **Both** need an on-disk store.

## Configuration

```toml
# The primary
[replication]
mode = "primary"

[store]
wal_archive = true          # keep the log for replicas that fall behind (see below)

# A replica
[replication]
mode = "replica"
primary = "https://primary.example:8080"
token = "..."               # an administrator's bearer token on the primary
poll = "500ms"
batch_bytes = "8MiB"
```

`primary` is the primary's own base URL: a replica follows no redirect from it, so its token goes only to that
address (a redirect is reported as the primary's error).

## Falling behind

The primary's log holds the records since its last checkpoint, unless `store.wal_archive`
keeps them. Bulk loads and rematerialisations write a checkpoint, not records.

A replica that asks for records the log no longer holds gets 410 Gone. It isn't ready then
(`diverged`, with why in its status), and still answers reads with what it has. It goes on
asking, with a growing pause, and is ready again once a round succeeds. Where the log stays
gone, start it again from an empty data directory: it takes a fresh image.
With `store.wal_archive = true` on the primary, only bulk loads, rematerialisations and an
[upgrade](#upgrading) send replicas back to an image.
`nrese-server prune-archive REVISION` removes archived segments that every replica has.

## Upgrading

Upgrade the replicas first, then the primary: an older replica can't open an image of a primary in
the new format ([upgrading](server-setup.md#upgrading)).

- A replica keeps the earlier format, since its primary may be older, and so do the images taken of
  it. It is brought to the new one when it is opened as a primary. Its other repositories, which
  aren't replicated, stay as they are until then too.
- A primary in the new format serves no record of its log in the earlier one. A replica gets 410 Gone and
  needs a new image if it was behind at the upgrade, or if the upgrade changed the primary's
  statements or inferences. One that was level with a primary that changed neither goes on.

## Watching

- `GET /api/v1/replication/status`: the mode, this server's revision, and on a replica the
  primary's revision when last asked, the lag in revisions, the records applied, the last
  contact, the last error, whether a round has come to its verdict since the start
  (`checked`) and why it is out of line with its primary, if it is (`diverged`).
- `/metrics` on a replica: `nrese_replication_lag_revisions`,
  `nrese_replication_records_applied_total`, `nrese_replication_healthy` (0 after a failed
  attempt, and while the replica is out of line: its status's `diverged` says why).

## Limits of this first step

- A replica serves its primary's statements without its primary's reasoning certificate:
  its reasoned reads say `not-certified`, under `dl.answers = "exact"` they are refused,
  and its consistency reads `unknown`. This holds from its start on: a replica refuses a
  rebuild of its inferences and a change of its repositories' settings.
- A primary under `reasoner.equality = "compact"`, with a ruleset that reasons with
  `owl:sameAs`, serves no replica in this release. It answers the log and the image with
  `409` and a sentence that says so, also where the log no longer holds the records. A
  replica shows the refusal as `last_error` in its status and asks again, about once a
  minute; one with an empty data directory doesn't start. A primary for replicas keeps the
  default, `representatives`.
- A replica started over a data directory restored from such a primary's backup takes no
  image: its reasoned reads say `not-certified` and may miss rows, and the primary's refusal
  shows only in its status. Don't start a replica over such a backup.
- On a replica, a reader of only some graphs who sees inferred statements
  (`inferred = "visible"` or `"supported"`) is refused every read with `503` and a sentence
  that says the replica doesn't serve it, also a read of the stored statements alone, though
  that one could be answered. Such a reader reads from the primary.
- Only the default repository is replicated. Other repositories on a replica are served
  read-only as its data directory holds them, with the inferences it holds (none are
  computed at its start), and their reasoned reads say `not-certified`.
- A replica isn't promoted automatically. To promote one, stop it, set
  `replication.mode = "primary"` (or `"off"`), and point the writers and the other replicas
  at it. No image carries `repository.json`: put the primary's in place before the first start as a
  primary, which converts a store that its GraphDB ruleset [keeps as it
  is](server-setup.md#upgrading) otherwise.
- For `inferred = "supported"`, a replica computes support graph sets afresh after
  the records it applies, not incrementally.
- A replica doesn't yet take a new image by itself when the log no longer
  serves it.
- A replica computes no inferences, so it keeps a closure an older build wrote: after an
  upgrade that changes the reasoning semantics (`reasoning_semantics` on `/version`), start
  it again from an empty data directory.
  A replica reports the OWL 2 QL identity with assessment off and accepts either primary marker,
  so a difference due to this setting alone does not require a new image.
