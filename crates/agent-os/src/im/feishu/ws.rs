//! 飞书长连接：取地址、握手、心跳、分包拼接、确认帧（im-entry.md“飞书适配器”）。
//! 协议按 oapi-sdk-go `9e68d3f` 的 ws 包实现。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{self, Message};

use super::Feishu;
use super::api::ClientConfig;
use super::frame::{Frame, METHOD_CONTROL, METHOD_DATA};
use crate::im::adapter::{AdapterError, InboundSink, StatusSink};

/// 分包缓存时长（oapi-sdk-go 同为 5 秒）。
const PART_TTL: Duration = Duration::from_secs(5);
/// 单条事件拼接后的上限，防止异常分包占满内存。
const EVENT_MAX: usize = 16 * 1024 * 1024;

struct Parts {
    started: Instant,
    parts: Vec<Option<Vec<u8>>>,
}

/// 连接一次，直到断开。连上后断开返回 `Ok`，交给网关重连。
pub async fn run_once(
    fs: &Feishu,
    sink: Arc<dyn InboundSink>,
    status: Arc<dyn StatusSink>,
) -> Result<(), AdapterError> {
    let (url, cfg) = fs.api.endpoint().await?;
    let mut conf = ClientConfig::default();
    if let Some(c) = cfg {
        conf.merge(&c);
    }
    let bot = fs.api.bot_open_id().await?;
    *fs.bot_open_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(bot.clone());
    let service: i32 = reqwest::Url::parse(&url)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "service_id")
                .and_then(|(_, v)| v.parse().ok())
        })
        .unwrap_or(0);

    let (mut ws, _) = match tokio_tungstenite::connect_async(url.as_str()).await {
        Ok(x) => x,
        Err(tungstenite::Error::Http(resp)) => {
            let code: u16 = resp
                .headers()
                .get("Handshake-Status")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .unwrap_or(resp.status().as_u16());
            let msg = resp
                .headers()
                .get("Handshake-Msg")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            return Err(if code == 403 {
                AdapterError::Auth(format!("长连接握手被拒绝：{msg}"))
            } else {
                AdapterError::Transient(format!("长连接握手失败：{code} {msg}"))
            });
        }
        Err(e) => return Err(AdapterError::Transient(format!("长连接失败：{e}"))),
    };
    status.set("connected", None);
    tracing::info!(entry = %fs.name, "飞书长连接已建立");

    let mut parts: HashMap<String, Parts> = HashMap::new();
    let mut ping = tokio::time::interval(Duration::from_secs(conf.ping_interval.max(1)));
    ping.tick().await;
    let mut last_seen = Instant::now();
    let result = loop {
        let dead = Duration::from_secs(conf.ping_interval.max(1) * 2 + 5);
        let wait = dead.saturating_sub(last_seen.elapsed());
        tokio::select! {
            _ = ping.tick() => {
                if let Err(e) = ws.send(Message::Binary(Frame::ping(service).encode().into())).await {
                    break Err(format!("发送心跳失败：{e}"));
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
                let data = match msg {
                    Message::Binary(b) => b,
                    Message::Close(_) => break Ok(()),
                    _ => continue,
                };
                let frame = match Frame::decode(&data) {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!(entry = %fs.name, "飞书帧无法解析：{e}");
                        continue;
                    }
                };
                match frame.method {
                    METHOD_CONTROL => {
                        if frame.header("type") == Some("pong") && !frame.payload.is_empty()
                            && let Ok(c) = serde_json::from_slice::<ClientConfig>(&frame.payload)
                        {
                            let before = conf.ping_interval;
                            conf.merge(&c);
                            if conf.ping_interval != before {
                                ping = tokio::time::interval(Duration::from_secs(conf.ping_interval.max(1)));
                                ping.tick().await;
                            }
                        }
                    }
                    METHOD_DATA => {
                        let Some((frame, payload)) = combine(&mut parts, frame) else { continue };
                        let started = Instant::now();
                        let code = if frame.header("type") == Some("event") {
                            match fs.handle_event(&payload, &bot, sink.as_ref()).await {
                                Ok(()) => 200,
                                Err(e) => {
                                    tracing::warn!(entry = %fs.name, "飞书事件处理失败：{e}");
                                    500
                                }
                            }
                        } else {
                            // card 等其他类型首版不处理（im-entry.md）。
                            200
                        };
                        let ack = ack_frame(frame, code, started.elapsed());
                        if let Err(e) = ws.send(Message::Binary(ack.encode().into())).await {
                            break Err(format!("发送确认帧失败：{e}"));
                        }
                    }
                    _ => {}
                }
            }
        }
    };
    let _ = ws.close(None).await;
    match result {
        Ok(()) => tracing::info!(entry = %fs.name, "飞书长连接被平台关闭"),
        Err(e) => {
            tracing::warn!(entry = %fs.name, "{e}");
            status.set("connecting", Some(e));
        }
    }
    // 先等 0 到 ReconnectNonce 秒的随机时长，再交回网关重连（实现时确定）。
    if conf.reconnect_nonce > 0 {
        let ms = (rand::random::<f64>() * conf.reconnect_nonce as f64 * 1000.0) as u64;
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    Ok(())
}

/// 按 `message_id`、`sum`、`seq` 拼接分包。没拼齐时返回 `None`，过期的分包丢弃。
fn combine(parts: &mut HashMap<String, Parts>, frame: Frame) -> Option<(Frame, Vec<u8>)> {
    parts.retain(|_, p| p.started.elapsed() < PART_TTL);
    let sum = frame.header_int("sum");
    if sum <= 1 {
        let payload = frame.payload.clone();
        return Some((frame, payload));
    }
    let seq = frame.header_int("seq");
    if sum > 1024 || seq < 0 || seq >= sum {
        return None;
    }
    let id = frame.header("message_id").unwrap_or("").to_string();
    let entry = parts.entry(id.clone()).or_insert_with(|| Parts {
        started: Instant::now(),
        parts: vec![None; sum as usize],
    });
    if entry.parts.len() != sum as usize {
        return None;
    }
    entry.parts[seq as usize] = Some(frame.payload.clone());
    if entry.parts.iter().any(Option::is_none) {
        return None;
    }
    let total: usize = entry.parts.iter().flatten().map(Vec::len).sum();
    let p = parts.remove(&id)?;
    if total > EVENT_MAX {
        return None;
    }
    let payload = p.parts.into_iter().flatten().flatten().collect();
    Some((frame, payload))
}

/// 确认帧：原帧加 `biz_rt` 头，正文换成 `{"code":200}`。
fn ack_frame(mut frame: Frame, code: u16, took: Duration) -> Frame {
    frame
        .headers
        .push(("biz_rt".into(), took.as_millis().to_string()));
    frame.payload = format!("{{\"code\":{code}}}").into_bytes();
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(id: &str, sum: i64, seq: i64, data: &[u8]) -> Frame {
        Frame {
            method: METHOD_DATA,
            headers: vec![
                ("message_id".into(), id.into()),
                ("sum".into(), sum.to_string()),
                ("seq".into(), seq.to_string()),
                ("type".into(), "event".into()),
            ],
            payload: data.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn combines_out_of_order() {
        let mut p = HashMap::new();
        assert!(combine(&mut p, part("m", 3, 2, b"c")).is_none());
        assert!(combine(&mut p, part("m", 3, 0, b"a")).is_none());
        let (_, body) = combine(&mut p, part("m", 3, 1, b"b")).unwrap();
        assert_eq!(body, b"abc");
        assert!(p.is_empty());
        assert!(combine(&mut p, part("x", 2, 5, b"z")).is_none());
        let (_, single) = combine(&mut p, part("y", 1, 0, b"q")).unwrap();
        assert_eq!(single, b"q");
    }

    #[test]
    fn ack_keeps_frame() {
        let f = part("m", 1, 0, b"{}");
        let a = ack_frame(f.clone(), 200, Duration::from_millis(12));
        assert_eq!(a.payload, b"{\"code\":200}");
        assert_eq!(a.header("biz_rt"), Some("12"));
        assert_eq!(a.header("message_id"), Some("m"));
        assert_eq!(a.method, f.method);
    }
}
