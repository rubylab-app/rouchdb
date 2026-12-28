use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};

use rouchdb::SecurityDocument;

use crate::auth::User;
use crate::error::AppError;
use crate::extract::JsonBody;
use crate::state::AppState;
use rouchdb_core::error::RouchError;

/// GET /{db}/_security — get database security document.
pub async fn get_security(
    State(state): State<AppState>,
    Path(db): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _open = state.open_db(&db).await?;

    let sec = state.db.get_security().await?;
    Ok(Json(serde_json::to_value(&sec).unwrap()))
}

/// PUT /{db}/_security — update database security document. Only for admins
/// of the server or the database.
pub async fn put_security(
    State(state): State<AppState>,
    user: User,
    Path(db): Path<String>,
    JsonBody(raw): JsonBody<serde_json::Value>,
) -> Result<Response, AppError> {
    let _open = state.open_db(&db).await?;
    if let Some(rejection) = user.db_admin_required(&state).await? {
        return Ok(rejection);
    }

    // Parse here (instead of via the extractor) so a malformed body yields the
    // standard CouchDB error JSON rather than axum's default rejection. Unknown
    // top-level fields are preserved via SecurityDocument::extra.
    let body: SecurityDocument = serde_json::from_value(raw)
        .map_err(|e| AppError(RouchError::BadRequest(format!("invalid security doc: {e}"))))?;

    state.db.put_security(body).await?;
    Ok(Json(serde_json::json!({"ok": true})).into_response())
}
