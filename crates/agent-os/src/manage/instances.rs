//! 实例的列表、详情、新建、修改、生命周期、修订、恢复归档与管理权（16、17）。

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::events::label;
use super::{Actor, Control, forbidden, key_reused, stored_result, valid_key};
use crate::admin::validate::{self, RuntimeInput};
use crate::admin::{ApiError, ApiResult};
use crate::db::params;
use crate::lifecycle::{CancelError, KINDS};
use crate::prompt;
use crate::store::{
    self, Instance, InstancePatch, NewInstance, NewOp, OpConflict, Operation, StoreError,
};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateReq {
    pub name: String,
    pub description: Option<String>,
    pub backend: Option<String>,
    pub model_connection: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub auto_memory: Option<bool>,
    pub routes: Option<Vec<String>>,
    pub runtime: Option<RuntimeInput>,
    /// Codex 账号（13）。主后端为 `codex` 时必填。
    pub codex_account: Option<String>,
    /// 管理员为 Codex 写的补充要求（13），0 到 20000 个字符。
    pub codex_prompt: Option<String>,
    /// 创建后立即启用。
    pub start: Option<bool>,
    /// 所属执行节点（18），默认 `local`。创建后不能修改。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PatchReq {
    pub name: Option<String>,
    pub description: Option<String>,
    pub backend: Option<String>,
    pub model_connection: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub auto_memory: Option<bool>,
    pub routes: Option<Vec<String>>,
    pub runtime: Option<RuntimeInput>,
    /// Codex 账号（13），空字符串表示清除。
    pub codex_account: Option<String>,
    pub codex_prompt: Option<String>,
}

impl PatchReq {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.description.is_none()
            && self.backend.is_none()
            && self.model_connection.is_none()
            && self.model.is_none()
            && self.prompt.is_none()
            && self.auto_memory.is_none()
            && self.routes.is_none()
            && self.runtime.is_none()
            && self.codex_account.is_none()
            && self.codex_prompt.is_none()
    }
}

/// 生命周期操作的参数。确认参数由调用方检查（网页与 CLI 的形式不同）。
#[derive(Debug, Clone)]
pub struct OpReq {
    pub kind: String,
    pub force: Option<bool>,
}

pub fn store_err(e: StoreError) -> ApiError {
    match e {
        StoreError::Conflict(m) if m.starts_with("route ") => ApiError::conflict(
            "route_conflict",
            format!("消息入口已被其他实例使用: {}", &m[6..]),
        ),
        StoreError::Conflict(m) if m == "archived" => ApiError::conflict("archived", "实例已归档"),
        StoreError::Conflict(m) if m == "handoff_pending" => ApiError::conflict(
            "handoff_pending",
            "主会话还有进行中的请求，先中断或等它结束再切换",
        ),
        StoreError::Conflict(m) if m == "operation_in_flight" => ApiError::conflict(
            "operation_in_flight",
            "该实例有未完成的停止、重建或归档操作，结束后再授予",
        ),
        other => other.into(),
    }
}

pub fn op_conflict(e: OpConflict) -> ApiError {
    match e {
        OpConflict::InFlight(op) => {
            ApiError::conflict("operation_in_flight", "该实例已有操作在进行")
                .with(json!({"operation": *op}))
        }
        OpConflict::KeyReused(op) => key_reused(&op),
        OpConflict::Store(e) => e.into(),
    }
}

fn runtime_diff(i: &Instance) -> Vec<Value> {
    let field = |r: &crate::store::RuntimeSettings| -> Vec<(&'static str, Value)> {
        vec![
            ("base_system", json!(r.base_system)),
            ("cpu", json!(r.cpu)),
            ("memory_mb", json!(r.memory_mb)),
            ("pids", json!(r.pids)),
            ("network", json!(r.network)),
            ("isolation", json!(r.isolation)),
        ]
    };
    field(&i.runtime_applied)
        .into_iter()
        .zip(field(&i.runtime_pending))
        .filter(|((_, a), (_, p))| a != p)
        .map(|((k, a), (_, p))| json!({"field": k, "applied": a, "pending": p}))
        .collect()
}

impl Control {
    pub fn meta(&self) -> Value {
        let cfg = self.config();
        json!({
            "default_prompt": prompt::default_prompt(),
            "model_connections": cfg.model_connections,
            "base_systems": cfg.runtime.base_systems,
            "backends": validate::BACKENDS,
            "codex": {
                "configured": cfg.codex.is_some(),
                "version": cfg.codex.as_ref().map(|c| c.version.clone()),
                "problem": self.hub().and_then(|h| h.problem()),
            },
            "default_runtime": validate::default_runtime(&cfg),
            "driver": self.life.sup.name(),
            "limits": {
                "prompt_bytes": validate::MAX_PROMPT,
                "message_bytes": crate::admin::timeline::MAX_MESSAGE,
                "memory_file_bytes": crate::memory::MAX_FILE,
                "agents_snapshot_bytes": crate::memory::AGENTS_LIMIT,
                "index_snapshot_lines": crate::memory::INDEX_LINE_LIMIT,
                "index_snapshot_bytes": crate::memory::INDEX_BYTE_LIMIT,
                "description_chars": 500,
                "codex_prompt_chars": validate::MAX_CODEX_PROMPT,
            },
            "max_instances": cfg.manager.max_instances,
        })
    }

    pub fn summary(&self, i: &Instance) -> ApiResult<Value> {
        let op = self.store.current_operation(&i.id)?;
        Ok(json!({
            "id": i.id,
            "name": i.name,
            "description": i.description,
            "can_manage": i.can_manage,
            "state": i.state,
            "enabled": i.enabled,
            "archived": i.archived,
            "epoch": i.epoch,
            "node_id": i.node_id,
            "address": i.address,
            "last_activity_at": i.last_activity_at,
            "last_error": i.last_error,
            "operation": op,
            "pending_runtime": i.runtime_applied != i.runtime_pending,
            "isolation": i.runtime_applied.isolation,
        }))
    }

    pub fn detail(&self, i: &Instance) -> ApiResult<Value> {
        let mut v = self.summary(i)?;
        let extra = json!({
            "decision": i.decision,
            "config_rev": i.config_rev,
            "backend": i.backend,
            "model_connection": i.model_connection,
            "model": i.model,
            "auto_memory": i.auto_memory,
            "prompt": i.prompt,
            "prompt_is_default": i.prompt == prompt::default_prompt(),
            "routes": i.routes,
            "codex_account": i.codex_account,
            "codex_prompt": i.codex_prompt,
            "main_session": i.main_session,
            "console_route": store::CONSOLE,
            "runtime": i.runtime_applied,
            "runtime_pending": i.runtime_pending,
            "runtime_diff": runtime_diff(i),
            "created_at": i.created_at,
            "updated_at": i.updated_at,
            "started_at": i.started_at,
            "archived_at": i.archived_at,
            "recent_operations": self.store.recent_operations(&i.id, 5)?,
            "last_boot": self.store.last_boot(&i.id)?.map(|r| json!({"seq": r.seq, "at": r.at, "boot": r.payload})),
            "stats": self.life.sup.stats(&i.id),
            "ports": self.port_views(&i.id)?,
            "jobs_running": self.store.list_jobs(&i.id)?.iter().filter(|j| j.state == "running").count(),
        });
        if let (Value::Object(a), Value::Object(b)) = (&mut v, extra) {
            a.extend(b);
        }
        Ok(v)
    }

    pub fn list(&self, actor: &Actor, archived: bool) -> ApiResult<Value> {
        self.authorize(actor)?;
        let all = self.store.list_instances(archived)?;
        let items = all
            .iter()
            .map(|i| self.summary(i))
            .collect::<ApiResult<Vec<_>>>()?;
        let running = all.iter().filter(|i| i.is_running()).count();
        let enabled = all.iter().filter(|i| i.enabled).count();
        Ok(json!({
            "items": items,
            "counts": {"running": running, "enabled": enabled, "total": all.iter().filter(|i| !i.archived).count()},
            "peer_pauses": self.store.peer_pauses()?,
        }))
    }

    pub fn show(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(id)?;
        self.detail(&inst)
    }

    /// 新建实例。带幂等键时，分配 ID、写入实例和保存结果在同一事务完成，重试返回同一个
    /// 实例。返回详情和是否新建。
    pub fn create(
        &self,
        actor: &Actor,
        req: CreateReq,
        key: Option<&str>,
    ) -> ApiResult<(Value, bool)> {
        self.authorize(actor)?;
        let cfg = self.config();
        let scope = actor.scope();
        let digest = key
            .map(|k| -> ApiResult<String> {
                valid_key(k)?;
                Ok(store::request_digest(
                    &json!({"kind": "create", "params": req}),
                ))
            })
            .transpose()?;
        if let (Some(k), Some(d)) = (key, &digest)
            && let Some(v) = self.replay_create(&scope, k, d)?
        {
            return Ok((v, false));
        }
        let name = validate::name(&req.name)?;
        let (node_id, node_images) = self.create_node(req.node_id.as_deref())?;
        let description = validate::description(req.description.as_deref().unwrap_or(""))?;
        let backend = validate::backend(req.backend.as_deref().unwrap_or("native"))?;
        let codex_account = req.codex_account.clone().filter(|a| !a.is_empty());
        if backend == "codex" {
            self.codex_ready()?;
            if codex_account.is_none() {
                return Err(ApiError::bad_request(
                    "codex_account_required",
                    "主后端为 Codex 时必须选择账号",
                ));
            }
        }
        if let Some(a) = &codex_account {
            self.existing_account(a)?;
        }
        let codex_prompt = validate::codex_prompt(req.codex_prompt.as_deref().unwrap_or(""))?;
        let conn_name = match &req.model_connection {
            Some(c) => c.clone(),
            None => cfg
                .model_connections
                .first()
                .map(|c| c.name.clone())
                .ok_or_else(|| {
                    ApiError::bad_request("no_model_connection", "配置文件中没有模型连接")
                })?,
        };
        let model = match &req.model {
            Some(m) => m.clone(),
            None => cfg
                .model_connections
                .iter()
                .find(|c| c.name == conn_name)
                .and_then(|c| c.models.first().cloned())
                .ok_or_else(|| ApiError::bad_request("invalid_field", "请填写模型名"))?,
        };
        validate::model(&cfg, &conn_name, &model)?;
        let prompt_text = req.prompt.clone().unwrap_or_else(prompt::default_prompt);
        validate::prompt(&prompt_text)?;
        let routes = validate::routes(&req.routes.clone().unwrap_or_default())?;
        let mut base = validate::default_runtime(&cfg);
        if !node_images.contains(&base.base_system)
            && let Some(first) = node_images.first()
        {
            base.base_system = first.clone();
        }
        // 运行方式（25）：默认用节点可用方式中的第一项；节点一种都不开放时拒绝。
        let choices = self.isolation_choices(&node_id);
        let Some(first) = choices.available.first().copied() else {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "isolation_unavailable",
                "所属节点没有开放任何运行方式",
            )
            .with(json!({"field": "runtime.isolation"})));
        };
        base.isolation = first;
        let runtime = validate::merge_runtime_on(
            &node_images,
            &choices,
            base,
            req.runtime.clone().unwrap_or_default(),
        )?;
        let new = NewInstance {
            name,
            backend,
            model_connection: conn_name,
            model,
            prompt: prompt_text,
            auto_memory: req.auto_memory.unwrap_or(true),
            routes,
            runtime,
            description,
            codex_account,
            codex_prompt,
            node_id,
        };
        let params = json!({"kind": "create"});
        let start = std::cell::Cell::new(None);
        let record = |tx: &crate::db::Conn, id: &str| -> store::Result<()> {
            if let (Some(k), Some(d)) = (key, &digest) {
                store::insert_operation(
                    tx,
                    &NewOp {
                        actor: &scope,
                        instance: Some(id),
                        kind: "create",
                        key: k,
                        digest: d,
                        params: &params,
                        phase: "succeeded",
                        result: Some(&json!({"id": id}).to_string()),
                    },
                )?;
            }
            // 同键重放先由上面的唯一约束识别，不计为第二次新建。事务内已经包含本次实例。
            if actor.is_agent() && store::Store::live_count(tx)? as u64 > cfg.manager.max_instances
            {
                return Err(StoreError::Conflict("instance_limit".into()));
            }
            if req.start == Some(true) {
                let start_key =
                    key.map_or_else(|| format!("create-{id}"), |k| format!("{k}:start"));
                let params = json!({});
                let digest = store::request_digest(
                    &json!({"instance": id, "kind": "start", "params": params}),
                );
                let op = store::insert_operation(
                    tx,
                    &NewOp {
                        actor: &scope,
                        instance: Some(id),
                        kind: "start",
                        key: &start_key,
                        digest: &digest,
                        params: &params,
                        phase: "pending",
                        result: None,
                    },
                )?;
                start.set(Some((op, start_key)));
            }
            Ok(())
        };
        let inst = match self.store.create_instance_with(new, Some(&record)) {
            Ok(i) => i,
            Err(e) => {
                // 同键并发请求也可能先碰到路由唯一约束。
                if let (Some(k), Some(d)) = (key, &digest) {
                    if let Some(v) = self.replay_create(&scope, k, d)? {
                        return Ok((v, false));
                    }
                    if req.start == Some(true)
                        && let Some((op, _)) =
                            self.store.operation_by_key(&scope, &format!("{k}:start"))?
                    {
                        return Err(key_reused(&op));
                    }
                }
                if matches!(&e, StoreError::Conflict(m) if m == "instance_limit") {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "instance_limit",
                        format!(
                            "未归档的实例已达到 {} 个上限（[manager] max_instances）",
                            cfg.manager.max_instances
                        ),
                    ));
                }
                return Err(store_err(e));
            }
        };
        self.audit(
            actor,
            "instance.create",
            Some(&inst.id),
            "success",
            json!({"key": key}),
        );
        // 远端实例的工作区在所属节点上创建（18）。尽力而为：首次启动时节点也会创建。
        if inst.node_id != crate::supervisor::nodes::LOCAL {
            let store = self.store.clone();
            let i = inst.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(e) = store.open_workspace(&i).and_then(|w| w.list().map(|_| ())) {
                    tracing::warn!(instance = %i.id, "在节点上创建工作区失败：{e}");
                }
            });
        }
        if !actor.is_agent() {
            self.store.notice_admin_op("created", &inst);
        }
        let op = if let Some((id, key)) = start.into_inner() {
            let op = self.store.get_operation(&id)?;
            self.life.spawn_created(op.clone());
            self.audit(
                actor,
                "instance.start",
                Some(&inst.id),
                "accepted",
                json!({"operation": id, "force": false, "key": key}),
            );
            Some(op)
        } else {
            None
        };
        let mut body = self.detail(&inst)?;
        if let Some(op) = op {
            body["operation"] = serde_json::to_value(op).unwrap_or_default();
        }
        Ok((body, true))
    }

    /// 已用同一个键新建过：返回那个实例的详情（带启动操作）。
    fn replay_create(&self, scope: &str, key: &str, digest: &str) -> ApiResult<Option<Value>> {
        let Some((op, d)) = self.store.operation_by_key(scope, key)? else {
            return Ok(None);
        };
        if d.as_deref() != Some(digest) {
            return Err(key_reused(&op));
        }
        let id = stored_result(&op)["id"]
            .as_str()
            .map(str::to_string)
            .unwrap_or(op.instance_id.clone());
        let inst = self.store.get_instance(&id)?;
        let mut body = self.detail(&inst)?;
        if let Some((start, _)) = self
            .store
            .operation_by_key(scope, &format!("{key}:start"))?
            && start.instance_id == id
            && start.kind == "start"
        {
            body["operation"] = serde_json::to_value(start).unwrap_or_default();
        }
        body["duplicate"] = json!(true);
        Ok(Some(body))
    }

    /// 按读取时的修订号修改配置。修改和保存结果在同一事务里。
    pub fn update(
        &self,
        actor: &Actor,
        id: &str,
        rev: i64,
        req: PatchReq,
        key: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.forbid_self(actor, id, "修改")?;
        let scope = actor.scope();
        let digest = match key {
            Some(k) => {
                valid_key(k)?;
                let d = store::request_digest(
                    &json!({"instance": id, "kind": "config", "rev": rev, "params": req}),
                );
                if let Some((op, od)) = self.store.operation_by_key(&scope, k)? {
                    if od.as_deref() != Some(d.as_str()) {
                        return Err(key_reused(&op));
                    }
                    let inst = self.store.get_instance(id)?;
                    let mut body = self.detail(&inst)?;
                    body["saved_rev"] = stored_result(&op)["config_rev"].clone();
                    body["duplicate"] = json!(true);
                    return Ok(body);
                }
                Some(d)
            }
            None => None,
        };
        let cfg = self.config();
        let cur = self.live_instance(id)?;
        let mut p = InstancePatch::default();
        if let Some(n) = &req.name {
            p.name = Some(validate::name(n)?);
        }
        if let Some(d) = &req.description {
            p.description = Some(validate::description(d)?);
        }
        if let Some(b) = &req.backend {
            p.backend = Some(validate::backend(b)?);
        }
        if req.model_connection.is_some() || req.model.is_some() {
            let c = req
                .model_connection
                .clone()
                .unwrap_or(cur.model_connection.clone());
            let m = req.model.clone().unwrap_or(cur.model.clone());
            validate::model(&cfg, &c, &m)?;
            p.model_connection = req.model_connection.clone();
            p.model = req.model.clone();
        }
        if let Some(t) = &req.prompt {
            validate::prompt(t)?;
            p.prompt = Some(t.clone());
        }
        p.auto_memory = req.auto_memory;
        if let Some(r) = &req.routes {
            p.routes = Some(validate::routes(r)?);
        }
        if let Some(r) = &req.runtime {
            let node = self.store.get_node(&cur.node_id)?;
            p.runtime = Some(validate::merge_runtime_on(
                &self.node_images(&node),
                &self.isolation_choices(&cur.node_id),
                cur.runtime_pending.clone(),
                r.clone(),
            )?);
        }
        if let Some(t) = &req.codex_prompt {
            p.codex_prompt = Some(validate::codex_prompt(t)?);
        }
        // 主后端与账号（13 交接）。
        let backend = p.backend.clone().unwrap_or(cur.backend.clone());
        let account = match &req.codex_account {
            Some(a) if a.is_empty() => None,
            Some(a) => Some(a.clone()),
            None => cur.codex_account.clone(),
        };
        if req.codex_account.is_some() {
            p.codex_account = Some(account.clone());
        }
        if backend == "codex" && account.is_none() {
            return Err(ApiError::bad_request(
                "codex_account_required",
                "主后端为 Codex 时必须选择账号",
            ));
        }
        let account_changed = account != cur.codex_account;
        if account_changed && let Some(a) = &account {
            self.existing_account(a)?;
        }
        let handoff = backend != cur.backend || (backend == "codex" && account_changed);
        if handoff {
            let c = p
                .model_connection
                .clone()
                .unwrap_or(cur.model_connection.clone());
            let m = p.model.clone().unwrap_or(cur.model.clone());
            self.handoff_preflight(&backend, account.as_deref(), &c, &m)?;
        }
        let close = if account_changed {
            cur.codex_account.clone()
        } else {
            None
        };
        let reason = if backend != cur.backend {
            format!("backend {} -> {backend}", cur.backend)
        } else {
            format!(
                "account {} -> {}",
                cur.codex_account.as_deref().unwrap_or("none"),
                account.as_deref().unwrap_or("none")
            )
        };
        // 事务提交后要通知的记录序号与要驱动的已关闭子会话。
        let effects: std::cell::RefCell<(Option<i64>, Vec<i64>)> = Default::default();
        let empty = json!({});
        let record = |tx: &crate::db::Conn, new_rev: i64| -> store::Result<()> {
            if handoff {
                let h = crate::runtime::store_backend::handoff_tx(
                    tx,
                    id,
                    &cur.backend,
                    &reason,
                    close.as_deref(),
                )?;
                *effects.borrow_mut() = (Some(h.seq), h.closed);
            } else if let Some(a) = &close {
                effects.borrow_mut().1 =
                    crate::runtime::store_backend::close_account_subs_tx(tx, id, a)?;
            }
            if let (Some(k), Some(d)) = (key, &digest) {
                store::insert_operation(
                    tx,
                    &NewOp {
                        actor: &scope,
                        instance: Some(id),
                        kind: "config",
                        key: k,
                        digest: d,
                        params: &empty,
                        phase: "succeeded",
                        result: Some(&json!({"config_rev": new_rev}).to_string()),
                    },
                )?;
            }
            Ok(())
        };
        match self.store.update_instance_with(id, rev, p, Some(&record)) {
            Ok(inst) => {
                let (seq, closed) = effects.take();
                if let Some(seq) = seq {
                    self.store.notify_items(&[(id.to_string(), seq)]);
                }
                if let Some(subs) = self.subs() {
                    for sid in closed {
                        subs.kick(sid);
                    }
                }
                self.audit(
                    actor,
                    "instance.update",
                    Some(id),
                    "success",
                    json!({"config_rev": inst.config_rev, "key": key, "handoff": seq.is_some()}),
                );
                if !actor.is_agent() && !req.is_empty() {
                    self.store.notice_admin_op("updated", &inst);
                }
                self.detail(&inst)
            }
            Err(StoreError::Conflict(m)) if m == "config_rev" => {
                let cur = self.store.get_instance(id)?;
                Err(
                    ApiError::conflict("config_conflict", "配置已被修改，请合并后重试")
                        .with(json!({"current": self.detail(&cur)?})),
                )
            }
            Err(e) => Err(store_err(e)),
        }
    }

    /// 生命周期操作：排入队列，返回操作和是否新建。
    pub fn operate(
        &self,
        actor: &Actor,
        id: &str,
        req: OpReq,
        key: &str,
    ) -> ApiResult<(Operation, bool)> {
        self.authorize(actor)?;
        valid_key(key)?;
        if !KINDS.contains(&req.kind.as_str()) {
            return Err(ApiError::bad_request(
                "invalid_field",
                "kind 只能是 start、stop、restart、reset、archive",
            ));
        }
        let what = match req.kind.as_str() {
            "start" => "启动",
            "stop" => "停止",
            "restart" => "重启",
            "reset" => "重建",
            _ => "归档",
        };
        self.forbid_self(actor, id, what)?;
        let inst = self.store.get_instance(id)?;
        if req.force.is_some()
            && !matches!(req.kind.as_str(), "stop" | "restart" | "reset" | "archive")
        {
            return Err(ApiError::bad_request(
                "invalid_field",
                "force 只用于停止类操作",
            ));
        }
        let params = json!({
            "force": req.force.unwrap_or(false),
        });
        let (op, created) = self
            .life
            .submit(id, &req.kind, &actor.scope(), key, params)
            .map_err(op_conflict)?;
        if created {
            self.audit(
                actor,
                &format!("instance.{}", req.kind),
                Some(id),
                "accepted",
                json!({"operation": op.id, "force": req.force.unwrap_or(false), "key": key}),
            );
            if !actor.is_agent() {
                let verb = match req.kind.as_str() {
                    "start" => "started",
                    "stop" => "stopped",
                    "restart" => "restarted",
                    "reset" => "reset",
                    _ => "archived",
                };
                self.store.notice_admin_op(verb, &inst);
            }
        }
        Ok((op, created))
    }

    pub fn operation(&self, actor: &Actor, op: &str) -> ApiResult<Operation> {
        self.authorize(actor)?;
        Ok(self.store.get_operation(op)?)
    }

    /// 授予或收回管理权。只有网页管理员能做（17）。
    pub fn set_manager(&self, actor: &Actor, id: &str, on: bool) -> ApiResult<Value> {
        if actor.is_agent() {
            return Err(forbidden(
                "forbidden",
                "管理权只能由管理员在网页上授予或收回",
            ));
        }
        let before = self.store.get_instance(id)?;
        let prev = self.store.set_manager(id, on).map_err(store_err)?;
        let inst = self.store.get_instance(id)?;
        self.audit(
            actor,
            if on {
                "instance.manage.grant"
            } else {
                "instance.manage.revoke"
            },
            Some(id),
            "success",
            json!({"previous": prev}),
        );
        // 授予和收回各写一条系统事件给获得或失去管理权的实例，不唤醒（17）。
        if on {
            if !before.can_manage {
                self.store
                    .notice_to(id, Some(id), "admin right granted", false);
            }
            if let Some(p) = prev.as_deref().filter(|p| *p != id) {
                self.store
                    .notice_to(p, Some(p), "admin right revoked", false);
            }
        } else if before.can_manage {
            self.store
                .notice_to(id, Some(id), "admin right revoked", false);
        }
        self.detail(&inst)
    }

    pub fn revisions(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(id)?;
        Ok(json!({
            "config_rev": inst.config_rev,
            "items": self.store.config_revisions(id)?,
        }))
    }

    /// 把旧修订的提示词、主后端、模型连接、模型和自动记忆写成新修订。
    pub fn restore_revision(
        &self,
        actor: &Actor,
        id: &str,
        rev: i64,
        current: i64,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.forbid_self(actor, id, "修改")?;
        let old = self
            .store
            .config_revisions(id)?
            .into_iter()
            .find(|r| r["rev"].as_i64() == Some(rev))
            .ok_or_else(ApiError::not_found)?;
        let cfg = self.config();
        let s = |k: &str| old[k].as_str().unwrap_or("").to_string();
        if !cfg
            .model_connections
            .iter()
            .any(|c| c.name == s("model_connection"))
        {
            return Err(ApiError::bad_request(
                "connection_missing",
                "该修订引用的模型连接已不在配置中",
            ));
        }
        let req = PatchReq {
            prompt: Some(s("prompt")),
            backend: Some(s("backend")),
            model_connection: Some(s("model_connection")),
            model: Some(s("model")),
            auto_memory: old["auto_memory"].as_bool(),
            codex_account: Some(s("codex_account")),
            codex_prompt: Some(s("codex_prompt")),
            ..Default::default()
        };
        let mut v = self.update(actor, id, current, req, None)?;
        v["restored_from"] = json!(rev);
        self.audit(
            actor,
            "instance.config.restore",
            Some(id),
            "success",
            json!({"from_rev": rev, "config_rev": v["config_rev"]}),
        );
        Ok(v)
    }

    /// 恢复归档：用原 ID、工作区和配置，恢复后处于停用状态。
    pub fn unarchive(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = match self.store.unarchive_instance(id) {
            Ok(i) => i,
            Err(StoreError::Conflict(m)) if m == "not_archived" => {
                return Err(ApiError::conflict("not_archived", "实例没有归档"));
            }
            Err(e) => return Err(store_err(e)),
        };
        self.audit(actor, "instance.unarchive", Some(id), "success", json!({}));
        if !actor.is_agent() {
            self.store.notice_admin_op("unarchived", &inst);
        }
        self.detail(&inst)
    }

    /// 下一次请求的系统提示词与记忆快照。
    pub async fn prompt_preview(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(id)?;
        let bash_tool = self
            .config()
            .model_connections
            .iter()
            .find(|c| c.name == inst.model_connection)
            .is_some_and(|c| c.bash_tool(&inst.model));
        let system_prompt = prompt::system_prompt(&inst, bash_tool);
        let snapshot = match self.store.window_memory_snapshot(id)? {
            Some((digest, text, at)) => {
                json!({"source": "window", "digest": digest, "text": text, "created_at": at})
            }
            None => {
                let auto = inst.auto_memory;
                let store = self.store.clone();
                let i2 = inst.clone();
                let s = tokio::task::spawn_blocking(move || {
                    store.open_workspace(&i2).and_then(|w| w.snapshot(auto))
                })
                .await
                .map_err(ApiError::internal)?;
                match s {
                    Ok(s) => json!({"source": "disk", "digest": s.digest, "text": s.text,
                        "agents_truncated": s.agents_truncated, "index_truncated": s.index_truncated}),
                    Err(e) => json!({"source": "disk", "error": e.to_string()}),
                }
            }
        };
        let codex = (inst.backend == "codex").then(|| {
            let text = crate::backend::codex::instructions::developer_instructions(&inst, "main");
            json!({
                "developer_instructions": text,
                "digest": crate::backend::codex::instructions::digest(&text),
                "account": inst.codex_account,
            })
        });
        Ok(json!({
            "config_rev": inst.config_rev,
            "backend": inst.backend,
            "model_connection": inst.model_connection,
            "model": inst.model,
            "system_prompt": system_prompt,
            "memory_snapshot": snapshot,
            "codex": codex,
        }))
    }

    /// 管理 Agent 能看到的标签：`<名称> <ID>`。
    pub fn label_of(&self, id: &str) -> String {
        self.store
            .get_instance(id)
            .map(|i| label(&i))
            .unwrap_or_else(|_| id.to_string())
    }
}

impl Control {
    /// 会话记录一页。`after` 与 `before` 都不给时取最近 `limit` 条。
    pub fn timeline(
        &self,
        actor: &Actor,
        id: &str,
        before: Option<i64>,
        after: Option<i64>,
        limit: i64,
    ) -> ApiResult<(Vec<store::TimelineRow>, bool)> {
        self.authorize(actor)?;
        self.store.get_instance(id)?;
        let rows = self.store.timeline_page(id, before, after, limit + 1)?;
        let has_more = rows.len() as i64 > limit;
        let rows: Vec<_> = if after.is_some() {
            rows.into_iter().take(limit as usize).collect()
        } else {
            let skip = rows.len().saturating_sub(limit as usize);
            rows.into_iter().skip(skip).collect()
        };
        Ok((rows, has_more))
    }

    pub fn jobs(&self, actor: &Actor, id: &str) -> ApiResult<Vec<store::Job>> {
        self.authorize(actor)?;
        self.store.get_instance(id)?;
        Ok(self.store.list_jobs(id)?)
    }

    /// 作业输出：(作业, 块, 缺失区间)。
    pub fn job_output(
        &self,
        actor: &Actor,
        id: &str,
        job: &str,
        after: i64,
        limit: i64,
    ) -> ApiResult<(store::Job, Vec<store::OutputBlock>, Vec<store::Gap>)> {
        self.authorize(actor)?;
        let j = self.store.get_job(id, job)?;
        let (blocks, gaps) = self.store.job_output(id, job, after, limit)?;
        Ok((j, blocks, gaps))
    }

    /// 管理员或管理 Agent 取消作业。
    pub async fn cancel_job(
        &self,
        actor: &Actor,
        id: &str,
        job: &str,
        key: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.store.get_instance(id)?;
        let res = self
            .once(
                actor,
                key,
                Some(id),
                "job.cancel",
                json!({"job_id": job}),
                || async {
                    match self.life.cancel_job(id, job).await {
                        Ok(seq) => Ok(json!({"job_id": job, "seq": seq})),
                        Err(CancelError::NotRunning) => {
                            Err(ApiError::conflict("job_not_running", "作业不在运行"))
                        }
                        Err(CancelError::InstanceStopped) => {
                            Err(ApiError::conflict("instance_not_running", "实例未运行"))
                        }
                        Err(CancelError::Driver(m)) => {
                            Err(ApiError::new(StatusCode::BAD_GATEWAY, "driver_error", m))
                        }
                        Err(CancelError::Store(e)) => Err(e.into()),
                    }
                },
            )
            .await;
        let result = match &res {
            Ok(_) => "success",
            Err(e) if e.status == StatusCode::NOT_FOUND => return res,
            Err(e) if e.status == StatusCode::CONFLICT => "rejected",
            Err(_) => "failed",
        };
        self.audit(
            actor,
            "job.cancel",
            Some(id),
            result,
            json!({"job_id": job, "key": key}),
        );
        res
    }

    /// 审计记录，新的在前。`actor` 为完整操作者或前缀 `admin`、`agent`。
    pub fn audit_list(
        &self,
        actor: &Actor,
        before: Option<i64>,
        limit: i64,
        filter: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        let (cond, value) = match filter {
            None | Some("") => ("", None),
            Some(f @ ("admin" | "agent")) => (" AND actor LIKE ?3", Some(format!("{f}:%"))),
            Some(f) => (" AND actor = ?3", Some(f.to_string())),
        };
        let sql = format!(
            "SELECT id, at, session, source_addr, action, instance_id, result, detail, actor
             FROM admin_audit WHERE id < ?1{cond} ORDER BY id DESC LIMIT ?2"
        );
        let map = |r: &crate::db::Row| {
            let detail: String = r.get(7)?;
            Ok(json!({
                "id": r.get::<i64>(0)?,
                "at": r.get::<String>(1)?,
                "session": r.get::<Option<String>>(2)?,
                "source_addr": r.get::<String>(3)?,
                "action": r.get::<String>(4)?,
                "instance_id": r.get::<Option<String>>(5)?,
                "result": r.get::<String>(6)?,
                "detail": serde_json::from_str::<Value>(&detail).unwrap_or(Value::Null),
                "actor": r.get::<Option<String>>(8)?,
            }))
        };
        let before = before.unwrap_or(i64::MAX);
        let conn = self.store.conn();
        let st = conn.prepare(&sql)?;
        let items: Vec<Value> = match value {
            Some(v) => st
                .query_map(params![before, limit, v], map)?
                .collect::<crate::db::Result<_>>()?,
            None => st
                .query_map(params![before, limit], map)?
                .collect::<crate::db::Result<_>>()?,
        };
        Ok(json!({ "items": items }))
    }
}
