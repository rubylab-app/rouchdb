use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::json_required;
use crate::auth::User;
use crate::error::{AppError, task_failed};
use crate::state::AppState;

/// POST /{db}/_compact — compact the database.
///
/// Only for admins of the server or the database. Like CouchDB, the request must be sent as `application/json` (it has no
/// body), otherwise it is a 415.
pub async fn compact(
    State(state): State<AppState>,
    user: User,
    Path(db): Path<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let open = state.open_db(&db).await?;
    if let Some(rejection) = user.db_admin_required(&state).await? {
        return Ok(rejection);
    }
    if let Some(rejection) = json_required(&headers) {
        return Ok(rejection);
    }

    // In a task of its own, because a compaction does not stop when the
    // client goes away: until it ends it is listed, and the database open.
    let task = state.tasks.start_compaction(&db);
    tokio::spawn(async move {
        let _guards = (open, task);
        state.db.compact().await
    })
    .await
    .map_err(task_failed)??;
    Ok((StatusCode::ACCEPTED, Json(serde_json::json!({"ok": true}))).into_response())
}
