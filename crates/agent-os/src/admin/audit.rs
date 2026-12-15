//! 管理员操作审计。不记录密码、消息正文和文件内容（16、A43）。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::Authed;
use super::{ApiResult, AppState, ReqCtx};
use crate::util::now;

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
    let res = state.store.conn().execute(
        "INSERT INTO admin_audit (at, session, source_addr, action, instance_id, result, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            now(),
            session,
            ctx.client_ip.to_string(),
            action,
            instance,
            result,
            detail.to_string()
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
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let conn = state.store.conn();
    let items: Vec<Value> = conn
        .prepare(
            "SELECT id, at, session, source_addr, action, instance_id, result, detail FROM admin_audit
             WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
        )?
        .query_map(params![q.before.unwrap_or(i64::MAX), limit], |r| {
            let detail: String = r.get(7)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "at": r.get::<_, String>(1)?,
                "session": r.get::<_, Option<String>>(2)?,
                "source_addr": r.get::<_, String>(3)?,
                "action": r.get::<_, String>(4)?,
                "instance_id": r.get::<_, Option<String>>(5)?,
                "result": r.get::<_, String>(6)?,
                "detail": serde_json::from_str::<Value>(&detail).unwrap_or(Value::Null),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Json(json!({ "items": items })))
}
