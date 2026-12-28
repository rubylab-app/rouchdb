//! Plugins also see writes that do not go through `Database::bulk_docs`:
//! replication into the database and attachment updates.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rouchdb::{Database, DocResult, Document, Plugin, ReplicationOptions, Result, RouchError};

const REASON: &str = "bad docs are not allowed";

/// Rejects documents with `"bad": true`, like a validate_doc_update.
struct RejectBad;

#[async_trait::async_trait]
impl Plugin for RejectBad {
    fn name(&self) -> &str {
        "reject-bad"
    }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        if docs.iter().any(|d| d.data.get("bad").is_some()) {
            return Err(RouchError::BadRequest(REASON.into()));
        }
        Ok(())
    }
}

/// Counts successful writes reported to `after_write`.
#[derive(Default)]
struct CountWrites(AtomicU64);

#[async_trait::async_trait]
impl Plugin for CountWrites {
    fn name(&self) -> &str {
        "count-writes"
    }

    async fn after_write(&self, results: &[DocResult]) -> Result<()> {
        let ok = results.iter().filter(|r| r.ok).count() as u64;
        self.0.fetch_add(ok, Ordering::SeqCst);
        Ok(())
    }
}

async fn source_with_one_bad_doc() -> Database {
    let source = Database::memory("source");
    source
        .put("good1", serde_json::json!({"v": 1}))
        .await
        .unwrap();
    source
        .put("bad", serde_json::json!({"bad": true}))
        .await
        .unwrap();
    source
        .put("good2", serde_json::json!({"v": 2}))
        .await
        .unwrap();
    source
}

#[tokio::test]
async fn replication_runs_the_target_plugins() {
    let source = source_with_one_bad_doc().await;
    let counter = Arc::new(CountWrites::default());
    let target = Database::memory("target")
        .with_plugin(Arc::new(RejectBad))
        .with_plugin(counter.clone());

    let result = target.replicate_from(&source).await.unwrap();

    // The rejected doc is reported as denied; the others still replicate.
    assert!(!result.ok);
    assert!(
        result.errors.iter().any(|e| e.contains("bad")),
        "{:?}",
        result.errors
    );
    assert_eq!(result.docs_written, 2);
    assert!(target.get("good1").await.is_ok());
    assert!(target.get("good2").await.is_ok());
    assert!(target.get("bad").await.is_err());
    assert_eq!(counter.0.load(Ordering::SeqCst), 2);

    // The denied doc does not stall later runs.
    let again = target.replicate_from(&source).await.unwrap();
    assert!(again.ok, "{:?}", again.errors);
    assert_eq!(again.docs_read, 0);
}

#[tokio::test]
async fn a_plugin_rejection_is_a_denied_event_with_its_reason() {
    let source = source_with_one_bad_doc().await;
    let target = Database::memory("target").with_plugin(Arc::new(RejectBad));
    let (result, mut rx) = source
        .replicate_to_with_events(&target, ReplicationOptions::default())
        .await
        .unwrap();
    assert_eq!((result.docs_written, result.doc_write_failures), (2, 1));
    let mut denied = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            rouchdb::ReplicationEvent::Denied {
                id, error, reason, ..
            } => denied.push((id, error, reason.unwrap())),
            rouchdb::ReplicationEvent::Error(e) => panic!("{e}"),
            _ => {}
        }
    }
    // The plugin's message, without the kind of error.
    assert_eq!(denied, [("bad".into(), "forbidden".into(), REASON.into())]);
}

#[tokio::test]
async fn push_and_live_replication_run_the_target_plugins() {
    let source = source_with_one_bad_doc().await;
    let target = Database::memory("target").with_plugin(Arc::new(RejectBad));
    source
        .replicate_to_with_opts(&target, ReplicationOptions::default())
        .await
        .unwrap();
    assert!(target.get("good1").await.is_ok());
    assert!(target.get("bad").await.is_err());

    let target = Database::memory("target2").with_plugin(Arc::new(RejectBad));
    let (mut rx, handle) = source.replicate_to_live(
        &target,
        ReplicationOptions {
            live: true,
            poll_interval: std::time::Duration::from_millis(20),
            ..Default::default()
        },
    );
    let paused = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if matches!(event, rouchdb::ReplicationEvent::Paused) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    handle.cancel();
    assert!(paused);
    assert!(target.get("good2").await.is_ok());
    assert!(target.get("bad").await.is_err());
}

#[tokio::test]
async fn attachment_writes_reach_after_write() {
    let counter = Arc::new(CountWrites::default());
    let db = Database::memory("test").with_plugin(counter.clone());
    let rev = db
        .put("doc", serde_json::json!({}))
        .await
        .unwrap()
        .rev
        .unwrap();
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);

    let put = db
        .put_attachment("doc", "a.txt", &rev, b"hi".to_vec(), "text/plain")
        .await
        .unwrap();
    assert_eq!(counter.0.load(Ordering::SeqCst), 2);

    db.remove_attachment("doc", "a.txt", put.rev.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(counter.0.load(Ordering::SeqCst), 3);
}

/// Stamps every written doc, like the TimestampPlugin in the docs.
struct Stamp;

#[async_trait::async_trait]
impl Plugin for Stamp {
    fn name(&self) -> &str {
        "stamp"
    }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        for doc in docs.iter_mut() {
            doc.data["stamped"] = serde_json::json!(true);
        }
        Ok(())
    }
}

/// Vetoes a write by dropping every document.
struct DropAll;

#[async_trait::async_trait]
impl Plugin for DropAll {
    fn name(&self) -> &str {
        "drop-all"
    }

    async fn before_write(&self, docs: &mut Vec<Document>) -> Result<()> {
        docs.clear();
        Ok(())
    }
}

#[tokio::test]
async fn replicated_docs_keep_the_source_body() {
    let source = Database::memory("source");
    let rev = source
        .put("d", serde_json::json!({"v": 1}))
        .await
        .unwrap()
        .rev
        .unwrap();
    let target = Database::memory("target").with_plugin(Arc::new(Stamp));

    target.replicate_from(&source).await.unwrap();

    // Same revision id, so it must be the same body: a modified copy would
    // never be repaired (revs_diff says the target already has it).
    let doc = target.get("d").await.unwrap();
    assert_eq!(doc.rev.unwrap().to_string(), rev);
    assert_eq!(doc.data, serde_json::json!({"v": 1}));
}

#[tokio::test]
async fn dropping_a_replicated_doc_denies_it() {
    let source = Database::memory("source");
    source.put("d", serde_json::json!({"v": 1})).await.unwrap();
    let target = Database::memory("target").with_plugin(Arc::new(DropAll));

    let result = target.replicate_from(&source).await.unwrap();
    assert!(!result.ok);
    assert_eq!(result.docs_written, 0);
    assert!(target.get("d").await.is_err());
}
