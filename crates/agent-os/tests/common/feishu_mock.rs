//! 本地模拟的飞书开放平台（A95）：HTTP 接口和长连接。不连真实飞书。

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_os::im::feishu::frame::Frame;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub const SERVICE: i32 = 33;
pub const APP_ID: &str = "cli_synthetic";
pub const SECRET: &str = "synthetic-secret";
pub const BOT: &str = "ou_bot";

/// 脚本里的一条响应：HTTP 状态、响应头、正文。
pub type Scripted = (u16, Vec<(String, String)>, Value);

#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Value,
}

#[derive(Default)]
pub struct St {
    pub addr: Mutex<Option<SocketAddr>>,
    pub reqs: Mutex<Vec<Req>>,
    /// 发信接口的脚本：HTTP 状态、响应头、正文。空时返回成功。
    pub script: Mutex<VecDeque<Scripted>>,
    pub files: Mutex<HashMap<String, Vec<u8>>>,
    /// 客户端发来的帧。
    pub frames: Mutex<Vec<Frame>>,
    push: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Option<Vec<u8>>>>>,
    pub conns: AtomicUsize,
    pub endpoint_calls: AtomicUsize,
    pub token_calls: AtomicUsize,
    pub sent: AtomicUsize,
    /// 第一次心跳回复带的新参数。
    pub pong_config: Mutex<Option<Value>>,
}

pub struct MockFeishu {
    pub st: Arc<St>,
    pub base: String,
}

impl MockFeishu {
    pub async fn start() -> Self {
        let st = Arc::new(St::default());
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(ws))
            .fallback(any)
            .with_state(st.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        *st.addr.lock().unwrap() = Some(addr);
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        Self {
            st,
            base: format!("http://{addr}"),
        }
    }

    /// 推一个帧给当前连接。
    pub fn push(&self, f: &Frame) {
        let tx = self.st.push.lock().unwrap().clone().expect("没有连接");
        tx.send(Some(f.encode())).unwrap();
    }

    /// 服务端关闭当前连接。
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

    /// 等待客户端发来满足条件的帧。
    pub async fn wait_frame(&self, f: impl Fn(&Frame) -> bool) -> Frame {
        for _ in 0..500 {
            if let Some(x) = self.st.frames.lock().unwrap().iter().find(|x| f(x)) {
                return x.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("没有等到期望的帧");
    }

    pub fn reqs(&self, prefix: &str) -> Vec<Req> {
        self.st
            .reqs
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path.starts_with(prefix))
            .cloned()
            .collect()
    }

    pub fn script(&self, status: u16, headers: &[(&str, &str)], body: Value) {
        self.st.script.lock().unwrap().push_back((
            status,
            headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body,
        ));
    }
}

/// 一个事件数据帧。
pub fn event_frame(msg_id: &str, payload: &Value) -> Frame {
    data_frame(msg_id, "event", 1, 0, payload.to_string().as_bytes())
}

pub fn data_frame(msg_id: &str, ty: &str, sum: i64, seq: i64, payload: &[u8]) -> Frame {
    Frame {
        seq_id: 7,
        log_id: 9,
        service: SERVICE,
        method: 1,
        headers: vec![
            ("type".into(), ty.into()),
            ("message_id".into(), msg_id.into()),
            ("sum".into(), sum.to_string()),
            ("seq".into(), seq.to_string()),
            ("trace_id".into(), "t-1".into()),
        ],
        payload: payload.to_vec(),
        log_id_new: "log-new".into(),
        ..Default::default()
    }
}

pub fn message_event(
    msg_id: &str,
    chat: &str,
    chat_type: &str,
    msg_type: &str,
    content: Value,
) -> Value {
    json!({
        "schema": "2.0",
        "header": {"event_id": format!("ev-{msg_id}"), "event_type": "im.message.receive_v1",
                   "app_id": APP_ID, "tenant_key": "tk"},
        "event": {
            "sender": {"sender_id": {"open_id": "ou_wang", "user_id": "u1"}, "sender_type": "user"},
            "message": {"message_id": msg_id, "chat_id": chat, "chat_type": chat_type,
                        "message_type": msg_type, "content": content.to_string(),
                        "create_time": "1700000000000"}
        }
    })
}

async fn ws(
    State(st): State<Arc<St>>,
    Query(q): Query<HashMap<String, String>>,
    up: WebSocketUpgrade,
) -> Response {
    if q.get("service_id").map(String::as_str) != Some("33") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    up.on_upgrade(move |s| conn(st, s))
}

async fn conn(st: Arc<St>, mut s: WebSocket) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    *st.push.lock().unwrap() = Some(tx);
    st.conns.fetch_add(1, Ordering::SeqCst);
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Some(b)) => { if s.send(Message::Binary(b.into())).await.is_err() { break; } }
                _ => { let _ = s.send(Message::Close(None)).await; break; }
            },
            inc = s.recv() => match inc {
                Some(Ok(Message::Binary(b))) => {
                    let f = Frame::decode(&b).expect("客户端帧可以解析");
                    if f.method == 0 && f.header("type") == Some("ping") {
                        let mut pong = Frame { method: 0, service: f.service,
                            headers: vec![("type".into(), "pong".into())], ..Default::default() };
                        if let Some(c) = st.pong_config.lock().unwrap().take() {
                            pong.payload = c.to_string().into_bytes();
                        }
                        let _ = s.send(Message::Binary(pong.encode().into())).await;
                    }
                    st.frames.lock().unwrap().push(f);
                }
                Some(Ok(_)) => {}
                _ => break,
            }
        }
    }
}

fn reply(status: u16, headers: Vec<(String, String)>, body: Value) -> Response {
    let mut r = (
        StatusCode::from_u16(status).unwrap(),
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response();
    for (k, v) in headers {
        r.headers_mut().insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    r
}

async fn any(
    State(st): State<Arc<St>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    st.reqs.lock().unwrap().push(Req {
        method: method.to_string(),
        path: path.clone(),
        headers: headers.clone(),
        body: body.clone(),
    });
    let authed = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Bearer t-"));
    if path == "/open-apis/auth/v3/tenant_access_token/internal" {
        let n = st.token_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if body["app_secret"] != SECRET {
            return reply(
                200,
                vec![],
                json!({"code": 10014, "msg": "app secret invalid"}),
            );
        }
        return reply(
            200,
            vec![],
            json!({"code": 0, "msg": "ok", "tenant_access_token": format!("t-{n}"), "expire": 7200}),
        );
    }
    if path == "/callback/ws/endpoint" {
        st.endpoint_calls.fetch_add(1, Ordering::SeqCst);
        if body["AppID"] != APP_ID || body["AppSecret"] != SECRET {
            return reply(200, vec![], json!({"code": 514, "msg": "auth failed"}));
        }
        let addr = st.addr.lock().unwrap().unwrap();
        return reply(
            200,
            vec![],
            json!({"code": 0, "msg": "", "data": {
                "URL": format!("ws://{addr}/ws?device_id=d1&service_id={SERVICE}"),
                "ClientConfig": {"ReconnectCount": -1, "ReconnectInterval": 120,
                                 "ReconnectNonce": 0, "PingInterval": 1}
            }}),
        );
    }
    if !authed {
        return reply(
            401,
            vec![],
            json!({"code": 99991661, "msg": "missing token"}),
        );
    }
    if path == "/open-apis/bot/v3/info" {
        return reply(
            200,
            vec![],
            json!({"code": 0, "msg": "ok", "bot": {"open_id": BOT, "app_name": "agent-os"}}),
        );
    }
    if let Some(rest) = path.strip_prefix("/open-apis/im/v1/messages/")
        && let Some((mid, res)) = rest.split_once("/resources/")
        && method == Method::GET
    {
        let _ = mid;
        let key = res.split('?').next().unwrap_or("");
        return match st.files.lock().unwrap().get(key) {
            Some(b) => (
                StatusCode::OK,
                [("content-type", "application/octet-stream")],
                b.clone(),
            )
                .into_response(),
            None => reply(
                400,
                vec![],
                json!({"code": 234003, "msg": "file not found"}),
            ),
        };
    }
    if path.starts_with("/open-apis/im/v1/messages") {
        if let Some((s, h, b)) = st.script.lock().unwrap().pop_front() {
            return reply(s, h, b);
        }
        let n = st.sent.fetch_add(1, Ordering::SeqCst) + 1;
        let id = if method == Method::PUT {
            path.trim_start_matches("/open-apis/im/v1/messages/")
                .to_string()
        } else {
            format!("om_sent_{n}")
        };
        return reply(
            200,
            vec![],
            json!({"code": 0, "msg": "success", "data": {"message_id": id}}),
        );
    }
    reply(404, vec![], json!({"code": 404, "msg": "not found"}))
}
