//! Codex 账号与后端会话的管理端接口（13）。业务逻辑在 `manage::codex`。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;

use super::auth::Authed;
use super::{ApiResult, AppState, Body};
use crate::manage::codex::{AccountReq, LoginReq};

pub async fn list_accounts(
    State(state): State<Arc<AppState>>,
    a: Authed,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.codex_accounts(&a.actor())?))
}

pub async fn create_account(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Body(req): Body<AccountReq>,
) -> ApiResult<Response> {
    let v = state.ctl.create_codex_account(&a.actor(), req)?;
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

pub async fn account(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.codex_account(&a.actor(), &id)?))
}

pub async fn delete_account(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    state.ctl.delete_codex_account(&a.actor(), &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(req): Body<LoginReq>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        state.ctl.login_codex_account(&a.actor(), &id, req).await?,
    ))
}

pub async fn logout(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.logout_codex_account(&a.actor(), &id).await?))
}

pub async fn backend(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.backend_view(&a.actor(), &id)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsQuery {
    after: Option<i64>,
    request: Option<i64>,
}

pub async fn events(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((id, sid)): Path<(String, String)>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Json<Value>> {
    let sid = sid
        .strip_prefix('s')
        .unwrap_or(&sid)
        .parse::<i64>()
        .map_err(|_| super::ApiError::not_found())?;
    Ok(Json(state.ctl.backend_events(
        &a.actor(),
        &id,
        sid,
        q.request,
        q.after.unwrap_or(0),
    )?))
}

pub async fn interrupt(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.interrupt_backend(&a.actor(), &id).await?))
}
