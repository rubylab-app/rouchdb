use axum::Json;
use axum::extract::State;

use crate::state::AppState;

/// GET /_active_tasks — list the running compactions, the only long-running
/// work of the server.
pub async fn get_active_tasks(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(state.tasks.list().into())
}
