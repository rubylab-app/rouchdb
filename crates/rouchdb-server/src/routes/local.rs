use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use rouchdb::{BulkDocsOptions, Document};
use rouchdb_core::error::RouchError;

use super::document::resolve_rev;
use super::set_location;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Deserialize, Default)]
pub struct LocalQuery {
    pub rev: Option<String>,
}

fn missing() -> AppError {
    AppError(RouchError::NotFound("missing".into()))
}

/// GET /{db}/_local/{id} — read a local (non-replicated) document.
pub async fn get_local(
    State(state): State<AppState>,
    Path((db, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _open = state.open_db(&db).await?;
    let stored = match state.db.adapter().get_local(&id).await {
        Ok(doc) => doc,
        Err(RouchError::NotFound(_)) => return Err(missing()),
        Err(e) => return Err(AppError(e)),
    };

    let mut obj = match stored {
        serde_json::Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    let rev = obj
        .remove("_rev")
        .and_then(|r| r.as_str().map(String::from))
        .unwrap_or_else(|| "0-1".to_string());
    obj.remove("_id");
    let mut doc = serde_json::Map::new();
    doc.insert("_id".into(), format!("_local/{id}").into());
    doc.insert("_rev".into(), rev.into());
    doc.extend(obj);
    Ok(Json(serde_json::Value::Object(doc)))
}

/// PUT /{db}/_local/{id} — write a local document, or delete it with
/// `_deleted: true`.
///
/// The rules are those of [`rouchdb_core::write::plan_local_write`], which
/// `_bulk_docs` uses too: there is no conflict check, and deleting a missing
/// document succeeds. The adapter is called directly, so that plugins do not
/// see local writes.
pub async fn put_local(
    State(state): State<AppState>,
    Path((db, id)): Path<(String, String)>,
    Query(query): Query<LocalQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    let _open = state.open_db(&db).await?;
    let mut obj = super::json_object_body(&body)?;

    let body_rev = match obj.remove("_rev") {
        None => None,
        Some(serde_json::Value::String(rev)) => Some(rev),
        Some(_) => {
            return Err(AppError(RouchError::BadRequest(
                "Invalid rev format".into(),
            )));
        }
    };
    if let Some(rev) = resolve_rev(query.rev, body_rev, &headers)? {
        obj.insert("_rev".into(), rev.into());
    }
    let local_id = format!("_local/{id}");
    obj.insert("_id".into(), local_id.clone().into());
    let doc = Document::from_json(serde_json::Value::Object(obj))?;
    let status = super::put_status(doc.deleted);

    let result = state
        .db
        .adapter()
        .bulk_docs(vec![doc], BulkDocsOptions::new())
        .await?
        .pop()
        .ok_or_else(|| AppError(RouchError::DatabaseError("no write result".into())))?;
    let result = super::write_result(result)?;

    let mut resp = (
        status,
        Json(serde_json::json!({
            "ok": true,
            "id": local_id,
            "rev": result.rev,
        })),
    )
        .into_response();
    set_location(&mut resp, &headers, &[&db, &local_id]);
    Ok(resp)
}

/// DELETE /{db}/_local/{id} — remove a local document.
pub async fn delete_local(
    State(state): State<AppState>,
    Path((db, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _open = state.open_db(&db).await?;
    match state.db.adapter().remove_local(&id).await {
        Ok(()) => Ok(Json(serde_json::json!({
            "ok": true,
            "id": format!("_local/{id}"),
            "rev": "0-0",
        }))),
        Err(RouchError::NotFound(_)) => Err(missing()),
        Err(e) => Err(AppError(e)),
    }
}
