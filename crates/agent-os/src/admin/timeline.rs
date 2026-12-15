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

use super::auth::Authed;
use super::instances::summary;
use super::{ApiError, ApiResult, AppState, Body, audit};
use crate::lifecycle::CancelError;
use crate::render;
use crate::store::{CONSOLE, Notice, Store, TimelineRow};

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
    Ok(Json(json!({
        "items": rows.iter().map(item_json).collect::<Vec<_>>(),
        "has_more": has_more,
        "latest_seq": state.store.latest_seq(&id)?,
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
    _a: Authed,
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
        loop {
            let n = tokio::select! {
                _ = tx.closed() => return,
                n = rx.recv() => n,
            };
            match n {
                Ok(n) if n.instance() != id => {}
                Ok(Notice::Item { .. }) => {
                    if !send_after(&st.store, &id, &mut last, &tx).await {
                        return;
                    }
                }
                Ok(Notice::Update { seq, status, .. }) => {
                    let ev = Event::default()
                        .event("update")
                        .data(json!({"seq": seq, "status": status}).to_string());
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
    client_msg_id: String,
    body: String,
}

fn valid_client_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// 以 `console` 身份写入来信。`client_msg_id` 重复时只入库一次。
pub(super) fn post_console(
    state: &AppState,
    id: &str,
    sender: &str,
    client_id: &str,
    body: &str,
) -> ApiResult<Value> {
    let inst = state.store.get_instance(id)?;
    if inst.archived {
        return Err(ApiError::conflict("archived", "实例已归档"));
    }
    let inbound = state
        .store
        .insert_inbound(id, CONSOLE, sender, client_id, body)?;
    let alive = state.life.sup.is_alive(id);
    if !inbound.duplicate && alive {
        state.life.wake(id, &inbound, CONSOLE, body);
    }
    Ok(json!({
        "message_id": inbound.message_id,
        "seq": inbound.timeline_seq,
        "duplicate": inbound.duplicate,
        "delivery": if alive { "now" } else { "after_start" },
        "state": inst.state,
    }))
}

pub async fn send_message(
    State(state): State<Arc<AppState>>,
    a: Authed,
    Path(id): Path<String>,
    Body(req): Body<MessageReq>,
) -> ApiResult<Response> {
    if !valid_client_id(&req.client_msg_id) {
        return Err(ApiError::bad_request(
            "invalid_field",
            "client_msg_id 须为 1 到 128 个字母、数字或 -_.:",
        ));
    }
    if req.body.trim().is_empty() || req.body.len() > MAX_MESSAGE {
        return Err(ApiError::bad_request(
            "invalid_field",
            "消息不能为空，且不超过 64 KB",
        ));
    }
    let v = post_console(&state, &id, &a.username, &req.client_msg_id, &req.body)?;
    let dup = v["duplicate"].as_bool() == Some(true);
    if !dup {
        audit::record(
            &state,
            &a.ctx,
            Some(&a.token_hash),
            "message.send",
            Some(&id),
            "success",
            json!({"message_id": v["message_id"], "bytes": req.body.len()}),
        );
    }
    let status = if dup {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(v)).into_response())
}

pub async fn jobs(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    state.store.get_instance(&id)?;
    Ok(Json(json!({"items": state.store.list_jobs(&id)?})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputQuery {
    after: Option<i64>,
    limit: Option<i64>,
}

pub async fn job_output(
    State(state): State<Arc<AppState>>,
    _a: Authed,
    Path((id, job)): Path<(String, String)>,
    Query(q): Query<OutputQuery>,
) -> ApiResult<Json<Value>> {
    let j = state.store.get_job(&id, &job)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let (blocks, gaps) = state
        .store
        .job_output(&id, &job, q.after.unwrap_or(-1), limit)?;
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
    let res = state.life.cancel_job(&id, &job).await;
    let (result, out) = match res {
        Ok(seq) => ("success", Ok(Json(json!({"job_id": job, "seq": seq})))),
        Err(CancelError::NotRunning) => (
            "rejected",
            Err(ApiError::conflict("job_not_running", "作业不在运行")),
        ),
        Err(CancelError::InstanceStopped) => (
            "rejected",
            Err(ApiError::conflict("instance_not_running", "实例未运行")),
        ),
        Err(CancelError::Driver(m)) => (
            "failed",
            Err(ApiError::new(StatusCode::BAD_GATEWAY, "driver_error", m)),
        ),
        Err(CancelError::Store(e)) => ("failed", Err(e.into())),
    };
    if !matches!(&out, Err(e) if e.status == StatusCode::NOT_FOUND) {
        audit::record(
            &state,
            &a.ctx,
            Some(&a.token_hash),
            "job.cancel",
            Some(&id),
            result,
            json!({"job_id": job}),
        );
    }
    out
}
