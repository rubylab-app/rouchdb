# Plugins

RouchDB has a plugin system that lets you hook into the document lifecycle. Plugins can modify documents before they are written, decide which writes are allowed, react to writes after they happen, and perform cleanup when a database is destroyed.

## The Plugin Trait

```rust
use rouchdb::{Plugin, Document, DocResult, DocValidator, Result};
use async_trait::async_trait;
use std::sync::Arc;

#[async_trait]
pub trait Plugin: Send + Sync {
    /// The plugin name (used for identification).
    fn name(&self) -> &str;

    /// Called before documents are written. Can modify or reject documents.
    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        Ok(()) // default: no-op
    }

    /// Called after documents are written with the results.
    async fn after_write(&self, results: &[DocResult]) -> Result<()> {
        Ok(()) // default: no-op
    }

    /// What decides whether a document may be written.
    fn validator(&self) -> Option<Arc<dyn DocValidator>> {
        None // default: every write is allowed
    }

    /// Called when the database is destroyed.
    async fn on_destroy(&self) -> Result<()> {
        Ok(()) // default: no-op
    }
}
```

## Adding Plugins

Use `with_plugin()` to register a plugin on a database:

```rust
use rouchdb::Database;
use std::sync::Arc;

let my_plugin = Arc::new(TimestampPlugin);
let db = Database::memory("mydb").with_plugin(my_plugin);
```

Note: `with_plugin()` consumes `self` and returns a new `Database`, so use the builder pattern.

Multiple plugins can be added. They execute in registration order.

## Example: Automatic Timestamps

```rust
use rouchdb::{Plugin, Document, Result};
use async_trait::async_trait;

struct TimestampPlugin;

#[async_trait]
impl Plugin for TimestampPlugin {
    fn name(&self) -> &str { "timestamp" }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        for doc in docs.iter_mut() {
            if let Some(obj) = doc.data.as_object_mut() {
                obj.insert(
                    "updated_at".into(),
                    serde_json::json!(chrono::Utc::now().to_rfc3339()),
                );
            }
        }
        Ok(())
    }
}
```

## Example: Checking the Shape of Documents

Return an error from `before_write` to reject the entire batch:

```rust
use rouchdb::{Plugin, Document, Result, RouchError};
use async_trait::async_trait;

struct RequireTypeField;

#[async_trait]
impl Plugin for RequireTypeField {
    fn name(&self) -> &str { "require-type" }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        for doc in docs {
            if doc.data.get("type").is_none() && !doc.deleted {
                return Err(RouchError::Forbidden(
                    "All documents must have a 'type' field".into(),
                ));
            }
        }
        Ok(())
    }
}
```

This is enough for a rule that only looks at the new document. For a rule that depends on the stored document or on the user, write a validator.

## Validators

A validator is the counterpart of CouchDB's `validate_doc_update(newDoc, oldDoc, userCtx, secObj)`. RouchDB stores the JavaScript functions of design documents but does not run them; write the rule in Rust instead:

```rust
use rouchdb::{Database, Denial, DocValidator, Plugin, UserContext, Validation};
use std::sync::Arc;

/// A locked document can only be changed by its owner.
struct Lock;

impl DocValidator for Lock {
    fn validate(&self, write: &Validation<'_>) -> Result<(), Denial> {
        let Some(old) = write.old else { return Ok(()) };
        let owner = old.data["owner"].as_str();
        if old.data["locked"] == true && write.user.name.as_deref() != owner {
            return Err(Denial::Forbidden("locked by its owner".into()));
        }
        Ok(())
    }
}

impl Plugin for Lock {
    fn name(&self) -> &str { "lock" }

    fn validator(&self) -> Option<Arc<dyn DocValidator>> {
        Some(Arc::new(Lock))
    }
}

let db = Database::memory("mydb").with_plugin(Arc::new(Lock));
let bob = db.as_user(UserContext::new("bob", ["writer"]));
bob.put("doc1", serde_json::json!({"owner": "bob", "locked": true})).await?;
```

`validate` gets a `Validation`:

| Field | Description |
|-------|-------------|
| `new` | The document that will be stored, after every `before_write`. Its `rev` is the parent revision (`None` for a new document), or its own revision for a replicated write. Attachments come without their data. |
| `old` | The revision it replaces. `None` for a new document, and for one that is re-created after its deletion. For a replicated write, the nearest ancestor whose body is stored. |
| `user` | Who writes; see [Users](#users). |
| `security` | The [security document](../reference/database-api.md) at the time of the write. |
| `replicated` | Whether this is a replicated (`new_edits: false`) write. |

It returns `Denial::Forbidden(reason)` or `Denial::Unauthorized(reason)` to refuse the document. In a `bulk_docs` or a replication the other documents are still written, and the result of the denied one has the error `forbidden` or `unauthorized`. Methods that write one document return `RouchError::Forbidden` or `RouchError::Unauthorized` (which does not carry the reason).

### `before_write` or a Validator?

| | `before_write` | `validator` |
|---|---|---|
| Can change the document | Yes | No |
| Sees the stored document | No. Reading it from the database is not safe: it can change before the write, and so can an earlier document of the same batch | Yes, `old` is the revision that is really replaced |
| Sees the user | No | Yes |
| Can use the database or `await` | Yes | No. It runs inside the write lock or transaction, so it must also be quick |
| A rejection in `bulk_docs` | Fails the whole batch | Only affects that document |
| Adapters | All | Memory and redb |

Use `before_write` to complete or normalize documents, and a validator for anything that protects them.

### What Is Validated

- Every write through a `Database`: single documents, `bulk_docs`, attachments, deletions, and replication into the database. Validators also run for admins.
- Conflicts are found first: `validate` is not called for a write that would fail anyway, nor for a replicated revision that is already stored.
- `_local/` documents are never validated.
- `_design/` documents are not passed to validators. Only a server admin or an admin in the security document can write them.
- A validator that panics denies the document (unless the program is built with `panic = "abort"`).

### Limits

- `Database::adapter()` and the free `replicate` functions are low-level access and are not validated.
- `purge` is not validated, as in CouchDB.
- A replicated write can omit its history, and then has no `old` document, as in CouchDB. Do not take a missing `old` as proof that the id is new.
- A replicated revision that is not a leaf is stored by RouchDB, while CouchDB ignores it. Since it is stored, it is validated.
- The replication does not try a denied document again, also if the rules change later, unless it starts from zero.
- A remote database (`Database::http`) and custom adapters without [`Adapter::write`](../reference/adapter-trait.md#validated-writes) cannot validate: with a validator, their writes return an error.

### Users

`db.as_user(user)` returns a cheap handle to the same database whose writes are made by that user. Without it, the user is the server admin (`UserContext::server_admin()`). It decides what validators see and who may write design documents, and nothing else: any handle can read the whole database, change the security document, purge, compact and destroy.

An application that embeds the `rouchdb-server` router can supply the user of each request, by adding a layer that inserts a `UserContext` in the request extensions. The server then applies that user's rights to the writes and to its administrative routes: creating, deleting and purging the database need a server admin; compaction and `PUT /{db}/_security` need a server or database admin. It does not restrict reads to the `members` of the security document.

## Plugin Hooks

| Hook | When | Can Modify? | Can Reject? |
|------|------|-------------|-------------|
| `before_write` | Before `bulk_docs` writes | Yes (mutable `&mut Vec<Document>`) | Yes (return `Err`) |
| `validator` | For each document, just before it is stored | No | Yes, per document |
| `after_write` | After successful writes | No (read-only `&[DocResult]`) | Yes (return `Err`) |
| `on_destroy` | When `db.destroy()` is called | N/A | Yes (return `Err`) |

Plugins are called for all write paths: `put()`, `update()`, `remove()`, `post()`, `bulk_docs()`,
`put_attachment()`, `remove_attachment()` and documents replicated into the database.
For attachment writes and replicated documents (also those of `bulk_docs` with
`new_edits: false`) `before_write` sees the revision being written (for an attachment write,
the parent's body with the attachment added or removed) and can reject it, but its changes are
not stored. A replicated document that it rejects does not affect the others.
