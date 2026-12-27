//! 企业微信智能机器人适配器（22 的“适配器：企业微信”，im-entry.md“企业微信适配器”）：
//! 能力声明、收信和发信映射、附件下载。长连接见 `ws.rs`。

pub mod crypto;
pub mod ws;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::im::adapter::*;

/// 长连接地址（22）。
pub const DEFAULT_URL: &str = "wss://openws.work.weixin.qq.com";
/// 心跳间隔（22，官方 SDK 同为 30 秒）。
pub const DEFAULT_PING: Duration = Duration::from_secs(30);
/// 每个请求等待回执的时长（官方 SDK 同为 5 秒）。
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// 调用频率超限。
const RATE_LIMITED: i64 = 45009;

/// 按地址和心跳间隔创建企业微信适配器。服务启动时用默认值注册，测试换成本地模拟服务。
pub struct WecomFactory {
    pub url: String,
    pub ping: Duration,
}

impl Default for WecomFactory {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_string(),
            ping: DEFAULT_PING,
        }
    }
}

impl AdapterFactory for WecomFactory {
    fn create(&self, cfg: EntryConfig) -> Arc<dyn Adapter> {
        Arc::new(Wecom::new(&self.url, self.ping, cfg))
    }
}

pub struct Wecom {
    name: String,
    bot_id: String,
    secret: String,
    url: String,
    ping: Duration,
    caps: Capabilities,
    http: reqwest::Client,
    /// 下载地址是本机时不走代理（测试的模拟服务）。
    direct: reqwest::Client,
    /// 当前连接的发送队列，连接未建立时为空。
    out: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    /// 等待回执的请求，按 `req_id` 对应。
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>,
}

/// 企业微信的能力声明（22）。
pub fn capabilities() -> Capabilities {
    Capabilities {
        group: true,
        reply_window: Some(Duration::from_secs(24 * 3600)),
        proactive: Proactive::AfterContact,
        update: Update::Stream {
            window: Duration::from_secs(600),
        },
        max_text_bytes: 20480,
        idempotent_send: None,
        per_second: None,
        rate: Some((30, 1000)),
        max_file_bytes: 100 * 1024 * 1024,
    }
}

fn client(direct: bool) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .user_agent(concat!("agent-os/", env!("CARGO_PKG_VERSION")));
    if direct {
        b = b.no_proxy();
    }
    b.build().expect("reqwest client")
}

pub fn req_id(cmd: &str) -> String {
    format!(
        "{cmd}_{}_{:08x}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>()
    )
}

impl Wecom {
    pub fn new(url: &str, ping: Duration, cfg: EntryConfig) -> Self {
        Self {
            name: cfg.name,
            bot_id: cfg.public_id,
            secret: cfg.secret,
            url: url.to_string(),
            ping,
            caps: capabilities(),
            http: client(false),
            direct: client(true),
            out: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// 发一个请求帧并等待回执。
    async fn request(&self, cmd: &str, req_id: &str, body: Value) -> Result<Value, AdapterError> {
        let tx = self
            .out
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| AdapterError::Transient("长连接未建立".into()))?;
        let (otx, orx) = tokio::sync::oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.to_string(), otx);
        let frame = json!({"cmd": cmd, "headers": {"req_id": req_id}, "body": body});
        if tx.send(frame.to_string()).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(req_id);
            return Err(AdapterError::Transient("长连接未建立".into()));
        }
        let ack = match tokio::time::timeout(ACK_TIMEOUT, orx).await {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => return Err(AdapterError::Unknown("等待回执时连接断开".into())),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(req_id);
                return Err(AdapterError::Unknown("等待回执超时".into()));
            }
        };
        match ack["errcode"].as_i64().unwrap_or(-1) {
            0 => Ok(ack),
            RATE_LIMITED => Err(AdapterError::RateLimited { retry_after: None }),
            c => Err(AdapterError::Permanent {
                code: c.to_string(),
            }),
        }
    }

    fn take_pending(&self, req_id: &str) -> Option<tokio::sync::oneshot::Sender<Value>> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(req_id)
    }

    async fn send_direct(&self, req: &SendRequest) -> Result<SendOutcome, AdapterError> {
        let (chat_type, chatid) = match req.chat_key.split_once(':') {
            Some(("u", id)) => (1, id),
            Some(("g", id)) => (2, id),
            _ => {
                return Err(AdapterError::Permanent {
                    code: "bad_chat_key".into(),
                });
            }
        };
        self.request(
            "aibot_send_msg",
            &req_id("aibot_send_msg"),
            json!({"chatid": chatid, "chat_type": chat_type, "msgtype": "markdown",
                   "markdown": {"content": req.text}}),
        )
        .await?;
        Ok(SendOutcome::default())
    }
}

/// 回调消息映射为入口层的来信。
pub fn map_callback(body: &Value, req_id: &str) -> Option<InboundMessage> {
    let userid = body["from"]["userid"].as_str().unwrap_or("").to_string();
    let (chat_key, chat_kind) = match body["chattype"].as_str()? {
        "group" => (format!("g:{}", body["chatid"].as_str()?), ChatKind::Group),
        _ => (format!("u:{userid}"), ChatKind::P2p),
    };
    let msgtype = body["msgtype"].as_str().unwrap_or("");
    let mut atts = Vec::new();
    let text = match msgtype {
        "text" => body["text"]["content"].as_str().unwrap_or("").to_string(),
        "image" => {
            atts.push(media(AttachKind::Image, &body["image"]));
            String::new()
        }
        "file" => {
            atts.push(media(AttachKind::File, &body["file"]));
            String::new()
        }
        "video" => {
            atts.push(media(AttachKind::Video, &body["video"]));
            String::new()
        }
        "voice" => format!(
            "[语音转写] {}",
            body["voice"]["content"].as_str().unwrap_or("")
        ),
        "mixed" => {
            let mut parts = Vec::new();
            for it in body["mixed"]["msg_item"].as_array().into_iter().flatten() {
                match it["msgtype"].as_str() {
                    Some("text") => {
                        parts.push(it["text"]["content"].as_str().unwrap_or("").to_string())
                    }
                    Some("image") => {
                        atts.push(media(AttachKind::Image, &it["image"]));
                        parts.push(format!("[附件 {}]", atts.len()));
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        other => format!("[{other} 消息，内容不能读取]"),
    };
    let text = if chat_kind == ChatKind::Group {
        strip_mention(&text)
    } else {
        text.trim().to_string()
    };
    Some(InboundMessage {
        chat_key,
        chat_kind,
        sender_id: userid,
        sender_is_bot: false,
        // 群里只有 @ 机器人的消息才会推送。
        mentions_bot: true,
        text,
        quote: quote_summary(&body["quote"]).map(Quote::Summary),
        attachments: atts,
        platform_msg_id: body["msgid"].as_str()?.to_string(),
        reply_token: Some(req_id.to_string()),
    })
}

/// 去掉群消息开头的 `@名字`：`@` 加到第一个空白为止。
fn strip_mention(text: &str) -> String {
    let t = text.trim_start();
    match t.strip_prefix('@') {
        Some(rest) => rest
            .split_once(char::is_whitespace)
            .map(|(_, r)| r)
            .unwrap_or("")
            .trim()
            .to_string(),
        None => t.trim().to_string(),
    }
}

fn media(kind: AttachKind, v: &Value) -> AttachmentRef {
    let url = v["url"].as_str().unwrap_or("");
    AttachmentRef {
        kind,
        file_name: None,
        // 下载地址和密钥只在内存里（自定 10）。
        resource: json!({"kind": kind}),
        ephemeral: (!url.is_empty())
            .then(|| json!({"url": url, "aeskey": v["aeskey"].as_str().unwrap_or("")})),
        note: None,
    }
}

fn quote_summary(q: &Value) -> Option<String> {
    let s = match q["msgtype"].as_str()? {
        "text" => q["text"]["content"].as_str().unwrap_or("").to_string(),
        "voice" => q["voice"]["content"].as_str().unwrap_or("").to_string(),
        "image" => "[图片]".into(),
        "file" => "[文件]".into(),
        "video" => "[视频]".into(),
        "mixed" => q["mixed"]["msg_item"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|it| match it["msgtype"].as_str() {
                Some("text") => it["text"]["content"].as_str().unwrap_or("").to_string(),
                _ => "[图片]".into(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        other => format!("[{other}]"),
    };
    Some(s).filter(|s| !s.trim().is_empty())
}

/// 从 `Content-Disposition` 取文件名。
pub fn disposition_name(h: &str) -> Option<String> {
    let lower = h.to_ascii_lowercase();
    if let Some(i) = lower.find("filename*=utf-8''") {
        let v = &h[i + "filename*=utf-8''".len()..];
        let v = v.split([';', ' ']).next().unwrap_or("");
        return percent_decode(v).filter(|s| !s.is_empty());
    }
    let i = lower.find("filename=")?;
    let v = h[i + "filename=".len()..].trim_start();
    let v = if let Some(r) = v.strip_prefix('"') {
        r.split('"').next().unwrap_or("")
    } else {
        v.split([';', ' ']).next().unwrap_or("")
    };
    percent_decode(v).filter(|s| !s.is_empty())
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[async_trait]
impl Adapter for Wecom {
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
        _platform_msg_id: &str,
        r: &AttachmentRef,
        limit: i64,
        dest: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> Result<Option<String>, AdapterError> {
        let expired = || AdapterError::Permanent {
            code: "expired".into(),
        };
        let eph = r.ephemeral.as_ref().ok_or_else(expired)?;
        let url = eph["url"]
            .as_str()
            .filter(|u| !u.is_empty())
            .ok_or_else(expired)?;
        let mut dec = crypto::Decrypt::new(eph["aeskey"].as_str().unwrap_or("")).map_err(|_| {
            AdapterError::Permanent {
                code: "bad_key".into(),
            }
        })?;
        let http = if crate::im::feishu::api::is_loopback(url) {
            &self.direct
        } else {
            &self.http
        };
        let resp = http
            .get(url)
            .send()
            .await
            .map_err(|e| AdapterError::Transient(e.without_url().to_string()))?;
        let status = resp.status();
        if matches!(status.as_u16(), 403 | 404 | 410) {
            return Err(expired());
        }
        if !status.is_success() {
            return Err(AdapterError::Transient(format!("下载失败：HTTP {status}")));
        }
        if resp
            .content_length()
            .is_some_and(|n| n > limit.max(0) as u64 + 32)
        {
            return Err(AdapterError::Permanent {
                code: "too_large".into(),
            });
        }
        let name = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(disposition_name);
        let too_large = || AdapterError::Permanent {
            code: "too_large".into(),
        };
        let mut total: i64 = 0;
        let mut write = async |b: Vec<u8>, dest: &mut (dyn AsyncWrite + Unpin + Send)| {
            total += b.len() as i64;
            if total > limit {
                return Err(too_large());
            }
            dest.write_all(&b).await.map_err(|e| {
                if crate::im::attach::is_too_large(&e) {
                    too_large()
                } else {
                    AdapterError::Transient(e.to_string())
                }
            })
        };
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| AdapterError::Transient(e.without_url().to_string()))?;
            write(dec.update(&chunk), dest).await?;
        }
        let tail = dec.finish().map_err(|e| AdapterError::Permanent {
            code: format!("decrypt: {e}"),
        })?;
        write(tail, dest).await?;
        Ok(name)
    }

    async fn send(&self, req: &SendRequest) -> Result<SendOutcome, AdapterError> {
        match req.mode {
            SendMode::Direct => self.send_direct(req).await,
            SendMode::Reply => {
                let Some(tok) = req.reply_token.as_deref() else {
                    return self.send_direct(req).await;
                };
                let stream_id = format!("ao{}", req.outbox_id);
                let body = if req.is_progress {
                    json!({"msgtype": "stream",
                           "stream": {"id": stream_id, "finish": false, "content": req.text}})
                } else {
                    json!({"msgtype": "markdown", "markdown": {"content": req.text}})
                };
                match self.request("aibot_respond_msg", tok, body).await {
                    Ok(_) => Ok(SendOutcome {
                        platform_msg_id: req.is_progress.then_some(stream_id),
                    }),
                    // 原回调已不能回复：改为直接发到会话一次（实现时确定）。
                    Err(AdapterError::Permanent { code }) if !req.is_progress => {
                        tracing::info!(entry = %self.name, "回复原消息失败（{code}），改为直接发送");
                        self.send_direct(req).await
                    }
                    Err(e) => Err(e),
                }
            }
            SendMode::Update => {
                let (Some(tok), Some(id)) =
                    (req.reply_token.as_deref(), req.update_target.as_deref())
                else {
                    return if req.is_progress {
                        Err(AdapterError::UpdateExhausted)
                    } else {
                        self.send_direct(req).await
                    };
                };
                let body = json!({"msgtype": "stream",
                    "stream": {"id": id, "finish": !req.is_progress, "content": req.text}});
                match self.request("aibot_respond_msg", tok, body).await {
                    Ok(_) => Ok(SendOutcome {
                        platform_msg_id: Some(id.to_string()),
                    }),
                    Err(AdapterError::Permanent { .. }) if req.is_progress => {
                        Err(AdapterError::UpdateExhausted)
                    }
                    Err(AdapterError::Permanent { code }) => {
                        tracing::info!(entry = %self.name, "结束流式消息失败（{code}），改为直接发送");
                        self.send_direct(req).await
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_group_and_quote() {
        let b = json!({"msgid": "m1", "aibotid": "b", "chatid": "wrc1", "chattype": "group",
            "from": {"userid": "zhang"}, "msgtype": "mixed",
            "mixed": {"msg_item": [
                {"msgtype": "text", "text": {"content": "@agent-os 看图"}},
                {"msgtype": "image", "image": {"url": "https://x/1", "aeskey": "k"}}]},
            "quote": {"msgtype": "text", "text": {"content": "上一条"}}});
        let m = map_callback(&b, "rid").unwrap();
        assert_eq!(m.chat_key, "g:wrc1");
        assert_eq!(m.text, "看图\n[附件 1]");
        assert_eq!(m.reply_token.as_deref(), Some("rid"));
        assert!(matches!(m.quote, Some(Quote::Summary(ref s)) if s == "上一条"));
        assert_eq!(
            m.attachments[0].ephemeral.as_ref().unwrap()["url"],
            "https://x/1"
        );
        assert!(
            serde_json::to_string(&m.attachments[0])
                .unwrap()
                .find("https")
                .is_none()
        );
        let p = json!({"msgid": "m2", "chattype": "single", "from": {"userid": "li"},
                       "msgtype": "voice", "voice": {"content": "你好"}});
        let m = map_callback(&p, "r2").unwrap();
        assert_eq!(
            (m.chat_key.as_str(), m.text.as_str()),
            ("u:li", "[语音转写] 你好")
        );
    }

    #[test]
    fn disposition() {
        assert_eq!(
            disposition_name("attachment; filename*=UTF-8''%E6%97%A5%E5%BF%97.txt").as_deref(),
            Some("日志.txt")
        );
        assert_eq!(
            disposition_name("attachment; filename=\"build.log\"").as_deref(),
            Some("build.log")
        );
        assert_eq!(disposition_name("inline"), None);
    }
}
