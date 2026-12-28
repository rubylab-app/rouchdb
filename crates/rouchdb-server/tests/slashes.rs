//! Empty path segments are ignored, as in CouchDB: `/db/`, `//db` and `/db//`
//! are `/db`. PouchDB addresses every database as `/{db}/`.
mod common;

use axum::Router;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;

async fn seeded() -> Router {
    let app = app();
    put(&app, "/db/d", json!({"n": 1})).await;
    put(&app, "/db/_design/x", json!({"views": {}})).await;
    put(&app, "/db/_local/l", json!({"v": 1})).await;
    app
}

#[tokio::test]
async fn database_url_with_a_trailing_slash() {
    let app = app();
    assert_eq!(get(&app, "/db/").await.json()["db_name"], "db");
    assert_eq!(
        call(&app, Method::HEAD, "/db/", None).await.status,
        StatusCode::OK
    );
    assert_eq!(
        put(&app, "/db/", json!({})).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    let posted = post(&app, "/db/", json!({"_id": "p"})).await;
    assert_eq!(posted.status, StatusCode::CREATED);
    assert_eq!(get(&app, "/db/p").await.status, StatusCode::OK);

    let plain = call(&app, Method::PATCH, "/db", None).await;
    let slash = call(&app, Method::PATCH, "/db/", None).await;
    assert_eq!(slash.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(slash.header("allow").is_some());
    assert_eq!(slash.header("allow"), plain.header("allow"));

    assert_eq!(delete(&app, "/db/").await.status, StatusCode::OK);
    assert_eq!(get(&app, "/db/").await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        put(&app, "/db/", json!({})).await.status,
        StatusCode::CREATED
    );
    assert_eq!(get(&app, "/db/").await.json()["doc_count"], 0);
}

#[tokio::test]
async fn extra_slashes_name_the_same_resource() {
    let app = seeded().await;
    let rev = get(&app, "/db/d").await.json()["_rev"].clone();
    let rev = rev.as_str().unwrap();
    put(&app, &format!("/db/d/a.txt?rev={rev}"), json!("hello")).await;
    for (path, variants) in [
        ("/_all_dbs", vec!["/_all_dbs/", "//_all_dbs"]),
        ("/_session", vec!["/_session/"]),
        ("/", vec!["//", "///"]),
        ("/db", vec!["//db", "/db//", "//db//"]),
        ("/db/d", vec!["/db/d/", "/db//d", "//db///d//"]),
        ("/db/d/a.txt", vec!["/db/d/a.txt/", "/db/d//a.txt"]),
        ("/db/_design/x", vec!["/db/_design/x/", "/db/_design//x"]),
        ("/db/_local/l", vec!["/db/_local/l/", "/db//_local//l"]),
        ("/db/_all_docs", vec!["/db/_all_docs/"]),
        ("/db/_changes", vec!["/db/_changes/"]),
        ("/db/_security", vec!["/db/_security/"]),
    ] {
        let plain = get(&app, path).await;
        assert_eq!(plain.status, StatusCode::OK, "{path}");
        for variant in variants {
            let resp = get(&app, variant).await;
            assert_eq!(resp.status, StatusCode::OK, "{variant}");
            assert_eq!(resp.body, plain.body, "{variant}");
        }
    }
    let bulk = json!({"docs": [{"_id": "b"}]});
    assert_eq!(
        post(&app, "/db/_bulk_docs/", bulk).await.status,
        StatusCode::CREATED
    );
    let found = post(&app, "/db/_find/", json!({"selector": {"n": 1}})).await;
    assert_eq!(found.json()["docs"][0]["_id"], "d");
}

#[tokio::test]
async fn writes_through_extra_slashes_use_the_plain_name() {
    let app = app();
    put(&app, "/db/_local/a/", json!({"v": 1})).await;
    assert_eq!(get(&app, "/db/_local/a").await.json()["_id"], "_local/a");
    put(&app, "/db/doc/", json!({"v": 1})).await;
    assert_eq!(get(&app, "/db/doc").await.json()["_id"], "doc");
}

#[tokio::test]
async fn the_query_string_is_kept() {
    let app = seeded().await;
    let resp = get(&app, "/db/_all_docs/?limit=1&include_docs=true").await;
    let rows = resp.json()["rows"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert!(rows[0]["doc"].is_object());
    // Slashes in the query are not part of the path.
    let resp = get(&app, "/db/_all_docs/?key=%22d%22&x=a//b/").await;
    assert_eq!(resp.json()["rows"][0]["id"], "d");
}

#[tokio::test]
async fn an_encoded_slash_is_not_a_separator() {
    let app = app();
    let created = put(&app, "/db/e%2F", json!({"v": 1})).await.json();
    assert_eq!(created["id"], "e/");
    assert_eq!(get(&app, "/db/e%2F").await.json()["_id"], "e/");
    assert_eq!(get(&app, "/db/e%2F/").await.json()["_id"], "e/");
    assert_eq!(get(&app, "/db/e").await.status, StatusCode::NOT_FOUND);

    put(&app, "/db/f/b%2F", json!("x")).await;
    assert!(get(&app, "/db/f").await.json()["_attachments"]["b/"].is_object());
    assert_eq!(get(&app, "/db/f/b").await.status, StatusCode::NOT_FOUND);

    assert_eq!(get(&app, "/db%2F").await.status, StatusCode::NOT_FOUND);
}

/// `DELETE /{db}?rev=..` is a document delete that lost its id (PouchDB's
/// `db.remove({_id: '', _rev})`): it must not destroy the database.
#[tokio::test]
async fn deleting_the_database_with_a_rev_is_refused() {
    let app = seeded().await;
    for uri in [
        "/db?rev=1-abc",
        "/db/?rev=1-abc",
        "/db?rev=",
        "/db?rev",
        "/db?a=b&rev=x",
        "/other?rev=1-abc",
    ] {
        let resp = delete(&app, uri).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(
            resp.json(),
            json!({
                "error": "bad_request",
                "reason": "You tried to DELETE a database with a ?=rev parameter. \
                           Did you mean to DELETE a document instead?",
            }),
            "{uri}"
        );
    }
    assert_eq!(get(&app, "/db/d").await.json()["n"], 1);
    assert_eq!(delete(&app, "/db?other=1").await.status, StatusCode::OK);
}

#[tokio::test]
async fn fauxton_is_served_with_and_without_the_slash() {
    let app = app();
    let plain = get(&app, "/_utils").await;
    assert_eq!(plain.status, StatusCode::OK);
    let slash = get(&app, "/_utils/").await;
    assert_eq!(slash.status, StatusCode::OK);
    assert_eq!(slash.body, plain.body);
}
