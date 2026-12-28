# Replication

Replication is what makes RouchDB a local-first database. It implements the CouchDB replication protocol, allowing bidirectional sync between any two databases -- local to local, local to remote CouchDB, or even remote to remote.

## Quick Start

```rust
use rouchdb::Database;
use serde_json::json;

let local = Database::open("data/myapp.redb", "myapp")?;
let remote = Database::http("http://localhost:5984/myapp");

// Push local changes to CouchDB
local.replicate_to(&remote).await?;

// Pull remote changes to local
local.replicate_from(&remote).await?;

// Or do both directions at once
let (push_result, pull_result) = local.sync(&remote).await?;
```

## Setting Up CouchDB with Docker

A minimal `docker-compose.yml` for local development:

```yaml
version: "3"
services:
  couchdb:
    image: couchdb:3
    ports:
      - "5984:5984"
    environment:
      COUCHDB_USER: admin
      COUCHDB_PASSWORD: password
    volumes:
      - couchdata:/opt/couchdb/data

volumes:
  couchdata:
```

Start it and create a database:

```bash
docker compose up -d

# Create the database
curl -X PUT http://admin:password@localhost:5984/myapp
```

Then connect from RouchDB:

```rust
let remote = Database::http("http://admin:password@localhost:5984/myapp");
```

## Replication Methods

### replicate_to

Push documents from this database to a target.

```rust
let result = local.replicate_to(&remote).await?;
println!("Pushed {} docs", result.docs_written);
```

### replicate_from

Pull documents from a source into this database.

```rust
let result = local.replicate_from(&remote).await?;
println!("Pulled {} docs", result.docs_written);
```

### sync

Bidirectional sync: pushes first, then pulls. Returns both results as a tuple.

```rust
let (push, pull) = local.sync(&remote).await?;

println!("Push: {} written, Pull: {} written",
    push.docs_written, pull.docs_written);
```

### replicate_to_with_opts

Push with custom replication options.

```rust
use rouchdb::ReplicationOptions;

let result = local.replicate_to_with_opts(&remote, ReplicationOptions {
    batch_size: 50,
    ..Default::default()
}).await?;
```

## ReplicationOptions

```rust
use rouchdb::ReplicationOptions;

let opts = ReplicationOptions {
    batch_size: 100,                                   // documents per batch (default: 100)
    batches_limit: 10,                                 // max batches to buffer (default: 10)
    filter: None,                                      // optional filter (default: None)
    live: false,                                       // continuous mode (default: false)
    retry: false,                                      // auto-retry on failure (default: false)
    poll_interval: std::time::Duration::from_millis(500), // live mode poll interval
    back_off_function: None,                           // custom backoff for retries
    ..Default::default()
};
```

| Field | Default | Description |
|-------|---------|-------------|
| `batch_size` | 100 | Number of documents to process in each replication batch. Smaller values mean more frequent checkpoints. `0` means the default. |
| `batches_limit` | 10 | Maximum number of batches to buffer. Controls memory usage for large replications. |
| `filter` | `None` | Optional `ReplicationFilter` for selective replication. See [Filtered Replication](#filtered-replication). |
| `since` | `None` | Override the starting sequence instead of reading from checkpoint. Useful for replaying changes from a known point. |
| `checkpoint` | `true` | Set to `false` to disable checkpoint saving. Each replication will start from the beginning (or `since`). |
| `live` | `false` | Enable continuous replication that keeps running and picks up new changes. |
| `retry` | `false` | Automatically retry on network or transient errors (live mode). |
| `poll_interval` | 500ms | How frequently to read the changes of a source that can neither announce them (memory, redb) nor wait for them (CouchDB, with [long polls](#waiting-for-changes)), and to check the identity of a target that cannot announce a reset. Zero means the default, and `Duration::MAX` never polls. |
| `back_off_function` | `None` | Custom backoff function for retries. Receives retry count, returns delay. |

## Filtered Replication

You can replicate a subset of documents using `ReplicationFilter`. Three filter types are available:

### Filter by Document IDs

Replicate only specific documents by their IDs. This is the most efficient filter -- it pushes the filtering down to the changes feed.

```rust
use rouchdb::{ReplicationOptions, ReplicationFilter};

let result = local.replicate_to_with_opts(&remote, ReplicationOptions {
    filter: Some(ReplicationFilter::DocIds(vec![
        "user:alice".into(),
        "user:bob".into(),
    ])),
    ..Default::default()
}).await?;
```

### Filter by Mango Selector

Replicate documents matching a Mango query selector. The selector is evaluated against each document's data after fetching.

```rust
use rouchdb::{ReplicationOptions, ReplicationFilter};

let result = local.replicate_to_with_opts(&remote, ReplicationOptions {
    filter: Some(ReplicationFilter::Selector(serde_json::json!({
        "type": "invoice",
        "status": "pending"
    }))),
    ..Default::default()
}).await?;
```

### Filter by Custom Closure

Pass a Rust closure that receives each `ChangeEvent` and returns `true` to replicate or `false` to skip.

```rust
use rouchdb::{ReplicationOptions, ReplicationFilter};

let result = local.replicate_to_with_opts(&remote, ReplicationOptions {
    filter: Some(ReplicationFilter::Custom(std::sync::Arc::new(|change| {
        change.id.starts_with("public:")
    }))),
    ..Default::default()
}).await?;
```

**Note:** Checkpoints advance past all processed changes regardless of filtering. This means re-running filtered replication won't re-evaluate previously seen changes.

## How the Replication Protocol Works

RouchDB implements the standard CouchDB replication protocol. Each replication run follows these steps:

1. **Read checkpoint** -- Load the last successfully replicated sequence from the local document store. This allows replication to resume where it left off.

2. **Fetch changes** -- Query the source's changes feed starting from the checkpoint sequence, limited to `batch_size` changes per request.

3. **Compute revs_diff** -- Send the changed document IDs and their revisions to the target. The target responds with which revisions it is missing, avoiding redundant transfers.

4. **Fetch missing documents** -- Use `bulk_get` to retrieve only the documents and revisions the target does not have.

5. **Write to target** -- Write the missing documents to the target using `bulk_docs` with `new_edits: false` (replication mode), which preserves the original revision IDs and merges them into the target's revision trees.

6. **Save checkpoint** -- Persist the last replicated sequence so the next run can start from where this one ended.

Steps 2-6 repeat in a loop until no more changes remain.

## ReplicationResult

Every replication call returns a `ReplicationResult`:

```rust
use rouchdb::ReplicationResult;

let result = local.replicate_to(&remote).await?;

if result.ok {
    println!("Replication succeeded");
} else {
    println!("Replication had errors:");
    for err in &result.errors {
        println!("  - {}", err);
    }
}

println!("Documents read:    {}", result.docs_read);
println!("Documents written: {}", result.docs_written);
println!("Last sequence:     {}", result.last_seq);
```

| Field | Type | Description |
|-------|------|-------------|
| `ok` | `bool` | `true` if no errors occurred. |
| `docs_read` | `u64` | Number of change events read from the source. |
| `docs_written` | `u64` | Number of documents written to the target. |
| `doc_write_failures` | `u64` | Number of documents the target did not store, including those it denied. |
| `errors` | `Vec<String>` | Descriptions of any errors during replication. |
| `last_seq` | `Seq` | The source sequence up to which replication completed. |
| `warnings` | `Vec<String>` | Conditions that did not stop the replication (such as both databases reporting the same identity, which disables checkpoints). They do not affect `ok`. |

Note that `docs_read` may be greater than `docs_written` when the target already has some of the documents (incremental replication).

## Incremental Replication

Replication is incremental by default. Checkpoints are stored as local documents (prefixed with `_local/`) that are not themselves replicated. After an initial full sync, subsequent calls only transfer new changes:

```rust
// First run: syncs everything
let r1 = local.replicate_to(&remote).await?;
println!("Initial: {} docs written", r1.docs_written); // e.g. 500

// Add some new documents
local.put("new_doc", json!({"data": "hello"})).await?;

// Second run: only syncs the delta
let r2 = local.replicate_to(&remote).await?;
println!("Incremental: {} docs written", r2.docs_written); // 1
```

Checkpoints are keyed on both databases' identities (`Adapter::id()`), not their names. A redb file's identity includes its path: a copy of the file is a different database (syncing a file with its copy works both ways), and a file that is moved or copied is rescanned once with each peer. Two databases that report the same identity (a custom adapter that keeps the default `id()`, the database name) are replicated without checkpoints, and `ReplicationResult::warnings` says so.

## Replication Events

Use `replicate_to_with_events()` to receive progress events during replication:

```rust
use rouchdb::ReplicationEvent;

let (result, mut rx) = local.replicate_to_with_events(
    &remote,
    ReplicationOptions::default(),
).await?;

// Drain events after replication completes
while let Ok(event) = rx.try_recv() {
    match event {
        ReplicationEvent::Active => println!("Replication started"),
        ReplicationEvent::Change { docs_read, docs_written, .. } => {
            println!("Progress: {} read, {} written", docs_read, docs_written);
        }
        ReplicationEvent::Denied { id, error, reason, .. } => {
            println!("{} rejected ({}): {:?}", id, error, reason);
        }
        ReplicationEvent::Complete(result) => {
            println!("Done: {} written", result.docs_written);
        }
        ReplicationEvent::Error(msg) => println!("Error: {}", msg),
        ReplicationEvent::Paused => println!("Waiting for changes..."),
        // `ReplicationEvent` is `#[non_exhaustive]`: new events may be added.
        _ => {}
    }
}
```

### Event Variants

| Variant | Description |
|---------|-------------|
| `Active` | The replication started or, in live mode, found changes after a pause or an error. |
| `Change { docs_read, docs_written, doc_write_failures, last_seq }` | A batch was written. The counters are totals since the replication started (a batch that is retried after a write failure counts again). `last_seq` is the end of the batch, or of the previous one if this one had a failure that stops the pass; it does not prove that the checkpoint was stored. |
| `Denied { id, error, reason }` | The target rejected a document for good: `error` is `forbidden` or `unauthorized`, for example from a `validate_doc_update` or a plugin. The replication goes on; the rejection is also in `ReplicationResult::errors`. |
| `CaughtUp { last_seq }` | Live mode: every change of the source up to `last_seq` was processed. Sent before `Paused`. |
| `Paused` | Live mode: waiting for more changes. Sent once per catch-up; idle polls send nothing. |
| `Complete(ReplicationResult)` | The replication ended. Sent once, at the end, also in live mode. |
| `Error(String)` | A failure stopped the pass. A live replication with `retry` tries again; without it, a `Complete` with `ok: false` follows. |
| `Warning(String)` | A condition that did not stop the replication, also listed in `ReplicationResult::warnings` (sent once per live session). |

`ReplicationEvent` is `#[non_exhaustive]` (a `match` needs a `_` arm) and so are its variants with fields (match them as `Change { docs_read, .. }`), so that events and fields can be added without a breaking release. See [API Stability](../reference/api-stability.md).

## Live (Continuous) Replication

Live replication keeps running in the background, replicating new changes as they happen: a local source (memory, redb) announces each committed change, a remote one is asked to [wait for the next one](#waiting-for-changes). This is the equivalent of PouchDB's `{ live: true }` option.

If a **local** database (memory, redb) at either end is destroyed (and maybe reused) while the replication runs, the replication notices it and starts over, copying every document of the source again, even when the source is idle. This automatic recovery does **not** cover a **remote** database: see [Re-creating a remote database](#re-creating-a-remote-database).

```rust
use rouchdb::{ReplicationOptions, ReplicationEvent};

let (mut rx, handle) = local.replicate_to_live(&remote, ReplicationOptions {
    live: true,
    poll_interval: std::time::Duration::from_millis(500),
    retry: true,
    ..Default::default()
});

// Process events in a loop
tokio::spawn(async move {
    while let Some(event) = rx.recv().await {
        match event {
            ReplicationEvent::Change { docs_written, .. } => {
                println!("{} docs written so far", docs_written);
            }
            ReplicationEvent::CaughtUp { last_seq, .. } => {
                println!("Up to date at {}, waiting for new changes...", last_seq);
            }
            ReplicationEvent::Complete(r) => {
                println!("Stopped: {} docs written in total", r.docs_written);
            }
            ReplicationEvent::Error(msg) => {
                eprintln!("Replication error: {}", msg);
            }
            _ => {}
        }
    }
});

// ... later, when you want to stop:
handle.cancel();
```

### Waiting for Changes

While there is nothing to copy from a remote CouchDB, the replication keeps one request open (`_changes?feed=longpoll`), which CouchDB answers as soon as there is a change. It is sent again every 25 seconds, or half of `HttpAdapterOptions::read_timeout` if that is less, so an idle replication sends a few requests per minute whatever its `poll_interval`. One second into each of them the changes are also read once: CouchDB can miss a write made at the moment a request starts, and would only report it with the next write or after the 25 seconds.

If those requests fail, for example because a proxy does not allow them, the replication reads the changes every `poll_interval` instead and tries again after some minutes. To always do that, turn them off:

```rust
let remote = Database::from_adapter(Arc::new(HttpAdapter::with_options(
    "http://localhost:5984/mydb",
    HttpAdapterOptions { longpoll: false, ..Default::default() },
)));
```

A client of your own (`HttpAdapter::with_client`) needs a read timeout of more than 25 seconds, or none, for these requests.

### ReplicationHandle

The `ReplicationHandle` returned by `replicate_to_live()` controls the background replication:

- **`handle.cancel()`** -- Stops the replication at once, even in the middle of a request.
- **Dropping the handle** also cancels the replication (via `Drop` implementation).

What a cancel leaves behind:

- The batch in flight is abandoned. The checkpoint is written after the documents of each batch, so a new replication resumes from the last finished batch and loses nothing.
- The last event is always one `Complete`. Its counters are totals of the whole replication, up to the last finished batch, while `ok`, `errors` and `last_seq` describe the latest pass; the target may also hold documents of the abandoned batch. If the replication was retrying after an error, `ok` is `false` and `errors` has it.
- A write that a **redb** target had already started still commits, maybe shortly after `Complete`, and the file stays open until then.

**Drain the event receiver, or drop it.** The channel holds 64 events: while it is full, the replication pauses until you read some. A dropped receiver does not stop the replication, it only discards the events.

### Retry and Backoff

When `retry: true` is set, live replication will automatically retry after transient errors. You can customize the backoff strategy:

```rust
let (rx, handle) = local.replicate_to_live(&remote, ReplicationOptions {
    live: true,
    retry: true,
    back_off_function: Some(Box::new(|retry_count| {
        // Exponential backoff: 1s, 2s, 4s, 8s, max 30s
        let delay = std::cmp::min(1000 * 2u64.pow(retry_count), 30_000);
        std::time::Duration::from_millis(delay)
    })),
    ..Default::default()
});
```

### Re-creating a remote database

The HTTP adapter identifies a remote database by the server's uuid and the database name. A remote database that is deleted and re-created under the same name therefore looks like the same database: a running live replication keeps its position, and a new replication resumes from the existing checkpoints. Neither copies the documents the re-created database lost, and simply retrying does not help.

(`rouchdb-server` derives its uuid from the served database's identity, which `DELETE /{db}` renews, so a replication set up with a new `Database::http` after the database is re-created there starts over by itself. A running replication, or a `Database::http` that already replicated before the re-creation (it keeps the uuid it read), still needs the steps below.)

When you delete and re-create a remote database that takes part in a replication:

1. Cancel every live replication to or from it (`handle.cancel()`).
2. Re-create the database.
3. Copy everything again with a one-shot replication that ignores the checkpoints:

   ```rust
   use rouchdb::{ReplicationOptions, Seq};

   local.replicate_to_with_opts(&remote, ReplicationOptions {
       since: Some(Seq::zero()),
       checkpoint: false,
       ..Default::default()
   }).await?;
   ```

4. Start the live replication again.

Destroying a **local** database (memory, redb) needs none of this: it gets a new identity, and replications from or to it start over on their own.

## Complete Example: Local-to-CouchDB Sync

```rust
use rouchdb::{Database, ReplicationOptions};
use serde_json::json;

#[tokio::main]
async fn main() -> rouchdb::Result<()> {
    // Open persistent local database
    let local = Database::open("data/todos.redb", "todos")?;

    // Connect to CouchDB
    let remote = Database::http("http://admin:password@localhost:5984/todos");

    // Create some local documents
    local.put("todo:1", json!({
        "title": "Buy groceries",
        "done": false
    })).await?;

    local.put("todo:2", json!({
        "title": "Write documentation",
        "done": true
    })).await?;

    // Push to CouchDB with custom batch size
    let push = local.replicate_to_with_opts(&remote, ReplicationOptions {
        batch_size: 50,
        ..Default::default()
    }).await?;

    println!("Push complete: {} docs written", push.docs_written);

    // Pull any changes others made on CouchDB
    let pull = local.replicate_from(&remote).await?;
    println!("Pull complete: {} docs written", pull.docs_written);

    // Check local state
    let info = local.info().await?;
    println!("Local database: {} docs, seq {}",
        info.doc_count, info.update_seq);

    Ok(())
}
```

## Local-to-Local Replication

Replication works between any two adapters, not just local and remote. This is useful for backup, migration, or testing:

```rust
let db_a = Database::memory("a");
let db_b = Database::memory("b");

db_a.put("doc1", json!({"from": "a"})).await?;
db_b.put("doc2", json!({"from": "b"})).await?;

// Sync both directions
let (push, pull) = db_a.sync(&db_b).await?;

// Both databases now have both documents
assert_eq!(db_a.info().await?.doc_count, 2);
assert_eq!(db_b.info().await?.doc_count, 2);
```
