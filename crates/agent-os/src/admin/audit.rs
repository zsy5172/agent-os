//! 管理员操作审计。不记录密码、消息正文和文件内容（16、A43）。操作者见 17。

use std::sync::Arc;

use crate::db::params;
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::Value;

use super::auth::Authed;
use super::{ApiResult, AppState, ReqCtx};
use crate::util::now;

/// 登录、退出等与会话本身有关的审计。其余操作经 `Control::audit` 记录。
pub fn record(
    state: &AppState,
    ctx: &ReqCtx,
    session: Option<&str>,
    action: &str,
    instance: Option<&str>,
    result: &str,
    detail: Value,
) {
    let session = session.map(|s| s.chars().take(12).collect::<String>());
    let actor = match &session {
        Some(s) => format!("admin:{s}"),
        None => "admin".to_string(),
    };
    let res = state.store.conn().execute(
        "INSERT INTO admin_audit (at, session, source_addr, action, instance_id, result, detail,
           actor)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            now(),
            session,
            ctx.client_ip.to_string(),
            action,
            instance,
            result,
            detail.to_string(),
            actor
        ],
    );
    if let Err(e) = res {
        tracing::error!("写入审计失败：{e}");
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditQuery {
    before: Option<i64>,
    limit: Option<i64>,
    /// 完整操作者，或 `admin`、`agent` 按前缀筛选（17）。
    actor: Option<String>,
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    Ok(Json(state.ctl.audit_list(
        &a.actor(),
        q.before,
        limit,
        q.actor.as_deref(),
    )?))
}
