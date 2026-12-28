use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rouchdb_core::error::RouchError;
use serde_json::json;

use super::set_location;
use crate::auth::{ServerAdmin, User};
use crate::error::{AppError, task_failed};
use crate::extract::JsonBody;
use crate::state::{AppState, db_not_found};

/// GET /{db} — database info with CouchDB-compatible fields.
pub async fn get_db_info(
    State(state): State<AppState>,
    Path(db): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _open = state.open_db(&db).await?;

    let info = state.db.info().await?;
    let uuid = state.uuid().await?;
    Ok(Json(serde_json::json!({
        "db_name": info.db_name,
        "doc_count": info.doc_count,
        "doc_del_count": info.doc_del_count,
        "update_seq": info.update_seq,
        "purge_seq": info.purge_seq.unwrap_or_default(),
        "compact_running": state.tasks.compact_running(),
        "disk_size": 0,
        "data_size": 0,
        "instance_start_time": "0",
        "disk_format_version": 8,
        "committed_update_seq": info.update_seq,
        "compacted_seq": 0,
        "uuid": uuid,
        "sizes": {
            "file": 0,
            "external": 0,
            "active": 0,
        },
        "props": {},
    })))
}

/// PUT /{db} — create the database.
///
/// In single-db mode the database exists from startup, so this only succeeds
/// after a `DELETE /{db}` (201, the database is back and empty); otherwise it
/// is CouchDB's 412 `file_exists`. Other names cannot be created.
pub async fn put_db(
    _: ServerAdmin,
    State(state): State<AppState>,
    Path(db): Path<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if db != state.db_name {
        return Err(AppError(RouchError::BadRequest(format!(
            "Cannot create database {db}: single-db mode"
        ))));
    }
    // Clients such as PouchDB try to create the database whenever they open
    // it: do not wait for the running requests just to refuse that.
    let exists = state.lifecycle.read().await.exists;
    if exists || std::mem::replace(&mut state.lifecycle.write().await.exists, true) {
        return Err(AppError(RouchError::DatabaseExists(
            "The database could not be created, the file already exists.".into(),
        )));
    }
    let mut resp = (StatusCode::CREATED, Json(json!({"ok": true}))).into_response();
    set_location(&mut resp, &headers, &[&db]);
    Ok(resp)
}

/// DELETE /{db} — delete the database: its data is destroyed and every
/// database route answers 404 until a `PUT /{db}` creates it again.
///
/// It waits for the requests that are using the database, and the ones that
/// arrive meanwhile wait for it. Once started it finishes even if the client
/// goes away.
///
/// The server keeps serving the same storage, so a restart brings the (empty)
/// database back.
///
/// With `?rev` it is a 400, as in CouchDB: such a request usually comes from
/// a document delete whose id is empty.
pub async fn delete_db(
    _: ServerAdmin,
    State(state): State<AppState>,
    Path(db): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Json<serde_json::Value>, AppError> {
    if query.iter().any(|(name, _)| name == "rev") {
        return Err(AppError(RouchError::BadRequest(
            "You tried to DELETE a database with a ?=rev parameter. Did you mean to DELETE a \
             document instead?"
                .into(),
        )));
    }
    if db != state.db_name {
        return Err(db_not_found());
    }
    tokio::spawn(async move {
        let mut lifecycle = state.lifecycle.write().await;
        if !lifecycle.exists {
            return Err(db_not_found());
        }
        // If destroying it fails, the database is still there.
        state.db.destroy().await?;
        lifecycle.exists = false;
        lifecycle.generation += 1;
        drop(lifecycle);
        // Here and not in the `notify_writes` middleware, which stops with
        // the request.
        state.notify_feeds();
        Ok(())
    })
    .await
    .map_err(task_failed)??;
    Ok(Json(json!({"ok": true})))
}

/// POST /{db} — create a new document with auto-generated ID.
pub async fn post_doc(
    State(state): State<AppState>,
    user: User,
    Path(db): Path<String>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<serde_json::Value>,
) -> Result<Response, AppError> {
    let _open = state.open_db(&db).await?;
    let database = user.database(&state);

    let result = database.post(body).await?;
    let mut resp = (
        StatusCode::CREATED,
        Json(json!({
            "ok": result.ok,
            "id": result.id,
            "rev": result.rev,
        })),
    )
        .into_response();
    set_location(&mut resp, &headers, &[&db, &result.id]);
    Ok(resp)
}
