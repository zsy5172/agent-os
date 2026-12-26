//! 记忆文件接口（15、16、17、A42）。业务逻辑在 `manage::memory`。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::Authed;
use super::{ApiError, ApiResult, AppState, Body};
use crate::manage::memory::{Pre, parse_file};
use crate::memory::MemoryFile;

pub async fn listing(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.memory_list(&a.actor(), &id).await?))
}

pub async fn workspace_usage(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.workspace_usage(&a.actor(), &id).await?))
}

pub async fn snapshot(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let inst = state.store.get_instance(&id)?;
    let auto = inst.auto_memory;
    let disk = state
        .ctl
        .with_ws(&id, move |ws| {
            ws.snapshot(auto).map_err(crate::manage::memory::mem_err)
        })
        .await?;
    let window = state.store.window_memory_snapshot(&id)?;
    Ok(Json(json!({
        "window": window.map(|(d, text, at)| json!({"digest": d, "text": text, "created_at": at})),
        "disk": disk,
    })))
}

async fn read(
    state: Arc<AppState>,
    a: Authed,
    id: String,
    f: MemoryFile,
) -> ApiResult<Json<Value>> {
    Ok(Json(state.ctl.memory_read(&a.actor(), &id, f).await?))
}

pub async fn read_agents(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    read(s, a, id, MemoryFile::Agents).await
}

pub async fn read_index(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    read(s, a, id, MemoryFile::Index).await
}

fn entry(name: &str) -> ApiResult<MemoryFile> {
    MemoryFile::parse(&format!("entries/{name}"))
        .ok_or_else(|| ApiError::bad_request("invalid_name", "条目名只允许小写字母、数字和连字符"))
}

pub async fn read_entry(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let f = entry(&name)?;
    read(s, a, id, f).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteReq {
    content: String,
}

fn precondition(headers: &HeaderMap) -> ApiResult<Pre> {
    let get = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().trim_matches('"').to_string())
    };
    match (get("if-match"), get("if-none-match")) {
        (Some(m), None) if m.len() == 64 && m.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(Pre::Match(m.to_ascii_lowercase()))
        }
        (None, Some(n)) if n == "*" => Ok(Pre::Create),
        (None, None) => Err(ApiError::new(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "改写需要 If-Match: <sha256>，新建需要 If-None-Match: *",
        )),
        _ => Err(ApiError::bad_request(
            "bad_precondition",
            "If-Match 或 If-None-Match 无效",
        )),
    }
}

async fn write(
    state: Arc<AppState>,
    a: Authed,
    id: String,
    f: MemoryFile,
    headers: HeaderMap,
    content: String,
) -> ApiResult<Response> {
    let pre = precondition(&headers)?;
    let body = state
        .ctl
        .memory_write(&a.actor(), &id, f, content, pre, None)
        .await?;
    let status = if body["created"].as_bool() == Some(true) {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(body)).into_response())
}

pub async fn write_agents(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    headers: HeaderMap,
    Body(req): Body<WriteReq>,
) -> ApiResult<Response> {
    write(s, a, id, MemoryFile::Agents, headers, req.content).await
}

pub async fn write_index(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    headers: HeaderMap,
    Body(req): Body<WriteReq>,
) -> ApiResult<Response> {
    write(s, a, id, MemoryFile::Index, headers, req.content).await
}

pub async fn write_entry(
    State(s): State<Arc<AppState>>,
    a: Authed,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
    Body(req): Body<WriteReq>,
) -> ApiResult<Response> {
    let f = entry(&name)?;
    write(s, a, id, f, headers, req.content).await
}

pub async fn delete_entry(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let f = entry(&name)?;
    let Pre::Match(version) = precondition(&headers)? else {
        return Err(ApiError::bad_request(
            "bad_precondition",
            "删除需要 If-Match: <sha256>",
        ));
    };
    Ok(Json(
        state
            .ctl
            .memory_delete(&a.actor(), &id, f, version, None)
            .await?,
    ))
}

/// 以 `console` 身份发送固定的整理请求（16）。
pub async fn tidy(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let v = state.ctl.memory_tidy(&a.actor(), &id, None).await?;
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionsQuery {
    file: Option<String>,
}

/// 管理 Agent 改写或删除前保存的旧版本（17）。
pub async fn versions(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Query(q): Query<VersionsQuery>,
) -> ApiResult<Json<Value>> {
    let file = match q.file.as_deref() {
        Some(f) => Some(parse_file(f)?.api_name()),
        None => None,
    };
    Ok(Json(state.ctl.memory_versions(
        &a.actor(),
        &id,
        file.as_deref(),
    )?))
}
