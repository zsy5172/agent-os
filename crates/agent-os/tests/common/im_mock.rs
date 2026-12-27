//! 即时消息入口的模拟适配器（22）。测试注入平台事件，记录发出的请求，按脚本返回结果。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_os::im::adapter::*;
use async_trait::async_trait;
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub struct MockAdapter {
    pub caps: Capabilities,
    sink: Mutex<Option<Arc<dyn InboundSink>>>,
    pub sent: Mutex<Vec<SendRequest>>,
    pub script: Mutex<VecDeque<Result<SendOutcome, AdapterError>>>,
    pub files: Mutex<HashMap<String, Vec<u8>>>,
    counter: Mutex<u64>,
}

impl MockAdapter {
    pub fn new(caps: Capabilities) -> Arc<Self> {
        Arc::new(Self {
            caps,
            sink: Mutex::new(None),
            sent: Mutex::default(),
            script: Mutex::default(),
            files: Mutex::default(),
            counter: Mutex::new(0),
        })
    }

    /// 飞书一样的能力：总能主动发、可编辑、可去重。
    pub fn editable() -> Capabilities {
        Capabilities {
            group: true,
            reply_window: None,
            proactive: Proactive::Always,
            update: Update::Edit { max: 3 },
            max_text_bytes: 200,
            idempotent_send: Some((Duration::from_secs(3600), 50)),
            per_second: None,
            rate: None,
            max_file_bytes: 1024 * 1024,
        }
    }

    /// 企业微信一样的能力：有回复窗口、流式、联系后能主动发、不可去重。
    pub fn windowed(window: Duration) -> Capabilities {
        Capabilities {
            group: true,
            reply_window: Some(window),
            proactive: Proactive::AfterContact,
            update: Update::Stream {
                window: Duration::from_secs(600),
            },
            max_text_bytes: 20480,
            idempotent_send: None,
            per_second: None,
            rate: Some((30, 1000)),
            max_file_bytes: 1024 * 1024,
        }
    }

    /// 不能主动发的平台。
    pub fn limited(window: Duration) -> Capabilities {
        Capabilities {
            group: false,
            reply_window: Some(window),
            proactive: Proactive::Never,
            update: Update::None,
            max_text_bytes: 2000,
            idempotent_send: None,
            per_second: None,
            rate: None,
            max_file_bytes: 1024 * 1024,
        }
    }

    pub async fn wait_connected(&self) {
        for _ in 0..200 {
            if self.sink.lock().unwrap().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("模拟适配器没有连上");
    }

    pub async fn inject(&self, ev: InboundEvent) -> Result<(), SinkError> {
        self.wait_connected().await;
        let sink = self.sink.lock().unwrap().clone().unwrap();
        sink.deliver(ev).await
    }

    pub fn sent(&self) -> Vec<SendRequest> {
        self.sent.lock().unwrap().clone()
    }

    pub fn push(&self, r: Result<SendOutcome, AdapterError>) {
        self.script.lock().unwrap().push_back(r);
    }
}

#[async_trait]
impl Adapter for MockAdapter {
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    async fn run(
        &self,
        sink: Arc<dyn InboundSink>,
        status: Arc<dyn StatusSink>,
    ) -> Result<(), AdapterError> {
        *self.sink.lock().unwrap() = Some(sink);
        status.set("connected", None);
        std::future::pending::<()>().await;
        Ok(())
    }

    async fn fetch(
        &self,
        _platform_msg_id: &str,
        r: &AttachmentRef,
        limit: i64,
        dest: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> Result<Option<String>, AdapterError> {
        let id = r.resource["id"].as_str().unwrap_or_default().to_string();
        if id == "expired" {
            return Err(AdapterError::Permanent {
                code: "expired".into(),
            });
        }
        let data = self
            .files
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| AdapterError::Transient("no such file".into()))?;
        if data.len() as i64 > limit {
            return Err(AdapterError::Permanent {
                code: "too_large".into(),
            });
        }
        dest.write_all(&data)
            .await
            .map_err(|e| AdapterError::Transient(e.to_string()))?;
        Ok(None)
    }

    async fn send(&self, req: &SendRequest) -> Result<SendOutcome, AdapterError> {
        self.sent.lock().unwrap().push(req.clone());
        if let Some(r) = self.script.lock().unwrap().pop_front() {
            return r;
        }
        let mut c = self.counter.lock().unwrap();
        *c += 1;
        Ok(SendOutcome {
            platform_msg_id: Some(format!("pm-{c}")),
        })
    }
}

pub struct MockFactory(pub Arc<MockAdapter>);

impl AdapterFactory for MockFactory {
    fn create(&self, _cfg: EntryConfig) -> Arc<dyn Adapter> {
        self.0.clone()
    }
}

pub fn text(chat: &str, kind: ChatKind, sender: &str, msg_id: &str, body: &str) -> InboundEvent {
    InboundEvent::Message(InboundMessage {
        chat_key: chat.into(),
        chat_kind: kind,
        sender_id: sender.into(),
        sender_is_bot: false,
        mentions_bot: true,
        text: body.into(),
        quote: None,
        attachments: Vec::new(),
        platform_msg_id: msg_id.into(),
        reply_token: None,
    })
}

/// 注册模拟适配器、启动网关、建入口 `mock`。
pub async fn setup(h: &super::Harness, caps: Capabilities) -> (Arc<MockAdapter>, super::Client) {
    let mock = MockAdapter::new(caps);
    h.state
        .ctl
        .im
        .register("mock", Arc::new(MockFactory(mock.clone())));
    agent_os::im::Gateway::spawn(h.state.ctl.clone());
    let c = h.admin().await;
    let r = c
        .post(
            "/api/im/entries",
            serde_json::json!({"name": "mock", "adapter": "mock", "public_id": "app",
                               "secret": "synthetic-secret"}),
        )
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK, "{}", r.text);
    mock.wait_connected().await;
    (mock, c)
}

/// 让会话出现并绑定到实例。
pub async fn bind(
    c: &super::Client,
    mock: &MockAdapter,
    chat: &str,
    kind: ChatKind,
    instance: &str,
    label: &str,
) {
    mock.inject(InboundEvent::ChatSeen {
        chat_key: chat.into(),
        kind,
    })
    .await
    .unwrap();
    let r = c
        .send(
            c.req(
                reqwest::Method::PUT,
                &format!("/api/im/chats/mock/{chat}/binding"),
            )
            .json(&serde_json::json!({"instance_id": instance, "label": label})),
        )
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK, "{}", r.text);
}
