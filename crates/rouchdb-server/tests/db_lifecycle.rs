//! `DELETE /{db}` removes the database until `PUT /{db}` creates it again,
//! as in CouchDB 3.5.1 (404 "Database does not exist." in between).
mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use common::*;
use rouchdb::{Database, Document, Plugin, RouchError};
use serde_json::json;
use tokio::task::JoinHandle;

#[track_caller]
fn assert_error(resp: &Resp, status: StatusCode, error: &str, reason: &str) {
    assert_eq!(
        resp.status,
        status,
        "{:?}",
        String::from_utf8_lossy(&resp.body)
    );
    let body = resp.json();
    assert_eq!(body["error"], error, "{body}");
    assert_eq!(body["reason"], reason, "{body}");
}

#[tokio::test]
async fn deleted_database_is_gone_until_recreated() {
    let db = Arc::new(Database::memory(DB));
    db.put("doc", json!({"v": 1})).await.unwrap();
    let app = app_with(db.clone(), &config());

    let resp = delete(&app, "/db").await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.json(), json!({"ok": true}));

    let gone = |resp: &Resp| {
        assert_error(
            resp,
            StatusCode::NOT_FOUND,
            "not_found",
            "Database does not exist.",
        )
    };
    gone(&get(&app, "/db").await);
    gone(&get(&app, "/db/doc").await);
    gone(&put(&app, "/db/doc", json!({"v": 2})).await);
    gone(&post(&app, "/db", json!({"v": 2})).await);
    gone(&get(&app, "/db/_all_docs").await);
    gone(&get(&app, "/db/_changes").await);
    gone(&post(&app, "/db/_find", json!({"selector": {}})).await);
    gone(&post(&app, "/db/_bulk_docs", json!({"docs": [{"_id": "x"}]})).await);
    gone(&put(&app, "/db/_local/l", json!({})).await);
    gone(&get(&app, "/db/_security").await);
    gone(&delete(&app, "/db").await);
    assert_eq!(get(&app, "/_all_dbs").await.json(), json!([]));
    // Nothing was written behind the 404s.
    assert_eq!(db.info().await.unwrap().doc_count, 0);

    // PUT /{db} creates it again, empty.
    let resp = call(&app, Method::PUT, "/db", None).await;
    assert_eq!(resp.status, StatusCode::CREATED);
    assert_eq!(resp.json(), json!({"ok": true}));
    let info = get(&app, "/db").await;
    assert_eq!(info.status, StatusCode::OK);
    assert_eq!(info.json()["doc_count"], 0);
    assert_eq!(get(&app, "/_all_dbs").await.json(), json!([DB]));
    assert_eq!(
        put(&app, "/db/doc", json!({"v": 3})).await.status,
        StatusCode::CREATED
    );

    // Creating an existing database is a 412 with CouchDB's reason.
    assert_error(
        &call(&app, Method::PUT, "/db", None).await,
        StatusCode::PRECONDITION_FAILED,
        "file_exists",
        "The database could not be created, the file already exists.",
    );
}

#[tokio::test]
async fn deleted_database_ends_waiting_changes_feeds() {
    for (feed, check) in [
        ("longpoll", "longpoll answers with no results"),
        ("continuous", "continuous ends with its last_seq line"),
    ] {
        let app = app();
        let waiting = {
            let app = app.clone();
            let uri = format!("/db/_changes?feed={feed}&since=now");
            tokio::spawn(async move { get(&app, &uri).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(delete(&app, "/db").await.status, StatusCode::OK);
        let resp = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap_or_else(|_| panic!("the {feed} feed must end when the database is deleted"))
            .unwrap();
        assert_eq!(resp.status, StatusCode::OK);
        let text = String::from_utf8_lossy(&resp.body).to_string();
        let last: serde_json::Value =
            serde_json::from_str(text.trim().lines().last().unwrap_or_default())
                .unwrap_or_else(|e| panic!("{check}: {e}: {text:?}"));
        if feed == "longpoll" {
            assert_eq!(last["results"], json!([]), "{check}: {text}");
        } else {
            assert!(last.get("last_seq").is_some(), "{check}: {text}");
            assert!(last.get("results").is_none(), "{check}: {text}");
        }
    }
}

// ─── Concurrent requests (issue 51) ─────────────────────────────────────────

/// Holds writes and `destroy()` where a test wants them, and can make
/// `destroy()` fail.
struct Hold {
    write: Gate,
    destroy: Gate,
    fail_destroy: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Plugin for Hold {
    fn name(&self) -> &str {
        "hold"
    }
    async fn before_write(&self, _: &mut Vec<Document>) -> rouchdb::Result<()> {
        self.write.pass().await;
        Ok(())
    }
    async fn on_destroy(&self) -> rouchdb::Result<()> {
        self.destroy.pass().await;
        if self.fail_destroy.load(Ordering::SeqCst) {
            return Err(RouchError::DatabaseError("disk on fire".into()));
        }
        Ok(())
    }
}

/// An app on each local adapter, with a document `old`.
async fn held_apps(dir: &tempfile::TempDir) -> Vec<(Arc<Hold>, axum::Router)> {
    let mut apps = Vec::new();
    for db in [
        Database::memory(DB),
        Database::open(dir.path().join("db.redb"), DB).unwrap(),
    ] {
        let hold = Arc::new(Hold {
            write: Gate::new(false),
            destroy: Gate::new(false),
            fail_destroy: Default::default(),
        });
        let app = app_with(Arc::new(db.with_plugin(hold.clone())), &config());
        assert_eq!(
            put(&app, "/db/old", json!({})).await.status,
            StatusCode::CREATED
        );
        apps.push((hold, app));
    }
    apps
}

fn start(app: &axum::Router, method: Method, uri: &'static str) -> JoinHandle<Resp> {
    let app = app.clone();
    let body = (method == Method::PUT && uri != "/db").then(|| json!({}));
    tokio::spawn(async move { call(&app, method, uri, body).await })
}

/// Give a request the time to go as far as it can.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

async fn doc_count(app: &axum::Router) -> serde_json::Value {
    get(app, "/db").await.json()["doc_count"].clone()
}

#[tokio::test]
async fn delete_waits_for_a_write_that_already_started() {
    let dir = tempfile::tempdir().unwrap();
    for (hold, app) in held_apps(&dir).await {
        hold.write.close();
        let write = start(&app, Method::PUT, "/db/late");
        hold.write.arrival().await;
        let deleted = start(&app, Method::DELETE, "/db");
        settle().await;
        let created = start(&app, Method::PUT, "/db");
        settle().await;
        assert!(!deleted.is_finished() && !created.is_finished());

        hold.write.open();
        assert_eq!(write.await.unwrap().status, StatusCode::CREATED);
        assert_eq!(deleted.await.unwrap().status, StatusCode::OK);
        assert_eq!(created.await.unwrap().status, StatusCode::CREATED);
        assert_eq!(doc_count(&app).await, 0);
        assert_eq!(get(&app, "/db/late").await.status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn create_waits_for_a_running_delete() {
    let dir = tempfile::tempdir().unwrap();
    for (hold, app) in held_apps(&dir).await {
        hold.destroy.close();
        let deleted = start(&app, Method::DELETE, "/db");
        hold.destroy.arrival().await;
        let created = start(&app, Method::PUT, "/db");
        let read = start(&app, Method::GET, "/db/old");
        settle().await;
        assert!(!created.is_finished() && !read.is_finished());

        hold.destroy.open();
        assert_eq!(deleted.await.unwrap().status, StatusCode::OK);
        assert_eq!(created.await.unwrap().status, StatusCode::CREATED);
        assert_eq!(read.await.unwrap().status, StatusCode::NOT_FOUND);
        let resp = put(&app, "/db/new", json!({})).await;
        assert_eq!(resp.status, StatusCode::CREATED);
        assert_eq!(get(&app, "/db/new").await.status, StatusCode::OK);
        assert_eq!(doc_count(&app).await, 1);
    }
}

#[tokio::test]
async fn delete_finishes_when_the_client_goes_away() {
    let dir = tempfile::tempdir().unwrap();
    for (hold, app) in held_apps(&dir).await {
        // While it waits for another request, and while it destroys.
        for gate in [&hold.write, &hold.destroy] {
            gate.close();
            let write = start(&app, Method::PUT, "/db/late");
            settle().await;
            let deleted = start(&app, Method::DELETE, "/db");
            settle().await;
            deleted.abort();
            assert!(deleted.await.unwrap_err().is_cancelled());
            gate.open();

            assert_eq!(write.await.unwrap().status, StatusCode::CREATED);
            // Waits for the delete.
            assert_eq!(get(&app, "/db").await.status, StatusCode::NOT_FOUND);
            let resp = call(&app, Method::PUT, "/db", None).await;
            assert_eq!(resp.status, StatusCode::CREATED);
            assert_eq!(doc_count(&app).await, 0);
        }
    }
}

#[tokio::test]
async fn a_failed_delete_keeps_the_database() {
    let dir = tempfile::tempdir().unwrap();
    for (hold, app) in held_apps(&dir).await {
        hold.fail_destroy.store(true, Ordering::SeqCst);
        let resp = delete(&app, "/db").await;
        assert_eq!(resp.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.json()["reason"].as_str().unwrap().contains("disk"));
        assert_eq!(get(&app, "/db/old").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/_all_dbs").await.json(), json!([DB]));
        let resp = call(&app, Method::PUT, "/db", None).await;
        assert_eq!(resp.status, StatusCode::PRECONDITION_FAILED);
    }
}

#[tokio::test]
async fn creating_an_existing_database_does_not_wait_for_requests() {
    let dir = tempfile::tempdir().unwrap();
    for (hold, app) in held_apps(&dir).await {
        hold.write.close();
        let write = start(&app, Method::PUT, "/db/slow");
        hold.write.arrival().await;
        let resp = call(&app, Method::PUT, "/db", None).await;
        assert_eq!(resp.status, StatusCode::PRECONDITION_FAILED);
        hold.write.open();
        write.await.unwrap();
    }
}

/// Changes of the new database are not for a feed of the old one, whose
/// `since` would skip them.
#[tokio::test(flavor = "multi_thread")]
async fn feeds_end_when_the_database_is_deleted_and_recreated() {
    for feed in ["longpoll", "continuous", "eventsource"] {
        for _ in 0..20 {
            let app = app();
            for id in ["a", "b", "c"] {
                put(&app, &format!("/db/{id}"), json!({})).await;
            }
            let waiting = {
                let app = app.clone();
                let uri = format!("/db/_changes?feed={feed}&since=now&heartbeat=60000");
                tokio::spawn(async move { get(&app, &uri).await })
            };
            tokio::time::sleep(Duration::from_millis(20)).await;
            // An idle feed does not delay the delete.
            let deleted = tokio::time::timeout(Duration::from_secs(5), delete(&app, "/db")).await;
            assert_eq!(deleted.unwrap().status, StatusCode::OK);
            call(&app, Method::PUT, "/db", None).await;
            put(&app, "/db/y", json!({})).await;

            let resp = tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .unwrap_or_else(|_| panic!("the {feed} feed must end"))
                .unwrap();
            let text = String::from_utf8_lossy(&resp.body).to_string();
            assert!(!text.contains("\"y\""), "{feed}: {text}");
        }
    }
}

/// The reproduction of the issue: writes racing with a delete.
#[tokio::test(flavor = "multi_thread")]
async fn a_recreated_database_is_empty() {
    let (_dir, apps) = local_apps();
    for (kind, _, app) in apps {
        for _ in 0..if kind == "memory" { 200 } else { 20 } {
            let uris = [
                "/db/w0", "/db/w1", "/db/w2", "/db/w3", "/db/w4", "/db/w5", "/db/w6", "/db/w7",
            ];
            let mut requests: Vec<_> = uris.map(|uri| start(&app, Method::PUT, uri)).into();
            requests.push(start(&app, Method::DELETE, "/db"));
            for request in requests {
                request.await.unwrap();
            }
            let resp = call(&app, Method::PUT, "/db", None).await;
            assert_eq!(resp.status, StatusCode::CREATED, "{kind}");
            assert_eq!(doc_count(&app).await, 0, "{kind}");
        }
    }
}
