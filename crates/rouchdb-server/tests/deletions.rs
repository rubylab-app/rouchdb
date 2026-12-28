//! `PUT` with `_deleted: true` (issues 44 and 48), and `u64` limits of
//! client-supplied values (issue 49).
mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use rouchdb::{Database, ReplicationFilter, ReplicationOptions, RouchError};
use serde_json::{Value, json};

fn rev(resp: &Resp) -> String {
    resp.json()["rev"].as_str().unwrap().to_string()
}

async fn put_if_match(app: &axum::Router, uri: &str, etag: &str, body: Value) -> Resp {
    let req = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header("if-match", format!("\"{etag}\""))
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, req).await
}

// ─── Documents ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn put_deleted_keeps_the_body() {
    let (_dir, apps) = local_apps();
    for (name, _db, app) in &apps {
        for source in ["body", "query", "if-match"] {
            let uri = format!("/db/{source}");
            let created = put(app, &uri, json!({"type": "note", "v": 1})).await;
            assert_eq!(created.status, StatusCode::CREATED);
            let r1 = rev(&created);
            let mut body = json!({"_deleted": true, "type": "note", "by": "alice"});
            let resp = match source {
                "body" => {
                    body["_rev"] = json!(r1);
                    put(app, &uri, body).await
                }
                "query" => put(app, &format!("{uri}?rev={r1}"), body).await,
                _ => put_if_match(app, &uri, &r1, body).await,
            };
            assert_eq!(resp.status, StatusCode::OK, "{name} {source}");
            let r2 = rev(&resp);
            assert_eq!(resp.header("etag"), Some(format!("\"{r2}\"").as_str()));
            assert_eq!(get(app, &uri).await.status, StatusCode::NOT_FOUND);
            assert_eq!(
                get(app, &format!("{uri}?rev={r2}")).await.json(),
                json!({"_id": source, "_rev": r2, "_deleted": true, "type": "note", "by": "alice"})
            );
        }
    }
}

#[tokio::test]
async fn put_deleted_without_a_live_document() {
    let app = app();
    let tombstone = json!({"_deleted": true, "by": "alice"});

    // A missing document gets a new tombstone.
    let resp = put(&app, "/db/missing", tombstone.clone()).await;
    assert_eq!(resp.status, StatusCode::OK);
    let tomb = rev(&resp);
    assert!(tomb.starts_with("1-"));
    let stored = get(&app, &format!("/db/missing?rev={tomb}")).await.json();
    assert_eq!(stored["by"], "alice");

    put(&app, "/db/live", json!({})).await;
    let made_up = format!("1-{}", "a".repeat(32));
    for uri in [
        // Without a revision, on a deleted and on a live document.
        "/db/missing".to_string(),
        "/db/live".to_string(),
        // The revision of a tombstone, and of a document that never existed.
        format!("/db/missing?rev={tomb}"),
        format!("/db/never?rev={made_up}"),
    ] {
        let resp = put(&app, &uri, tombstone.clone()).await;
        assert_eq!(resp.status, StatusCode::CONFLICT, "{uri}");
    }
}

#[tokio::test]
async fn design_document_deleted_with_put() {
    let app = app();
    let created = put(&app, "/db/_design/d", json!({"views": {}})).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let body = json!({"_rev": rev(&created), "_deleted": true, "by": "alice"});
    let resp = put(&app, "/db/_design/d", body.clone()).await;
    assert_eq!(resp.status, StatusCode::OK);
    let tomb = get(&app, &format!("/db/_design/d?rev={}", rev(&resp))).await;
    assert_eq!(tomb.json()["by"], "alice");
    let mut again = body;
    again["_rev"] = json!(rev(&resp));
    let resp = put(&app, "/db/_design/d", again).await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
}

/// The endpoints agree on the revision of the same deletion, and `DELETE`
/// writes an empty tombstone.
#[tokio::test]
async fn deletions_have_the_same_revision_on_every_endpoint() {
    let deletion = |rev: &str| json!({"_id": "d", "_rev": rev, "_deleted": true, "by": "alice"});
    let mut revs = Vec::new();
    for endpoint in ["put", "post", "bulk"] {
        let app = app();
        let r1 = rev(&put(&app, "/db/d", json!({"v": 1})).await);
        revs.push(match endpoint {
            "put" => rev(&put(&app, "/db/d", deletion(&r1)).await),
            "post" => rev(&post(&app, "/db", deletion(&r1)).await),
            _ => {
                let resp = post(&app, "/db/_bulk_docs", json!({"docs": [deletion(&r1)]})).await;
                resp.json()[0]["rev"].as_str().unwrap().to_string()
            }
        });
    }
    assert_eq!(revs[0], revs[1]);
    assert_eq!(revs[0], revs[2]);

    let app = app();
    let r1 = rev(&put(&app, "/db/d", json!({"v": 1})).await);
    let r2 = rev(&delete(&app, &format!("/db/d?rev={r1}")).await);
    assert_eq!(
        get(&app, &format!("/db/d?rev={r2}")).await.json(),
        json!({"_id": "d", "_rev": r2, "_deleted": true})
    );
}

/// The fields kept in the tombstone let a selector copy the deletion.
#[tokio::test]
async fn selector_replication_copies_a_deletion_made_with_put() {
    let db = Arc::new(Database::memory(DB));
    let app = app_with(db.clone(), &config());
    let target = Database::memory("target");
    let options = || ReplicationOptions {
        filter: Some(ReplicationFilter::Selector(json!({"type": "note"}))),
        ..Default::default()
    };
    let r1 = rev(&put(&app, "/db/d", json!({"type": "note"})).await);
    db.replicate_to_with_opts(&target, options()).await.unwrap();
    assert!(target.get("d").await.is_ok());

    let body = json!({"_rev": r1, "_deleted": true, "type": "note"});
    put(&app, "/db/d", body).await;
    db.replicate_to_with_opts(&target, options()).await.unwrap();
    assert!(matches!(
        target.get("d").await,
        Err(RouchError::NotFound(_))
    ));
}

// ─── Local documents ────────────────────────────────────────────────────────

#[tokio::test]
async fn local_document_deleted_with_put() {
    let deleted = json!({"ok": true, "id": "_local/x", "rev": "0-0"});
    let (_dir, apps) = local_apps();
    for (name, _db, app) in &apps {
        put(app, "/db/_local/x", json!({"v": 1})).await;
        let body = json!({"_rev": "0-1", "_deleted": true});
        // The second time the document is missing.
        for _ in 0..2 {
            let resp = put(app, "/db/_local/x", body.clone()).await;
            assert_eq!(resp.status, StatusCode::OK, "{name}");
            assert_eq!(resp.json(), deleted);
            assert_eq!(get(app, "/db/_local/x").await.status, StatusCode::NOT_FOUND);
        }
        let resp = delete(app, "/db/_local/x").await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);

        // Any well-formed revision will do.
        put(app, "/db/_local/x", json!({"v": 1})).await;
        let resp = put(app, "/db/_local/x?rev=1-abc", json!({"_deleted": true})).await;
        assert_eq!(
            (resp.status, resp.json()),
            (StatusCode::OK, deleted.clone())
        );

        for body in [
            json!({"_rev": "0-4"}),
            json!({"_rev": "0-4", "_deleted": false}),
        ] {
            let resp = put(app, "/db/_local/x", body).await;
            assert_eq!(
                (resp.status, rev(&resp)),
                (StatusCode::CREATED, "0-5".into())
            );
        }
    }
}

#[tokio::test]
async fn local_documents_are_validated_like_documents() {
    let app = app();
    let format = ("bad_request", "Invalid rev format");
    for (uri, body, (error, reason)) in [
        (
            "/db/_local/x",
            json!({"_rev": "garbage", "_deleted": true}),
            format,
        ),
        ("/db/_local/x", json!({"_rev": 1}), format),
        ("/db/_local/x?rev=0-1", json!({"_rev": null}), format),
        ("/db/_local/x?rev=1-abc", json!({}), format),
        (
            "/db/_local/x",
            json!({"_foo": 1}),
            ("doc_validation", "Bad special document member: _foo"),
        ),
        (
            "/db/_local/x?rev=0-1",
            json!({"_rev": "0-2"}),
            (
                "bad_request",
                "Document rev from request body and query string have different values",
            ),
        ),
    ] {
        let resp = put(&app, uri, body.clone()).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{uri} {body}");
        assert_eq!(resp.json(), json!({"error": error, "reason": reason}));
    }
    let resp = put(&app, "/db/_local/x", json!({"_deleted": "yes"})).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let resp = put_if_match(&app, "/db/_local/x", "0-1", json!({"_rev": "0-2"})).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let resp = put_if_match(&app, "/db/_local/x", "0-1", json!({})).await;
    assert_eq!(rev(&resp), "0-2");
}

// ─── Limits ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn local_revision_at_the_u64_limit() {
    let max = format!("0-{}", u64::MAX);
    let (_dir, apps) = local_apps();
    for (name, _db, app) in &apps {
        for (uri, body) in [
            ("/db/_local/x".to_string(), json!({"_rev": max})),
            (format!("/db/_local/x?rev={max}"), json!({})),
        ] {
            let resp = put(app, &uri, body).await;
            assert_eq!(resp.status, StatusCode::CREATED, "{name} {uri}");
            assert_eq!(rev(&resp), max);
        }
    }
}

#[tokio::test]
async fn find_offset_at_the_u64_limit() {
    // {"skip":18446744073709551615}
    let bookmark = "eyJza2lwIjoxODQ0Njc0NDA3MzcwOTU1MTYxNX0";
    let (_dir, apps) = local_apps();
    for (name, _db, app) in &apps {
        for n in 0..3 {
            put(app, &format!("/db/d{n}"), json!({"n": n})).await;
        }
        let body = json!({"selector": {"n": {"$gte": 0}}, "skip": 1, "bookmark": bookmark});
        let resp = post(app, "/db/_find", body).await;
        assert_eq!(resp.status, StatusCode::OK, "{name}");
        assert_eq!(resp.json()["docs"], json!([]));
        assert_eq!(resp.json()["bookmark"], bookmark);
    }
}

// ─── purge_seq ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn database_info_reports_the_purge_sequence() {
    let (_dir, apps) = local_apps();
    for (name, _db, app) in &apps {
        assert_eq!(get(app, "/db").await.json()["purge_seq"], 0, "{name}");
        let r1 = rev(&put(app, "/db/a", json!({})).await);
        let purge = post(app, "/db/_purge", json!({"a": [r1]})).await.json();
        assert_eq!(purge["purge_seq"], 1);
        assert_eq!(get(app, "/db").await.json()["purge_seq"], 1, "{name}");
    }
}

/// Issue 44 on a real CouchDB: the statuses and the tombstone bodies are the
/// same as here.
#[tokio::test]
#[ignore = "requires CouchDB"]
async fn deletions_with_put_match_couchdb() {
    let base = std::env::var("COUCHDB_URL")
        .unwrap_or_else(|_| "http://admin:password@localhost:15984".into());
    let name = format!("deletions_{}", uuid::Uuid::new_v4().simple());
    let couch = format!("{base}/{name}");
    let client = reqwest::Client::new();
    let created = client.put(&couch).send().await.unwrap();
    assert!(created.status().is_success());
    let ours = serve(app()).await;

    let mut outcomes = Vec::new();
    for root in [couch.clone(), format!("http://{ours}/db")] {
        let request = async |method: Method, path: &str, body: Value| {
            let mut req = client.request(method.clone(), format!("{root}/{path}"));
            if method == Method::PUT {
                req = req.body(body.to_string());
            }
            let resp = req.send().await.unwrap();
            let status = resp.status().as_u16();
            let body: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
            (status, body)
        };
        let mut seen = Vec::new();
        for id in ["d", "_design/d", "missing"] {
            let mut body = json!({"_deleted": true, "type": "note", "by": "alice"});
            if id != "missing" {
                let (status, created) = request(Method::PUT, id, json!({"v": 1})).await;
                assert_eq!(status, 201);
                body["_rev"] = created["rev"].clone();
            }
            let (status, deleted) = request(Method::PUT, id, body.clone()).await;
            let rev = deleted["rev"].as_str().unwrap();
            let (_, mut tomb) = request(Method::GET, &format!("{id}?rev={rev}"), Value::Null).await;
            tomb.as_object_mut().unwrap().remove("_rev");
            seen.push(json!([id, status, rev.split('-').next(), tomb]));
            // Again, with the revision of the tombstone and without one.
            body["_rev"] = json!(rev);
            let (with_rev, _) = request(Method::PUT, id, body.clone()).await;
            body.as_object_mut().unwrap().remove("_rev");
            let (without, _) = request(Method::PUT, id, body).await;
            seen.push(json!([with_rev, without]));
        }
        outcomes.push(seen);
    }
    client.delete(&couch).send().await.unwrap();
    assert_eq!(outcomes[0], outcomes[1]);
    assert_eq!(outcomes[1][0][1], 200);
}
