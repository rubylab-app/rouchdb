//! A running compaction is listed in `GET /_active_tasks` and sets
//! `compact_running` (issue 59).
mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use rouchdb::*;
use serde_json::{Value, json};

/// How a held compaction ends.
#[derive(Clone, Copy, Debug)]
enum End {
    Succeed,
    Fail,
    Panic,
}

/// A memory adapter whose compactions wait at a gate.
struct SlowCompaction {
    inner: MemoryAdapter,
    gate: Gate,
    end: Mutex<End>,
}

#[async_trait::async_trait]
impl Adapter for SlowCompaction {
    async fn compact(&self) -> Result<()> {
        self.gate.pass().await;
        let end = *self.end.lock().unwrap();
        match end {
            End::Succeed => self.inner.compact().await,
            End::Fail => Err(RouchError::DatabaseError("disk on fire".into())),
            End::Panic => panic!("compaction panics on purpose"),
        }
    }

    async fn info(&self) -> Result<DbInfo> {
        self.inner.info().await
    }
    async fn id(&self) -> Result<String> {
        self.inner.id().await
    }
    async fn get(&self, id: &str, opts: GetOptions) -> Result<Document> {
        self.inner.get(id, opts).await
    }
    async fn bulk_docs(
        &self,
        docs: Vec<Document>,
        opts: BulkDocsOptions,
    ) -> Result<Vec<DocResult>> {
        self.inner.bulk_docs(docs, opts).await
    }
    async fn all_docs(&self, opts: AllDocsOptions) -> Result<AllDocsResponse> {
        self.inner.all_docs(opts).await
    }
    async fn changes(&self, opts: ChangesOptions) -> Result<ChangesResponse> {
        self.inner.changes(opts).await
    }
    async fn revs_diff(&self, revs: HashMap<String, Vec<String>>) -> Result<RevsDiffResponse> {
        self.inner.revs_diff(revs).await
    }
    async fn bulk_get(&self, docs: Vec<BulkGetItem>) -> Result<BulkGetResponse> {
        self.inner.bulk_get(docs).await
    }
    async fn put_attachment(
        &self,
        doc_id: &str,
        att_id: &str,
        rev: &str,
        data: Vec<u8>,
        content_type: &str,
    ) -> Result<DocResult> {
        self.inner
            .put_attachment(doc_id, att_id, rev, data, content_type)
            .await
    }
    async fn get_attachment(
        &self,
        doc_id: &str,
        att_id: &str,
        opts: GetAttachmentOptions,
    ) -> Result<Vec<u8>> {
        self.inner.get_attachment(doc_id, att_id, opts).await
    }
    async fn remove_attachment(&self, doc_id: &str, att_id: &str, rev: &str) -> Result<DocResult> {
        self.inner.remove_attachment(doc_id, att_id, rev).await
    }
    async fn get_local(&self, id: &str) -> Result<Value> {
        self.inner.get_local(id).await
    }
    async fn put_local(&self, id: &str, doc: Value) -> Result<()> {
        self.inner.put_local(id, doc).await
    }
    async fn remove_local(&self, id: &str) -> Result<()> {
        self.inner.remove_local(id).await
    }
    async fn destroy(&self) -> Result<()> {
        self.inner.destroy().await
    }
}

fn slow_app() -> (Arc<SlowCompaction>, axum::Router) {
    let adapter = Arc::new(SlowCompaction {
        inner: MemoryAdapter::new(DB),
        gate: Gate::new(true),
        end: Mutex::new(End::Succeed),
    });
    let db = Arc::new(Database::from_adapter(adapter.clone()));
    (adapter, app_with(db, &config()))
}

async fn tasks(app: &axum::Router) -> Value {
    get(app, "/_active_tasks").await.json()
}

async fn compact_running(app: &axum::Router) -> Value {
    get(app, "/db").await.json()["compact_running"].clone()
}

#[tokio::test]
async fn a_running_compaction_is_reported() {
    for (end, status) in [
        (End::Succeed, StatusCode::ACCEPTED),
        (End::Fail, StatusCode::INTERNAL_SERVER_ERROR),
        (End::Panic, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let (adapter, app) = slow_app();
        *adapter.end.lock().unwrap() = end;
        assert_eq!(tasks(&app).await, json!([]));
        assert_eq!(compact_running(&app).await, false);

        let request = {
            let app = app.clone();
            tokio::spawn(async move { post(&app, "/db/_compact", json!({})).await })
        };
        adapter.gate.arrival().await;
        let listed = tasks(&app).await;
        let started_on = listed[0]["started_on"].as_u64().unwrap();
        assert!(started_on > 1_700_000_000);
        assert_eq!(
            listed,
            json!([{
                "node": "nonode@nohost",
                "pid": "<0.1.0>",
                "type": "database_compaction",
                "database": "db",
                "started_on": started_on,
                "updated_on": started_on,
            }])
        );
        assert_eq!(compact_running(&app).await, true);

        adapter.gate.open();
        assert_eq!(request.await.unwrap().status, status, "{end:?}");
        assert_eq!(tasks(&app).await, json!([]), "{end:?}");
        assert_eq!(compact_running(&app).await, false, "{end:?}");
    }
}

#[tokio::test]
async fn a_compaction_stays_listed_after_the_client_goes_away() {
    let (adapter, app) = slow_app();
    let request = {
        let app = app.clone();
        tokio::spawn(async move { post(&app, "/db/_compact", json!({})).await })
    };
    adapter.gate.arrival().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(tasks(&app).await.as_array().unwrap().len(), 1);
    assert_eq!(compact_running(&app).await, true);

    adapter.gate.open();
    let ended = async {
        while tasks(&app).await != json!([]) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), ended)
        .await
        .expect("the task must be removed when the compaction ends");
    assert_eq!(compact_running(&app).await, false);
}
