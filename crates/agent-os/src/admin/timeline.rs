//! 会话视图、实时推送、console 消息与作业（16、A40、A41）。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use super::auth::{self, Authed};
use super::instances::summary;
use super::{ApiError, ApiResult, AppState, Body};
use crate::manage::{Actor, Control};
use crate::render;
use crate::store::{Notice, Store, TimelineRow};

pub const MAX_MESSAGE: usize = 64 * 1024;
/// 单块输出超过此值时条目只带首尾片段（16）。
pub const BIG_OUTPUT: usize = 64 * 1024;
pub const OUTPUT_EDGE: usize = 8 * 1024;
const PAGE_DEFAULT: i64 = 200;
const PAGE_MAX: i64 = 500;

fn head(s: &str, n: usize) -> &str {
    let mut i = n.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

fn tail(s: &str, n: usize) -> &str {
    let mut i = s.len().saturating_sub(n);
    while !s.is_char_boundary(i) {
        i += 1;
    }
    &s[i..]
}

/// 会话项的接口形式：记录本身加 `terminal` 渲染结果。
pub fn item_json(row: &TimelineRow) -> Value {
    let terminal = render::render(row);
    let mut v = json!({"seq": row.seq, "type": row.kind, "at": row.at});
    if let (Value::Object(o), Value::Object(p)) = (&mut v, &row.payload) {
        for (k, val) in p {
            o.entry(k.clone()).or_insert_with(|| val.clone());
        }
    }
    if row.kind == "observation" {
        for stream in ["stdout", "stderr"] {
            let Some(s) = row.payload.get(stream).and_then(Value::as_str) else {
                continue;
            };
            if s.len() > BIG_OUTPUT {
                v[stream] = json!(head(s, OUTPUT_EDGE));
                v[format!("{stream}_tail")] = json!(tail(s, OUTPUT_EDGE));
                v[format!("{stream}_total")] = json!(s.len());
                v["display_truncated"] = json!(true);
            }
        }
        let t = row
            .payload
            .get("truncated_total")
            .is_some_and(|v| !v.is_null());
        v["truncated"] = json!(t);
    }
    v["terminal"] = json!(terminal);
    v
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    before: Option<i64>,
    after: Option<i64>,
    limit: Option<i64>,
}

pub async fn timeline(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<Value>> {
    state.store.get_instance(&id)?;
    if q.before.is_some() && q.after.is_some() {
        return Err(ApiError::bad_request(
            "invalid_query",
            "before 与 after 只能给一个",
        ));
    }
    let limit = q.limit.unwrap_or(PAGE_DEFAULT).clamp(1, PAGE_MAX);
    let rows = state
        .store
        .timeline_page(&id, q.before, q.after, limit + 1)?;
    let has_more = rows.len() as i64 > limit;
    let rows: Vec<_> = if q.after.is_some() {
        rows.into_iter().take(limit as usize).collect()
    } else {
        let skip = rows.len().saturating_sub(limit as usize);
        rows.into_iter().skip(skip).collect()
    };
    // 首屏的游标必须和这一页取自同一次读取。再次查询 MAX(seq) 会跳过
    // 在读取和渲染之间提交、只应该通过 SSE 送达的新记录。
    let latest = if q.before.is_none() && q.after.is_none() {
        rows.last().map_or(0, |r| r.seq)
    } else {
        state.store.latest_seq(&id)?
    };
    Ok(Json(json!({
        "items": rows.iter().map(item_json).collect::<Vec<_>>(),
        "has_more": has_more,
        "latest_seq": latest,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamQuery {
    after: Option<i64>,
}

type Tx = mpsc::Sender<Result<Event, Infallible>>;

/// 补发 `last` 之后的记录。客户端断开时返回 `false`。
async fn send_after(store: &Store, id: &str, last: &mut i64, tx: &Tx) -> bool {
    loop {
        let rows = match store.timeline_page(id, None, Some(*last), PAGE_MAX) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("读取会话失败：{e}");
                return false;
            }
        };
        if rows.is_empty() {
            return true;
        }
        for row in rows {
            *last = row.seq;
            let ev = Event::default()
                .event("item")
                .id(row.seq.to_string())
                .data(item_json(&row).to_string());
            if tx.send(Ok(ev)).await.is_err() {
                return false;
            }
        }
    }
}

pub async fn stream(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<StreamQuery>,
) -> ApiResult<Response> {
    state.store.get_instance(&id)?;
    let mut rx = state.store.subscribe();
    let from_header = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok());
    let start = match from_header.or(q.after) {
        Some(n) => n,
        None => state.store.latest_seq(&id)?,
    };
    let (tx, out) = mpsc::channel(256);
    let st = state.clone();
    tokio::spawn(async move {
        let mut last = start;
        if !send_after(&st.store, &id, &mut last, &tx).await {
            return;
        }
        // 被动接收不延长登录时间。空闲时也要能收回过期的长连接。
        let mut recheck = tokio::time::interval(Duration::from_secs(60));
        recheck.tick().await;
        loop {
            let n = tokio::select! {
                _ = recheck.tick() => {
                    if !auth::session_alive(&st, &headers, &a.ctx) { return; }
                    continue;
                }
                _ = tx.closed() => return,
                n = rx.recv() => n,
            };
            match n {
                Ok(n) if n.instance() != id => {}
                Ok(Notice::Item { seq, .. }) if seq <= last => {}
                Ok(_) if !auth::session_alive(&st, &headers, &a.ctx) => return,
                Ok(Notice::Item { .. }) => {
                    if !send_after(&st.store, &id, &mut last, &tx).await {
                        return;
                    }
                }
                Ok(Notice::Update { seq, status, .. }) => {
                    let mut data = json!({"seq": seq, "status": status});
                    if status == "failed"
                        && let Ok(Some(code)) = Store::delivery_failure(&st.store.conn(), seq)
                    {
                        data["error_code"] = json!(code);
                    }
                    let ev = Event::default().event("update").data(data.to_string());
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                }
                Ok(Notice::State { .. }) => {
                    let data = st
                        .store
                        .get_instance(&id)
                        .ok()
                        .and_then(|i| summary(&st, &i).ok());
                    if let Some(d) = data {
                        let ev = Event::default().event("state").data(d.to_string());
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                }
                // 跟不上时关闭连接，客户端重连后按序号补读。
                Err(broadcast::error::RecvError::Lagged(_))
                | Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    Ok(Sse::new(ReceiverStream::new(out))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageReq {
    pub(super) client_msg_id: String,
    pub(super) body: String,
}

fn valid_client_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

pub async fn send_message(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(req): Body<MessageReq>,
) -> ApiResult<Response> {
    let v = deliver(&state, &a, &id, req)?;
    let status = if v["duplicate"] == true {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(v)).into_response())
}

pub(super) fn deliver(state: &AppState, a: &Authed, id: &str, req: MessageReq) -> ApiResult<Value> {
    if !valid_client_id(&req.client_msg_id) {
        return Err(ApiError::bad_request(
            "invalid_field",
            "client_msg_id 须为 1 到 128 个字母、数字或 -_.:",
        ));
    }
    check_body(&req.body)?;
    let v = state
        .ctl
        .post_console(id, &a.username, &req.client_msg_id, &req.body)?;
    audit_message(&state.ctl, &a.actor(), id, &req.body, &v);
    Ok(v)
}

/// 投递通话里交代的事。`sender` 是信头里的发送人。
pub(super) fn deliver_voice(
    ctl: &Control,
    actor: &Actor,
    sender: &str,
    id: &str,
    internal_id: &str,
    body: &str,
    call_id: &str,
) -> ApiResult<Value> {
    check_body(body)?;
    let v = ctl.post_live_console(id, sender, internal_id, body, call_id)?;
    audit_message(ctl, actor, id, body, &v);
    Ok(v)
}

fn check_body(body: &str) -> ApiResult<()> {
    if body.trim().is_empty() || body.len() > MAX_MESSAGE {
        return Err(ApiError::bad_request(
            "invalid_field",
            "消息不能为空，且不超过 64 KB",
        ));
    }
    Ok(())
}

fn audit_message(ctl: &Control, actor: &Actor, id: &str, body: &str, v: &Value) {
    if v["duplicate"].as_bool() != Some(true) {
        ctl.audit(
            actor,
            "message.send",
            Some(id),
            "success",
            json!({"message_id": v["message_id"], "bytes": body.len()}),
        );
    }
}

pub async fn jobs(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!({"items": state.ctl.jobs(&a.actor(), &id)?})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputQuery {
    after: Option<i64>,
    limit: Option<i64>,
}

pub async fn job_output(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((id, job)): Path<(String, String)>,
    Query(q): Query<OutputQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let (j, blocks, gaps) =
        state
            .ctl
            .job_output(&a.actor(), &id, &job, q.after.unwrap_or(-1), limit)?;
    let next = blocks.last().map(|b| b.block);
    Ok(Json(json!({
        "job": j,
        "blocks": blocks.iter().map(|b| json!({
            "block": b.block, "stream": b.stream, "data": b.data,
            "terminal": render::escape(&b.data),
        })).collect::<Vec<_>>(),
        "gaps": gaps.iter().map(|(f, t)| json!({"from": f, "to": t})).collect::<Vec<_>>(),
        "next_after": next,
    })))
}

pub async fn cancel_job(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path((id, job)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        state.ctl.cancel_job(&a.actor(), &id, &job, None).await?,
    ))
}
