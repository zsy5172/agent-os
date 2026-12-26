//! Codex 账号与后端会话的管理（13）：账号增删、登录、退出，实例的主会话、子会话、
//! 请求与事件，中断主线程，以及修改主后端或账号时的预检。

use std::time::Duration;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Actor, Control};
use crate::admin::validate;
use crate::admin::{ApiError, ApiResult};
use crate::backend::codex::account::check_api_key_connection;
use crate::runtime::store_backend::CodexAccount;
use crate::store::StoreError;

/// 登录前等账号进程就绪的时间（自定）。
const CONN_WAIT: Duration = Duration::from_secs(10);
/// `events` 每次最多返回的条数。
const EVENTS_LIMIT: i64 = 200;

fn unprocessable(code: &'static str, msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, msg)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountReq {
    pub id: String,
    pub name: Option<String>,
    /// `chatgpt` 或 `api_key`。
    pub method: String,
    /// `api_key` 时为 `[[model_connections]]` 里的连接名。
    pub api_key_connection: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginReq {
    /// `chatgpt` 或 `api_key`，须与账号方式一致。
    #[serde(rename = "type")]
    pub kind: String,
}

/// 新账号可以用的系统用户号：起点，以及同名账号留下的目录的属主。删除账号不删目录，里面可能还有
/// 登录凭据，所以起点要高过每个留下的目录的属主，免得新账号的进程能读到。
fn account_uids(dir: &std::path::Path, id: &str, base: i64) -> (i64, Option<i64>) {
    use std::os::unix::fs::MetadataExt;
    let mut floor = base;
    let mut own = None;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Some(uid) = e.metadata().ok().map(|m| m.uid() as i64) else {
            continue;
        };
        if uid < base {
            continue;
        }
        floor = floor.max(uid + 1);
        if e.file_name() == id {
            own = Some(uid);
        }
    }
    (floor, own)
}

impl Control {
    /// `[codex]` 已配置且账号进程可以启动。
    pub(crate) fn codex_ready(&self) -> ApiResult<&std::sync::Arc<crate::backend::codex::Hub>> {
        let Some(hub) = self.hub() else {
            return Err(unprocessable(
                "codex_unavailable",
                "宿主没有配置 Codex 后端（[codex]）",
            ));
        };
        if let Some(p) = hub.unavailable() {
            return Err(unprocessable(
                "codex_unavailable",
                format!("Codex 后端不可用：{p}"),
            ));
        }
        Ok(hub)
    }

    /// 实例引用的账号必须存在。
    pub(crate) fn existing_account(&self, id: &str) -> ApiResult<CodexAccount> {
        if self.hub().is_none() {
            return Err(unprocessable(
                "codex_unavailable",
                "宿主没有配置 Codex 后端（[codex]）",
            ));
        }
        match self.store.codex_account(id) {
            Ok(a) => Ok(a),
            Err(StoreError::NotFound) => Err(unprocessable(
                "account_missing",
                format!("没有 Codex 账号 {id}"),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// 交接预检（实现文档“交接”第 1 步）：目标为 `codex` 时 Hub 可用、账号为 `ready`；
    /// 目标为 `native` 时模型连接有效。
    pub(crate) fn handoff_preflight(
        &self,
        backend: &str,
        account: Option<&str>,
        connection: &str,
        model: &str,
    ) -> ApiResult<()> {
        if backend == "codex" {
            self.codex_ready()?;
            let id = account.unwrap_or_default();
            let a = self.existing_account(id)?;
            if a.status != "ready" {
                return Err(unprocessable(
                    "account_not_ready",
                    format!("Codex 账号 {id} 未登录（{}），先登录再切换", a.status),
                ));
            }
            Ok(())
        } else {
            validate::model(&self.config(), connection, model)
                .map_err(|e| unprocessable("model_invalid", e.message))
        }
    }

    fn account_view(&self, a: &CodexAccount) -> ApiResult<Value> {
        let mut v = serde_json::to_value(a).map_err(ApiError::internal)?;
        // 账号自己没有错误时显示 Codex 整体的问题（缺 `codex-code-mode-host` 等）。
        if a.diagnostic.is_none()
            && let Some(p) = self.hub().and_then(|h| h.problem())
        {
            v["diagnostic"] = json!(p);
        }
        v["users"] = json!(self.store.codex_account_users(&a.id)?);
        v["process"] = json!(match self.hub() {
            Some(h) if h.conn(&a.id).is_ok() => "running",
            Some(h) if h.unavailable().is_some() => "unavailable",
            Some(_) => "starting",
            None => "unavailable",
        });
        Ok(v)
    }

    pub fn codex_accounts(&self, actor: &Actor) -> ApiResult<Value> {
        self.authorize(actor)?;
        let items = self
            .store
            .codex_accounts()?
            .iter()
            .map(|a| self.account_view(a))
            .collect::<ApiResult<Vec<_>>>()?;
        Ok(json!({ "items": items }))
    }

    pub fn codex_account(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let a = self.store.codex_account(id)?;
        self.account_view(&a)
    }

    pub fn create_codex_account(&self, actor: &Actor, req: AccountReq) -> ApiResult<Value> {
        self.authorize(actor)?;
        let hub = self.codex_ready()?.clone();
        let cfg = self.config();
        let id = validate::account_id(&req.id)?;
        let name = validate::name(req.name.as_deref().unwrap_or(&id))?;
        let conn = match req.method.as_str() {
            "chatgpt" => {
                if req.api_key_connection.is_some() {
                    return Err(ApiError::bad_request(
                        "invalid_field",
                        "ChatGPT 账号不使用 api_key_connection",
                    ));
                }
                None
            }
            "api_key" => {
                let Some(c) = &req.api_key_connection else {
                    return Err(ApiError::bad_request(
                        "invalid_field",
                        "api_key 账号需要 api_key_connection",
                    ));
                };
                let Some(m) = cfg.model_connections.iter().find(|m| &m.name == c) else {
                    return Err(unprocessable("api_key_connection", "模型连接不在配置中"));
                };
                check_api_key_connection(m).map_err(|e| unprocessable("api_key_connection", e))?;
                Some(c.as_str())
            }
            _ => {
                return Err(ApiError::bad_request(
                    "invalid_field",
                    "method 只能是 chatgpt 或 api_key",
                ));
            }
        };
        let (floor, own) = match &cfg.codex {
            Some(c) => account_uids(&c.accounts_dir, &id, c.uid_base as i64),
            None => (64000, None),
        };
        let a = match self
            .store
            .create_codex_account(&id, &name, &req.method, conn, floor, own)
        {
            Ok(a) => a,
            Err(StoreError::Conflict(_)) => {
                return Err(ApiError::conflict("account_exists", "账号 ID 已存在"));
            }
            Err(e) => return Err(e.into()),
        };
        hub.ensure_account(&id);
        self.audit(
            actor,
            "codex.account.create",
            None,
            "success",
            json!({"account": id, "method": req.method, "api_key_connection": conn}),
        );
        self.account_view(&a)
    }

    pub async fn delete_codex_account(&self, actor: &Actor, id: &str) -> ApiResult<()> {
        self.authorize(actor)?;
        match self.store.delete_codex_account(id) {
            Ok(()) => {}
            Err(StoreError::Conflict(_)) => {
                let users = self.store.codex_account_users(id)?;
                return Err(ApiError::conflict("account_in_use", "仍有实例使用这个账号")
                    .with(json!({ "users": users })));
            }
            Err(e) => return Err(e.into()),
        }
        if let Some(h) = self.hub() {
            h.remove_account(id).await;
        }
        self.audit(
            actor,
            "codex.account.delete",
            None,
            "success",
            json!({ "account": id }),
        );
        Ok(())
    }

    /// 登录。ChatGPT 返回验证地址和一次性代码，只在这次响应里给出，不写入审计。
    pub async fn login_codex_account(
        &self,
        actor: &Actor,
        id: &str,
        req: LoginReq,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        let hub = self.codex_ready()?.clone();
        let a = self.store.codex_account(id)?;
        if req.kind != a.method {
            return Err(ApiError::bad_request(
                "invalid_field",
                format!("账号 {id} 的登录方式是 {}", a.method),
            ));
        }
        hub.wait_conn(id, CONN_WAIT)
            .await
            .map_err(|e| unprocessable("account_process", e))?;
        let mut body = match a.method.as_str() {
            "chatgpt" => match hub.login_chatgpt(id).await {
                Ok(code) => json!({
                    "verification_url": code.verification_url,
                    "user_code": code.user_code,
                }),
                Err(e) => {
                    self.audit(
                        actor,
                        "codex.account.login",
                        None,
                        "failure",
                        json!({"account": id, "method": "chatgpt", "error": e}),
                    );
                    return Err(unprocessable("login_failed", e));
                }
            },
            _ => {
                let cfg = self.config();
                let name = a.api_key_connection.clone().unwrap_or_default();
                let Some(m) = cfg.model_connections.iter().find(|m| m.name == name) else {
                    return Err(unprocessable("api_key_connection", "模型连接不在配置中"));
                };
                if let Err(e) = hub.login_api_key(id, m).await {
                    self.audit(
                        actor,
                        "codex.account.login",
                        None,
                        "failure",
                        json!({"account": id, "method": "api_key", "error": e}),
                    );
                    return Err(unprocessable("login_failed", e));
                }
                json!({})
            }
        };
        self.audit(
            actor,
            "codex.account.login",
            None,
            if a.method == "chatgpt" {
                "accepted"
            } else {
                "success"
            },
            json!({"account": id, "method": a.method}),
        );
        body["account"] = self.account_view(&self.store.codex_account(id)?)?;
        Ok(body)
    }

    pub async fn logout_codex_account(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let hub = self.codex_ready()?.clone();
        self.store.codex_account(id)?;
        hub.wait_conn(id, CONN_WAIT)
            .await
            .map_err(|e| unprocessable("account_process", e))?;
        hub.logout(id)
            .await
            .map_err(|e| unprocessable("logout_failed", e))?;
        self.audit(
            actor,
            "codex.account.logout",
            None,
            "success",
            json!({ "account": id }),
        );
        self.account_view(&self.store.codex_account(id)?)
    }

    /// 实例的主会话、子会话与主会话最近的请求。
    pub fn backend_view(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(id)?;
        let sessions = self.store.backend_sessions(id)?;
        let main = sessions
            .iter()
            .find(|s| Some(s.id) == inst.main_session)
            .cloned();
        let previous: Vec<_> = sessions
            .iter()
            .filter(|s| s.role == "main" && Some(s.id) != inst.main_session)
            .rev()
            .take(5)
            .cloned()
            .collect();
        let subs: Vec<_> = sessions
            .iter()
            .filter(|s| s.role == "sub")
            .rev()
            .take(50)
            .cloned()
            .collect();
        let requests = match &main {
            Some(s) => self.store.recent_backend_requests(s.id, 20)?,
            None => Vec::new(),
        };
        // 未结算的请求在重试时带上原因（实现记录“重试与错误通知”）。
        let mut items = Vec::with_capacity(requests.len());
        for r in requests {
            let retrying = if crate::runtime::store_backend::is_terminal(&r.phase) {
                None
            } else {
                self.store.retrying(r.id)?
            };
            let mut v = serde_json::to_value(&r).unwrap_or_default();
            if let Some((message, at)) = retrying {
                v["retrying"] = json!({"message": message, "at": at});
            }
            items.push(v);
        }
        Ok(json!({
            "backend": inst.backend,
            "codex_account": inst.codex_account,
            "main_session": main,
            "previous_main_sessions": previous,
            "sub_sessions": subs,
            "recent_requests": items,
        }))
    }

    /// 会话事件，按本地序号读，每次最多 200 条。
    pub fn backend_events(
        &self,
        actor: &Actor,
        id: &str,
        session: i64,
        request: Option<i64>,
        after: i64,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        let s = self.store.backend_session(session)?;
        if s.instance_id != id {
            return Err(ApiError::not_found());
        }
        let (items, first) = self
            .store
            .backend_events(session, request, after, EVENTS_LIMIT)?;
        let truncated = first.is_some_and(|f| f > after + 1);
        Ok(json!({
            "session": s,
            "items": items,
            "first_seq": first,
            "truncated": truncated,
        }))
    }

    /// 中断主线程当前回合。
    pub async fn interrupt_backend(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        self.forbid_self(actor, id, "中断")?;
        let inst = self.store.get_instance(id)?;
        if inst.backend != "codex" {
            return Err(ApiError::conflict("not_codex", "实例的主后端不是 Codex"));
        }
        let hub = self.codex_ready()?.clone();
        let done = crate::runtime::codex_loop::interrupt_main(&self.store, &hub, id)
            .await
            .map_err(|e| unprocessable("interrupt_failed", e))?;
        self.audit(
            actor,
            "instance.backend.interrupt",
            Some(id),
            if done { "success" } else { "noop" },
            json!({}),
        );
        Ok(json!({ "interrupted": done }))
    }
}
