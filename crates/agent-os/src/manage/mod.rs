//! 管理模块（17）：网页管理员和管理 Agent 共用的业务操作。权限、审计和幂等都在这里，
//! HTTP 处理函数与 `agent admin` 只负责解析请求和格式化结果。

use std::future::Future;
use std::sync::{Arc, OnceLock, RwLock};

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::admin::{ApiError, ApiResult};
use crate::config::Config;
use crate::db::params;
use crate::lifecycle::Lifecycle;
use crate::store::{self, Instance, NewOp, Operation, Store};
use crate::util::now;

pub mod codex;
pub mod events;
pub mod hardware;
pub mod hwlink;
pub mod im;
pub mod instances;
pub mod memory;
pub mod node_invites;
pub mod nodes;
pub mod peers;
pub mod ports;
mod records;

/// 同一操作者同一幂等键的异步操作串行执行。只持有弱引用，完成或取消后下次清理。
type OperationLocks = std::sync::Mutex<
    std::collections::HashMap<(String, String), std::sync::Weak<tokio::sync::Mutex<()>>>,
>;

/// 宿主上共用的管理状态。服务启动时与 `Lifecycle` 一起创建，交给管理端和宿主接口。
pub struct Control {
    pub store: Arc<Store>,
    pub life: Arc<Lifecycle>,
    config: RwLock<Arc<Config>>,
    pub mem_locks: crate::memory::Locks,
    operation_locks: OperationLocks,
    /// 配置了 `[codex]` 时的账号进程与子会话驱动（13）。
    codex: OnceLock<(
        Arc<crate::backend::codex::Hub>,
        Arc<crate::runtime::backend_cli::Subs>,
    )>,
    /// 节点路由（18）。模拟驱动不设置。
    nodes: OnceLock<Arc<crate::supervisor::nodes::NodeRouter>>,
    /// 节点入口（19）。
    node_hub: OnceLock<Arc<crate::node::hub::NodeHub>>,
    /// 即时消息入口的状态与变更通知（22）。
    pub im: Arc<crate::im::Shared>,
    /// 本机节点运行方式检查的缓存（25），60 秒内复用。
    local_isolation: std::sync::Mutex<Option<(std::time::Instant, Vec<serde_json::Value>)>>,
    /// 硬件的接通器（24）。
    hw_links: std::sync::OnceLock<Arc<hwlink::HwLinks>>,
    /// 本机硬件识别结果的缓存（24）。
    local_hardware: std::sync::Mutex<Option<(std::time::Instant, crate::hardware::Catalog)>>,
    /// 网页端口的监听（pages.md）。管理页没有启动时为空。
    pages: OnceLock<Arc<crate::admin::pages::Pages>>,
}

impl Control {
    pub fn new(store: Arc<Store>, life: Arc<Lifecycle>, config: Config) -> Arc<Self> {
        Arc::new(Self {
            store,
            life,
            config: RwLock::new(Arc::new(config)),
            mem_locks: crate::memory::Locks::default(),
            operation_locks: Default::default(),
            codex: OnceLock::new(),
            nodes: OnceLock::new(),
            node_hub: OnceLock::new(),
            im: Arc::default(),
            local_isolation: Default::default(),
            local_hardware: Default::default(),
            hw_links: Default::default(),
            pages: OnceLock::new(),
        })
    }

    pub fn set_codex(
        &self,
        hub: Arc<crate::backend::codex::Hub>,
        subs: Arc<crate::runtime::backend_cli::Subs>,
    ) {
        let _ = self.codex.set((hub, subs));
    }

    pub fn hub(&self) -> Option<&Arc<crate::backend::codex::Hub>> {
        self.codex.get().map(|(h, _)| h)
    }

    pub fn subs(&self) -> Option<&Arc<crate::runtime::backend_cli::Subs>> {
        self.codex.get().map(|(_, s)| s)
    }

    pub fn config(&self) -> Arc<Config> {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_config(&self, cfg: Config) {
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(cfg);
    }
}

/// 发起管理操作的一方。
#[derive(Debug, Clone)]
pub enum Actor {
    /// 通过 16 的登录和 CSRF 检查的网页管理员。`session` 为会话令牌的哈希。
    Admin {
        session: String,
        addr: String,
        username: String,
    },
    /// bridge 绑定的实例与代次。
    Agent { id: String, epoch: i64 },
}

impl Actor {
    /// 审计里的操作者：`admin:<会话前 12 位>` 或 `agent:<实例 ID>`。
    pub fn label(&self) -> String {
        match self {
            Actor::Admin { session, .. } => {
                format!("admin:{}", session.chars().take(12).collect::<String>())
            }
            Actor::Agent { id, .. } => format!("agent:{id}"),
        }
    }

    /// 幂等键的范围。只有一个管理员账号，所有网页会话共用 `admin`（自定）。
    pub fn scope(&self) -> String {
        match self {
            Actor::Admin { .. } => "admin".into(),
            Actor::Agent { id, .. } => format!("agent:{id}"),
        }
    }

    pub fn agent_id(&self) -> Option<&str> {
        match self {
            Actor::Agent { id, .. } => Some(id),
            Actor::Admin { .. } => None,
        }
    }

    pub fn is_agent(&self) -> bool {
        matches!(self, Actor::Agent { .. })
    }
}

pub fn forbidden(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, code, message)
}

/// 同一操作者用同一个幂等键提交了不同的请求。
pub fn key_reused(op: &Operation) -> ApiError {
    ApiError::conflict(
        "idempotency_conflict",
        "同一个幂等键已用于另一个请求，请换一个键",
    )
    .with(json!({"operation": op}))
}

pub fn valid_key(key: &str) -> ApiResult<()> {
    if !key.is_empty() && key.len() <= 128 && key.bytes().all(|b| b.is_ascii_graphic()) {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "invalid_key",
            "幂等键须为 1 到 128 个可见 ASCII 字符",
        ))
    }
}

impl Control {
    /// 管理 Agent 每次请求都重新核对：实例未归档、拥有管理权、请求来自当前代次。
    /// 网页管理员已通过登录检查，直接放行。
    pub fn authorize(&self, actor: &Actor) -> ApiResult<()> {
        let Actor::Agent { id, epoch } = actor else {
            return Ok(());
        };
        let inst = match self.store.get_instance(id) {
            Ok(i) => i,
            Err(store::StoreError::NotFound) => {
                return Err(forbidden("not_manager", "没有管理权"));
            }
            Err(e) => return Err(e.into()),
        };
        if inst.archived || !inst.can_manage {
            return Err(forbidden("not_manager", "没有管理权"));
        }
        if inst.epoch != *epoch {
            return Err(forbidden("stale_epoch", "请求来自旧代次，没有管理权"));
        }
        Ok(())
    }

    /// 管理 Agent 不能改变自己的运行状态和配置。
    pub fn forbid_self(&self, actor: &Actor, target: &str, what: &str) -> ApiResult<()> {
        if actor.agent_id() == Some(target) {
            return Err(forbidden(
                "self_forbidden",
                format!("不能{what}自己所在的实例"),
            ));
        }
        Ok(())
    }

    /// 写一条审计。管理 Agent 的代次写入详情。
    pub fn audit(
        &self,
        actor: &Actor,
        action: &str,
        instance: Option<&str>,
        result: &str,
        mut detail: Value,
    ) {
        let (session, addr) = match actor {
            Actor::Admin { session, addr, .. } => (
                Some(session.chars().take(12).collect::<String>()),
                addr.clone(),
            ),
            Actor::Agent { epoch, .. } => {
                if let Value::Object(o) = &mut detail {
                    o.insert("epoch".into(), json!(epoch));
                }
                (None, "bridge".to_string())
            }
        };
        let res = self.store.conn().execute(
            "INSERT INTO admin_audit (at, session, source_addr, action, instance_id, result, detail,
               actor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                now(),
                session,
                addr,
                action,
                instance,
                result,
                detail.to_string(),
                actor.label()
            ],
        );
        if let Err(e) = res {
            tracing::error!("写入审计失败：{e}");
        }
    }

    /// 不经网页或 bridge 的操作者写审计，例如即时消息的发送人 `<入口名>:<用户 ID>`（22）。
    pub fn audit_label(
        &self,
        actor: &str,
        source: &str,
        action: &str,
        instance: Option<&str>,
        detail: Value,
    ) {
        let res = self.store.conn().execute(
            "INSERT INTO admin_audit (at, session, source_addr, action, instance_id, result, detail,
               actor)
             VALUES (?1, NULL, ?2, ?3, ?4, 'success', ?5, ?6)",
            params![now(), source, action, instance, detail.to_string(), actor],
        );
        if let Err(e) = res {
            tracing::error!("写入审计失败：{e}");
        }
    }

    pub fn instance(&self, id: &str) -> ApiResult<Instance> {
        Ok(self.store.get_instance(id)?)
    }

    pub fn live_instance(&self, id: &str) -> ApiResult<Instance> {
        let inst = self.store.get_instance(id)?;
        if inst.archived {
            return Err(ApiError::conflict("archived", "实例已归档"));
        }
        Ok(inst)
    }

    /// 写操作记录后执行，重试返回原结果（取消作业、整理记忆、恢复暂停等）。
    /// 没有键时直接执行。执行失败时删掉记录，同一个键可以再试。
    pub async fn once<F, Fut>(
        &self,
        actor: &Actor,
        key: Option<&str>,
        instance: Option<&str>,
        kind: &str,
        params: Value,
        run: F,
    ) -> ApiResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ApiResult<Value>>,
    {
        let Some(key) = key else {
            return run().await;
        };
        valid_key(key)?;
        let scope = actor.scope();
        let digest =
            store::request_digest(&json!({"instance": instance, "kind": kind, "params": params}));
        let gate = {
            let mut locks = self
                .operation_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            let entry = locks.entry((scope.clone(), key.to_owned())).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                *entry = Arc::downgrade(&lock);
                lock
            })
        };
        let _guard = gate.lock().await;
        self.authorize(actor)?;
        let op_id = match self.claim(&scope, key, instance, kind, &digest, &params)? {
            Claim::Done(v) => return Ok(v),
            Claim::Run(id) => id,
        };
        match run().await {
            Ok(v) => {
                self.finish_op(&op_id, &v)?;
                Ok(v)
            }
            Err(e) => {
                self.drop_op(&op_id);
                Err(e)
            }
        }
    }

    /// 按“操作者 + 键”登记一条进行中的操作。已成功的返回保存的结果；摘要不同返回冲突；
    /// 进行中或失败的记录交还调用方重新执行。
    pub(crate) fn claim(
        &self,
        scope: &str,
        key: &str,
        instance: Option<&str>,
        kind: &str,
        digest: &str,
        params: &Value,
    ) -> ApiResult<Claim> {
        for _ in 0..2 {
            if let Some((op, d)) = self.store.operation_by_key(scope, key)? {
                if d.as_deref() != Some(digest) {
                    return Err(key_reused(&op));
                }
                if op.phase == "succeeded" {
                    return Ok(Claim::Done(stored_result(&op)));
                }
                return Ok(Claim::Run(op.id));
            }
            let conn = self.store.conn();
            let res = store::insert_operation(
                &conn,
                &NewOp {
                    actor: scope,
                    instance,
                    kind,
                    key,
                    digest,
                    params,
                    phase: "running",
                    result: None,
                },
            );
            match res {
                Ok(id) => return Ok(Claim::Run(id)),
                // 并发的同键请求先写入了：重新读取。
                Err(store::StoreError::Db(e)) if e.is_unique_violation() => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(ApiError::conflict(
            "idempotency_conflict",
            "幂等键正被另一请求使用",
        ))
    }

    pub(crate) fn finish_op(&self, op_id: &str, result: &Value) -> ApiResult<()> {
        self.store.conn().execute(
            "UPDATE operations SET phase='succeeded', result=?2, error=NULL, finished_at=?3
             WHERE id=?1",
            params![op_id, result.to_string(), now()],
        )?;
        Ok(())
    }

    pub(crate) fn drop_op(&self, op_id: &str) {
        if let Err(e) = self
            .store
            .conn()
            .execute("DELETE FROM operations WHERE id=?1", [op_id])
        {
            tracing::warn!("删除操作记录失败：{e}");
        }
    }

    /// `agent admin operation --key KEY`：只在自己的范围里查。
    pub fn operation_by_key(&self, actor: &Actor, key: &str) -> ApiResult<Operation> {
        self.store
            .operation_by_key(&actor.scope(), key)?
            .map(|(op, _)| op)
            .ok_or_else(ApiError::not_found)
    }
}

pub(crate) enum Claim {
    Done(Value),
    Run(String),
}

/// 操作记录里保存的结果（JSON 文本）。
pub fn stored_result(op: &Operation) -> Value {
    op.result
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}
