# The quarantine of invalid statements

What a bulk load does with statements it can't read (after the Claros case: one IRI with a
`%` that starts no escape stopped a load of millions of good statements). Code:
`nrese_store::quarantine`, the bulk loader (`nrese_store::bulk_load`), the parsers'
`SkippedStatement` (`nrese_rdf_io::error`).

Not to be confused with the *reasoning* quarantine (`reasoning_state`, `/readyz` 503): a
store whose asserted data is inconsistent. This one holds statements that are not data.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../img/quarantine-dark.svg">
  <img src="../img/quarantine-light.svg" width="480" alt="A bulk load sends valid statements to the data, what queries, reasoning and exports see. A bad statement the loader can read past goes to the quarantine, kept with its file and reason, and its text and line where known; it is not data. Re-admission, drawn dashed: fixed if need be, it is checked like any write; refused, it stays in quarantine; otherwise it becomes data. Today re-admission is a store function only; its HTTP API and command are proposed. A cut-off file, or another error the loader can't read past, stops the whole load, as a syntax error does with --strict; none of it is committed.">
</picture>

## 1. The rule

1. A bulk load loads every valid statement. Each invalid one goes into the repository's
   quarantine: its text verbatim (within the limits of §2), file, the document's line, the
   reason, and the load. In RDF/XML and JSON-LD the record stands for the whole outermost
   node element or top-level node object the parser skipped, which can hold several
   statements. An error after which the parser reads no
   further stops the load and commits nothing: malformed XML or JSON, any error in N3 or
   Binary RDF, a read error, and a file that ends inside a statement or a directive, which
   may be cut off (its error says so, with the line the statement starts on). A last
   statement without a line end is not cut: it loads. A Turtle or TriG string still open at
   the end of the file is a cut too, whatever follows its quote (a stray quote with no other
   after it, say). Recovery looks for a malformed string's closing quote within 1 MiB of
   where the string starts, counted in bytes, whatever the parser has already
   read: past that the load stops too, with the string's line. A malformed statement whose
   end recovery finds is quarantined however long it is, its text `truncated` as in §2.
2. Quarantined statements are not data: queries, reasoning, exports and statistics don't
   see them. By construction: they never reach the engine.
3. The load warns: its report carries the number of statements it lost, the number of records
   that hold them, the load's id and the first examples
   (file, line, reason; at most 5, in the files' order whatever the threads did); the CLI
   prints them, the import endpoints return them, the log names the first 20.
4. Resolution later: list, export, fix, then re-admit through the commit pipeline, or
   discard. Repairs only on request, recorded in the statement's resolution.
5. `strict` stops at the first invalid statement, and nothing of the load is committed (the
   behaviour before). Writes other than bulk loads (SPARQL Update, Graph Store, the
   statements API, sessions, `TELL`) stay strict: they answer their client at once.
6. `store.invalid_statements = "quarantine" | "strict"`, default `quarantine`; a load may
   ask for either (`--strict`, `--quarantine`; `invalid=` on the import endpoints).
7. One invalid statement is read, not quarantined, strict or not: `"x"^^rdf:langString` without a
   language tag, which earlier versions exported, is the plain string `"x"` in a replacing load
   and in any load of RDF/XML, JSON-LD and Binary RDF ([older
   exports](../ops/backups.md#older-exports)). An adding load of the other formats quarantines it.

The statements lost are the ones that the corrected file would add: what is skipped is counted, not
only what is wrong in it. The count is exact only where that is certain; elsewhere the report says
"at least":

- **N-Triples, N-Quads:** a line is one statement. That is exact where the line reads as a single
  one once what its IRIs can't hold is percent-encoded. If it doesn't, is longer than 1 MiB, or has
  a `<` in an IRI, it is "at least" one: there may be a second one on it, as where files are
  joined without a line end. A line that doesn't start with `<` or `_`, a byte order mark aside,
  counts as none, "at least": `VERSION`, or the rest of a statement with a line break in a string.
- **RDF/XML, Turtle, TriG:** a term that is refused, an IRI, a language tag or the datatype of a
  language string without a tag, doesn't stop the reader: it reads the statement or element on,
  gives nothing more of it, and counts what it would have given; so it does with the block of a TriG
  graph whose name is refused. Read to its end, only such terms were wrong and the count is exact,
  but where a Turtle or TriG IRI holds a character that none can: its `>` may be missing. What can't
  be read ends the count, as do an escape that is none and a prefix that isn't declared: it is what
  was read until there, or one, "at least". A Turtle or TriG directive counts as none, "at least",
  since it may have taken a statement with it. RDF/XML's statements before the error were loaded and
  don't count.
- **JSON-LD:** never exact. A skipped element counts as one.

The count is made in the pass that reads the document, never by a second one. What can't be read to
its end counts as one at least, though it may hold none. A load that quarantined anything reports
one statement at least, also where its records count as none. How much of a text is kept, or whether
the file is still there for it (section 2), changes nothing of the count.

## 2. What is kept

The parser reports the statement an error is in (`RdfSyntaxError::statement`): its span in
the document, from its first character to where parsing resumed after it, the `@base` and
`@prefix` directives in effect, and its TriG block's graph. The line formats give the
line; Turtle and TriG the statement up to its `.` (the recovery's own unit); RDF/XML the
outermost node element and JSON-LD the element of the document's array, by their byte
offsets. The loader reads the span's bytes back from the file. An RDF/XML or JSON-LD file is
parsed in its order, so it is read back in that order too, 64 KiB at a time, and a piece gives the
line of every bad element in it and the text of each that lies whole in it; another is read alone.
Built on the error path only. Records of these two formats are made beside the parser, the last of
them at the file's end: one made after a change of the file has no text and no line.

**A file mustn't be changed while it is loaded.** What is read back is only of the file the parser
itself opened: its length and the time it was written are the same before and after the reading,
and, except on Windows, its number and the time of its last change, which renaming it moves too. If
they aren't, or the file can't be read again, the load goes on, and the record has no text; nor a
line, but in Turtle and TriG, whose parser counts the lines itself. The lines before a part of a
file of N-Triples or N-Quads are counted through its path: where that leads to another file by
then, as when a directory's link is switched, the record has no line, and neither has the log or
the error that ends a load: they give the byte, and no place where that is the file's first.
The record has its text only where an earlier bad statement of the file was read again before,
which keeps the file open for the next
ones. So it is on Windows with a file that is removed: open, it stays readable.

What this can't see:

- **A file overwritten** during its load with as many bytes and no later time: the file system's
  clock is coarse or, on Windows, somebody set the time back, or the program that writes the file
  hasn't closed it yet. The record can then hold a text the load never read, as the data can, and
  a line counted in it.
- **On Windows, another file put in its place** with the same length and time: it can give the
  text, and in N-Triples and N-Quads the line.
- **A path that leads to another file and back again,** if the lines before a part of N-Triples or
  N-Quads are counted in between: the lines told of that part, in the log, the records and the
  error that ends the load, can be wrong.
- **In Turtle and TriG, a file overwritten** after the reading that finds its parts and before a
  part is begun, or replaced before the part is opened: the part is read as the file is by then,
  with the prefixes and the first line of before. Its data, and its records' lines, are then of
  both.

A record (`QuarantinedStatement`, one JSON line):

| field | |
|---|---|
| `id` | `<load>.<file>.<offset>`: unique, the same whatever the threads did |
| `load`, `file`, `line`, `column` | the load, the file as given, where the statement starts (from 1); in N-Triples and N-Quads a line ends in `\n`, `\r` or `\r\n` |
| `reason` | the parser's message, after the byte it is about where the record has no line |
| `format` | the file's format, as its extension |
| `text` | the statement verbatim; none where the file was changed or gone before it was read back; `truncated` past `store.quarantine_text_bytes` (1 MiB), before a character that would pass it, `not_utf8` where its bytes aren't UTF-8 (then lossy) |
| `context` | what was in effect: `@base`/`@prefix` lines (Turtle, TriG); the document type, where it declares entities, and the `rdf:RDF` start tag (RDF/XML); the document's `@context` (JSON-LD). An RDF/XML or JSON-LD one past `store.quarantine_text_bytes` is left out, as is any once the contexts of the load's records together would pass `store.quarantine_context_bytes` (256 MiB), and the record `truncated` |
| `graph` | its TriG block's graph |
| `target` | the load's graph for a triple format (none: the default graph) |
| `base` | the base IRI the file was read with |
| `blank_nodes` | the prefix the load gave its blank-node labels |

With `context`, `graph`, `target` and `base` the text reads on its own, into the place the
load would have put it; a JSON-LD text without a context is read as an array's one element,
which it was. A record without its text takes a fix, and one with its context left out a fix that
brings its own; so does an RDF/XML or JSON-LD record of an earlier version, which has no text,
context or line. In JSON-LD the fix for a record without a context that is `truncated` or has no
text is a whole document.

## 3. Where it is kept

`quarantine/` of the repository's data directory, beside `namespaces.json`:

- `load-<id>.jsonl`: one file per load that quarantined something, written as the load
  goes (`load-<id>.partial`). Before the load publishes (or, changing nothing, is done),
  the file is synced and renamed to `load-<id>.<revision>.waiting`, with the revision the
  load will have, and the directory synced: the two syncs a load with invalid statements
  pays, and one without pays none. Once the load is in the store, the file is renamed to
  its listed name; if that rename reports an error and the file isn't under that name, it
  stays waiting and is listed from the next start on (the log says so). A load that fails
  or is cancelled before that removes its file, and
  `quarantine/` if that leaves it empty; a `.partial` found at a start is from such a load
  and is removed. If the file can't be made durable under its waiting name, the load is
  refused and publishes nothing.
  A refused load takes its waiting file away at once: the next commit takes the revision
  it waited for. It empties the file and syncs it, then removes it (an empty `quarantine/`
  may stay); an empty waiting file is a withdrawn one. If neither works, the refusal is
  told as it is and the log names the file at error level: after a restart, its statements
  may be listed although the load never was. The same holds for a crash in the moment
  between a refusal by the engine and the withdrawal, where another commit took the
  writer's place first.
  Where the load's outcome is unknown, the file waits, and so does the store, which takes
  no commit until it opens again. Each start decides about every waiting file before
  anything commits: where the store holds its revision the file is renamed to its listed
  name, otherwise, or where it is empty, it is removed; then the directory is synced,
  whether anything waited or not, so that a decision whose sync failed is made durable by
  the next start. A rename or removal that fails there fails the start; the next one
  decides.
  Decided once: a file under its listed name is never decided again. Under `OsBuffered`, a
  load acknowledged and lost in a power loss can leave its file listed.
- `resolutions.jsonl`: append-only, one record per resolved statement (`outcome`
  `readmitted` with the commit's revision, or `discarded`; when; the repairs; the text
  admitted where it isn't the quarantined one; a note). On open, an incomplete final
  record is logged and truncated; a complete last record missing its newline (or followed
  only by zero bytes, a crash during that repair) gets a synced delimiter before any
  append. Earlier complete records are kept. A `readmitted` record is in effect only where
  the store holds its revision: one past the revision the engine recovered (its commit
  never durable, lost under `OsBuffered`, or an older image under this directory) is open
  again, and the log is rewritten without it (aside, synced, renamed) before anything
  commits, so a later commit at that revision can't bring it back.

`converted-<revision>-<time>.jsonl` lies beside them and is no part of the quarantine: the statements
the commit of that revision changed when it made the store's language strings without a
language plain ones ([limits](../limits.md#language-datatypes)). A line has `was` and `now`, whole
statements in N-Quads, the `reason`, and `joined` where the store held `now` already; lines with
one `now` became one statement. The file is written aside, synced and named before the commit is
made. If that commit never was, after a crash or a failed try, the next open removes the file; the
others stay. While a store isn't in the new format yet, such a file says that a part of it is
converted, and the store opens only once the rest is. Neither image backups nor replicas carry it: archive it with them.

Both survive restarts; checkpoints and the WAL don't touch them. Image backups and
restores carry the engine's files only, as for the namespaces: a restored store starts
with the quarantine its directory has. A store in memory keeps them in memory.

Costs nothing without errors: the directory and a load's file come with its first
invalid statement. On the success path a load creates one collector (its id and file list),
the Turtle parser copies four counters per statement (where it starts, resolved to a line
only for an error), the RDF/XML parser one offset per element and, once, the document's
start, the JSON-LD parser one range per element, and the line formats do nothing new.

## 4. Re-admission

`quarantine::readmit(pipeline, requester, ticket, id, Readmission)` builds the statement's
document (its context, its TriG block, the text kept or the fix given, the repairs
asked for applied in order), parses it (still invalid: an error, the statement stays
open), and applies it as `MutationCommand::Statements` (an `Add` of that payload, into the
load's graph for a triple format) through `MutationPipeline::apply`: the same gates,
access control and commit as any write. Refused by a gate, the statement stays open. One
resolution per statement.

The resolution and the commit are one outcome, keyed by the revision. The resolution is
the commit's note (`Transaction::note_commit`): appended and synced under the writer slot
once the revision is fixed, before any byte of the commit's record is in the log. A note
that fails takes its bytes back and refuses the commit; a record that fails after it
poisons the log, so no other commit takes that revision, and the statement is undecided
until the next open. With the check at open (§3), a re-admission stopped anywhere is in
the data once or not at all, and resolved exactly when it is in: retrying one, fresh blank
nodes included, never makes a second copy. A commit that publishes nothing (the statement
was in the data already) is recorded after it.

Repairs (`Repair`), on request only:

- `percent-encode-iris`: inside `<…>`, a `%` that starts no escape becomes `%25`, and a
  character IRIs can't hold (space, `"`, `{`, `}`, `|`, `^`, `` ` ``, controls) its
  percent-encoded UTF-8; strings and comments stay as they are. The Claros case. Refused
  for RDF/XML and JSON-LD, which don't write IRIs so.

Blank nodes: the load gave its labels a prefix (`blank_nodes`), so the statement's
`_:b1` is the store's `_:<prefix>b1`. The pipeline's payloads get fresh blank nodes
(`RdfPayload`, like `INSERT DATA`); a statement with blank nodes is refused unless the
request accepts fresh ones (`fresh_blank_nodes`). An add can keep its payload's labels
(`StatementOp::add`, RDF4J's `preserveNodeId`), but a re-admission doesn't use it: to name
the load's nodes, its labels would need the load's prefix first.

## 5. The API proposed

Store (done): `StoreService::quarantine()` with `open_count`, `list(QuarantineFilter)`
(by load, open/resolved/all, offset and limit), `get(id)`, `export(filter, writer)` (JSON
lines, streamed), `discard(ids, note)` (all or none); `quarantine::readmit`. `list` and `get` hold
what they return: they copy no other record.

HTTP (proposed, administrators, per repository):

| | |
|---|---|
| `GET …/repositories/{id}/quarantine?load=&state=open\|resolved\|all&offset=&limit=` | the records as JSON (`{"open": n, "items": [...]}`), each with its `resolution` once resolved |
| `GET …/quarantine/export?…` | the same as JSON lines (`application/x-ndjson`), streamed |
| `GET …/quarantine/{sid}` | one record |
| `POST …/quarantine/{sid}/readmit` | body `{"text"?, "repairs"?: ["percent-encode-iris"], "fresh_blank_nodes"?, "note"?}`: 200 with the resolution; 400 still invalid (the parser's message) or blank nodes; 409 already resolved; a gate's rejection as for any write (422 with its explanation) |
| `POST …/quarantine/discard` | body `{"ids": [...], "note"?}`: 200 with the count; 409 if one isn't open, and nothing is discarded |

`…/info` and `/summary` would carry `quarantined` (open count) beside the statistics, not
in them. CLI (offline, the same lock as `load`): `nrese-server quarantine list|export|
discard ID…|readmit ID [--repair percent-encode-iris] [--text TEXT]`.

## 6. Open

- The HTTP endpoints and CLI of §5, once the API is agreed.
- Blank nodes kept the load's on re-admission (§4): the write path's extension.
- A Turtle-load case in the fast suite: the cost claim of §3 is measured on N-Triples
  loads and by a parse timing of a generated Turtle file (performance.md lab log).
