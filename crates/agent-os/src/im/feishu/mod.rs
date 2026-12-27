//! 飞书适配器（22 的“适配器：飞书”，im-entry.md“飞书适配器”）：能力声明、收信和发信映射。

pub mod api;
pub mod frame;
pub mod ws;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncWrite;

use crate::im::adapter::*;
use api::{Api, Reply};

/// 飞书开放平台的默认基地址。
pub const DEFAULT_BASE: &str = "https://open.feishu.cn";

/// 按基地址创建飞书适配器。服务启动时用默认基地址注册，测试换成本地模拟服务。
pub struct FeishuFactory {
    pub base: String,
}

impl Default for FeishuFactory {
    fn default() -> Self {
        Self {
            base: DEFAULT_BASE.to_string(),
        }
    }
}

impl AdapterFactory for FeishuFactory {
    fn create(&self, cfg: EntryConfig) -> Arc<dyn Adapter> {
        Arc::new(Feishu::new(&self.base, cfg))
    }
}

pub struct Feishu {
    name: String,
    api: Api,
    caps: Capabilities,
    bot_open_id: Mutex<Option<String>>,
}

impl Feishu {
    pub fn new(base: &str, cfg: EntryConfig) -> Self {
        Self {
            name: cfg.name,
            api: Api::new(base, &cfg.public_id, &cfg.secret),
            caps: capabilities(),
            bot_open_id: Mutex::new(None),
        }
    }

    async fn handle_event(
        &self,
        payload: &[u8],
        bot: &str,
        sink: &dyn InboundSink,
    ) -> Result<(), SinkError> {
        let v: Value = match serde_json::from_slice(payload) {
            Ok(v) => v,
            Err(_) => {
                tracing::warn!(entry = %self.name, "飞书事件不是 JSON，已忽略");
                return Ok(());
            }
        };
        match map_event(&v, bot) {
            Some(ev) => sink.deliver(ev).await,
            None => Ok(()),
        }
    }
}

/// 飞书的能力声明（22）。
pub fn capabilities() -> Capabilities {
    Capabilities {
        group: true,
        reply_window: None,
        proactive: Proactive::Always,
        update: Update::Edit { max: 20 },
        max_text_bytes: 140_000,
        idempotent_send: Some((Duration::from_secs(3600), 50)),
        per_second: Some(5),
        rate: None,
        max_file_bytes: 100 * 1024 * 1024,
    }
}

/// 把一个事件（`schema` 2.0）映射为入口层事件。不处理的事件返回 `None`。
pub fn map_event(v: &Value, bot_open_id: &str) -> Option<InboundEvent> {
    let ev = &v["event"];
    match v["header"]["event_type"].as_str()? {
        "im.message.receive_v1" => map_message(ev, bot_open_id).map(InboundEvent::Message),
        "im.chat.member.bot.added_v1" => Some(InboundEvent::ChatSeen {
            chat_key: ev["chat_id"].as_str()?.to_string(),
            kind: ChatKind::Group,
        }),
        "im.chat.member.bot.deleted_v1" | "im.chat.disbanded_v1" => Some(InboundEvent::ChatLeft {
            chat_key: ev["chat_id"].as_str()?.to_string(),
        }),
        "im.chat.access_event.bot_p2p_chat_entered_v1" => Some(InboundEvent::ChatSeen {
            chat_key: ev["chat_id"].as_str()?.to_string(),
            kind: ChatKind::P2p,
        }),
        _ => None,
    }
}

fn map_message(ev: &Value, bot_open_id: &str) -> Option<InboundMessage> {
    let m = &ev["message"];
    let chat_kind = match m["chat_type"].as_str()? {
        "p2p" => ChatKind::P2p,
        _ => ChatKind::Group,
    };
    let mentions: Vec<&Value> = m["mentions"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let mentions_bot = mentions
        .iter()
        .any(|x| x["id"]["open_id"].as_str() == Some(bot_open_id));
    let msg_type = m["message_type"].as_str().unwrap_or("");
    let raw = m["content_v2"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| m["content"].as_str())
        .unwrap_or("{}");
    let content: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let (mut text, attachments) = parse_content(msg_type, &content);
    for x in &mentions {
        if let (Some(k), Some(n)) = (x["key"].as_str(), x["name"].as_str()) {
            text = text.replace(k, &format!("@{n}"));
        }
    }
    Some(InboundMessage {
        chat_key: m["chat_id"].as_str()?.to_string(),
        chat_kind,
        sender_id: ev["sender"]["sender_id"]["open_id"]
            .as_str()
            .unwrap_or("")
            .to_string(),
        sender_is_bot: ev["sender"]["sender_type"].as_str().unwrap_or("user") != "user",
        mentions_bot,
        text: text.trim().to_string(),
        quote: m["parent_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| Quote::Platform(s.to_string())),
        attachments,
        platform_msg_id: m["message_id"].as_str()?.to_string(),
        reply_token: None,
    })
}

fn resource(kind: AttachKind, key: &str, ty: &str, name: Option<&str>) -> AttachmentRef {
    AttachmentRef {
        kind,
        file_name: name.filter(|s| !s.is_empty()).map(str::to_string),
        resource: json!({"key": key, "type": ty}),
        ephemeral: None,
        note: None,
    }
}

/// 按 `message_type` 解析正文和附件引用（22 的“附件”）。
pub fn parse_content(msg_type: &str, c: &Value) -> (String, Vec<AttachmentRef>) {
    let s = |k: &str| c[k].as_str().unwrap_or("");
    match msg_type {
        "text" => (s("text").to_string(), vec![]),
        "image" => (
            String::new(),
            vec![resource(AttachKind::Image, s("image_key"), "image", None)],
        ),
        "file" => (
            String::new(),
            vec![resource(
                AttachKind::File,
                s("file_key"),
                "file",
                Some(s("file_name")),
            )],
        ),
        "audio" => (
            String::new(),
            vec![resource(AttachKind::Audio, s("file_key"), "file", None)],
        ),
        "media" => (
            String::new(),
            vec![resource(
                AttachKind::Video,
                s("file_key"),
                "file",
                Some(s("file_name")),
            )],
        ),
        "post" => parse_post(c),
        "sticker" => (
            String::new(),
            vec![AttachmentRef {
                kind: AttachKind::Image,
                file_name: None,
                resource: Value::Null,
                ephemeral: None,
                note: Some("表情包不能下载".into()),
            }],
        ),
        "merge_forward" => ("[合并转发的消息，内容不能读取]".into(), vec![]),
        "interactive" => ("[卡片消息，内容不能读取]".into(), vec![]),
        "share_chat" => ("[分享的群名片]".into(), vec![]),
        "share_user" => ("[分享的个人名片]".into(), vec![]),
        "location" => (format!("[位置：{}]", s("name")), vec![]),
        other => (format!("[{other} 消息，内容不能读取]"), vec![]),
    }
}

/// 富文本转纯文本，`img`、`media` 转附件引用。接收事件里的富文本没有语言层，
/// 带语言层时取第一个语言。
fn parse_post(c: &Value) -> (String, Vec<AttachmentRef>) {
    let body = if c["content"].is_array() {
        c
    } else {
        c.as_object()
            .and_then(|o| o.values().find(|v| v["content"].is_array()))
            .unwrap_or(c)
    };
    let mut lines = Vec::new();
    if let Some(t) = body["title"].as_str().filter(|t| !t.is_empty()) {
        lines.push(t.to_string());
    }
    let mut atts = Vec::new();
    for para in body["content"].as_array().into_iter().flatten() {
        let mut line = String::new();
        for el in para.as_array().into_iter().flatten() {
            let t = |k: &str| el[k].as_str().unwrap_or("");
            match t("tag") {
                "text" | "md" => line.push_str(t("text")),
                "a" => {
                    line.push_str(t("text"));
                    if !t("href").is_empty() && t("href") != t("text") {
                        line.push_str(&format!("（{}）", t("href")));
                    }
                }
                "at" => line.push_str(&format!("@{}", t("user_name"))),
                "code_block" => {
                    line.push_str("```");
                    line.push_str(t("language"));
                    line.push('\n');
                    line.push_str(t("text"));
                    line.push_str("\n```");
                }
                "emotion" => line.push_str(&format!("[{}]", t("emoji_type"))),
                "hr" => line.push_str("---"),
                "img" => {
                    atts.push(resource(AttachKind::Image, t("image_key"), "image", None));
                    line.push_str(&format!("[附件 {}]", atts.len()));
                }
                "media" => {
                    atts.push(resource(AttachKind::Video, t("file_key"), "file", None));
                    line.push_str(&format!("[附件 {}]", atts.len()));
                }
                _ => {}
            }
        }
        lines.push(line);
    }
    (lines.join("\n"), atts)
}

#[async_trait]
impl Adapter for Feishu {
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    async fn run(
        &self,
        sink: Arc<dyn InboundSink>,
        status: Arc<dyn StatusSink>,
    ) -> Result<(), AdapterError> {
        ws::run_once(self, sink, status).await
    }

    async fn fetch(
        &self,
        platform_msg_id: &str,
        r: &AttachmentRef,
        limit: i64,
        dest: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> Result<Option<String>, AdapterError> {
        let key = r.resource["key"].as_str().filter(|k| !k.is_empty()).ok_or(
            AdapterError::Permanent {
                code: "no_key".into(),
            },
        )?;
        let ty = match r.resource["type"].as_str() {
            Some("image") => "image",
            _ => "file",
        };
        self.api
            .download(platform_msg_id, key, ty, limit, dest)
            .await?;
        Ok(None)
    }

    async fn send(&self, req: &SendRequest) -> Result<SendOutcome, AdapterError> {
        let (msg_type, content) = api::content(&req.text);
        let mut body = json!({"msg_type": msg_type, "content": content});
        if let Some(k) = &req.idem_key {
            body["uuid"] = json!(k);
        }
        let (method, path) = match req.mode {
            SendMode::Reply => (
                reqwest::Method::POST,
                format!(
                    "/open-apis/im/v1/messages/{}/reply",
                    api::enc(&req.reply_to_msg_id)
                ),
            ),
            SendMode::Direct => {
                body["receive_id"] = json!(req.chat_key);
                (
                    reqwest::Method::POST,
                    "/open-apis/im/v1/messages?receive_id_type=chat_id".to_string(),
                )
            }
            SendMode::Update => {
                let target = req
                    .update_target
                    .as_deref()
                    .ok_or(AdapterError::Permanent {
                        code: "no_target".into(),
                    })?;
                body.as_object_mut().map(|o| o.remove("uuid"));
                (
                    reqwest::Method::PUT,
                    format!("/open-apis/im/v1/messages/{}", api::enc(target)),
                )
            }
        };
        match self.api.call(method, &path, Some(&body)).await {
            Reply::Ok(v) => Ok(SendOutcome {
                platform_msg_id: v["data"]["message_id"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| req.update_target.clone()),
            }),
            Reply::Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_text_with_mentions() {
        let v = json!({
            "schema": "2.0",
            "header": {"event_type": "im.message.receive_v1"},
            "event": {
                "sender": {"sender_id": {"open_id": "ou_u"}, "sender_type": "user"},
                "message": {
                    "message_id": "om_1", "chat_id": "oc_1", "chat_type": "group",
                    "message_type": "text", "parent_id": "om_0",
                    "content": "{\"text\":\"@_user_1 看下 @_user_2\"}",
                    "mentions": [
                        {"key": "@_user_1", "id": {"open_id": "ou_bot"}, "name": "agent-os"},
                        {"key": "@_user_2", "id": {"open_id": "ou_x"}, "name": "小王"}
                    ]
                }
            }
        });
        let Some(InboundEvent::Message(m)) = map_event(&v, "ou_bot") else {
            panic!()
        };
        assert!(m.mentions_bot);
        assert_eq!(m.text, "@agent-os 看下 @小王");
        assert_eq!(m.chat_kind, ChatKind::Group);
        assert!(matches!(m.quote, Some(Quote::Platform(ref p)) if p == "om_0"));
        assert!(!m.sender_is_bot);
    }

    #[test]
    fn post_with_image() {
        let c = json!({"title": "标题", "content": [
            [{"tag": "text", "text": "看图 "}, {"tag": "img", "image_key": "img_1"}],
            [{"tag": "a", "text": "链接", "href": "https://x"}]
        ]});
        let (t, a) = parse_content("post", &c);
        assert_eq!(t, "标题\n看图 [附件 1]\n链接（https://x）");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].resource["key"], "img_1");
        let (_, a) = parse_content("file", &json!({"file_key": "f", "file_name": "日志.txt"}));
        assert_eq!(a[0].file_name.as_deref(), Some("日志.txt"));
        assert_eq!(a[0].resource["type"], "file");
    }
}
