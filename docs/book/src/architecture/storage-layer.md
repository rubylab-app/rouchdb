# Storage Layer

The `rouchdb-adapter-redb` crate provides persistent local storage backed by
[redb](https://github.com/cberner/redb), a pure-Rust embedded key-value store
with ACID transactions. This document describes the on-disk format of
rouchdb 0.6 (tables, keys and values), how files written by older versions
are upgraded, and the transactional guarantees.

## Why redb

- **Pure Rust, no C dependencies.** Eliminates build complexity and
  cross-compilation issues.
- **ACID transactions.** A commit is applied completely or not at all (see
  [Power Loss](#power-loss) for what rouchdb adds).
- **Typed tables.** `redb::TableDefinition` encodes key and value types, and
  redb checks them every time a table is opened (the format guard below
  relies on this).
- **Single-file database.** One `.redb` file per database, easy to manage.

## Table Schema

A file has seven tables, the same as in rouchdb 0.5:

```
+--------------------------+----------------+-------------+-----------------+
| Constant                 | Table name     | Key type    | Value type      |
+--------------------------+----------------+-------------+-----------------+
| DOC_TABLE                | "docs"         | &str        | &[u8]           |
| REV_DATA_TABLE           | "rev_data"     | &str        | &[u8]           |
| CHANGES_TABLE            | "changes"      | u64         | &[u8]           |
| LOCAL_TABLE              | "local_docs"   | &str        | &[u8]           |
| ATTACHMENT_TABLE         | "attachments"  | &str        | &[u8]           |
| META_TABLE               | "rouchdb_meta" | &str        | &[u8]           |
| GUARD_TABLE (the guard)  | "metadata"     | &str        | FormatGuard     |
+--------------------------+----------------+-------------+-----------------+
```

Except for the guard, values are JSON (`serde_json::to_vec` /
`from_slice`) or raw attachment bytes.

### DOC_TABLE (`"docs"`)

**Purpose:** Stores each document's revision tree and current sequence
number.

**Key:** Document ID (`&str`).

**Value:** JSON `DocRecord`: the revision tree as a flat, pre-order list of
nodes, each pointing at its parent's index. Flat storage keeps
(de)serialization depth constant however long the history is.

```rust
struct DocRecord {
    revs: Vec<FlatRevNode>,
    seq: u64,
}

struct FlatRevNode {
    pos: u64,
    hash: String,
    parent: Option<u32>, // index of the parent node; absent for a root
    missing: bool,       // omitted when false; true: the body is not stored
    deleted: bool,       // omitted when false
}
```

**Example stored value** (`1-a1b2…` compacted away, `2-f7e8…` its child):

```json
{"revs":[{"pos":1,"hash":"a1b2c3d4...","missing":true},
         {"pos":2,"hash":"f7e8d9c0...","parent":0}],
 "seq":42}
```

rouchdb ≤ 0.4 stored a nested record (`{"rev_tree": [{"pos", "tree":
{"hash", "status", "deleted", "children": [...]}}], "seq"}`), two JSON levels
per generation. Such records are still read (deep ones on a thread with a
large stack and serde_json's recursion limit disabled) and are rewritten flat
the next time the document is written. A record that cannot be decoded is an
error, never a missing document.

### REV_DATA_TABLE (`"rev_data"`)

**Purpose:** Stores the body and attachment metadata of each stored
revision.

**Key:** `"{doc_id}\0{rev}"`, e.g. `"doc1\03-abc123…"`. Revision ids are
stored in canonical form (32-digit hex ids in lower case).

Document ids may themselves contain NUL (CouchDB accepts `"a\u0000b"`), so
the key range of `a` (`"a\0"` .. `"a\x01"`) also holds the keys of `a\0b`.
Revision ids never contain NUL (they are rejected), so a key in that range
whose remainder contains a NUL belongs to a longer id and is skipped when
the bodies of `a` are listed (compaction, purge).

**Value:** JSON `RevDataRecord`:

```rust
struct RevDataRecord {
    data: serde_json::Value,                        // body without _id, _rev, ...
    deleted: bool,
    attachments: HashMap<String, AttachmentRecord>, // omitted when empty
}

struct AttachmentRecord {
    content_type: String,
    digest: String,              // "md5-<base64>", the ATTACHMENT_TABLE key
    length: u64,
    revpos: u64,                 // omitted when 0 (attachments stored by 0.4)
    encoding: Option<String>,    // omitted when absent
    encoded_length: Option<u64>, // omitted when absent
}
```

### CHANGES_TABLE (`"changes"`)

**Purpose:** The changes feed. Each document has one entry, at its most
recent sequence.

**Key:** Sequence number (`u64`), incremented by 1 on every document write.

**Value:** JSON `ChangeRecord { doc_id: String, deleted: bool }` (`deleted`:
whether the document's winning revision is a deletion).

When a document is written, the entry at its previous sequence is removed
and a new one inserted, so `changes(since: N)` is a range scan over
`(N+1..)`:

```
Seq | doc_id   | deleted
----|----------|--------
  3 | "doc1"   | false      (doc1 was written at seq 1, updated at seq 3)
  4 | "doc2"   | false
  5 | "doc3"   | true       (doc3 was deleted)
```

### LOCAL_TABLE (`"local_docs"`)

**Purpose:** Local documents: not replicated, not in `all_docs` or the
changes feed, no revision tree. Replication checkpoints live here.

**Key:** The id without its `_local/` prefix.

**Value:** The JSON body. A local document written through `bulk_docs` /
`Database::put` with a `_local/` id carries its revision (`"_rev": "0-N"`)
in the body, like the server's `PUT /{db}/_local/{id}`.

rouchdb ≤ 0.4 stored `_local/…` documents written through `bulk_docs` in
`docs` like any other document; the upgrade moves them here (see below).

### ATTACHMENT_TABLE (`"attachments"`)

**Purpose:** Attachment bytes, content-addressed.

**Key:** The digest (`"md5-<base64 of the MD5>"`), as referenced by
`AttachmentRecord::digest`.

**Value:** The raw bytes.

Identical bytes are stored once, whichever documents and revisions reference
them. Bytes stay while any stored revision references them; `compact()`
deletes the rest. (rouchdb ≤ 0.4 keyed bytes by `"{doc_id}\0{name}"`, so
re-attaching a name overwrote the bytes older revisions referenced.)

### META_TABLE (`"rouchdb_meta"`)

**Purpose:** Database metadata.

**Keys:** `"meta"` (the `MetaRecord`) and `"security"` (the security
document, once one is set).

```rust
struct MetaRecord {
    update_seq: u64,    // highest sequence number
    db_uuid: String,    // random, reset by destroy(); part of Adapter::id()
    schema: u32,        // on-disk layout version (currently 2)
    purge_seq: u64,     // number of purge requests applied
    doc_count: u64,     // live documents, maintained on every write
    doc_del_count: u64, // deleted documents
}
```

`info()` and `all_docs().total_rows` read the counts from this record
instead of scanning documents.

`Adapter::id()` is `db_uuid` followed by the MD5 of the file's canonical
path (resolved when the file is opened). A copy of a file holds the same
`db_uuid` but lives at another path, so it is a different database for
replication; reopening a file at the same path, or through a symlink, keeps
its id and so its checkpoints, while moving it costs one rescan per peer. A file whose `schema` is higher than this
version knows is refused unchanged.

### The format guard (`"metadata"`)

rouchdb ≤ 0.4 kept its metadata in a table named `"metadata"` and opens it
as `Table<&str, &[u8]>` in `RedbAdapter::open`. A 0.4 build must never use a
0.5 file: it cannot decode flat document records, would treat those
documents as missing and replace their history on its next write, and cannot
find digest-keyed attachments.

So in a 0.5 file `"metadata"` is a guard table whose value type,
`FormatGuard`, is zero-sized and named
`rouchdb-format-2 (this file requires rouchdb >= 0.5)`. redb refuses to open
a table with a different type, so rouchdb 0.1–0.4 fail in `open` with

```
database error: metadata is of type Table<&str, rouchdb-format-2 (this file requires rouchdb >= 0.5)>
```

before writing anything. (They can only read the type in files of rouchdb 0.5:
since 0.6 the format of the file itself stops them first, with a panic or an
error inside redb 2.) The guard is created in the same transaction that
creates or upgrades the file, `destroy()` keeps it, and its type name must
never change (every 0.5 file stores it). A future incompatible format would
install a different guard type; 0.5 reports that type's name when it cannot
open such a file.

## Serialization Approach

Structured values are JSON. This was chosen over binary formats (bincode,
MessagePack) for:

1. **Debuggability.** JSON values can be inspected with standard tools.
2. **Compatibility.** The serialized format closely mirrors what CouchDB
   stores and returns.
3. **Flexibility.** Document bodies are already `serde_json::Value`, so no
   format conversion is needed.

Document bodies may be nested up to `MAX_NESTING_DEPTH` (1000) levels; they
are decoded with a matching recursion limit.

## Opening and Initialization

`RedbAdapter::open` (and `open_with`) opens or creates the file, then looks
at it in a read transaction:

| The file has | `open` |
|--------------|--------|
| no tables (a new file) | creates, in one write transaction, the seven tables, a fresh `MetaRecord` (`update_seq` 0, new UUID, current `schema`) and the guard |
| the guard | writes nothing (unless a table is missing); a newer `schema` is refused |
| other tables only | refuses the file ("not a rouchdb database") |
| a `"metadata"` table of another type | refuses the file, naming that type |

A file written by rouchdb 0.5 or earlier does not get this far: redb 4 refuses
its format after reading the header. `open` then returns
`RouchError::UpgradeRequired` and changes nothing, unless
`OpenOptions::upgrade` allows the upgrade.

An empty file is treated as a new one. Any other file that is not a redb
database is refused and left as it is.

### Power Loss

While redb creates a file, losing power (killing the process is not enough)
would leave a file that cannot be opened again, although it holds nothing: redb
writes its magic number last, and before that the file is neither empty nor a
database. rouchdb opens every file through a small storage backend
(`durable_file.rs`) that keeps the marker `rouchdb\x1a\n` in that place
meanwhile, so `open` recognizes an unfinished file and creates it again.
`upgrade` and `inspect_upgrade` refuse it.

redb 2, which rouchdb 0.5 used, had the same problem each time a file grew.
redb 4 does not, and the tests that simulate a power cut at every sync check
it.

After creating a file, its directory is synced too where the system allows it.
A finished file is the same as one written by redb alone. All of this relies on
the disk honouring flush requests.

Files stranded by rouchdb 0.5.1 or earlier are not repaired.

### Locking

redb locks the file while it is open, so a second process gets an "already
open" error. rouchdb stays on redb 4 because its lock is also seen by the redb 2
of older rouchdb versions; redb 5 uses another kind of lock, which on Linux they
would not notice.

## Upgrading Files Written by Older Versions

rouchdb 0.5 and earlier used redb 2, whose file format redb 4 cannot read.
`RedbAdapter::upgrade(path, policy)`, `rouchdb migrate <path>` and
`open_with` with `UpgradePolicy::WithBackup` / `InPlaceNoBackup` write a new
file and put it in the place of the old one.

The old file is read with redb 2, which rouchdb keeps only for this. (It is
planned to go in rouchdb 1.0: from then on, upgrade such a file with a 0.x
release first.) redb 2
writes to every file it opens, at least its header, so it gets a view of the
file whose changes stay in memory (`old_file.rs`): **nothing writes to the old
file**, also if it was not closed cleanly. It stays locked during the whole
upgrade.

redb 2.6 has its own in-place conversion (`Database::upgrade`). rouchdb does not
use it, because a power cut during the conversion of a file that was not closed
cleanly could leave one that no version of redb opens.

Pages are cached up to 32 MiB (redb's default is 1 GiB) and records and
attachments are handled one at a time, so memory stays small whatever the file
size.

**1. Analysis (read only).** For a file of rouchdb 0.5 this is only its
metadata: its tables do not change. For one of rouchdb 0.4 or earlier, the
upgrade works out from one read transaction everything it will change, and the
report:

1. Read every entry of the old `"metadata"` table.
2. Compute the digest of every attachment stored under
   `"{doc_id}\0{name}"` (reading one entry at a time).
3. Plan the move of `_local/…` documents from `docs` to `local_docs`: the
   winning revision's body, with `"_rev": "0-N"` (`N` = its generation);
   deleted ones are dropped; their bodies and change entries are removed. A
   collision with an existing local document, or a live document whose id is
   exactly `_local/` (an empty local name 0.5 cannot address), stops the
   upgrade.
4. Plan the lower-casing of upper-case 32-digit hex revision ids in revision
   trees and body keys. A revision stored under several spellings becomes one
   node (the root-to-leaf paths are merged again); of several stored bodies,
   an identical copy is dropped, and when they differ the body of the
   spelling 0.4 ranked first is kept (leaf before inner revision, live leaf
   before deleted, then the greater id in byte order: 0.4's winner order) and
   each other body is listed in `UpgradeReport::case_duplicate_bodies_discarded`.
   Documents whose winning revision differs once ids are lower case are
   counted.
5. Count live and deleted documents, and collect the report's facts
   (attachment references without bytes, old revision bodies, attachment
   bytes only old revisions reference), as the file will be after the
   upgrade.

A record that cannot be decoded stops the upgrade here with an error naming
it; nothing is skipped. So does a table rouchdb did not create.
`RedbAdapter::inspect_upgrade` (`rouchdb migrate --dry-run`) is this step
alone: the file is not modified and no disk space is used.

**2. Backup** (`WithBackup`). The default path is `<file>.rouchdb-0.5.bak`,
`<file>.rouchdb-0.4.bak` for a file of rouchdb 0.4 or earlier, or
`<file>.rouchdb-0.5-pre.bak` for one of an unreleased 0.5 development build. The
file is copied byte for byte into `<backup>.partial`, synced, compared with the
original, renamed to the backup path, and the directory synced. The backup path
must not exist; on any error before the rename the partial copy is removed. If
only the directory sync fails, the backup is complete and the upgrade goes on
with a warning in the report. After a crash, a leftover `<backup>.partial` is
not a backup (delete it); a `<backup>` is complete, as it only gets its name once
verified.

**3. New file.** Every table is copied to `<file>.rouchdb-upgrading`, and the
copy is reopened and compared with the original, entry by entry. For a file of
rouchdb 0.4 or earlier, one more transaction applies the plan: re-key the
attachment bytes, move the `_local/` documents, rewrite the revision trees and
body keys, write the `MetaRecord` (and the security document, if any) to
`rouchdb_meta`, delete the old `"metadata"` table and create the guard. The file
gets the permissions of the old one and, if possible, its owner, and is synced.

**4. Replacement.** The new file is renamed over the old one, and the directory
synced. The rename is atomic, so whatever interrupts the upgrade, the path holds
the old file, unchanged, or the new one, complete. An unfinished new file is
replaced by the next attempt. After an error, the new file and the backup made
for that attempt are removed.

**Disk space.** The new file needs about the size of the old one (up to twice as
much for a file of rouchdb 0.4 or earlier, whose attachments are written twice),
and the backup needs the size of the old file again.

**The first `compact()` after upgrading a 0.4 file** deletes every non-leaf body 0.4
kept (0.4's `compact` did nothing) and the attachment bytes only those bodies
referenced.

## Write Serialization

Every storage operation runs on Tokio's blocking thread pool
(`spawn_blocking`), since redb commits fsync. Writers first take an async
`Mutex`, so waiting writers do not each hold a blocking thread, then run one
redb write transaction:

```
1. Acquire the write lock
2. Begin a redb write transaction
3. Read the MetaRecord (update_seq, counts)
4. For each document:
   a. Read its DocRecord (a decode error aborts the batch)
   b. Plan the edit with rouchdb_core::write (conflicts, revision id,
      attachment inheritance, stemming)
   c. Store new attachment bytes under their digest
   d. Increment update_seq; remove the old CHANGES_TABLE entry
   e. Write the DocRecord, the RevDataRecord and the ChangeRecord; drop the
      bodies of stemmed revisions; adjust the document counts
5. Write the MetaRecord
6. Commit, then notify change subscribers
```

If any step fails, the transaction is not committed and nothing changes.

## Two Write Modes

### `new_edits=true` (Normal Writes)

Used for local application writes:

1. The provided `_rev` is checked against the tree as CouchDB does (a stale
   or unknown revision is a `conflict`).
2. The new revision id comes from `generate_rev_hash`: MD5 over the parent
   revision, the deleted flag, the body and the attachment set.
3. The path `[new, parent]` is merged into the tree and stemmed to the
   revision limit.

### `new_edits=false` (Replication Writes)

Used during replication:

1. No conflict check.
2. The revision id is accepted as sent (in canonical form).
3. With `_revisions`, the whole ancestry is merged
   (`build_path_from_revs`); `_revisions` is not stored.
4. Attachment stubs must refer to bytes already stored (`missing_stub`
   otherwise).

## Transactional Guarantees

- **Atomicity.** A `bulk_docs` call, an attachment write, a purge and a
  compaction are each one redb transaction. An upgrade replaces the file with
  one rename.
- **Durability.** Once `commit()` returns, data is on disk (redb fsyncs).
- **Consistency.** The sequence and counts in the `MetaRecord` always match
  the documents; each document has exactly one change entry.
- **Isolation.** Reads (`begin_read`) see a consistent snapshot and are not
  blocked by writes.

## Compaction, Purge and Destroy

- `compact()` keeps only the bodies of leaf revisions (marking the others
  missing) and deletes attachment bytes no remaining body references.
- `purge()` removes leaf revisions (and ancestors no other leaf needs), their
  bodies and, when the tree becomes empty, the document.
- `destroy()` deletes and recreates every table except the guard, and resets
  the metadata (new UUID, `update_seq` 0, no security document). The file
  stays on disk, and the handle keeps working as a new,
  empty database. Once committed, it sends `ChangeNotice::reset()` to the
  subscribers, so live replications to or from the file start over.

## Key Format Summary

```
docs:          "doc1"                 -> DocRecord JSON (flat; legacy nested readable)
rev_data:      "doc1\03-a1b2c3..."    -> RevDataRecord JSON
changes:       42                     -> ChangeRecord JSON
local_docs:    "replication-id-hash"  -> JSON body
attachments:   "md5-<base64>"         -> raw bytes
rouchdb_meta:  "meta" / "security"    -> MetaRecord JSON / security document
metadata:      "format"               -> FormatGuard (zero bytes; its type is the point)
```
