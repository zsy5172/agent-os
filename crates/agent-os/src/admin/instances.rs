//! 实例的列表、新建、修改与生命周期操作（16、17、A39）。业务逻辑在 `manage`，
//! 这里只解析 HTTP 请求。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;

use super::auth::Authed;
use super::{ApiError, ApiResult, AppState, Body};
use crate::manage::instances::{CreateReq, OpReq, PatchReq};
use crate::store::Operation;

pub async fn meta(State(state): State<Arc<AppState>>, _a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.meta()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    archived: Option<bool>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    a: Authed,
    axum::extract::Query(q): axum::extract::Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        state.ctl.list(&a.actor(), q.archived.unwrap_or(false))?,
    ))
}

/// 可选的 `Idempotency-Key` 头。
fn optional_key(headers: &HeaderMap) -> ApiResult<Option<String>> {
    match headers.get("idempotency-key") {
        None => Ok(None),
        Some(v) => {
            let k = v.to_str().unwrap_or("").to_string();
            crate::manage::valid_key(&k)?;
            Ok(Some(k))
        }
    }
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    a: Authed,
    headers: HeaderMap,
    Body(req): Body<CreateReq>,
) -> ApiResult<Response> {
    let key = optional_key(&headers)?;
    let (body, created) = state.ctl.create(&a.actor(), req, key.as_deref())?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(body)).into_response())
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.show(&a.actor(), &id)?))
}

fn if_match_rev(headers: &HeaderMap) -> Result<i64, ApiError> {
    let v = headers.get("if-match").ok_or_else(|| {
        ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "修改配置需要 If-Match: <config_rev>",
        )
    })?;
    v.to_str()
        .ok()
        .map(|s| s.trim().trim_matches('"'))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ApiError::bad_request("bad_precondition", "If-Match 须为 config_rev 整数"))
}

pub async fn patch(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    headers: HeaderMap,
    Body(req): Body<PatchReq>,
) -> ApiResult<Json<Value>> {
    let rev = if_match_rev(&headers)?;
    let key = optional_key(&headers)?;
    Ok(Json(state.ctl.update(
        &a.actor(),
        &id,
        rev,
        req,
        key.as_deref(),
    )?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperateReq {
    kind: String,
    force: Option<bool>,
    /// 重建系统需要 `true`。
    confirm: Option<bool>,
    /// 归档需要输入实例显示名。
    confirm_name: Option<String>,
}

pub async fn operate(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    headers: HeaderMap,
    Body(req): Body<OperateReq>,
) -> ApiResult<Response> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|k| !k.is_empty() && k.len() <= 128 && k.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| {
            ApiError::bad_request(
                "idempotency_key_required",
                "需要 Idempotency-Key 头（1 到 128 个可见 ASCII 字符）",
            )
        })?
        .to_string();
    let inst = state.store.get_instance(&id)?;
    match req.kind.as_str() {
        "reset" if req.confirm != Some(true) => {
            return Err(ApiError::bad_request(
                "confirmation_required",
                "重建系统需要 confirm: true",
            ));
        }
        "archive" if req.confirm_name.as_deref() != Some(inst.name.as_str()) => {
            return Err(ApiError::bad_request(
                "confirmation_required",
                "归档需要在 confirm_name 中输入实例显示名",
            ));
        }
        _ => {}
    }
    let (op, _) = state.ctl.operate(
        &a.actor(),
        &id,
        OpReq {
            kind: req.kind,
            force: req.force,
        },
        &key,
    )?;
    Ok((StatusCode::ACCEPTED, Json(op)).into_response())
}

pub async fn operation(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(op): Path<String>,
) -> ApiResult<Json<Operation>> {
    Ok(Json(state.ctl.operation(&a.actor(), &op)?))
}

/// 下一次请求的系统提示词与记忆快照。当前窗口已有快照时用已保存的快照，否则按磁盘现状生成。
pub async fn prompt_preview(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.prompt_preview(&a.actor(), &id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManageReq {
    can_manage: bool,
}

/// 授予或收回管理权（17）。
pub async fn set_manager(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(req): Body<ManageReq>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.set_manager(
        &a.actor(),
        &id,
        req.can_manage,
    )?))
}

pub async fn revisions(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.revisions(&a.actor(), &id)?))
}

pub async fn restore_revision(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((id, rev)): Path<(String, i64)>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let current = if_match_rev(&headers)?;
    Ok(Json(state.ctl.restore_revision(
        &a.actor(),
        &id,
        rev,
        current,
    )?))
}

pub async fn unarchive(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.unarchive(&a.actor(), &id)?))
}

pub async fn peer_pauses(State(state): State<Arc<AppState>>, a: Authed) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.pauses(&a.actor())?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeReq {
    a: String,
    b: String,
}

pub async fn resume_peers(
    State(state): State<Arc<AppState>>,
    a: Authed,
    headers: HeaderMap,
    Body(req): Body<ResumeReq>,
) -> ApiResult<Json<Value>> {
    let key = optional_key(&headers)?;
    Ok(Json(
        state
            .ctl
            .resume(&a.actor(), &req.a, &req.b, key.as_deref())
            .await?,
    ))
}

/// 列表和实时推送用的摘要。
pub(super) fn summary(state: &AppState, i: &crate::store::Instance) -> ApiResult<Value> {
    state.ctl.summary(i)
}

/// 收回实例为自己的 `target` 端口申请的网页端口。
pub async fn close_port(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((id, target)): Path<(String, u16)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.close_port(&a.actor(), &id, target).await?))
}
