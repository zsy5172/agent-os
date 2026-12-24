//! 记忆文件的读写、删除、整理与旧版本（15、16、17）。
//!
//! 管理 Agent 的写入和删除带幂等键：先写一条 `running` 操作记录，带写入前后的 SHA-256
//! （文件不存在记为 `absent`），再改文件，最后标为成功。重试时按文件当前摘要判断是否已执行。

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Actor, Control, key_reused, stored_result, valid_key};
use crate::admin::{ApiError, ApiResult};
use crate::db::params;
use crate::memory::{self, MemoryError, MemoryFile, Precondition, WsOps};
use crate::store::{self, NewOp, Store};
use crate::util::{now, random_id, sha256_hex};

/// 文件不存在时的摘要。
pub const ABSENT: &str = "absent";

/// 写入的前置条件：按版本改写，或只在不存在时新建。
#[derive(Debug, Clone)]
pub enum Pre {
    Match(String),
    Create,
}

pub fn mem_err(e: MemoryError) -> ApiError {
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
        MemoryError::Unavailable(m) => ApiError::conflict("node_offline", m),
    }
}

pub fn parse_file(s: &str) -> ApiResult<MemoryFile> {
    MemoryFile::parse(s).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_name",
            "文件须为 agents、index 或 entries/<名称>，名称只允许小写字母、数字和连字符",
        )
    })
}

/// 保存成功但超出快照上限时的提示（16）。
pub fn snapshot_warning(f: &MemoryFile, content: &str) -> Option<String> {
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

/// 执行中的写入或删除。
struct Job {
    store: std::sync::Arc<Store>,
    instance: String,
    /// 保存旧版本时的操作者；网页管理员的修改不保存旧版本。
    versions_by: Option<String>,
    /// 幂等记录：范围、键、摘要。
    key: Option<(String, String, String)>,
}

enum Step {
    /// 已执行过，返回保存的结果。
    Done(Value),
    /// 执行，`Some` 为已有的进行中记录。
    Run(Option<String>),
}

impl Job {
    fn current(ws: &dyn WsOps, f: &MemoryFile) -> Result<Option<memory::FileContent>, ApiError> {
        match ws.read(f) {
            Ok(c) => Ok(Some(c)),
            Err(MemoryError::NotFound) => Ok(None),
            Err(e) => Err(mem_err(e)),
        }
    }

    /// 按已有记录判断这次请求是否已执行。
    fn check(&self, before: &str, result: impl FnOnce() -> ApiResult<Value>) -> ApiResult<Step> {
        let Some((scope, key, digest)) = &self.key else {
            return Ok(Step::Run(None));
        };
        let Some((op, d)) = self.store.operation_by_key(scope, key)? else {
            return Ok(Step::Run(None));
        };
        if d.as_deref() != Some(digest.as_str()) {
            return Err(key_reused(&op));
        }
        if op.phase == "succeeded" {
            return Ok(Step::Done(stored_result(&op)));
        }
        let rec_before = op.params["before"].as_str().unwrap_or_default();
        let rec_after = op.params["after"].as_str().unwrap_or_default();
        if before == rec_after {
            // 写完文件后连接中断：补记成功。
            let v = result()?;
            self.finish(&op.id, &v)?;
            return Ok(Step::Done(v));
        }
        if before == rec_before {
            return Ok(Step::Run(Some(op.id)));
        }
        Err(
            ApiError::conflict("version_conflict", "上次请求之后文件已被其他人修改")
                .with(json!({"current_sha256": before})),
        )
    }

    /// 写进行中的记录。
    fn begin(
        &self,
        existing: Option<String>,
        kind: &str,
        file: &str,
        before: &str,
        after: &str,
    ) -> ApiResult<Option<String>> {
        if existing.is_some() {
            return Ok(existing);
        }
        let Some((scope, key, digest)) = &self.key else {
            return Ok(None);
        };
        let params = json!({"file": file, "before": before, "after": after});
        let conn = self.store.conn();
        match store::insert_operation(
            &conn,
            &NewOp {
                actor: scope,
                instance: Some(&self.instance),
                kind,
                key,
                digest,
                params: &params,
                phase: "running",
                result: None,
            },
        ) {
            Ok(id) => Ok(Some(id)),
            Err(store::StoreError::Db(e)) if e.is_unique_violation() => Err(ApiError::conflict(
                "idempotency_conflict",
                "幂等键正被另一请求使用",
            )),
            Err(e) => Err(e.into()),
        }
    }

    fn finish(&self, op: &str, v: &Value) -> ApiResult<()> {
        self.store.conn().execute(
            "UPDATE operations SET phase='succeeded', result=?2, finished_at=?3 WHERE id=?1",
            params![op, v.to_string(), now()],
        )?;
        Ok(())
    }

    fn drop(&self, op: Option<String>) {
        if let Some(op) = op
            && let Err(e) = self
                .store
                .conn()
                .execute("DELETE FROM operations WHERE id=?1", [op])
        {
            tracing::warn!("删除操作记录失败：{e}");
        }
    }

    fn keep(&self, f: &MemoryFile, old: &Option<memory::FileContent>) {
        let (Some(by), Some(old)) = (&self.versions_by, old) else {
            return;
        };
        if let Err(e) = self.store.save_memory_version(
            &self.instance,
            &f.api_name(),
            &old.content,
            &old.sha256,
            by,
        ) {
            tracing::warn!("保存记忆旧版本失败：{e}");
        }
    }

    fn write(&self, ws: &dyn WsOps, f: &MemoryFile, content: &str, pre: &Pre) -> ApiResult<Value> {
        let cur = Self::current(ws, f)?;
        let before = cur
            .as_ref()
            .map_or(ABSENT.to_string(), |c| c.sha256.clone());
        let after = sha256_hex(content.as_bytes());
        let creating = matches!(pre, Pre::Create);
        let existing = match self.check(&before, || {
            let c = ws.read(f).map_err(mem_err)?;
            Ok(write_result(f, &c, creating, false))
        })? {
            Step::Done(v) => return Ok(v),
            Step::Run(op) => op,
        };
        // 先按前置条件检查，再登记，避免为必然失败的请求留下记录。
        match (pre, &cur) {
            (Pre::Create, Some(_)) => return Err(mem_err(MemoryError::Exists)),
            (Pre::Match(v), Some(c)) if c.sha256 != *v => {
                return Err(mem_err(MemoryError::Conflict(Box::new(cur))));
            }
            (Pre::Match(_), None) => return Err(mem_err(MemoryError::Conflict(Box::new(None)))),
            _ => {}
        }
        if content.len() > memory::MAX_FILE {
            return Err(mem_err(MemoryError::TooLarge));
        }
        let op = self.begin(existing, "memory.write", &f.api_name(), &before, &after)?;
        let res = (|| -> ApiResult<Value> {
            self.keep(f, &cur);
            let precond = match pre {
                Pre::Match(v) => Precondition::IfMatch(v),
                Pre::Create => Precondition::IfNoneMatch,
            };
            let out = ws.write(f, content, precond).map_err(mem_err)?;
            // 新建条目时在索引末尾追加一行（16）。
            let mut index_updated = false;
            if let (MemoryFile::Entry(name), Pre::Create) = (f, pre) {
                let line = memory::index_line(name, content);
                let idx = Self::current(ws, &MemoryFile::Index)?;
                self.keep(&MemoryFile::Index, &idx);
                match idx {
                    Some(idx) => {
                        let new = memory::index_append(&idx.content, &line);
                        ws.write(&MemoryFile::Index, &new, Precondition::IfMatch(&idx.sha256))
                            .map_err(mem_err)?;
                    }
                    None => {
                        ws.write(
                            &MemoryFile::Index,
                            &memory::index_append("", &line),
                            Precondition::IfNoneMatch,
                        )
                        .map_err(mem_err)?;
                    }
                }
                index_updated = true;
            }
            Ok(write_result(f, &out, creating, index_updated))
        })();
        match res {
            Ok(v) => {
                if let Some(op) = &op {
                    self.finish(op, &v)?;
                }
                Ok(v)
            }
            Err(e) => {
                self.drop(op);
                Err(e)
            }
        }
    }

    fn delete(&self, ws: &dyn WsOps, f: &MemoryFile, version: &str) -> ApiResult<Value> {
        let MemoryFile::Entry(name) = f else {
            return Err(ApiError::bad_request(
                "invalid_name",
                "只能删除 entries/<名称>",
            ));
        };
        let cur = Self::current(ws, f)?;
        let before = cur
            .as_ref()
            .map_or(ABSENT.to_string(), |c| c.sha256.clone());
        let existing = match self.check(&before, || Ok(delete_result(f, true)))? {
            Step::Done(v) => return Ok(v),
            Step::Run(op) => op,
        };
        match &cur {
            None => return Err(mem_err(MemoryError::NotFound)),
            Some(c) if c.sha256 != version => {
                return Err(mem_err(MemoryError::Conflict(Box::new(cur))));
            }
            _ => {}
        }
        let op = self.begin(existing, "memory.delete", &f.api_name(), &before, ABSENT)?;
        let res = (|| -> ApiResult<Value> {
            self.keep(f, &cur);
            ws.delete(f, version).map_err(mem_err)?;
            let removed = match Self::current(ws, &MemoryFile::Index)? {
                Some(idx) => {
                    let (new, removed) = memory::index_remove(&idx.content, name);
                    if removed {
                        self.keep(&MemoryFile::Index, &Some(idx.clone()));
                        ws.write(&MemoryFile::Index, &new, Precondition::IfMatch(&idx.sha256))
                            .map_err(mem_err)?;
                    }
                    removed
                }
                None => false,
            };
            Ok(delete_result(f, removed))
        })();
        match res {
            Ok(v) => {
                if let Some(op) = &op {
                    self.finish(op, &v)?;
                }
                Ok(v)
            }
            Err(e) => {
                self.drop(op);
                Err(e)
            }
        }
    }
}

fn write_result(
    f: &MemoryFile,
    c: &memory::FileContent,
    created: bool,
    index_updated: bool,
) -> Value {
    let mut body = serde_json::to_value(c).unwrap_or_default();
    body["created"] = json!(created);
    body["index_updated"] = json!(index_updated);
    body["snapshot_warning"] = json!(snapshot_warning(f, &c.content));
    body
}

fn delete_result(f: &MemoryFile, removed: bool) -> Value {
    json!({
        "deleted": f.api_name(),
        "index_line_removed": removed,
        "notice": if removed { None } else { Some("索引中没有找到链接到该条目的行，只删除了文件") },
    })
}

impl Control {
    /// 在实例的工作区上执行一段阻塞的文件操作，同一实例串行。
    pub async fn with_ws<T: Send + 'static>(
        &self,
        id: &str,
        f: impl FnOnce(&dyn WsOps) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        let inst = self.store.get_instance(id)?;
        let store = self.store.clone();
        let lock = self.mem_locks.get(id);
        tokio::task::spawn_blocking(move || {
            let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let ws = store.open_workspace(&inst).map_err(mem_err)?;
            f(ws.as_ref())
        })
        .await
        .map_err(ApiError::internal)?
    }

    /// 工作区用量（16）。只读，不占用记忆写入的串行锁。
    pub async fn workspace_usage(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(id)?;
        let store = self.store.clone();
        let u = tokio::task::spawn_blocking(move || {
            store
                .open_workspace(&inst)
                .and_then(|ws| ws.usage())
                .map_err(mem_err)
        })
        .await
        .map_err(ApiError::internal)??;
        serde_json::to_value(u).map_err(ApiError::internal)
    }

    pub async fn memory_list(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(id)?;
        let list = self.with_ws(id, |ws| ws.list().map_err(mem_err)).await?;
        let window = self.store.latest_memory_snapshot(id)?;
        Ok(json!({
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
        }))
    }

    pub async fn memory_read(&self, actor: &Actor, id: &str, f: MemoryFile) -> ApiResult<Value> {
        self.authorize(actor)?;
        let c = self
            .with_ws(id, move |ws| ws.read(&f).map_err(mem_err))
            .await?;
        serde_json::to_value(c).map_err(ApiError::internal)
    }

    fn job(&self, actor: &Actor, id: &str, key: Option<&str>, request: Value) -> ApiResult<Job> {
        let key = match key {
            Some(k) => {
                valid_key(k)?;
                Some((
                    actor.scope(),
                    k.to_string(),
                    store::request_digest(&request),
                ))
            }
            None => None,
        };
        Ok(Job {
            store: self.store.clone(),
            instance: id.to_string(),
            versions_by: actor.is_agent().then(|| actor.label()),
            key,
        })
    }

    fn changed(&self, actor: &Actor, id: &str, f: &MemoryFile, action: &str) {
        let by = if actor.is_agent() {
            actor.label()
        } else {
            "admin".into()
        };
        let payload = json!({"kind": "memory.changed", "path": f.display_path(),
            "action": action, "by": by});
        if let Err(e) = self.store.record_system(id, payload, true, false) {
            tracing::warn!("记录 memory.changed 失败：{e}");
        }
    }

    /// 写入记忆文件。返回结果，`created` 表示新建。
    pub async fn memory_write(
        &self,
        actor: &Actor,
        id: &str,
        f: MemoryFile,
        content: String,
        pre: Pre,
        key: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.live_instance(id)?;
        let request = json!({
            "instance": id, "kind": "memory.write", "file": f.api_name(),
            "pre": match &pre { Pre::Match(v) => v.as_str(), Pre::Create => "create" },
            "sha256": sha256_hex(content.as_bytes()),
        });
        let job = self.job(actor, id, key, request)?;
        let f2 = f.clone();
        let res = self
            .with_ws(id, move |ws| job.write(ws, &f2, &content, &pre))
            .await;
        match res {
            Ok(v) => {
                let created = v["created"].as_bool().unwrap_or(false);
                if !v.get("duplicate").is_some_and(|d| d == true) {
                    self.changed(actor, id, &f, if created { "create" } else { "update" });
                }
                self.audit(
                    actor,
                    "memory.write",
                    Some(id),
                    "success",
                    json!({"file": f.api_name(), "bytes": v["size"], "sha256": v["sha256"],
                        "key": key}),
                );
                Ok(v)
            }
            Err(e) => {
                self.audit(
                    actor,
                    "memory.write",
                    Some(id),
                    "rejected",
                    json!({"file": f.api_name(), "error": e.code, "key": key}),
                );
                Err(e)
            }
        }
    }

    pub async fn memory_delete(
        &self,
        actor: &Actor,
        id: &str,
        f: MemoryFile,
        version: String,
        key: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.live_instance(id)?;
        let request = json!({
            "instance": id, "kind": "memory.delete", "file": f.api_name(), "pre": version,
        });
        let job = self.job(actor, id, key, request)?;
        let f2 = f.clone();
        let v = self
            .with_ws(id, move |ws| job.delete(ws, &f2, &version))
            .await?;
        self.changed(actor, id, &f, "delete");
        self.audit(
            actor,
            "memory.delete",
            Some(id),
            "success",
            json!({"file": f.api_name(), "index_line_removed": v["index_line_removed"],
                "key": key}),
        );
        Ok(v)
    }

    /// 请实例整理记忆。网页管理员以 `console` 身份发送（16）；管理 Agent 以实例间消息发送。
    pub async fn memory_tidy(
        &self,
        actor: &Actor,
        id: &str,
        key: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        let v = match actor {
            Actor::Admin { username, .. } => {
                let client_id = match key {
                    Some(k) => {
                        valid_key(k)?;
                        format!("tidy-{k}")
                    }
                    None => random_id("tidy-"),
                };
                self.post_console(id, username, &client_id, memory::TIDY_MESSAGE)?
            }
            Actor::Agent { id: from, .. } => {
                let k = key
                    .map(str::to_string)
                    .unwrap_or_else(|| random_id("tidy-"));
                let out_key = format!("{k}:tidy");
                let from = from.clone();
                let target = id.to_string();
                self.once(
                    actor,
                    Some(&k),
                    Some(id),
                    "memory.tidy",
                    json!({}),
                    || async move {
                        let d = self.deliver(&super::peers::Outgoing {
                            from: &from,
                            target: &target,
                            kind: "send",
                            reply_to: None,
                            body: memory::TIDY_MESSAGE,
                            key: &out_key,
                        })?;
                        Ok(d.json())
                    },
                )
                .await?
            }
        };
        self.audit(
            actor,
            "memory.tidy",
            Some(id),
            "success",
            json!({"message_id": v["message_id"], "out_id": v["out_id"], "key": key}),
        );
        Ok(v)
    }

    pub fn memory_versions(&self, actor: &Actor, id: &str, file: Option<&str>) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.store.get_instance(id)?;
        Ok(json!({"items": self.store.memory_versions(id, file)?}))
    }

    /// 以 `console` 身份写入来信。`client_msg_id` 重复时只入库一次。
    pub fn post_console(
        &self,
        id: &str,
        sender: &str,
        client_id: &str,
        body: &str,
    ) -> ApiResult<Value> {
        self.post_console_inner(id, sender, client_id, body, None)
    }

    pub(crate) fn post_live_console(
        &self,
        id: &str,
        sender: &str,
        internal_id: &str,
        body: &str,
        call_id: &str,
    ) -> ApiResult<Value> {
        self.post_console_inner(id, sender, internal_id, body, Some(call_id))
    }

    fn post_console_inner(
        &self,
        id: &str,
        sender: &str,
        client_id: &str,
        body: &str,
        live_call_id: Option<&str>,
    ) -> ApiResult<Value> {
        let inst = self.live_instance(id)?;
        let inbound = match live_call_id {
            Some(call_id) => self
                .store
                .insert_live_inbound(id, sender, client_id, body, call_id)?,
            None => self
                .store
                .insert_inbound(id, store::CONSOLE, sender, client_id, body)?,
        };
        let alive = self.life.sup.is_connected(id);
        if !inbound.duplicate && alive {
            self.life.wake(id, &inbound, store::CONSOLE, body);
        }
        Ok(json!({
            "message_id": inbound.message_id,
            "seq": inbound.timeline_seq,
            "duplicate": inbound.duplicate,
            "delivery": if alive { "now" } else { "after_start" },
            "state": inst.state,
        }))
    }
}
