//! Requests of users other than the server admin. The server only
//! authenticates the admin; an application that embeds the router can supply
//! other users with a layer that inserts a `UserContext`.

mod common;

use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use base64::Engine;
use common::*;
use rouchdb::{Database, Denial, DocValidator, Plugin, SecurityDocument, UserContext, Validation};
use rouchdb_server::ServerConfig;
use rouchdb_server::auth::AdminCredentials;
use serde_json::{Value, json};

/// `app` as `user` sees it.
fn as_user(app: &Router, user: UserContext) -> Router {
    app.clone().layer(axum::Extension(user))
}

fn bob() -> UserContext {
    UserContext::new("bob", ["writer"])
}

/// Denies what the document asks for, with the user in the reason.
struct Policy;

impl DocValidator for Policy {
    fn validate(&self, write: &Validation<'_>) -> Result<(), Denial> {
        let user = format!("{:?} {:?}", write.user.name, write.user.roles);
        match write.new.data["deny"].as_str() {
            Some("forbidden") => Err(Denial::Forbidden(user)),
            Some("unauthorized") => Err(Denial::Unauthorized(user)),
            _ => Ok(()),
        }
    }
}

impl Plugin for Policy {
    fn name(&self) -> &str {
        "policy"
    }

    fn validator(&self) -> Option<Arc<dyn DocValidator>> {
        Some(Arc::new(Policy))
    }
}

fn validated_app() -> Router {
    let db = Database::memory(DB).with_plugin(Arc::new(Policy));
    app_with(Arc::new(db), &config())
}

/// The status, error and reason of a refused request.
fn refusal(resp: &Resp) -> (u16, String, String) {
    let body = resp.json();
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    (resp.status.as_u16(), text("error"), text("reason"))
}

fn unauthorized(reason: &str) -> (u16, String, String) {
    (401, "unauthorized".into(), reason.into())
}

fn forbidden(reason: &str) -> (u16, String, String) {
    (403, "forbidden".into(), reason.into())
}

#[tokio::test]
async fn every_write_route_passes_the_user_to_the_validators() {
    let app = validated_app();
    assert_eq!(put(&app, "/db/old", json!({})).await.status, 201);
    let rev = get(&app, "/db/old").await.json()["_rev"].clone();
    let rev = rev.as_str().unwrap();
    let bobs = as_user(&app, bob());
    let reason = r#"Some("bob") ["writer"]"#;

    let deny = |kind: &str| json!({"deny": kind});
    for (method, uri) in [
        (Method::PUT, "/db/a".to_string()),
        (Method::PUT, format!("/db/old?rev={rev}")),
        (Method::POST, "/db".to_string()),
    ] {
        let resp = call(&bobs, method.clone(), &uri, Some(deny("forbidden"))).await;
        assert_eq!(refusal(&resp), forbidden(reason), "{method} {uri}");
        // `RouchError::Unauthorized` does not carry the reason.
        let resp = call(&bobs, method.clone(), &uri, Some(deny("unauthorized"))).await;
        assert_eq!(resp.status, 401, "{method} {uri}");
        assert_eq!(resp.json()["error"], "unauthorized", "{method} {uri}");
    }

    let docs = json!([
        {"_id": "f", "deny": "forbidden"},
        {"_id": "u", "deny": "unauthorized"},
        {"_id": "ok"},
    ]);
    let resp = post(&bobs, "/db/_bulk_docs", json!({"docs": docs})).await;
    assert_eq!(resp.status, 201);
    let results = resp.json();
    assert_eq!(
        results[0],
        json!({"id": "f", "error": "forbidden", "reason": reason})
    );
    assert_eq!(
        results[1],
        json!({"id": "u", "error": "unauthorized", "reason": reason})
    );
    assert_eq!(results[2]["ok"], true);

    // Replicated writes only list the failures.
    let docs = json!([
        {"_id": "f", "_rev": "1-a", "deny": "forbidden"},
        {"_id": "ok2", "_rev": "1-a"},
    ]);
    let body = json!({"new_edits": false, "docs": docs});
    let resp = post(&bobs, "/db/_bulk_docs", body).await;
    assert_eq!(
        (resp.status, resp.json()),
        (
            StatusCode::CREATED,
            json!([{"id": "f", "error": "forbidden", "reason": reason}])
        )
    );
    assert_eq!(get(&app, "/db/f").await.status, 404);
    assert_eq!(get(&app, "/db/ok2").await.status, 200);

    // Without a layer the user is the server admin.
    let resp = put(&app, "/db/a", deny("forbidden")).await;
    assert_eq!(refusal(&resp), forbidden(r#"None ["_admin"]"#));
}

#[tokio::test]
async fn the_configured_admin_is_the_user() {
    let config = ServerConfig {
        admin: Some(AdminCredentials::parse("root:pw").unwrap()),
        ..config()
    };
    let db = Database::memory(DB).with_plugin(Arc::new(Policy));
    let app = app_with(Arc::new(db), &config);
    let basic = base64::engine::general_purpose::STANDARD.encode("root:pw");
    let req = axum::http::Request::builder()
        .method(Method::PUT)
        .uri("/db/a")
        .header("authorization", format!("Basic {basic}"))
        .body(r#"{"deny": "forbidden"}"#.into())
        .unwrap();
    let resp = send(&app, req).await;
    assert_eq!(refusal(&resp), forbidden(r#"Some("root") ["_admin"]"#));

    // A user supplied by an outer layer needs no credentials here, and gets
    // no more rights than their own.
    assert_eq!(put(&app, "/db/b", json!({})).await.status, 401);
    let bobs = as_user(&app, bob());
    assert_eq!(put(&bobs, "/db/b", json!({})).await.status, 201);
    assert_eq!(delete(&bobs, "/db").await.status, 401);
    // The public routes work without a user.
    assert_eq!(get(&app, "/").await.status, 200);
}

#[tokio::test]
async fn design_documents_need_an_admin() {
    const REASON: &str = "You are not a db or server admin.";
    let app = app();
    assert_eq!(put(&app, "/db/_design/d", json!({})).await.status, 201);
    let rev = get(&app, "/db/_design/d").await.json()["_rev"].clone();
    let rev = rev.as_str().unwrap();
    let index = json!({"index": {"fields": ["a"]}, "ddoc": "i", "name": "n"});
    assert_eq!(post(&app, "/db/_index", index.clone()).await.status, 200);

    let anonymous = as_user(&app, UserContext::anonymous());
    let bobs = as_user(&app, bob());
    let attachment = format!("/db/_design%2Fd/att?rev={rev}");
    let other = json!({"index": {"fields": ["b"]}, "ddoc": "i", "name": "m"});
    for (method, uri, body) in [
        (Method::PUT, "/db/_design/e", Some(json!({}))),
        (Method::DELETE, &format!("/db/_design/d?rev={rev}"), None),
        (Method::POST, "/db/_index", Some(other)),
        (Method::DELETE, "/db/_index/i/json/n", None),
        (Method::PUT, &attachment, Some(json!({}))),
        (Method::PUT, "/db/_design%2Fnew/att", Some(json!({}))),
    ] {
        let resp = call(&bobs, method.clone(), uri, body.clone()).await;
        assert_eq!(refusal(&resp), forbidden(REASON), "{method} {uri}");
        let resp = call(&anonymous, method.clone(), uri, body).await;
        assert_eq!(resp.status, 401, "{method} {uri}");
    }
    let docids = json!({"docids": ["i"]});
    let resp = post(&bobs, "/db/_index/_bulk_delete", docids).await;
    assert_eq!(resp.json()["success"], json!([]));
    let indexes = get(&app, "/db/_index").await.json();
    assert_eq!(indexes["total_rows"], 2, "{indexes}");

    let mut security = SecurityDocument::default();
    security.admins.names = vec!["bob".into()];
    let security = serde_json::to_value(security).unwrap();
    assert_eq!(put(&app, "/db/_security", security).await.status, 200);
    assert_eq!(put(&bobs, "/db/_design/e", json!({})).await.status, 201);
}

#[tokio::test]
async fn administrative_routes_need_an_admin() {
    let app = app();
    assert_eq!(put(&app, "/db/a", json!({})).await.status, 201);
    let anonymous = as_user(&app, UserContext::anonymous());
    let bobs = as_user(&app, bob());

    // The database name, the query and the body do not matter: as in
    // CouchDB, the user is checked first.
    let server = [
        (Method::PUT, "/db", None),
        (Method::PUT, "/other", None),
        (Method::DELETE, "/db", None),
        (Method::DELETE, "/other", None),
        (Method::DELETE, "/db?rev=1-a", None),
        (Method::POST, "/db/_purge", Some(json!({"a": ["1-a"]}))),
        (Method::POST, "/other/_purge", Some(json!([]))),
    ];
    let database = [
        (Method::POST, "/db/_compact", Some(json!({}))),
        (Method::POST, "/db/_compact", None),
        (Method::PUT, "/db/_security", Some(json!({}))),
    ];
    for user in [&anonymous, &bobs] {
        for (method, uri, body) in server.clone() {
            let resp = call(user, method.clone(), uri, body).await;
            let expected = unauthorized("You are not a server admin.");
            assert_eq!(refusal(&resp), expected, "{method} {uri}");
        }
        for (method, uri, body) in database.clone() {
            let resp = call(user, method.clone(), uri, body).await;
            let expected = unauthorized("You are not a server or db admin.");
            assert_eq!(refusal(&resp), expected, "{method} {uri}");
        }
        for uri in ["/other/_compact", "/other/_security"] {
            let method = if uri.ends_with("compact") {
                Method::POST
            } else {
                Method::PUT
            };
            assert_eq!(call(user, method, uri, Some(json!({}))).await.status, 404);
        }
    }
    assert_eq!(get(&app, "/db/a").await.status, 200);

    // An admin of the database is not one of the server.
    let security = json!({"admins": {"roles": ["writer"]}});
    assert_eq!(put(&app, "/db/_security", security).await.status, 200);
    assert_eq!(post(&bobs, "/db/_compact", json!({})).await.status, 202);
    assert_eq!(put(&bobs, "/db", json!({})).await.status, 401);
    assert_eq!(delete(&bobs, "/db").await.status, 401);
    assert_eq!(post(&bobs, "/db/_purge", json!({})).await.status, 401);
    let resp = put(&bobs, "/db/_security", json!({})).await;
    assert_eq!(
        (resp.status, resp.json()),
        (StatusCode::OK, json!({"ok": true}))
    );
    // That removed bob's rights.
    assert_eq!(put(&bobs, "/db/_security", json!({})).await.status, 401);
}

#[tokio::test]
async fn the_session_reports_the_user() {
    let app = app();
    let user = |resp: Resp| resp.json()["userCtx"].clone();
    let bobs = as_user(&app, bob());
    assert_eq!(
        user(get(&bobs, "/_session").await),
        json!({"name": "bob", "roles": ["writer"]})
    );
    let anonymous = as_user(&app, UserContext::anonymous());
    let session = get(&anonymous, "/_session").await.json();
    assert_eq!(session["userCtx"], json!({"name": null, "roles": []}));
    assert_eq!(session["info"].get("authenticated"), None);
    assert_eq!(
        user(get(&app, "/_session").await),
        json!({"name": "admin", "roles": ["_admin"]})
    );
}

fn remove_rev(result: &mut Value) {
    if let Some(result) = result.as_object_mut() {
        result.remove("rev");
    }
}

/// The answers to an anonymous user, compared with CouchDB's.
#[tokio::test]
#[ignore = "requires CouchDB"]
async fn anonymous_requests_match_couchdb() {
    let admin_url = std::env::var("COUCHDB_URL")
        .unwrap_or_else(|_| "http://admin:password@localhost:15984".into());
    let mut anonymous_url = reqwest::Url::parse(&admin_url).unwrap();
    anonymous_url.set_username("").unwrap();
    anonymous_url.set_password(None).unwrap();
    let anonymous_url = anonymous_url.as_str().trim_end_matches('/').to_string();
    let name = format!("rouchdb_test_users_{}", uuid::Uuid::new_v4().simple());
    let couch_admin = format!("{}/{name}", admin_url.trim_end_matches('/'));

    let admin = app_with(
        Arc::new(Database::memory(&name)),
        &ServerConfig {
            db_name: name.clone(),
            ..Default::default()
        },
    );
    let ours = serve(as_user(&admin, UserContext::anonymous())).await;
    let client = reqwest::Client::new();
    let send = async |method: Method, url: String, body: &Value| {
        let resp = client
            .request(method, url)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap();
        (status, body)
    };

    assert_eq!(
        send(Method::PUT, couch_admin.clone(), &json!({})).await.0,
        201
    );
    // Without members, anyone can read and write the database.
    let security = format!("{couch_admin}/_security");
    assert_eq!(send(Method::PUT, security, &json!({})).await.0, 200);

    let mut mismatches = Vec::new();
    for (method, path, body) in [
        (Method::PUT, format!("/{name}"), json!({})),
        (Method::PUT, format!("/{name}_other"), json!({})),
        (Method::DELETE, format!("/{name}"), json!({})),
        (Method::DELETE, format!("/{name}_other"), json!({})),
        (Method::DELETE, format!("/{name}?rev=1-a"), json!({})),
        (Method::POST, format!("/{name}/_purge"), json!({})),
        (Method::POST, format!("/{name}_other/_purge"), json!({})),
        (Method::POST, format!("/{name}/_compact"), json!({})),
        (Method::POST, format!("/{name}_other/_compact"), json!({})),
        (Method::PUT, format!("/{name}_other/_security"), json!({})),
        (Method::PUT, format!("/{name}/a"), json!({"v": 1})),
        (Method::PUT, format!("/{name}/_local/a"), json!({})),
        (
            Method::POST,
            format!("/{name}/_bulk_docs"),
            json!({"docs": [{"_id": "_design/a"}, {"_id": "a"}, {"_id": "b", "v": 1}]}),
        ),
        (
            Method::POST,
            format!("/{name}/_bulk_docs"),
            json!({"new_edits": false, "docs": [
                {"_id": "_design/a", "_rev": "1-abc"},
                {"_id": "c", "_rev": "1-abc"},
            ]}),
        ),
        (Method::GET, format!("/{name}/_design/a"), json!({})),
    ] {
        let mut couch = send(method.clone(), format!("{anonymous_url}{path}"), &body).await;
        let mut mine = send(method.clone(), format!("http://{ours}{path}"), &body).await;
        // The hashes of the revisions differ, and CouchDB adds the revision
        // to the failures of replicated writes.
        for (_, body) in [&mut couch, &mut mine] {
            match body {
                Value::Array(results) => results.iter_mut().for_each(remove_rev),
                other => remove_rev(other),
            }
        }
        if couch != mine {
            mismatches.push(format!(
                "{method} {path}\n  couchdb: {couch:?}\n  rouchdb: {mine:?}"
            ));
        }
    }
    let _ = client.delete(&couch_admin).send().await;
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
