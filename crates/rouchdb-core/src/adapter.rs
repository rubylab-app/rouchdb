use std::collections::HashMap;

use async_trait::async_trait;

use crate::document::*;
use crate::error::{Result, RouchError};
use crate::validate::WriteContext;

/// A change an adapter committed, announced to the subscribers of
/// [`Adapter::subscribe`]: one notice per changed document, sent after the
/// write is visible to readers, or a [reset](ChangeNotice::reset) notice
/// after [`destroy`](Adapter::destroy).
///
/// `#[non_exhaustive]`: build it with [`ChangeNotice::new`] or
/// [`ChangeNotice::reset`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeNotice {
    /// The sequence of the change (`0` for a reset notice).
    pub seq: Seq,
    /// The id of the changed document (empty for a reset notice).
    pub doc_id: String,
    /// Whether the database was destroyed (and possibly reused) rather than
    /// a document changed: its sequences start over and it has a new
    /// [`id`](Adapter::id), so a reader following its changes feed must
    /// start over from the beginning instead of resuming from the last
    /// sequence it processed.
    pub reset: bool,
}

/// What [`Adapter::wait_for_changes`] found.
///
/// `#[non_exhaustive]`: treat an unknown value as
/// [`Unsupported`](ChangesWait::Unsupported).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangesWait {
    /// The feed has something after `since`.
    Changed,
    /// Nothing new before the wait ended.
    TimedOut,
    /// This adapter, or the server behind it, does not wait: poll it.
    Unsupported,
}

/// A document write, for [`Adapter::write`].
///
/// `#[non_exhaustive]`: answer an operation you do not know with an error.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WriteOp {
    /// [`Adapter::bulk_docs`].
    BulkDocs {
        docs: Vec<Document>,
        opts: BulkDocsOptions,
    },
    /// [`Adapter::put_attachment`].
    PutAttachment {
        doc_id: String,
        att_id: String,
        rev: String,
        data: Vec<u8>,
        content_type: String,
    },
    /// [`Adapter::remove_attachment`].
    RemoveAttachment {
        doc_id: String,
        att_id: String,
        rev: String,
    },
}

impl ChangeNotice {
    /// Document `doc_id` changed at `seq`.
    pub fn new(seq: impl Into<Seq>, doc_id: impl Into<String>) -> Self {
        Self {
            seq: seq.into(),
            doc_id: doc_id.into(),
            reset: false,
        }
    }

    /// The database was destroyed: its sequences start over (see
    /// [`reset`](ChangeNotice::reset)).
    pub fn reset() -> Self {
        Self {
            seq: Seq::default(),
            doc_id: String::new(),
            reset: true,
        }
    }
}

/// The trait all storage adapters must implement.
///
/// This mirrors PouchDB's internal adapter interface (underscore-prefixed
/// methods in JavaScript). Each method corresponds to a CouchDB API endpoint.
///
/// Adapters are responsible for:
/// - Storing and retrieving documents with full revision tree support
/// - Tracking sequence numbers for the changes feed
/// - Managing local (non-replicated) documents for checkpoints
/// - Attachment storage and retrieval
#[async_trait]
pub trait Adapter: Send + Sync {
    /// Get database information: name, document count, update sequence.
    async fn info(&self) -> Result<DbInfo>;

    /// A stable identifier for this database, used to derive replication
    /// ids so that replications with different peers never share a
    /// checkpoint.
    ///
    /// It must tell apart two databases that share a name, and should
    /// change when [`destroy`](Adapter::destroy) empties the database: a
    /// live replication compares it on every pass and starts over from the
    /// peer's checkpoint when it changes, since the sequences of a
    /// destroyed database start over too. The local adapters use a uuid of
    /// their own that `destroy` renews: per instance in memory; for redb,
    /// the uuid persisted in the file combined with the file's canonical
    /// path, so a copy of a file (which holds the same uuid) is a different
    /// database, and a file that is copied or moved is replicated with a
    /// full rescan once instead of resuming its old checkpoints. The HTTP
    /// adapter uses the server's uuid plus the database name.
    ///
    /// Replication never uses checkpoints between two peers that report the
    /// same id: it could not tell their checkpoints apart, so it scans the
    /// whole changes feed every time and reports a warning
    /// (`ReplicationResult::warnings` in `rouchdb-replication`).
    ///
    /// The Mango indexes of a `rouchdb::Database`, and `rouchdb-views`, rely
    /// on the id changing in `destroy` too: an index built from a database
    /// that was destroyed through another handle is recognized by it.
    ///
    /// Defaults to the database name, which meets neither requirement:
    /// override it.
    async fn id(&self) -> Result<String> {
        Ok(self.info().await?.db_name)
    }

    /// Retrieve a single document by ID.
    ///
    /// Supports fetching specific revisions, open revisions (all leaves),
    /// and including conflict information.
    async fn get(&self, id: &str, opts: GetOptions) -> Result<crate::document::Document>;

    /// Write multiple documents atomically.
    ///
    /// When `opts.new_edits` is `true` (default), the adapter generates new
    /// revision IDs and checks for conflicts.
    ///
    /// When `opts.new_edits` is `false` (replication mode), the adapter
    /// accepts revision IDs as-is and merges them into the existing revision
    /// tree without conflict checks.
    async fn bulk_docs(
        &self,
        docs: Vec<crate::document::Document>,
        opts: BulkDocsOptions,
    ) -> Result<Vec<DocResult>>;

    /// Write documents on behalf of a user, if the validators of `ctx`
    /// accept them.
    ///
    /// The results are those of the method that `op` names (one for an
    /// attachment). A document of a `BulkDocs` that is denied has the error
    /// `forbidden` or `unauthorized` and does not affect the others; a
    /// denied attachment write is an error.
    ///
    /// The default can only do what needs no check
    /// ([`WriteContext::is_trusted`]): it calls that method, and refuses
    /// anything else with a `BadRequest` instead of writing it unchecked.
    /// To support it, call
    /// [`WriteGuard::check`](crate::validate::WriteGuard::check) on each
    /// planned write, in the same lock or transaction that stores it. An
    /// adapter for a remote database cannot do that and should keep the
    /// default: the server does its own validation.
    async fn write(&self, op: WriteOp, ctx: &WriteContext) -> Result<Vec<DocResult>> {
        if !ctx.is_trusted() {
            return Err(RouchError::BadRequest(
                "this adapter cannot validate writes".into(),
            ));
        }
        match op {
            WriteOp::BulkDocs { docs, opts } => self.bulk_docs(docs, opts).await,
            WriteOp::PutAttachment {
                doc_id,
                att_id,
                rev,
                data,
                content_type,
            } => self
                .put_attachment(&doc_id, &att_id, &rev, data, &content_type)
                .await
                .map(|result| vec![result]),
            WriteOp::RemoveAttachment {
                doc_id,
                att_id,
                rev,
            } => self
                .remove_attachment(&doc_id, &att_id, &rev)
                .await
                .map(|result| vec![result]),
        }
    }

    /// Query all documents, optionally filtered by key range.
    async fn all_docs(&self, opts: AllDocsOptions) -> Result<AllDocsResponse>;

    /// Get changes since a given sequence number.
    async fn changes(&self, opts: ChangesOptions) -> Result<ChangesResponse>;

    /// Compare sets of document revisions to find which ones the adapter
    /// is missing. Used during replication to avoid transferring data the
    /// target already has.
    async fn revs_diff(&self, revs: HashMap<String, Vec<String>>) -> Result<RevsDiffResponse>;

    /// Fetch multiple documents by ID and revision in a single request.
    /// Used during replication to efficiently retrieve missing documents.
    async fn bulk_get(&self, docs: Vec<BulkGetItem>) -> Result<BulkGetResponse>;

    /// Store an attachment on a document.
    async fn put_attachment(
        &self,
        doc_id: &str,
        att_id: &str,
        rev: &str,
        data: Vec<u8>,
        content_type: &str,
    ) -> Result<DocResult>;

    /// Retrieve raw attachment data.
    async fn get_attachment(
        &self,
        doc_id: &str,
        att_id: &str,
        opts: GetAttachmentOptions,
    ) -> Result<Vec<u8>>;

    /// Remove an attachment from a document.
    ///
    /// Creates a new revision of the document with the attachment removed.
    async fn remove_attachment(&self, doc_id: &str, att_id: &str, rev: &str) -> Result<DocResult>;

    /// Retrieve a local document (not replicated, used for checkpoints).
    async fn get_local(&self, id: &str) -> Result<serde_json::Value>;

    /// Write a local document (not replicated, used for checkpoints).
    async fn put_local(&self, id: &str, doc: serde_json::Value) -> Result<()>;

    /// Remove a local document.
    async fn remove_local(&self, id: &str) -> Result<()>;

    /// Compact the database: remove old revisions, clean up unreferenced
    /// attachment data.
    async fn compact(&self) -> Result<()>;

    /// Destroy the database and all its data, local documents (replication
    /// checkpoints) and the security document included.
    ///
    /// The adapter stays usable afterwards and behaves as a new, empty
    /// database (a remote one is re-created on its next use). A local
    /// database also gets a new [`id`](Adapter::id), so replications with it
    /// start over instead of resuming from the old database's checkpoints.
    /// A remote (HTTP) database keeps its id when it is re-created, so
    /// replications with it must be restarted from scratch by the caller
    /// (`since: Some(Seq::zero())`, `checkpoint: false`). Live changes
    /// streams do not start over either: create a new one from
    /// `Seq::zero()` after destroying the database.
    async fn destroy(&self) -> Result<()>;

    /// Subscribe to the changes this adapter commits, if it can announce
    /// them; `None` (the default) means it cannot, and live changes feeds
    /// and live replication poll it instead.
    ///
    /// Subscribe *before* reading the changes feed: every change committed
    /// after the call is announced. Notices are hints to read the feed
    /// again, not a replacement for it: a receiver that falls behind gets
    /// [`RecvError::Lagged`](tokio::sync::broadcast::error::RecvError) and
    /// must re-read from the last sequence it processed. Writes of local
    /// (`_local/`) documents are not announced.
    ///
    /// An adapter that announces its changes must also announce
    /// [`destroy`](Adapter::destroy), with a [`ChangeNotice::reset`] sent
    /// once the database is empty and has its new id: a live replication
    /// listens for it on both peers (to notice a target that is destroyed
    /// and reused while the source is idle) and starts over. Peers that
    /// return `None` are checked by comparing their `id` every
    /// `poll_interval` instead.
    fn subscribe(&self) -> Option<tokio::sync::broadcast::Receiver<ChangeNotice>> {
        None
    }

    /// Wait until the changes feed has something after `opts.since`, if this
    /// adapter can; [`ChangesWait::Unsupported`] (the default) means it
    /// cannot, and live replication reads its feed every `poll_interval`
    /// instead. Only used for a source without
    /// [`subscribe`](Adapter::subscribe).
    ///
    /// Only `since`, `doc_ids` and `selector` of `opts` count. Like a
    /// [`ChangeNotice`], the answer is a hint to read the feed again, so it
    /// may be [`Changed`](ChangesWait::Changed) for a change that the
    /// filter excludes. A wait has to end by itself after a while, with
    /// [`TimedOut`](ChangesWait::TimedOut), and dropping the future has to
    /// stop it.
    async fn wait_for_changes(&self, _opts: ChangesOptions) -> Result<ChangesWait> {
        Ok(ChangesWait::Unsupported)
    }

    /// Close the database, releasing any held resources.
    /// Default implementation is a no-op.
    async fn close(&self) -> Result<()> {
        Ok(())
    }

    /// Purge (permanently remove) document revisions.
    async fn purge(
        &self,
        _req: HashMap<String, Vec<String>>,
    ) -> Result<crate::document::PurgeResponse> {
        Err(RouchError::BadRequest("purge not supported".into()))
    }

    /// Get the security document for this database.
    ///
    /// The default returns an empty document (no admins or members), which
    /// is what an adapter without security support effectively enforces.
    async fn get_security(&self) -> Result<crate::document::SecurityDocument> {
        Ok(crate::document::SecurityDocument::default())
    }

    /// Set the security document for this database.
    ///
    /// The default returns an error: an adapter that cannot store the
    /// document must not report success and silently drop it.
    async fn put_security(&self, _doc: crate::document::SecurityDocument) -> Result<()> {
        Err(RouchError::BadRequest("put_security not supported".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An adapter that only implements the required methods.
    struct Minimal;

    #[async_trait]
    impl Adapter for Minimal {
        async fn info(&self) -> Result<DbInfo> {
            unimplemented!()
        }
        async fn get(&self, _: &str, _: GetOptions) -> Result<Document> {
            unimplemented!()
        }
        async fn bulk_docs(&self, _: Vec<Document>, _: BulkDocsOptions) -> Result<Vec<DocResult>> {
            unimplemented!()
        }
        async fn all_docs(&self, _: AllDocsOptions) -> Result<AllDocsResponse> {
            unimplemented!()
        }
        async fn changes(&self, _: ChangesOptions) -> Result<ChangesResponse> {
            unimplemented!()
        }
        async fn revs_diff(&self, _: HashMap<String, Vec<String>>) -> Result<RevsDiffResponse> {
            unimplemented!()
        }
        async fn bulk_get(&self, _: Vec<BulkGetItem>) -> Result<BulkGetResponse> {
            unimplemented!()
        }
        async fn put_attachment(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Vec<u8>,
            _: &str,
        ) -> Result<DocResult> {
            unimplemented!()
        }
        async fn get_attachment(
            &self,
            _: &str,
            _: &str,
            _: GetAttachmentOptions,
        ) -> Result<Vec<u8>> {
            unimplemented!()
        }
        async fn remove_attachment(&self, _: &str, _: &str, _: &str) -> Result<DocResult> {
            unimplemented!()
        }
        async fn get_local(&self, _: &str) -> Result<serde_json::Value> {
            unimplemented!()
        }
        async fn put_local(&self, _: &str, _: serde_json::Value) -> Result<()> {
            unimplemented!()
        }
        async fn remove_local(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn compact(&self) -> Result<()> {
            unimplemented!()
        }
        async fn destroy(&self) -> Result<()> {
            unimplemented!()
        }
    }

    #[test]
    fn default_adapter_has_no_change_notifications() {
        // Implementors that do not announce changes keep compiling and are
        // polled by live feeds.
        assert!(Minimal.subscribe().is_none());
    }

    #[tokio::test]
    async fn default_put_security_is_not_a_silent_success() {
        // An adapter that cannot store a security document must say so
        // instead of reporting success and dropping it.
        let res = Minimal.put_security(SecurityDocument::default()).await;
        assert!(matches!(res, Err(RouchError::BadRequest(_))), "{:?}", res);
        assert!(Minimal.purge(HashMap::new()).await.is_err());
    }

    /// Only answers writes, with the name of the method called.
    struct Writes;

    fn called(method: &str) -> DocResult {
        DocResult::ok(method, "1-a")
    }

    #[async_trait]
    impl Adapter for Writes {
        async fn info(&self) -> Result<DbInfo> {
            unimplemented!()
        }
        async fn get(&self, _: &str, _: GetOptions) -> Result<Document> {
            unimplemented!()
        }
        async fn bulk_docs(
            &self,
            docs: Vec<Document>,
            opts: BulkDocsOptions,
        ) -> Result<Vec<DocResult>> {
            let call = format!("bulk_docs {} {}", docs.len(), opts.new_edits);
            Ok(vec![called(&call)])
        }
        async fn all_docs(&self, _: AllDocsOptions) -> Result<AllDocsResponse> {
            unimplemented!()
        }
        async fn changes(&self, _: ChangesOptions) -> Result<ChangesResponse> {
            unimplemented!()
        }
        async fn revs_diff(&self, _: HashMap<String, Vec<String>>) -> Result<RevsDiffResponse> {
            unimplemented!()
        }
        async fn bulk_get(&self, _: Vec<BulkGetItem>) -> Result<BulkGetResponse> {
            unimplemented!()
        }
        async fn put_attachment(
            &self,
            doc: &str,
            att: &str,
            rev: &str,
            data: Vec<u8>,
            content_type: &str,
        ) -> Result<DocResult> {
            Ok(called(&format!(
                "put {doc} {att} {rev} {data:?} {content_type}"
            )))
        }
        async fn get_attachment(
            &self,
            _: &str,
            _: &str,
            _: GetAttachmentOptions,
        ) -> Result<Vec<u8>> {
            unimplemented!()
        }
        async fn remove_attachment(&self, doc: &str, att: &str, rev: &str) -> Result<DocResult> {
            Ok(called(&format!("remove {doc} {att} {rev}")))
        }
        async fn get_local(&self, _: &str) -> Result<serde_json::Value> {
            unimplemented!()
        }
        async fn put_local(&self, _: &str, _: serde_json::Value) -> Result<()> {
            unimplemented!()
        }
        async fn remove_local(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn compact(&self) -> Result<()> {
            unimplemented!()
        }
        async fn destroy(&self) -> Result<()> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn default_write_dispatches_trusted_writes_and_refuses_the_others() {
        use crate::validate::UserContext;

        let ids = ["doc_id", "att_id", "1-a"].map(String::from);
        let [doc_id, att_id, rev] = ids;
        let ops = [
            (
                "bulk_docs 0 false",
                WriteOp::BulkDocs {
                    docs: Vec::new(),
                    opts: BulkDocsOptions::replication(),
                },
            ),
            (
                "put doc_id att_id 1-a [7] text/plain",
                WriteOp::PutAttachment {
                    doc_id: doc_id.clone(),
                    att_id: att_id.clone(),
                    rev: rev.clone(),
                    data: vec![7],
                    content_type: "text/plain".into(),
                },
            ),
            (
                "remove doc_id att_id 1-a",
                WriteOp::RemoveAttachment {
                    doc_id,
                    att_id,
                    rev,
                },
            ),
        ];
        let anonymous = WriteContext::trusted().with_user(UserContext::anonymous());
        for (expected, op) in ops {
            let results = Writes.write(op.clone(), &WriteContext::trusted()).await;
            assert_eq!(results.unwrap()[0].id, expected);
            let refused = Writes.write(op, &anonymous).await;
            assert!(matches!(refused, Err(RouchError::BadRequest(_))));
        }
    }
}
