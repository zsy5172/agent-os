//! 本地模拟的企业微信智能机器人长连接和附件下载（A96）。不连真实企业微信。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub const BOT_ID: &str = "aibsynthetic";
pub const SECRET: &str = "synthetic-secret";
/// 附件密钥：Base64 编码的 32 字节，末尾不带 `=`。
pub const AESKEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY";

/// 一个下载地址的内容：响应头里的文件名和正文。
pub type Media = (Option<String>, Vec<u8>);

#[derive(Default)]
pub struct St {
    /// 客户端发来的帧。
    pub frames: Mutex<Vec<Value>>,
    /// 回复和主动发送的回执脚本：errcode。空时为 0。
    pub script: Mutex<VecDeque<i64>>,
    /// 接受下一次出站帧，但不确认，让测试能在结算前停止适配器。
    pub lose_next_send_ack: AtomicBool,
    /// 下载地址：名字 → (响应头里的文件名, 正文)。
    pub media: Mutex<HashMap<String, Media>>,
    push: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Option<String>>>>,
    pub conns: AtomicUsize,
}

pub struct MockWecom {
    pub st: Arc<St>,
    pub url: String,
    pub http: String,
}

impl MockWecom {
    pub async fn start() -> Self {
        let st = Arc::new(St::default());
        let app = axum::Router::new()
            .route("/", axum::routing::get(ws))
            .route("/media/{name}", axum::routing::get(media))
            .with_state(st.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        Self {
            st,
            url: format!("ws://{addr}/"),
            http: format!("http://{addr}"),
        }
    }

    pub fn push(&self, v: &Value) {
        let tx = self.st.push.lock().unwrap().clone().expect("没有连接");
        tx.send(Some(v.to_string())).unwrap();
    }

    pub fn close(&self) {
        if let Some(tx) = self.st.push.lock().unwrap().take() {
            let _ = tx.send(None);
        }
    }

    pub async fn wait_conns(&self, n: usize) {
        for _ in 0..500 {
            if self.st.conns.load(Ordering::SeqCst) >= n && self.st.push.lock().unwrap().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("长连接数没有达到 {n}");
    }

    pub fn frames(&self, cmd: &str) -> Vec<Value> {
        self.st
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["cmd"] == cmd)
            .cloned()
            .collect()
    }

    pub async fn wait_frames(&self, cmd: &str, n: usize) -> Vec<Value> {
        for _ in 0..500 {
            let f = self.frames(cmd);
            if f.len() >= n {
                return f;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("没有等到 {n} 个 {cmd} 帧：{:?}", self.frames(cmd));
    }
}

pub fn callback(req_id: &str, body: Value) -> Value {
    json!({"cmd": "aibot_msg_callback", "headers": {"req_id": req_id}, "body": body})
}

async fn ws(State(st): State<Arc<St>>, up: WebSocketUpgrade) -> Response {
    up.on_upgrade(move |s| conn(st, s))
}

async fn conn(st: Arc<St>, mut s: WebSocket) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
    let mut subscribed = false;
    loop {
        tokio::select! {
            out = rx.recv(), if subscribed => match out {
                Some(Some(t)) => { if s.send(Message::Text(t.into())).await.is_err() { break; } }
                _ => { let _ = s.send(Message::Close(None)).await; break; }
            },
            inc = s.recv() => match inc {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).expect("客户端帧是 JSON");
                    let rid = v["headers"]["req_id"].as_str().unwrap_or("").to_string();
                    let cmd = v["cmd"].as_str().unwrap_or("").to_string();
                    st.frames.lock().unwrap().push(v.clone());
                    let code = match cmd.as_str() {
                        "aibot_subscribe" => {
                            let ok = v["body"]["bot_id"] == BOT_ID && v["body"]["secret"] == SECRET;
                            if ok {
                                subscribed = true;
                                *st.push.lock().unwrap() = Some(tx.clone());
                                st.conns.fetch_add(1, Ordering::SeqCst);
                                0
                            } else {
                                40058
                            }
                        }
                        "ping" => 0,
                        _ => st.script.lock().unwrap().pop_front().unwrap_or(0),
                    };
                    if matches!(cmd.as_str(), "aibot_respond_msg" | "aibot_send_msg")
                        && st.lose_next_send_ack.swap(false, Ordering::SeqCst)
                    {
                        continue;
                    }
                    let ack = json!({"headers": {"req_id": rid}, "errcode": code,
                                     "errmsg": if code == 0 { "ok" } else { "error" }});
                    if s.send(Message::Text(ack.to_string().into())).await.is_err() { break; }
                }
                Some(Ok(_)) => {}
                _ => break,
            }
        }
    }
}

async fn media(State(st): State<Arc<St>>, Path(name): Path<String>) -> Response {
    match st.media.lock().unwrap().get(&name).cloned() {
        Some((fname, body)) => {
            let mut r = (StatusCode::OK, body).into_response();
            if let Some(f) = fname {
                r.headers_mut().insert(
                    "content-disposition",
                    format!("attachment; filename=\"{f}\"").parse().unwrap(),
                );
            }
            r
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
