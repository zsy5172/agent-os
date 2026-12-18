//! 执行节点的管理端接口（18）。业务逻辑在 `manage::nodes`。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use serde_json::Value;

use super::auth::Authed;
use super::{ApiResult, AppState};

pub async fn list(State(state): State<Arc<AppState>>, a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.nodes(&a.actor())?))
}

pub async fn get(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.node(&a.actor(), &id)?))
}
