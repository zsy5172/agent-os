//! 记忆文件接口（15、16、A42）。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::Authed;
use super::timeline::post_console;
use super::{ApiError, ApiResult, AppState, Body, audit};
use crate::memory::{self, MemoryError, MemoryFile, Precondition, Workspace};
use crate::util::random_id;

fn mem_err(e: MemoryError) -> ApiError {
    match e {
        MemoryError::NotFound => ApiError::new(StatusCode::NOT_FOUND, "not_found", "文件不存在"),
        MemoryError::Problem(p) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_regular_file",
            p.to_string(),
        )
        .with(json!({"reason": p})),
        MemoryError::Conflict(cur) => {
            ApiError::conflict("version_conflict", "文件已被修改，请合并后重试")
                .with(json!({"current": *cur}))
        }
        MemoryError::TooLarge => ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "单个文件不能超过 256 KB",
        ),
        MemoryError::Exists => {
            ApiError::new(StatusCode::PRECONDITION_FAILED, "exists", "文件已存在")
        }
        MemoryError::Io(e) => ApiError::internal(e),
    }
}

/// 在实例的工作区上执行一段阻塞的文件操作，同一实例串行。
async fn with_ws<T: Send + 'static>(
    state: &Arc<AppState>,
    id: &str,
    f: impl FnOnce(&Workspace) -> Result<T, MemoryError> + Send + 'static,
) -> ApiResult<T> {
    let inst = state.store.get_instance(id)?;
    let path = state.store.workspace_path(&inst.workspace_id);
    let lock = state.mem_locks.get(id);
    tokio::task::spawn_blocking(move || {
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let ws = Workspace::open(&path)?;
        f(&ws)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(mem_err)
}

pub async fn listing(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let inst = state.store.get_instance(&id)?;
    let list = with_ws(&state, &id, |ws| Ok(ws.list())).await?;
    let window = state.store.latest_memory_snapshot(&id)?;
    Ok(Json(json!({
        "auto_memory": inst.auto_memory,
        "config_rev": inst.config_rev,
        "agents": list.agents,
        "index": list.index,
        "entries": list.entries,
        "directory_problem": list.directory_problem,
        "window_snapshot": window.map(|(d, _, at)| json!({"digest": d, "created_at": at})),
        "limits": {
            "file_bytes": memory::MAX_FILE,
            "agents_snapshot_bytes": memory::AGENTS_LIMIT,
            "index_snapshot_lines": memory::INDEX_LINE_LIMIT,
            "index_snapshot_bytes": memory::INDEX_BYTE_LIMIT,
        },
    })))
}

pub async fn snapshot(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let inst = state.store.get_instance(&id)?;
    let auto = inst.auto_memory;
    let disk = with_ws(&state, &id, move |ws| Ok(ws.snapshot(auto))).await?;
    let window = state.store.latest_memory_snapshot(&id)?;
    Ok(Json(json!({
        "window": window.map(|(d, text, at)| json!({"digest": d, "text": text, "created_at": at})),
        "disk": disk,
    })))
}

async fn read(state: Arc<AppState>, id: String, f: MemoryFile) -> ApiResult<Json<Value>> {
    let c = with_ws(&state, &id, move |ws| ws.read(&f)).await?;
    Ok(Json(serde_json::to_value(c).map_err(ApiError::internal)?))
}

pub async fn read_agents(
    State(s): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    read(s, id, MemoryFile::Agents).await
}

pub async fn read_index(
    State(s): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    read(s, id, MemoryFile::Index).await
}

fn entry(name: &str) -> ApiResult<MemoryFile> {
    MemoryFile::parse(&format!("entries/{name}"))
        .ok_or_else(|| ApiError::bad_request("invalid_name", "条目名只允许小写字母、数字和连字符"))
}

pub async fn read_entry(
    State(s): State<Arc<AppState>>,
    _a: Authed,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let f = entry(&name)?;
    read(s, id, f).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteReq {
    content: String,
}

enum Pre {
    Match(String),
    NoneMatch,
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
        (None, Some(n)) if n == "*" => Ok(Pre::NoneMatch),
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

fn changed(state: &AppState, id: &str, f: &MemoryFile, action: &str) {
    let payload = json!({"kind": "memory.changed", "path": f.display_path(), "action": action});
    if let Err(e) = state.store.record_system(id, payload, true, false) {
        tracing::warn!("记录 memory.changed 失败：{e}");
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
    let inst = state.store.get_instance(&id)?;
    if inst.archived {
        return Err(ApiError::conflict("archived", "实例已归档"));
    }
    let creating = matches!(pre, Pre::NoneMatch);
    let f2 = f.clone();
    let res = with_ws(&state, &id, move |ws| {
        let out = match &pre {
            Pre::Match(v) => ws.write(&f2, &content, Precondition::IfMatch(v))?,
            Pre::NoneMatch => ws.write(&f2, &content, Precondition::IfNoneMatch)?,
        };
        // 新建条目时在索引末尾追加一行（16）。
        let mut index_updated = false;
        if let (MemoryFile::Entry(name), Pre::NoneMatch) = (&f2, &pre) {
            let line = memory::index_line(name, &content);
            match ws.read(&MemoryFile::Index) {
                Ok(idx) => {
                    let new = memory::index_append(&idx.content, &line);
                    ws.write(&MemoryFile::Index, &new, Precondition::IfMatch(&idx.sha256))?;
                }
                Err(MemoryError::NotFound) => {
                    ws.write(
                        &MemoryFile::Index,
                        &memory::index_append("", &line),
                        Precondition::IfNoneMatch,
                    )?;
                }
                Err(e) => return Err(e),
            }
            index_updated = true;
        }
        Ok((out, index_updated))
    })
    .await;
    let (content, index_updated) = match res {
        Ok(v) => v,
        Err(e) => {
            audit::record(
                &state,
                &a.ctx,
                Some(&a.token_hash),
                "memory.write",
                Some(&id),
                "rejected",
                json!({"file": f.api_name(), "error": e.code}),
            );
            return Err(e);
        }
    };
    changed(&state, &id, &f, if creating { "create" } else { "update" });
    audit::record(
        &state,
        &a.ctx,
        Some(&a.token_hash),
        "memory.write",
        Some(&id),
        "success",
        json!({"file": f.api_name(), "bytes": content.size, "sha256": content.sha256}),
    );
    let warnings = snapshot_warning(&f, &content.content);
    let status = if creating {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut body = serde_json::to_value(&content).map_err(ApiError::internal)?;
    body["index_updated"] = json!(index_updated);
    body["snapshot_warning"] = json!(warnings);
    Ok((status, Json(body)).into_response())
}

/// 保存成功但超出快照上限时的提示（16）。
fn snapshot_warning(f: &MemoryFile, content: &str) -> Option<String> {
    match f {
        MemoryFile::Agents if content.len() > memory::AGENTS_LIMIT => Some(format!(
            "快照只显示前 {} 字节，其余部分 Agent 需要用 cat 查看",
            memory::AGENTS_LIMIT
        )),
        MemoryFile::Index => {
            let lines = content.lines().count();
            (lines > memory::INDEX_LINE_LIMIT || content.len() > memory::INDEX_BYTE_LIMIT).then(
                || {
                    format!(
                        "快照只显示索引的前 {} 行且不超过 {} 字节",
                        memory::INDEX_LINE_LIMIT,
                        memory::INDEX_BYTE_LIMIT
                    )
                },
            )
        }
        _ => None,
    }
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
    let inst = state.store.get_instance(&id)?;
    if inst.archived {
        return Err(ApiError::conflict("archived", "实例已归档"));
    }
    let f2 = f.clone();
    let n = name.clone();
    let index_line_removed = with_ws(&state, &id, move |ws| {
        ws.delete(&f2, &version)?;
        match ws.read(&MemoryFile::Index) {
            Ok(idx) => {
                let (new, removed) = memory::index_remove(&idx.content, &n);
                if removed {
                    ws.write(&MemoryFile::Index, &new, Precondition::IfMatch(&idx.sha256))?;
                }
                Ok(removed)
            }
            Err(MemoryError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    })
    .await?;
    changed(&state, &id, &f, "delete");
    audit::record(
        &state,
        &a.ctx,
        Some(&a.token_hash),
        "memory.delete",
        Some(&id),
        "success",
        json!({"file": f.api_name(), "index_line_removed": index_line_removed}),
    );
    Ok(Json(json!({
        "deleted": f.api_name(),
        "index_line_removed": index_line_removed,
        "notice": if index_line_removed { None } else { Some("索引中没有找到链接到该条目的行，只删除了文件") },
    })))
}

/// 以 `console` 身份发送固定的整理请求（16）。
pub async fn tidy(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let client_id = random_id("tidy-");
    let v = post_console(&state, &id, &a.username, &client_id, memory::TIDY_MESSAGE)?;
    audit::record(
        &state,
        &a.ctx,
        Some(&a.token_hash),
        "memory.tidy",
        Some(&id),
        "success",
        json!({"message_id": v["message_id"]}),
    );
    Ok((StatusCode::CREATED, Json(v)).into_response())
}
