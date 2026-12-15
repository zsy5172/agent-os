//! 实例的列表、新建、修改与生命周期操作（16、A39）。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::Authed;
use super::validate::{self, RuntimeInput};
use super::{ApiError, ApiResult, AppState, Body, audit};
use crate::lifecycle::KINDS;
use crate::memory::Workspace;
use crate::prompt;
use crate::store::{Instance, InstancePatch, NewInstance, OpConflict, Operation, StoreError};

pub async fn meta(State(state): State<Arc<AppState>>, _a: Authed) -> ApiResult<Json<Value>> {
    let cfg = state.config();
    Ok(Json(json!({
        "default_prompt": prompt::default_prompt(),
        "model_connections": cfg.model_connections,
        "base_systems": cfg.runtime.base_systems,
        "backends": validate::BACKENDS,
        "default_runtime": validate::default_runtime(&cfg),
        "driver": state.life.sup.name(),
        "limits": {
            "prompt_bytes": validate::MAX_PROMPT,
            "message_bytes": super::timeline::MAX_MESSAGE,
            "memory_file_bytes": crate::memory::MAX_FILE,
            "agents_snapshot_bytes": crate::memory::AGENTS_LIMIT,
            "index_snapshot_lines": crate::memory::INDEX_LINE_LIMIT,
            "index_snapshot_bytes": crate::memory::INDEX_BYTE_LIMIT,
        },
    })))
}

pub(super) fn summary(state: &AppState, i: &Instance) -> Result<Value, StoreError> {
    let op = state.store.current_operation(&i.id)?;
    Ok(json!({
        "id": i.id,
        "name": i.name,
        "state": i.state,
        "enabled": i.enabled,
        "archived": i.archived,
        "epoch": i.epoch,
        "last_activity_at": i.last_activity_at,
        "last_error": i.last_error,
        "operation": op,
        "pending_runtime": i.runtime_applied != i.runtime_pending,
    }))
}

fn runtime_diff(i: &Instance) -> Vec<Value> {
    let a = serde_json::to_value(&i.runtime_applied).unwrap_or_default();
    let p = serde_json::to_value(&i.runtime_pending).unwrap_or_default();
    let mut out = Vec::new();
    if let (Value::Object(a), Value::Object(p)) = (a, p) {
        for (k, av) in a {
            let pv = p.get(&k).cloned().unwrap_or(Value::Null);
            if av != pv {
                out.push(json!({"field": k, "applied": av, "pending": pv}));
            }
        }
    }
    out
}

pub(super) fn detail_json(state: &AppState, i: &Instance) -> Result<Value, StoreError> {
    let mut v = summary(state, i)?;
    let extra = json!({
        "decision": i.decision,
        "config_rev": i.config_rev,
        "backend": i.backend,
        "model_connection": i.model_connection,
        "model": i.model,
        "model_proxy": i.model_proxy,
        "auto_memory": i.auto_memory,
        "prompt": i.prompt,
        "prompt_is_default": i.prompt == prompt::default_prompt(),
        "routes": i.routes,
        "console_route": crate::store::CONSOLE,
        "runtime": i.runtime_applied,
        "runtime_pending": i.runtime_pending,
        "runtime_diff": runtime_diff(i),
        "created_at": i.created_at,
        "updated_at": i.updated_at,
        "started_at": i.started_at,
        "archived_at": i.archived_at,
        "recent_operations": state.store.recent_operations(&i.id, 5)?,
        "last_boot": state.store.last_boot(&i.id)?.map(|r| json!({"seq": r.seq, "at": r.at, "boot": r.payload})),
        "stats": state.life.sup.stats(&i.id),
        "jobs_running": state.store.list_jobs(&i.id)?.iter().filter(|j| j.state == "running").count(),
    });
    if let (Value::Object(a), Value::Object(b)) = (&mut v, extra) {
        a.extend(b);
    }
    Ok(v)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    archived: Option<bool>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    axum::extract::Query(q): axum::extract::Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let all = state.store.list_instances(q.archived.unwrap_or(false))?;
    let items = all
        .iter()
        .map(|i| summary(&state, i))
        .collect::<Result<Vec<_>, _>>()?;
    let running = all.iter().filter(|i| i.is_running()).count();
    let enabled = all.iter().filter(|i| i.enabled).count();
    Ok(Json(json!({
        "items": items,
        "counts": {"running": running, "enabled": enabled, "total": all.iter().filter(|i| !i.archived).count()},
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateReq {
    name: String,
    backend: Option<String>,
    model_connection: Option<String>,
    model: Option<String>,
    model_proxy: Option<bool>,
    prompt: Option<String>,
    auto_memory: Option<bool>,
    routes: Option<Vec<String>>,
    runtime: Option<RuntimeInput>,
    /// 创建后立即启用。
    start: Option<bool>,
}

fn store_err(e: StoreError) -> ApiError {
    match e {
        StoreError::Conflict(m) if m.starts_with("route ") => ApiError::conflict(
            "route_conflict",
            format!("消息入口已被其他实例使用: {}", &m[6..]),
        ),
        other => other.into(),
    }
}

pub async fn create(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Body(req): Body<CreateReq>,
) -> ApiResult<Response> {
    let cfg = state.config();
    let name = validate::name(&req.name)?;
    let backend = validate::backend(req.backend.as_deref().unwrap_or("native"))?;
    let conn_name = match req.model_connection {
        Some(c) => c,
        None => cfg
            .model_connections
            .first()
            .map(|c| c.name.clone())
            .ok_or_else(|| {
                ApiError::bad_request("no_model_connection", "配置文件中没有模型连接")
            })?,
    };
    let model = match req.model {
        Some(m) => m,
        None => cfg
            .model_connections
            .iter()
            .find(|c| c.name == conn_name)
            .and_then(|c| c.models.first().cloned())
            .ok_or_else(|| ApiError::bad_request("invalid_field", "请填写模型名"))?,
    };
    validate::model(&cfg, &conn_name, &model)?;
    let prompt_text = req.prompt.unwrap_or_else(prompt::default_prompt);
    validate::prompt(&prompt_text)?;
    let routes = validate::routes(&req.routes.unwrap_or_default())?;
    let runtime = validate::merge_runtime(
        &cfg,
        validate::default_runtime(&cfg),
        req.runtime.unwrap_or_default(),
    )?;
    let inst = state
        .store
        .create_instance(NewInstance {
            name,
            backend,
            model_connection: conn_name,
            model,
            model_proxy: req.model_proxy.unwrap_or(false),
            prompt: prompt_text,
            auto_memory: req.auto_memory.unwrap_or(true),
            routes,
            runtime,
        })
        .map_err(store_err)?;
    audit::record(
        &state,
        &a.ctx,
        Some(&a.token_hash),
        "instance.create",
        Some(&inst.id),
        "success",
        json!({}),
    );
    let mut body = detail_json(&state, &inst)?;
    if req.start == Some(true) {
        let key = format!("create-{}", inst.id);
        match state.life.submit(&inst.id, "start", &key, json!({})) {
            Ok((op, _)) => {
                audit::record(
                    &state,
                    &a.ctx,
                    Some(&a.token_hash),
                    "instance.start",
                    Some(&inst.id),
                    "accepted",
                    json!({"operation": op.id, "force": false}),
                );
                body["operation"] = serde_json::to_value(op).unwrap_or_default();
            }
            Err(e) => return Err(op_conflict(e)),
        }
    }
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

pub async fn detail(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let inst = state.store.get_instance(&id)?;
    Ok(Json(detail_json(&state, &inst)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchReq {
    name: Option<String>,
    backend: Option<String>,
    model_connection: Option<String>,
    model: Option<String>,
    model_proxy: Option<bool>,
    prompt: Option<String>,
    auto_memory: Option<bool>,
    routes: Option<Vec<String>>,
    runtime: Option<RuntimeInput>,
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
    let cfg = state.config();
    let cur = state.store.get_instance(&id)?;
    if cur.archived {
        return Err(ApiError::conflict("archived", "实例已归档"));
    }
    let mut p = InstancePatch::default();
    if let Some(n) = req.name {
        p.name = Some(validate::name(&n)?);
    }
    if let Some(b) = req.backend {
        p.backend = Some(validate::backend(&b)?);
    }
    if req.model_connection.is_some() || req.model.is_some() {
        let c = req
            .model_connection
            .clone()
            .unwrap_or(cur.model_connection.clone());
        let m = req.model.clone().unwrap_or(cur.model.clone());
        validate::model(&cfg, &c, &m)?;
        p.model_connection = req.model_connection;
        p.model = req.model;
    }
    p.model_proxy = req.model_proxy;
    if let Some(t) = req.prompt {
        validate::prompt(&t)?;
        p.prompt = Some(t);
    }
    p.auto_memory = req.auto_memory;
    if let Some(r) = req.routes {
        p.routes = Some(validate::routes(&r)?);
    }
    if let Some(r) = req.runtime {
        p.runtime = Some(validate::merge_runtime(
            &cfg,
            cur.runtime_pending.clone(),
            r,
        )?);
    }
    match state.store.update_instance(&id, rev, p) {
        Ok(inst) => {
            audit::record(
                &state,
                &a.ctx,
                Some(&a.token_hash),
                "instance.update",
                Some(&id),
                "success",
                json!({"config_rev": inst.config_rev}),
            );
            Ok(Json(detail_json(&state, &inst)?))
        }
        Err(StoreError::Conflict(m)) if m == "config_rev" => {
            let cur = state.store.get_instance(&id)?;
            Err(
                ApiError::conflict("config_conflict", "配置已被修改，请合并后重试")
                    .with(json!({"current": detail_json(&state, &cur)?})),
            )
        }
        Err(e) => Err(store_err(e)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperateReq {
    kind: String,
    force: Option<bool>,
    skip_boot_script: Option<bool>,
    /// 重建系统需要 `true`。
    confirm: Option<bool>,
    /// 归档需要输入实例显示名。
    confirm_name: Option<String>,
}

fn op_conflict(e: OpConflict) -> ApiError {
    match e {
        OpConflict::InFlight(op) => {
            ApiError::conflict("operation_in_flight", "该实例已有操作在进行")
                .with(json!({"operation": *op}))
        }
        OpConflict::Store(e) => e.into(),
    }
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
    if !KINDS.contains(&req.kind.as_str()) {
        return Err(ApiError::bad_request(
            "invalid_field",
            "kind 只能是 start、stop、restart、reset、archive",
        ));
    }
    let inst = state.store.get_instance(&id)?;
    if req.force.is_some() && !matches!(req.kind.as_str(), "stop" | "restart" | "reset" | "archive")
    {
        return Err(ApiError::bad_request(
            "invalid_field",
            "force 只用于停止类操作",
        ));
    }
    if req.skip_boot_script.is_some() && req.kind != "reset" {
        return Err(ApiError::bad_request(
            "invalid_field",
            "skip_boot_script 只用于重建系统",
        ));
    }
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
    let params = json!({
        "force": req.force.unwrap_or(false),
        "skip_boot_script": req.skip_boot_script.unwrap_or(false),
    });
    let (op, created) = state
        .life
        .submit(&id, &req.kind, &key, params)
        .map_err(op_conflict)?;
    if created {
        audit::record(
            &state,
            &a.ctx,
            Some(&a.token_hash),
            &format!("instance.{}", req.kind),
            Some(&id),
            "accepted",
            json!({"operation": op.id, "force": req.force.unwrap_or(false)}),
        );
    }
    Ok((StatusCode::ACCEPTED, Json(op)).into_response())
}

pub async fn operation(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(op): Path<String>,
) -> ApiResult<Json<Operation>> {
    Ok(Json(state.store.get_operation(&op)?))
}

/// 下一次请求的系统提示词与记忆快照。当前窗口已有快照时用已保存的快照，否则按磁盘现状生成。
pub async fn prompt_preview(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let inst = state.store.get_instance(&id)?;
    let system_prompt = prompt::system_prompt(&inst);
    let snapshot = match state.store.latest_memory_snapshot(&id)? {
        Some((digest, text, at)) => {
            json!({"source": "window", "digest": digest, "text": text, "created_at": at})
        }
        None => {
            let ws = state.store.workspace_path(&inst.workspace_id);
            let auto = inst.auto_memory;
            let s =
                tokio::task::spawn_blocking(move || Workspace::open(&ws).map(|w| w.snapshot(auto)))
                    .await
                    .map_err(ApiError::internal)?;
            match s {
                Ok(s) => json!({"source": "disk", "digest": s.digest, "text": s.text,
                    "agents_truncated": s.agents_truncated, "index_truncated": s.index_truncated}),
                Err(e) => json!({"source": "disk", "error": e.to_string()}),
            }
        }
    };
    Ok(Json(json!({
        "config_rev": inst.config_rev,
        "model_connection": inst.model_connection,
        "model": inst.model,
        "system_prompt": system_prompt,
        "memory_snapshot": snapshot,
    })))
}
