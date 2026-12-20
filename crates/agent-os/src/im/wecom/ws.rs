//! 企业微信智能机器人的长连接：订阅、心跳、回调、被替换和回执（im-entry.md“企业微信适配器”）。
//! 帧格式按官方 Node.js SDK（`@wecom/aibot-node-sdk` 1.0.7）核对。

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::{Wecom, map_callback, req_id};
use crate::im::adapter::{AdapterError, ChatKind, InboundEvent, InboundSink, StatusSink};

const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

/// 连接一次，直到断开。连上后断开返回 `Ok`，交给网关重连；被替换返回 `Replaced`。
pub async fn run_once(
    wc: &Wecom,
    sink: Arc<dyn InboundSink>,
    status: Arc<dyn StatusSink>,
) -> Result<(), AdapterError> {
    let (mut ws, _) = tokio_tungstenite::connect_async(wc.url.as_str())
        .await
        .map_err(|e| AdapterError::Transient(format!("长连接失败：{e}")))?;
    let sub = req_id("aibot_subscribe");
    let frame = json!({"cmd": "aibot_subscribe", "headers": {"req_id": sub},
                       "body": {"bot_id": wc.bot_id, "secret": wc.secret}});
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .map_err(|e| AdapterError::Transient(format!("发送订阅失败：{e}")))?;
    let deadline = Instant::now() + SUBSCRIBE_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let msg = match tokio::time::timeout(left, ws.next()).await {
            Err(_) => return Err(AdapterError::Transient("订阅没有回执".into())),
            Ok(None) => return Err(AdapterError::Transient("订阅时连接被关闭".into())),
            Ok(Some(Err(e))) => return Err(AdapterError::Transient(format!("订阅失败：{e}"))),
            Ok(Some(Ok(m))) => m,
        };
        let Message::Text(t) = msg else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&t) else {
            continue;
        };
        if v["headers"]["req_id"].as_str() != Some(sub.as_str()) {
            continue;
        }
        let code = v["errcode"].as_i64().unwrap_or(-1);
        if code != 0 {
            let _ = ws.close(None).await;
            return Err(AdapterError::Auth(format!(
                "订阅被拒绝：{code} {}",
                v["errmsg"].as_str().unwrap_or("")
            )));
        }
        break;
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    *wc.out.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    status.set("connected", None);
    tracing::info!(entry = %wc.name, "企业微信长连接已建立");

    let mut ping = tokio::time::interval(wc.ping);
    ping.tick().await;
    let mut last_seen = Instant::now();
    let dead = wc.ping * 2 + Duration::from_secs(5);
    let result: Result<(), String> = loop {
        let wait = dead.saturating_sub(last_seen.elapsed());
        tokio::select! {
            _ = ping.tick() => {
                let f = json!({"cmd": "ping", "headers": {"req_id": req_id("ping")}});
                if let Err(e) = ws.send(Message::Text(f.to_string().into())).await {
                    break Err(format!("发送心跳失败：{e}"));
                }
            }
            out = rx.recv() => {
                let Some(text) = out else { break Ok(()) };
                if let Err(e) = ws.send(Message::Text(text.into())).await {
                    break Err(format!("发送失败：{e}"));
                }
            }
            _ = tokio::time::sleep(wait) => break Err("长时间没有收到平台的帧".to_string()),
            msg = ws.next() => {
                let msg = match msg {
                    None => break Ok(()),
                    Some(Err(e)) => break Err(format!("长连接断开：{e}")),
                    Some(Ok(m)) => m,
                };
                last_seen = Instant::now();
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Close(_) => break Ok(()),
                    _ => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    tracing::warn!(entry = %wc.name, "企业微信帧不是 JSON，已忽略");
                    continue;
                };
                let rid = v["headers"]["req_id"].as_str().unwrap_or("").to_string();
                match v["cmd"].as_str() {
                    Some("aibot_msg_callback") => {
                        match map_callback(&v["body"], &rid) {
                            Some(m) => {
                                if let Err(e) = sink.deliver(InboundEvent::Message(m)).await {
                                    tracing::warn!(entry = %wc.name, "企业微信来信处理失败：{e}");
                                }
                            }
                            None => tracing::warn!(entry = %wc.name, "企业微信回调缺少字段，已忽略"),
                        }
                    }
                    Some("aibot_event_callback") => {
                        let body = &v["body"];
                        match body["event"]["eventtype"].as_str() {
                            Some("disconnected_event") => {
                                *wc.out.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                wc.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
                                let _ = ws.close(None).await;
                                return Err(AdapterError::Replaced);
                            }
                            Some("enter_chat") => {
                                if let Some(u) = body["from"]["userid"].as_str() {
                                    let ev = InboundEvent::ChatSeen { chat_key: format!("u:{u}"), kind: ChatKind::P2p };
                                    if let Err(e) = sink.deliver(ev).await {
                                        tracing::warn!(entry = %wc.name, "企业微信事件处理失败：{e}");
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(_) => {}
                    None => {
                        if let Some(tx) = wc.take_pending(&rid) {
                            let _ = tx.send(v);
                        }
                    }
                }
            }
        }
    };
    *wc.out.lock().unwrap_or_else(|e| e.into_inner()) = None;
    wc.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let _ = ws.close(None).await;
    if let Err(e) = result {
        tracing::warn!(entry = %wc.name, "{e}");
        status.set("connecting", Some(e));
    }
    Ok(())
}
