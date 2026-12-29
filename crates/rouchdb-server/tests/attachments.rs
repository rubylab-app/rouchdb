//! F110: attachment GET honors `?rev`, PUT without rev creates the doc,
//! and attachment names may contain `/`.
mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::*;
use rouchdb::Database;
use serde_json::json;

async fn put_att(
    app: &axum::Router,
    uri: &str,
    ct: &str,
    data: &str,
    headers: &[(&str, &str)],
) -> Resp {
    let mut req = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header(header::CONTENT_TYPE, ct);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    send(app, req.body(Body::from(data.to_string())).unwrap()).await
}

fn rev_of(resp: &Resp) -> String {
    assert_eq!(
        resp.status,
        StatusCode::CREATED,
        "{:?}",
        String::from_utf8_lossy(&resp.body)
    );
    resp.json()["rev"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn get_attachment_honors_rev() {
    let db = Arc::new(Database::memory(DB));
    let r1 = db.put("doc", json!({})).await.unwrap().rev.unwrap();
    let app = app_with(db, &config());

    let r2 = rev_of(
        &put_att(
            &app,
            &format!("/db/doc/f.txt?rev={r1}"),
            "text/plain",
            "hello",
            &[],
        )
        .await,
    );
    let r3 = rev_of(
        &put_att(
            &app,
            &format!("/db/doc/f.txt?rev={r2}"),
            "text/markdown",
            "world",
            &[],
        )
        .await,
    );

    let resp = get(&app, &format!("/db/doc/f.txt?rev={r2}")).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(&resp.body[..], b"hello");
    assert_eq!(resp.header("content-type"), Some("text/plain"));

    let resp = get(&app, "/db/doc/f.txt").await;
    assert_eq!(&resp.body[..], b"world");
    assert_eq!(resp.header("content-type"), Some("text/markdown"));
    let resp = get(&app, &format!("/db/doc/f.txt?rev={r3}")).await;
    assert_eq!(&resp.body[..], b"world");

    let resp = get(&app, "/db/doc/f.txt?rev=9-nope").await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(
        resp.json(),
        json!({"error": "not_found", "reason": "missing"})
    );
    let resp = get(&app, "/db/doc/nope.txt").await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(
        resp.json(),
        json!({"error": "not_found", "reason": "Document is missing attachment"})
    );
}

#[tokio::test]
async fn put_attachment_without_rev_creates_the_document() {
    let app = app();
    let resp = put_att(&app, "/db/newdoc/f.txt", "text/plain", "hi", &[]).await;
    rev_of(&resp);
    assert_eq!(resp.json()["id"], "newdoc");

    let doc = get(&app, "/db/newdoc").await.json();
    assert_eq!(doc["_attachments"]["f.txt"]["content_type"], "text/plain");
    assert_eq!(&get(&app, "/db/newdoc/f.txt").await.body[..], b"hi");

    // On an existing document a revision is required.
    let resp = put_att(&app, "/db/newdoc/g.txt", "text/plain", "x", &[]).await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
    assert_eq!(resp.json()["error"], "conflict");
}

#[tokio::test]
async fn attachment_revision_from_if_match() {
    let db = Arc::new(Database::memory(DB));
    let r1 = db.put("doc", json!({})).await.unwrap().rev.unwrap();
    let app = app_with(db, &config());

    let etag = format!("\"{r1}\"");
    let r2 = rev_of(
        &put_att(
            &app,
            "/db/doc/i.txt",
            "text/plain",
            "x",
            &[("if-match", &etag)],
        )
        .await,
    );
    assert!(r2.starts_with("2-"), "{r2}");
    assert_eq!(&get(&app, "/db/doc/i.txt").await.body[..], b"x");
    let r3 = rev_of(
        &put_att(
            &app,
            "/db/doc/j.txt",
            "text/plain",
            "y",
            &[("if-match", &format!("\"{r2}\""))],
        )
        .await,
    );

    let resp = send(
        &app,
        Request::builder()
            .method(Method::DELETE)
            .uri("/db/doc/i.txt")
            .header("if-match", format!("\"{r3}\""))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status, StatusCode::OK);
    let r4 = resp.json()["rev"].as_str().unwrap().to_string();
    assert!(r4.starts_with("4-"), "{r4}");
    assert_eq!(resp.json(), json!({"ok": true, "id": "doc", "rev": r4}));
    assert_eq!(
        get(&app, "/db/doc/i.txt").await.status,
        StatusCode::NOT_FOUND
    );

    // Deleting an existing attachment without any revision is a conflict.
    let resp = delete(&app, "/db/doc/j.txt").await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
    assert_eq!(resp.json()["error"], "conflict");
    assert_eq!(&get(&app, "/db/doc/j.txt").await.body[..], b"y");
}

#[tokio::test]
async fn attachment_names_may_contain_slashes() {
    let db = Arc::new(Database::memory(DB));
    let r1 = db.put("doc", json!({})).await.unwrap().rev.unwrap();
    let app = app_with(db, &config());

    rev_of(
        &put_att(
            &app,
            &format!("/db/doc/dir/h.txt?rev={r1}"),
            "text/plain",
            "nested",
            &[],
        )
        .await,
    );

    let doc = get(&app, "/db/doc").await.json();
    assert!(doc["_attachments"]["dir/h.txt"].is_object(), "{doc}");
    assert_eq!(&get(&app, "/db/doc/dir/h.txt").await.body[..], b"nested");
    assert_eq!(&get(&app, "/db/doc/dir%2Fh.txt").await.body[..], b"nested");
}

/// #78: like CouchDB, an attachment sent with its data has neither `length`
/// nor `stub`; a stub has both.
#[tokio::test]
async fn only_stubs_have_length_and_stub() {
    let (_dir, apps) = local_apps();
    for (name, _db, app) in apps {
        // Base64 with two, one and no padding characters.
        let atts = json!({
            "1": {"content_type": "text/plain", "data": "YQ=="},
            "2": {"content_type": "text/plain", "data": "YWI="},
            "3": {"content_type": "text/plain", "data": "YWJj"},
            "empty": {"content_type": "text/plain", "data": ""},
        });
        rev_of(&put(&app, "/db/a", json!({"_attachments": atts})).await);

        let body = json!({"docs": [{"id": "a"}]});
        for attachments in [true, false] {
            let query = format!("attachments={attachments}");
            let doc = get(&app, &format!("/db/a?{query}")).await.json();
            let bulk = post(&app, &format!("/db/_bulk_get?{query}"), body.clone()).await;
            let revs = get(&app, &format!("/db/a?open_revs=all&{query}")).await;
            for doc in [
                &doc,
                &bulk.json()["results"][0]["docs"][0]["ok"],
                &revs.json()[0]["ok"],
            ] {
                for (att, length) in [("1", 1), ("2", 2), ("3", 3), ("empty", 0)] {
                    let mut got = doc["_attachments"][att].clone();
                    let got = got.as_object_mut().unwrap();
                    assert!(got.remove("digest").is_some(), "{name} {att} {doc}");
                    let expected = if attachments {
                        json!({"content_type": "text/plain", "revpos": 1, "data": atts[att]["data"]})
                    } else {
                        json!({"content_type": "text/plain", "revpos": 1, "length": length, "stub": true})
                    };
                    assert_eq!(json!(got), expected, "{name} {att} {doc}");
                }
            }
        }
    }
}

/// #76: the documents in `_all_docs`, `_changes` and `_find` responses list
/// their attachments, with their data under `attachments=true`.
#[tokio::test]
async fn embedded_docs_have_attachments() {
    let (_dir, apps) = local_apps();
    for (name, _db, app) in apps {
        let resp = put(
            &app,
            "/db/a",
            json!({"k": 1, "_attachments": {"h.txt": {"content_type": "text/plain", "data": "aGVsbG8="}}}),
        )
        .await;
        rev_of(&resp);
        let stubs = get(&app, "/db/a").await.json();
        assert_eq!(stubs["_attachments"]["h.txt"]["stub"], true, "{name}");
        let full = get(&app, "/db/a?attachments=true").await.json();
        assert_eq!(full["_attachments"]["h.txt"]["data"], "aGVsbG8=", "{name}");

        for (param, expected) in [
            ("", &stubs),
            ("&attachments=false", &stubs),
            ("&attachments=true", &full),
        ] {
            let query = format!("include_docs=true{param}");
            let all_docs = format!("/db/_all_docs?{query}");
            let rows = get(&app, &all_docs).await.json();
            assert_eq!(&rows["rows"][0]["doc"], expected, "{name} {all_docs}");
            let rows = post(&app, &all_docs, json!({"keys": ["a"]})).await.json();
            assert_eq!(&rows["rows"][0]["doc"], expected, "{name} POST {all_docs}");

            let changes = format!("/db/_changes?{query}");
            for uri in [changes.clone(), format!("{changes}&feed=longpoll")] {
                let body = get(&app, &uri).await.json();
                assert_eq!(&body["results"][0]["doc"], expected, "{name} {uri}");
            }
            let uri = format!("{changes}&feed=continuous&timeout=1");
            let body = get(&app, &uri).await.body;
            let line = body.split(|b| *b == b'\n').next().unwrap();
            let change: serde_json::Value = serde_json::from_slice(line).unwrap();
            assert_eq!(&change["doc"], expected, "{name} {uri}");
        }

        let body = json!({"include_docs": true, "attachments": true});
        let changes = post(&app, "/db/_changes", body).await.json();
        assert_eq!(changes["results"][0]["doc"], full, "{name}");

        let found = post(&app, "/db/_find", json!({"selector": {"k": 1}})).await;
        assert_eq!(found.json()["docs"], json!([stubs]), "{name}");

        let resp = get(&app, "/db/_all_docs?attachments=x").await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{name}");
    }
}
