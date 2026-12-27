//! 模型接口适配（04）：`openai` 为 chat completions，`anthropic` 为 messages，
//! `responses` 为 Responses（按输出项与消息阶段读取，01）。只请求一个候选，不使用
//! 流式。按模型开启时只注册一个 `bash` 工具（01）。密钥只在发起请求时读取，不进入
//! 日志、会话记录或接口响应（05）。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::config::{ModelConnection, ProviderKind};
use crate::media::Kind as MediaKind;
use crate::proxy::HttpProxy;

mod anthropic;
mod openai;

struct HttpResponse {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MediaSlot {
    pub seq: i64,
    pub after: usize,
    pub digest: String,
    pub kind: MediaKind,
    pub mime: String,
    /// 路径最后一段，PDF 的 `filename` 用它。
    pub name: String,
    pub bytes: usize,
    /// 音频的秒数，不足一秒按一秒。
    pub seconds: u64,
    pub encoded: Option<std::sync::Arc<str>>,
    pub disposition: &'static str,
    /// 提供方拒绝的原因。
    pub reason: Option<String>,
}

impl MediaSlot {
    /// 从 `attachment` 记录读出；内容在 [`ChatRequest::project_media`] 里才取。
    pub fn from_row(row: &crate::store::TimelineRow, after: usize) -> Option<Self> {
        let p = &row.payload;
        let mime = p["mime"].as_str()?;
        Some(Self {
            seq: row.seq,
            after,
            digest: p["digest"].as_str()?.into(),
            kind: MediaKind::of_mime(mime)?,
            mime: mime.into(),
            name: p["path"]
                .as_str()
                .and_then(|p| p.rsplit('/').next())
                .unwrap_or("")
                .into(),
            bytes: p["bytes"]
                .as_u64()
                .filter(|n| *n <= crate::media::MEDIA_MAX as u64)? as usize,
            seconds: p["seconds"].as_f64().unwrap_or(0.0).ceil() as u64,
            encoded: None,
            disposition: "unprojected",
            reason: None,
        })
    }
}

impl std::fmt::Debug for MediaSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaSlot")
            .field("seq", &self.seq)
            .field("digest", &self.digest)
            .field("disposition", &self.disposition)
            .finish_non_exhaustive()
    }
}

/// 一条对话消息。`call` 在 assistant 消息上是这条脚本的 `bash` 调用 ID，在 user
/// 消息上是这段终端记录回答的调用；`phase` 只用于 assistant 消息（Responses）。
/// 其他字段都是中性内容，哪个型号都能用；`native` 是同一路由产生的原样输出，有它时
/// 整条照原样重放，不再从中性内容构造。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub text: String,
    pub call: Option<String>,
    pub phase: Option<String>,
    pub native: Option<Value>,
    pub media: Vec<MediaSlot>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            text: text.into(),
            call: None,
            phase: None,
            native: None,
            media: Vec::new(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            text: text.into(),
            call: None,
            phase: None,
            native: None,
            media: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub max_tokens: u64,
    /// 注册单一 `bash` 工具（01）。关闭时带调用 ID 的脚本按普通文本重放。
    pub bash_tool: bool,
}

impl ChatRequest {
    /// 全部改用中性内容。
    pub fn drop_native(&mut self) {
        for m in &mut self.messages {
            m.native = None;
        }
    }

    pub fn media_dispositions(&self) -> Vec<Value> {
        self.messages
            .iter()
            .enumerate()
            .flat_map(|(message, m)| {
                m.media.iter().map(move |slot| {
                    json!({"id":format!("a{}",slot.seq), "seq":slot.seq, "digest":slot.digest,
                "message":message, "after_text_bytes":slot.after, "disposition":slot.disposition})
                })
            })
            .collect()
    }

    pub fn reject_media(&mut self, rejected: &Rejected) {
        for slot in self.messages.iter_mut().flat_map(|m| &mut m.media) {
            if let Some(reason) = rejected.get(&slot.seq) {
                slot.encoded = None;
                slot.disposition = "rejected";
                slot.reason = Some(reason.clone());
            }
        }
    }

    /// 本次请求附带了内容的附件。
    pub fn included_media(&self) -> impl Iterator<Item = &MediaSlot> {
        let all = self.messages.iter().flat_map(|m| &m.media);
        all.filter(|i| i.encoded.is_some())
    }

    /// 附带的附件大约占多少 token。
    pub fn media_tokens(&self, conn: &ModelConnection) -> u64 {
        self.included_media()
            .map(|i| conn.media_limits.tokens(i.kind, i.bytes, i.seconds))
            .fold(0, u64::saturating_add)
    }

    /// Provider-specific wire budget includes text, JSON overhead and base64, not raw bytes.
    pub fn project_media(
        &mut self,
        store: &crate::store::Store,
        conn: &ModelConnection,
        model: &str,
        excluded: &Rejected,
    ) -> usize {
        self.project_media_with_limit(store, conn, model, excluded, conn.attachment_budget())
    }

    fn project_media_with_limit(
        &mut self,
        store: &crate::store::Store,
        conn: &ModelConnection,
        model: &str,
        excluded: &Rejected,
        limit: usize,
    ) -> usize {
        let mut wanted = false;
        for slot in self.messages.iter_mut().flat_map(|m| &mut m.media) {
            slot.encoded = None;
            slot.reason = excluded.get(&slot.seq).cloned();
            slot.disposition = if !conn.accepts_media(model, slot.kind) {
                "unsupported"
            } else if slot.reason.is_some() {
                "rejected"
            } else {
                wanted = true;
                "budget"
            };
        }
        if !wanted {
            return 0;
        }
        let count = conn
            .max_request_attachments
            .unwrap_or(crate::media::REQUEST_COUNT);
        // 某些 Chat 接口拒绝默认推理与工具并用，给拒绝后重试的额外字段留出空间。
        let limit = if self.bash_tool && conn.kind == ProviderKind::Openai {
            limit.saturating_sub(r#","reasoning_effort":"none""#.len())
        } else {
            limit
        };
        let mut remaining =
            limit.saturating_sub(wire_body(conn.kind, model, self).to_string().len());
        let mut kept = 0;
        for slot in self
            .messages
            .iter_mut()
            .rev()
            .flat_map(|m| m.media.iter_mut().rev())
        {
            let minimum = slot.bytes.div_ceil(3) * 4;
            if slot.disposition != "budget" || kept == count || remaining < minimum {
                continue;
            }
            let Some(bytes) = store
                .native_media(&slot.digest)
                .ok()
                .flatten()
                .filter(|data| {
                    data.len() == slot.bytes && crate::util::sha256_hex(data) == slot.digest
                })
            else {
                slot.disposition = "unavailable";
                continue;
            };
            slot.encoded = Some(
                base64::engine::general_purpose::STANDARD
                    .encode(bytes)
                    .into(),
            );
            slot.disposition = "included";
            remaining -= minimum;
            kept += 1;
        }
        // The sizing above avoids repeatedly serializing large candidates. Check the final
        // body, including provider-specific block envelopes and grouping, before dispatch.
        while kept > 0 && wire_body(conn.kind, model, self).to_string().len() > limit {
            let Some(slot) = self
                .messages
                .iter_mut()
                .flat_map(|m| &mut m.media)
                .find(|slot| slot.disposition == "included")
            else {
                break;
            };
            slot.encoded = None;
            slot.disposition = "budget";
            kept -= 1;
        }
        kept
    }
}

/// 一次请求的用量。`input_tokens` 是整个提示词的 token 数，含命中缓存的部分；
/// `cached_tokens` 是其中从提供方缓存读取的部分；`reasoning_tokens` 是输出里用于推理的
/// 部分。提供方没有返回时为空。
#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

/// 一次生成得到的脚本。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Script {
    pub body: String,
    /// `bash` 工具调用 ID。
    pub call: Option<String>,
    /// Responses 消息阶段，只在回答带阶段字段时有值。
    pub phase: Option<String>,
    /// 提供方的原样输出，见 [`native_output`]。
    pub native: Option<Value>,
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// 可执行的脚本。
    Script(Script),
    /// 工具模式下没有调用工具的完整终答。`phase` 同 [`Script::phase`]。
    Reply { text: String, phase: Option<String> },
    /// 长度截断，不执行（A07）。
    Truncated,
    /// 提供方拒绝回答。
    Refused,
    /// 没有可用正文和工具调用。
    Empty,
    /// 协议冲突，不执行（01）。
    Conflict(String),
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub kind: Kind,
    pub usage: Usage,
    /// Responses `commentary` 阶段的文本：只记录，不执行。
    pub commentary: Option<String>,
    /// 工具模式下与调用一起出现的普通文本：只记录，不执行。
    pub text: Option<String>,
}

impl Outcome {
    fn new(kind: Kind, usage: Usage) -> Self {
        Self {
            kind,
            usage,
            commentary: None,
            text: None,
        }
    }

    /// 普通文本回答。
    pub fn plain(body: impl Into<String>, usage: Usage) -> Self {
        Self::new(
            Kind::Script(Script {
                body: body.into(),
                ..Default::default()
            }),
            usage,
        )
    }

    /// 摘要请求等只要普通文本的场合：工具调用里的脚本不算。
    pub fn into_plain_text(self) -> Option<String> {
        match self.kind {
            Kind::Script(s) if s.call.is_none() => Some(s.body),
            Kind::Reply { text, .. } => Some(text),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderError {
    /// 连接失败、超时、5xx、429：退避重试。
    #[error("{message}")]
    Retryable {
        message: String,
        retry_after: Option<Duration>,
    },
    /// 上下文超长：压缩后重试一次。
    #[error("上下文超长：{0}")]
    ContextTooLong(String),
    /// 其他错误：写失败记录，不重发。
    #[error("{0}")]
    Fatal(String),
    /// 提供方因为附件拒绝请求（23）。
    #[error("提供方拒绝附件：{}", .0.reason)]
    MediaRejected(MediaRejection),
    /// 原样重放的推理被拒：换过密钥，中转换了上游账户，或者对话的前文变过。
    #[error("提供方不接受带回的推理")]
    NativeRejected,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaRejection {
    pub reason: String,
    /// 该去掉哪几类。说明里看不出来时为空。
    pub kinds: Vec<MediaKind>,
    /// 说明里提到了附件。否则只是带着附件时失败，去掉后成功才算附件的问题。
    pub sure: bool,
}

impl MediaRejection {
    /// 从 `set` 里选出这一次要去掉的：说明里点名的类型；没有点名时去掉一类，
    /// 从支持的型号最少的开始。
    pub fn pick(&self, set: &[(i64, MediaKind)]) -> Vec<i64> {
        let of = |kinds: &[MediaKind]| -> Vec<i64> {
            let hit = set.iter().filter(|(_, k)| kinds.contains(k));
            hit.map(|(seq, _)| *seq).collect()
        };
        // 点名的类型可能只在上一轮已经成功带过的附件里。此时让调用者
        // 再从全集挑，不能把本轮新增的另一种附件误记为被拒。
        if !self.kinds.is_empty() {
            return of(&self.kinds);
        }
        [MediaKind::Audio, MediaKind::Pdf, MediaKind::Image]
            .into_iter()
            .map(|k| of(&[k]))
            .find(|ids| !ids.is_empty())
            .unwrap_or_default()
    }
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) fn read_key(conn: &ModelConnection) -> Result<String, ProviderError> {
    if let Some(var) = &conn.api_key_env {
        return std::env::var(var)
            .ok()
            .filter(|k| !k.trim().is_empty())
            .map(|k| k.trim().to_string())
            .ok_or_else(|| {
                ProviderError::Fatal(format!(
                    "模型连接 {} 的密钥环境变量 {var} 未设置",
                    conn.name
                ))
            });
    }
    if let Some(path) = &conn.api_key_file {
        return std::fs::read_to_string(path)
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ProviderError::Fatal(format!(
                    "模型连接 {} 的密钥文件 {} 无法读取",
                    conn.name,
                    path.display()
                ))
            });
    }
    Err(ProviderError::Fatal(format!(
        "模型连接 {} 没有配置密钥（api_key_env 或 api_key_file）",
        conn.name
    )))
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| u.host_str().is_some_and(crate::proxy::is_loopback))
}

/// 每种代理设置一个 HTTP 客户端，用到时建立。键 `Some(空)` 是直连，`None` 按环境变量。
pub struct Client {
    clients: Mutex<HashMap<Option<HttpProxy>, reqwest::Client>>,
    /// 明确要求关掉推理才能用工具的 Chat 连接与型号。
    chat_without_reasoning: Mutex<HashSet<(String, String)>>,
}

impl Client {
    pub fn new() -> anyhow::Result<Self> {
        let c = Self {
            clients: Mutex::default(),
            chat_without_reasoning: Mutex::default(),
        };
        // 证书等环境问题在启动时就报告。
        c.http(None)?;
        Ok(c)
    }

    fn http(&self, proxy: Option<&HttpProxy>) -> anyhow::Result<reqwest::Client> {
        let mut all = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = all.get(&proxy.cloned()) {
            return Ok(c.clone());
        }
        let b = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("agent-os/", env!("CARGO_PKG_VERSION")));
        let c = crate::proxy::http(b, proxy)?.build()?;
        all.insert(proxy.cloned(), c.clone());
        Ok(c)
    }

    pub async fn complete(
        &self,
        conn: &ModelConnection,
        model: &str,
        req: &ChatRequest,
    ) -> Result<Outcome, ProviderError> {
        let base = conn
            .base_url
            .as_deref()
            .ok_or_else(|| {
                ProviderError::Fatal(format!("模型连接 {} 没有配置 base_url", conn.name))
            })?
            .trim_end_matches('/');
        let key = read_key(conn)?;
        // SDK 在生成认证头时要求合法的 HTTP 字段值。不要把无效凭据交给它。
        reqwest::header::HeaderValue::from_str(&key)
            .map_err(|_| ProviderError::Fatal("模型连接密钥格式无效".into()))?;
        let direct = HttpProxy::direct();
        let proxy = if is_loopback(base) {
            Some(&direct)
        } else {
            conn.http_proxy.as_ref()
        };
        let http = self
            .http(proxy)
            .map_err(|_| ProviderError::Fatal(format!("模型连接 {} 的代理无效", conn.name)))?;
        let body = wire_body(conn.kind, model, req);
        let v = match conn.kind {
            ProviderKind::Openai | ProviderKind::Responses => {
                self.openai(http, base, &key, conn, body, req).await?
            }
            ProviderKind::Anthropic => anthropic::send(http, base, &key, &body)
                .await?
                .into_json(req, &key)?,
        };
        let mut out = match conn.kind {
            ProviderKind::Openai => parse_openai(&v, req.bash_tool),
            ProviderKind::Anthropic => parse_anthropic(&v, req.bash_tool),
            ProviderKind::Responses => parse_responses(&v, req.bash_tool),
        };
        if let Kind::Script(s) = &mut out.kind {
            s.native = native_output(conn.kind, &v);
        }
        Ok(out)
    }
}

impl HttpResponse {
    fn into_json(self, req: &ChatRequest, key: &str) -> Result<Value, ProviderError> {
        let Self {
            status,
            headers,
            text,
        } = self;
        let retry_after = headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| retry_after(v, std::time::SystemTime::now()));
        if !status.is_success() {
            // 兼容服务有时会在错误说明里回显密钥。先替换，再截取或记录原因。
            let text = text.replace(key, "[redacted]");
            if status.as_u16() == 429 && quota_exhausted(&text) {
                return Err(ProviderError::Fatal("HTTP 429：模型额度已用尽".into()));
            }
            let kinds: Vec<MediaKind> = req.included_media().map(|i| i.kind).collect();
            let used_media = !kinds.is_empty();
            if let Some(why) = media_rejection(status.as_u16(), &text, &kinds) {
                return Err(ProviderError::MediaRejected(why));
            }
            if matches!(status.as_u16(), 400 | 422)
                && req.messages.iter().any(|m| m.native.is_some())
                && native_rejection(&text)
            {
                return Err(ProviderError::NativeRejected);
            }
            // A provider can quote part of the request in its error reply; do not record
            // transformed file bytes or any portion of an image data URL in host logs.
            let detail: String = if used_media {
                error_reason(status.as_u16(), &text)
            } else {
                text.chars().take(500).collect()
            };
            if status.as_u16() == 429 || status.is_server_error() {
                return Err(ProviderError::Retryable {
                    message: format!("HTTP {status}: {detail}"),
                    retry_after,
                });
            }
            let lower = text.chars().take(500).collect::<String>().to_lowercase();
            if context_too_long(&lower) {
                return Err(ProviderError::ContextTooLong(format!("HTTP {status}")));
            }
            if used_media && matches!(status.as_u16(), 400 | 404 | 415 | 422) {
                return Err(ProviderError::MediaRejected(MediaRejection {
                    reason: format!("HTTP {status}: {detail}"),
                    kinds,
                    sure: false,
                }));
            }
            return Err(ProviderError::Fatal(format!("HTTP {status}: {detail}")));
        }
        serde_json::from_str(&text).map_err(|_| ProviderError::Fatal("响应不是 JSON".into()))
    }
}

/// 4xx 说的是不是带回的推理。提供方的说法不统一，漏认时这个窗口再也发不出请求，所以提到推理
/// 就算；说的是请求里的推理设置（强度、预算）时不算，去掉历史推理也没有用（A129）。
fn native_rejection(body: &str) -> bool {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let error = &v["error"];
    if matches!(
        error["code"].as_str(),
        Some("invalid_encrypted_content" | "item_conflict")
    ) {
        return true;
    }
    let m = error["message"].as_str().unwrap_or("").to_ascii_lowercase();
    let setting = match error["param"].as_str().filter(|p| !p.is_empty()) {
        Some(p) => !p.starts_with("input") && !p.starts_with("messages"),
        None => {
            let names = [
                "reasoning_effort",
                "reasoning effort",
                "reasoning.effort",
                "reasoning.summary",
                "budget_tokens",
                "thinking.type",
            ];
            !m.contains("messages") && names.iter().any(|w| m.contains(w))
        }
    };
    !setting
        && ["encrypted", "reasoning", "thinking"]
            .iter()
            .any(|w| m.contains(w))
}

/// 429 中明确的额度耗尽不能按短时限流反复重试。
fn quota_exhausted(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    ["code", "type"].iter().any(|k| {
        matches!(
            v["error"][*k].as_str(),
            Some("insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached")
        )
    })
}

fn retry_after(value: &str, now: std::time::SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        std::time::SystemTime::from(at)
            .duration_since(now)
            .unwrap_or_default(),
    )
}

/// 被拒的附件（会话记录序号）和原因。
pub type Rejected = HashMap<i64, String>;

/// 错误回应里的说明，去掉可能引用的文件内容。
fn error_reason(status: u16, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let error = &v["error"];
    [&error["message"], error, &v["message"], &error["code"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|s| !s.trim().is_empty())
        .map_or(format!("HTTP {status}"), without_base64)
}

/// 小写的说明里提到了 `kinds` 中的哪几类。按整词比较：错误里常带文档链接，
/// `documentation` 不是 `document`。
fn named_kinds(m: &str, kinds: &[MediaKind]) -> Vec<MediaKind> {
    let words: std::collections::HashSet<&str> =
        m.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let mut named = kinds.to_vec();
    named.retain(|k| {
        let names: &[&str] = match k {
            MediaKind::Image => &["image", "images"],
            MediaKind::Audio => &["audio"],
            MediaKind::Pdf => &["pdf", "pdfs", "document", "documents", "file", "files"],
        };
        names.iter().any(|n| words.contains(n))
    });
    named
}

/// 提供方是不是因为附件拒绝了请求。`kinds` 是本次附带的类型。
fn media_rejection(status: u16, body: &str, kinds: &[MediaKind]) -> Option<MediaRejection> {
    let client = matches!(status, 400 | 413 | 415 | 422);
    if kinds.is_empty() || !(client || status >= 500) {
        return None;
    }
    let found = |kinds| {
        Some(MediaRejection {
            reason: error_reason(status, body),
            kinds,
            sure: true,
        })
    };
    if status == 413 {
        return found(kinds.to_vec());
    }
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let error = &v["error"];
    let m = error["message"].as_str().unwrap_or("").to_ascii_lowercase();
    let about = !named_kinds(&m, kinds).is_empty();
    // “expected …”“supported values are …”后面列的是可以用的类型，不是出错的。
    let blamed = || {
        let ends = ["expected", "supported values", "supported types"];
        let end = ends.iter().filter_map(|w| m.find(w)).min();
        named_kinds(&m[..end.unwrap_or(m.len())], kinds)
    };
    if !client {
        // 有的本地服务对不支持的附件返回 500，重试没有用。
        let unsupported = m.contains("not support") || m.contains("unsupported");
        return if about && unsupported {
            found(blamed())
        } else {
            None
        };
    }
    match error["code"].as_str() {
        Some(
            "invalid_image"
            | "invalid_image_format"
            | "invalid_image_url"
            | "image_parse_error"
            | "image_too_large"
            | "image_too_small"
            | "image_codec_error"
            | "unsupported_image_media_type"
            | "invalid_base64_image",
        ) => return found(vec![MediaKind::Image]),
        Some("audio_too_large") => return found(vec![MediaKind::Audio]),
        _ => {}
    }
    // 上下文超长由压缩处理。
    if error["type"] != "invalid_request_error" || context_too_long(&m) {
        return None;
    }
    let why = [
        "dimension",
        "media type",
        "format",
        "process",
        "decod",
        "duration",
        "too long",
        "too large",
        "too small",
        "size",
        "page",
        "password",
        "encrypt",
        "corrupt",
        "invalid",
        "not valid",
        "unsupported",
        "not support",
    ];
    if about && why.iter().any(|w| m.contains(w)) {
        found(blamed())
    } else {
        None
    }
}

/// 错误说明的小写文字是不是在说上下文超长。
fn context_too_long(m: &str) -> bool {
    m.contains("context") && (m.contains("length") || m.contains("long"))
        || m.contains("too many tokens")
        || m.contains("prompt is too long")
}

/// 错误里可能引用文件内容：去掉换行和长串 Base64，最多 200 个字符。
fn without_base64(s: &str) -> String {
    let base64 = |c: char| c.is_ascii_alphanumeric() || "+/=_-".contains(c);
    let mut out = String::new();
    let mut run = String::new();
    for c in s.chars().chain(std::iter::once(' ')) {
        if base64(c) {
            run.push(c);
            continue;
        }
        if run.len() >= 40 {
            out.push('…');
        } else {
            out.push_str(&run);
        }
        run.clear();
        out.push(if c.is_control() { ' ' } else { c });
    }
    let out: String = out.trim().chars().take(200).collect();
    out.replace([']', '['], " ")
}

/// reqwest 的错误信息可能带完整地址；地址不含密钥，但仍只保留错误类型。
fn without_url(e: reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "无法连接"
    } else {
        "网络错误"
    };
    format!("{kind}（{}）", e.without_url())
}

const TOOL: &str = "bash";
const TOOL_DESCRIPTION: &str = "在终端执行一段 Bash 脚本。script 是脚本原文，不加 Markdown 围栏。";

fn tool_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {"script": {"type": "string"}},
        "required": ["script"],
        "additionalProperties": false,
    })
}

fn tool_arguments(body: &str) -> String {
    json!({"script": body}).to_string()
}

/// 重放时实际使用的调用 ID：只有开启工具时才按工具调用重放。
fn call_of(req: &ChatRequest, m: &Message) -> Option<String> {
    if req.bash_tool { m.call.clone() } else { None }
}

/// Anthropic 只接受字母、数字、`_` 和 `-`；窗口里可能有换型号之前别家给的 ID。
fn anthropic_call_id(id: String) -> String {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    id.replace(|c| !ok(c), "_")
}

fn wire_body(kind: ProviderKind, model: &str, req: &ChatRequest) -> Value {
    match kind {
        ProviderKind::Openai => openai_body(model, req),
        ProviderKind::Anthropic => anthropic_body(model, req),
        ProviderKind::Responses => responses_body(model, req),
    }
}

fn text_block(kind: ProviderKind, text: &str) -> Value {
    let tag = if kind == ProviderKind::Responses {
        "input_text"
    } else {
        "text"
    };
    json!({"type":tag, "text":text})
}

/// 一个附件在请求里的段（23）。
fn media_block(kind: ProviderKind, i: &MediaSlot, encoded: &str) -> Value {
    let url = || format!("data:{};base64,{encoded}", i.mime);
    let source = || json!({"type":"base64", "media_type":i.mime, "data":encoded});
    let name = || {
        if i.name.to_ascii_lowercase().ends_with(".pdf") {
            i.name.clone()
        } else {
            format!("{}.pdf", i.name)
        }
    };
    match (kind, i.kind) {
        (ProviderKind::Openai, MediaKind::Image) => {
            json!({"type":"image_url", "image_url":{"url":url()}})
        }
        (ProviderKind::Openai, MediaKind::Audio) => {
            let format = if i.mime == "audio/wav" { "wav" } else { "mp3" };
            json!({"type":"input_audio", "input_audio":{"data":encoded, "format":format}})
        }
        (ProviderKind::Openai, MediaKind::Pdf) => {
            json!({"type":"file", "file":{"filename":name(), "file_data":url()}})
        }
        (ProviderKind::Anthropic, MediaKind::Pdf) => json!({"type":"document", "source":source()}),
        // 配置校验保证 `anthropic` 的型号不会声明音频。
        (ProviderKind::Anthropic, _) => json!({"type":"image", "source":source()}),
        (ProviderKind::Responses, MediaKind::Image) => {
            json!({"type":"input_image", "image_url":url(), "detail":"auto"})
        }
        (ProviderKind::Responses, MediaKind::Audio) => {
            json!({"type":"input_audio", "audio_url":url()})
        }
        (ProviderKind::Responses, MediaKind::Pdf) => {
            json!({"type":"input_file", "filename":name(), "file_data":url()})
        }
    }
}

/// Preserve terminal-derived text verbatim; these provider-only blocks are a projection.
fn media_blocks(m: &Message, kind: ProviderKind, with_text: bool) -> Vec<Value> {
    let mut content = Vec::new();
    let mut cursor = 0;
    for i in &m.media {
        if i.disposition == "unsupported" || i.disposition == "unprojected" {
            continue;
        }
        if with_text && i.after > cursor {
            content.push(text_block(kind, &m.text[cursor..i.after]));
            cursor = i.after;
        }
        if let Some(encoded) = &i.encoded {
            content.push(media_block(kind, i, encoded));
        } else {
            let reason = match (i.disposition, &i.reason) {
                ("rejected", Some(why)) if !why.is_empty() => format!("提供方拒绝：{why}"),
                ("rejected", _) => "提供方拒绝".into(),
                ("unavailable", _) => "附件内容不可用".into(),
                _ => "超出请求预算".into(),
            };
            content.push(text_block(
                kind,
                &format!(
                    "[a{} 未附带（{reason}），重新附带: agent attach --id a{}]\n",
                    i.seq, i.seq
                ),
            ));
        }
    }
    if with_text && cursor < m.text.len() {
        content.push(text_block(kind, &m.text[cursor..]));
    }
    content
}

fn media_present(m: &Message) -> bool {
    m.media
        .iter()
        .any(|slot| !matches!(slot.disposition, "unsupported" | "unprojected"))
}

fn openai_body(model: &str, req: &ChatRequest) -> Value {
    let mut messages = vec![json!({"role": "system", "content": req.system})];
    for m in &req.messages {
        if let Some(native) = &m.native {
            messages.push(native.clone());
            continue;
        }
        let call = call_of(req, m);
        let separates_media = m.role == Role::User && call.is_some() && media_present(m);
        messages.push(match (m.role, call) {
            (Role::Assistant, Some(id)) => json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": TOOL, "arguments": tool_arguments(&m.text)},
                }],
            }),
            (Role::User, Some(id)) => {
                json!({"role": "tool", "tool_call_id": id, "content": m.text})
            }
            (Role::User, None) if media_present(m) => {
                json!({"role":"user", "content":media_blocks(m, ProviderKind::Openai,true)})
            }
            (Role::User, None) => json!({"role": "user", "content": m.text}),
            (Role::Assistant, None) => json!({"role": "assistant", "content": m.text}),
        });
        if separates_media {
            messages.push(
                json!({"role":"user", "content":media_blocks(m, ProviderKind::Openai,false)}),
            );
        }
    }
    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": req.max_tokens,
        "n": 1,
        "stream": false,
    });
    if req.bash_tool {
        openai::register_bash(&mut body, ProviderKind::Openai);
    }
    body
}

/// 在最后一条消息的最后一个内容块上放缓存标记。窗口内的记录只追加，下一次请求的
/// 前缀与这次相同，所以这次写入的缓存下次能读到。
fn mark_cached(messages: &mut [Value]) {
    let Some(content) = messages.last_mut().map(|m| &mut m["content"]) else {
        return;
    };
    if let Some(text) = content.as_str() {
        *content = json!([{"type": "text", "text": text}]);
    }
    if let Some(block) = content.as_array_mut().and_then(|b| b.last_mut()) {
        block["cache_control"] = json!({"type": "ephemeral"});
    }
}

/// Anthropic 只缓存标记过的前缀，不标记就从不缓存。系统提示词（连同它前面的工具
/// 定义）和对话末尾各放一个标记。
fn anthropic_body(model: &str, req: &ChatRequest) -> Value {
    let mut messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| match (m.role, call_of(req, m).map(anthropic_call_id)) {
            (Role::Assistant, _) if m.native.is_some() =>
                json!({"role": "assistant", "content": m.native}),
            (Role::Assistant, Some(id)) => json!({
                "role": "assistant",
                "content": [{"type": "tool_use", "id": id, "name": TOOL, "input": {"script": m.text}}],
            }),
            (Role::User, Some(id)) => {
                let mut blocks = vec![json!({"type":"tool_result", "tool_use_id":id, "content":m.text})];
                blocks.extend(media_blocks(m, ProviderKind::Anthropic, false));
                json!({"role":"user", "content":blocks})
            },
            (Role::User, None) if media_present(m) =>
                json!({"role":"user", "content":media_blocks(m, ProviderKind::Anthropic,true)}),
            (Role::User, None) => json!({"role": "user", "content": m.text}),
            (Role::Assistant, None) => json!({"role": "assistant", "content": m.text}),
        })
        .collect();
    mark_cached(&mut messages);
    let mut body = json!({
        "model": model,
        "system": [{
            "type": "text",
            "text": req.system,
            "cache_control": {"type": "ephemeral"},
        }],
        "messages": messages,
        "max_tokens": req.max_tokens,
    });
    if req.bash_tool {
        body["tools"] = json!([{
            "name": TOOL,
            "description": TOOL_DESCRIPTION,
            "input_schema": tool_parameters(),
        }]);
        body["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
    }
    body
}

fn responses_body(model: &str, req: &ChatRequest) -> Value {
    let mut input = Vec::new();
    for m in &req.messages {
        if let Some(Value::Array(items)) = &m.native {
            input.extend(items.iter().cloned());
            continue;
        }
        let call = call_of(req, m);
        let separates_media = m.role == Role::User && call.is_some() && media_present(m);
        input.push(match (m.role, call) {
            (Role::Assistant, Some(id)) => json!({
                "type": "function_call",
                "call_id": id,
                "name": TOOL,
                "arguments": tool_arguments(&m.text),
            }),
            (Role::User, Some(id)) => json!({
                "type": "function_call_output",
                "call_id": id,
                "output": m.text,
            }),
            (Role::User, None) if media_present(m) => json!({
                "type":"message", "role":"user", "content":media_blocks(m, ProviderKind::Responses,true),
            }),
            (Role::User, None) => json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": m.text}],
            }),
            (Role::Assistant, None) => {
                let mut v = json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": m.text}],
                });
                if let Some(p) = &m.phase {
                    v["phase"] = json!(p);
                }
                v
            }
        });
        if separates_media {
            input.push(json!({"type":"message", "role":"user", "content":media_blocks(m, ProviderKind::Responses,false)}));
        }
    }
    let mut body = json!({
        "model": model,
        "instructions": req.system,
        "input": input,
        "max_output_tokens": req.max_tokens,
        "store": false,
        "stream": false,
    });
    if req.bash_tool {
        openai::register_bash(&mut body, ProviderKind::Responses);
    }
    body
}

/// 一次工具调用：名字、调用 ID 和参数（JSON 文本或已解析的对象）。
struct Call<'a> {
    name: &'a str,
    id: &'a str,
    args: Result<Value, ()>,
}

/// 工具模式下只有一次合法的 bash 调用才执行。伴随调用的正文仅作记录。
fn classify(calls: &[Call], text: String, usage: Usage, tool: bool) -> Outcome {
    let kind = match calls {
        [] => return text_outcome(text, usage, tool),
        _ if !tool => Kind::Conflict("没有注册工具时出现了工具调用".into()),
        [c] if c.id.trim().is_empty() => Kind::Conflict("调用缺少 ID".into()),
        [c] if c.name != TOOL => Kind::Conflict(format!("工具名不是 bash：{}", c.name)),
        [c] => match &c.args {
            Ok(Value::Object(o))
                if o.len() == 1 && o.get("script").is_some_and(Value::is_string) =>
            {
                Kind::Script(Script {
                    body: o["script"].as_str().unwrap_or("").to_string(),
                    call: Some(c.id.to_string()),
                    ..Default::default()
                })
            }
            _ => Kind::Conflict("bash 调用的参数不是只含字符串 script 的对象".into()),
        },
        _ => Kind::Conflict(format!("一次回答里有 {} 次工具调用", calls.len())),
    };
    Outcome {
        text: (!text.trim().is_empty()).then_some(text),
        ..Outcome::new(kind, usage)
    }
}

fn parse_args(v: &Value) -> Result<Value, ()> {
    match v {
        Value::String(s) => serde_json::from_str(s).map_err(|_| ()),
        _ => Err(()),
    }
}

fn text_outcome(text: String, usage: Usage, tool: bool) -> Outcome {
    if text.trim().is_empty() {
        Outcome::new(Kind::Empty, usage)
    } else if tool {
        Outcome::new(Kind::Reply { text, phase: None }, usage)
    } else {
        Outcome::plain(text, usage)
    }
}

fn parse_openai(v: &Value, tool: bool) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["prompt_tokens"].as_u64(),
        cached_tokens: v["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64(),
        output_tokens: v["usage"]["completion_tokens"].as_u64(),
        reasoning_tokens: v["usage"]["completion_tokens_details"]["reasoning_tokens"].as_u64(),
    };
    if !v["choices"]
        .as_array()
        .is_some_and(|choices| choices.len() == 1)
    {
        return Outcome::new(Kind::Conflict("必须恰好有一个候选".into()), usage);
    }
    let choice = &v["choices"][0];
    let text = choice["message"]["content"].as_str().unwrap_or("");
    match choice["finish_reason"].as_str() {
        Some("length") => return Outcome::new(Kind::Truncated, usage),
        Some("content_filter") => return Outcome::new(Kind::Refused, usage),
        Some("stop" | "tool_calls") => {}
        _ => return Outcome::new(Kind::Conflict("回答未正常结束".into()), usage),
    }
    if choice["message"]["refusal"]
        .as_str()
        .is_some_and(|r| !r.is_empty())
    {
        return Outcome::new(Kind::Refused, usage);
    }
    let message = &choice["message"];
    let calls = &message["tool_calls"];
    if !message["function_call"].is_null()
        || (!calls.is_null() && !calls.is_array())
        || calls.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|call| !call["type"].is_null() && call["type"] != "function")
        })
        || (choice["finish_reason"] == "tool_calls" && calls.as_array().is_none_or(Vec::is_empty))
        || (!message["role"].is_null() && message["role"] != "assistant")
    {
        return Outcome::new(Kind::Conflict("回答或工具调用格式错误".into()), usage);
    }
    let calls: Vec<Call> = calls
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Call {
            name: c["function"]["name"].as_str().unwrap_or(""),
            id: c["id"].as_str().unwrap_or(""),
            args: parse_args(&c["function"]["arguments"]),
        })
        .collect();
    classify(&calls, text.to_string(), usage, tool)
}

fn parse_anthropic(v: &Value, tool: bool) -> Outcome {
    // 这里的 input_tokens 只算没命中缓存、也没写入缓存的部分，三项相加才是整个提示词。
    let u = &v["usage"];
    let read = u["cache_read_input_tokens"].as_u64();
    let written = u["cache_creation_input_tokens"].as_u64();
    let usage = Usage {
        input_tokens: u["input_tokens"].as_u64().map(|n| {
            n.saturating_add(read.unwrap_or(0))
                .saturating_add(written.unwrap_or(0))
        }),
        cached_tokens: read,
        output_tokens: v["usage"]["output_tokens"].as_u64(),
        reasoning_tokens: None,
    };
    match v["stop_reason"].as_str() {
        Some("max_tokens" | "model_context_window_exceeded") => {
            return Outcome::new(Kind::Truncated, usage);
        }
        Some("refusal") => return Outcome::new(Kind::Refused, usage),
        Some("end_turn" | "stop_sequence" | "tool_use") => {}
        _ => return Outcome::new(Kind::Conflict("回答未正常结束".into()), usage),
    }
    let mut text = String::new();
    let mut calls = Vec::new();
    for b in v["content"].as_array().into_iter().flatten() {
        if b["type"] == "text" {
            text.push_str(b["text"].as_str().unwrap_or(""));
        } else if b["type"] == "tool_use" {
            calls.push(Call {
                name: b["name"].as_str().unwrap_or(""),
                id: b["id"].as_str().unwrap_or(""),
                args: Ok(b["input"].clone()),
            });
        }
    }
    if v["stop_reason"] == "tool_use" && calls.is_empty() {
        return Outcome::new(Kind::Conflict("缺少工具调用".into()), usage);
    }
    classify(&calls, text, usage, tool)
}

/// Responses（01 通道映射）：逐项读取 `output`，不用 `output_text` 聚合字段。
fn parse_responses(v: &Value, tool: bool) -> Outcome {
    let usage = Usage {
        input_tokens: v["usage"]["input_tokens"].as_u64(),
        cached_tokens: v["usage"]["input_tokens_details"]["cached_tokens"].as_u64(),
        output_tokens: v["usage"]["output_tokens"].as_u64(),
        reasoning_tokens: v["usage"]["output_tokens_details"]["reasoning_tokens"].as_u64(),
    };
    if v["status"] == "incomplete" {
        return match v["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => Outcome::new(Kind::Truncated, usage),
            Some("content_filter") => Outcome::new(Kind::Refused, usage),
            other => Outcome::new(
                Kind::Conflict(format!("回答未完成：{}", other.unwrap_or("原因未知"))),
                usage,
            ),
        };
    }
    if v["status"] != "completed" {
        return Outcome::new(Kind::Conflict("回答未正常结束".into()), usage);
    }
    // (阶段, 正文)；含 refusal 片段的消息项直接记为拒绝。
    let mut messages: Vec<(Option<&str>, String)> = Vec::new();
    let mut calls = Vec::new();
    for item in v["output"].as_array().into_iter().flatten() {
        if !item["status"].is_null() && item["status"] != "completed" {
            return Outcome::new(Kind::Conflict("输出项未完成".into()), usage);
        }
        match item["type"].as_str() {
            Some("message") => {
                if (!item["role"].is_null() && item["role"] != "assistant")
                    || (!item["phase"].is_null() && !item["phase"].is_string())
                {
                    return Outcome::new(Kind::Conflict("消息格式错误".into()), usage);
                }
                let mut text = String::new();
                for part in item["content"].as_array().into_iter().flatten() {
                    match part["type"].as_str() {
                        Some("output_text") => text.push_str(part["text"].as_str().unwrap_or("")),
                        Some("refusal") => return Outcome::new(Kind::Refused, usage),
                        _ => {}
                    }
                }
                messages.push((item["phase"].as_str(), text));
            }
            Some("function_call") => calls.push(Call {
                name: item["name"].as_str().unwrap_or(""),
                id: item["call_id"].as_str().unwrap_or(""),
                args: parse_args(&item["arguments"]),
            }),
            Some("reasoning") => {}
            Some(other) if other.ends_with("_call") => {
                return Outcome::new(
                    Kind::Conflict(format!("未注册的工具调用项：{other}")),
                    usage,
                );
            }
            _ => {}
        }
    }
    let phased = messages.iter().any(|(p, _)| p.is_some());
    let commentary: Vec<&str> = messages
        .iter()
        .filter(|(p, _)| *p == Some("commentary"))
        .map(|(_, t)| t.as_str())
        .collect();
    let commentary = (!commentary.is_empty()).then(|| commentary.join("\n"));
    let mut out = if !calls.is_empty() {
        let text: Vec<&str> = messages
            .iter()
            .filter(|(p, _)| *p != Some("commentary"))
            .map(|(_, t)| t.as_str())
            .collect();
        classify(&calls, text.join("\n"), usage, tool)
    } else {
        // 有阶段字段时只接受唯一的 final_answer，不能拼接多个候选或误发中间文字。
        let mut finals = messages
            .into_iter()
            .filter(|(p, _)| !phased || *p == Some("final_answer"));
        match (finals.next(), finals.next()) {
            (None, _) => Outcome::new(Kind::Empty, usage),
            (Some((phase, text)), None) => {
                let mut out = text_outcome(text, usage, tool);
                if let Kind::Script(Script { phase: p, .. }) | Kind::Reply { phase: p, .. } =
                    &mut out.kind
                {
                    *p = phase.map(str::to_owned);
                }
                out
            }
            _ => Outcome::new(Kind::Conflict("一次回答里有多个最终消息".into()), usage),
        }
    };
    out.commentary = commentary;
    out
}

/// 回答里有只对提供方有意义的推理时，返回可以原样重放的整段输出：Responses 的输出项、
/// Anthropic 的内容块、chat completions 的 assistant 消息。没有这种推理时返回 `None`，
/// 脚本原文等中性内容已经够重放。
fn native_output(kind: ProviderKind, v: &Value) -> Option<Value> {
    let filled = |v: &Value, k: &str| v[k].as_str().is_some_and(|s| !s.is_empty());
    match kind {
        ProviderKind::Responses => {
            // `store: false` 时提供方不保存输出项，没有加密内容的推理带回去也没用。
            let opaque = |i: &Value| filled(i, "encrypted_content");
            let items = v["output"].as_array()?;
            if !items.iter().any(|i| i["type"] == "reasoning" && opaque(i)) {
                return None;
            }
            let items = items
                .iter()
                .filter(|i| i["type"] != "reasoning" || opaque(i))
                .cloned()
                .map(|mut i| {
                    // 带着 ID 时提供方会去找它保存的那一项，中转换过账户就冲突。
                    if let Some(o) = i.as_object_mut() {
                        o.retain(|k, v| k != "id" && !v.is_null());
                    }
                    i
                });
            Some(items.collect())
        }
        ProviderKind::Anthropic => {
            let mut blocks = v["content"].as_array()?.iter();
            blocks
                .any(|b| match b["type"].as_str() {
                    Some("thinking") => filled(b, "signature"),
                    Some("redacted_thinking") => filled(b, "data"),
                    _ => false,
                })
                .then(|| v["content"].clone())
        }
        ProviderKind::Openai => {
            let mut m = v["choices"][0]["message"].as_object()?.clone();
            m.retain(|_, v| !v.is_null());
            m.insert("role".into(), json!("assistant"));
            let m = Value::Object(m);
            let details = m["reasoning_details"].as_array();
            (filled(&m, "reasoning_content")
                || filled(&m, "reasoning")
                || details.is_some_and(|d| !d.is_empty()))
            .then_some(m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有说到历史推理的错误才清掉附件，推理设置写错不算（A129）。
    #[test]
    fn only_errors_about_replayed_reasoning_drop_it() {
        let body = |code: Value, param: Value, message: &str| {
            json!({"error": {"code": code, "param": param, "message": message}}).to_string()
        };
        let null = Value::Null;
        for (code, param, message, want) in [
            (
                json!("invalid_encrypted_content"),
                null.clone(),
                "bad",
                true,
            ),
            (json!("item_conflict"), json!("input"), "duplicate", true),
            (
                null.clone(),
                json!("input[2].encrypted_content"),
                "Invalid encrypted content",
                true,
            ),
            (
                null.clone(),
                null.clone(),
                "messages.1.content.0: Invalid `signature` in `thinking` block",
                true,
            ),
            (
                null.clone(),
                null.clone(),
                "messages.1: thinking.type is not allowed here",
                true,
            ),
            (
                null.clone(),
                json!("messages.[1].reasoning_content"),
                "property 'reasoning_content' is unsupported",
                true,
            ),
            (
                null.clone(),
                json!(""),
                "Item 'rs_1' of type 'reasoning' was provided without its following item",
                true,
            ),
            (
                json!("unsupported_parameter"),
                json!("reasoning.effort"),
                "reasoning.effort is not supported",
                false,
            ),
            (
                null.clone(),
                json!("reasoning_effort"),
                "Function tools with reasoning_effort are not supported",
                false,
            ),
            (
                null.clone(),
                null.clone(),
                "max_tokens must be greater than thinking.budget_tokens",
                false,
            ),
            (
                null.clone(),
                null.clone(),
                "Unsupported reasoning effort: xhigh",
                false,
            ),
            (
                null.clone(),
                json!("model"),
                "The model does not exist",
                false,
            ),
        ] {
            assert_eq!(
                native_rejection(&body(code, param, message)),
                want,
                "{message}"
            );
        }
        assert!(!native_rejection("reasoning"));
    }

    /// 充当代理：收一条请求，返回请求行和 `Proxy-Authorization`，回一个最短的模型响应。
    async fn one_proxied_request(l: tokio::net::TcpListener) -> (String, bool) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut c, _) = l.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(c.read_u8().await.unwrap());
        }
        let body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let head = String::from_utf8(head).unwrap();
        (
            head.lines().next().unwrap().to_owned(),
            // u:p
            head.to_ascii_lowercase()
                .contains("proxy-authorization: basic dtpw\r\n"),
        )
    }

    #[tokio::test]
    async fn model_requests_use_the_configured_proxy() {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("k");
        std::fs::write(&key, "test-key").unwrap();
        let cfg = format!(
            "[[model_connections]]\nname = \"c\"\nmodels = [\"m\"]\n\
             base_url = \"http://model.example.test/v1\"\napi_key_file = {key:?}\n\
             http_proxy = \"http://u:p@{}\"\n",
            l.local_addr().unwrap()
        );
        let conn = crate::config::Config::parse(&cfg)
            .unwrap()
            .model_connections
            .remove(0);
        let seen = tokio::spawn(one_proxied_request(l));
        let req = ChatRequest {
            system: "s".into(),
            messages: vec![],
            max_tokens: 10,
            bash_tool: false,
        };
        assert!(
            Client::new()
                .unwrap()
                .complete(&conn, "m", &req)
                .await
                .is_ok()
        );
        assert_eq!(
            seen.await.unwrap(),
            (
                "POST http://model.example.test/v1/chat/completions HTTP/1.1".into(),
                true
            )
        );
    }

    fn slot(seq: i64, after: usize, mime: &str, path: &str) -> MediaSlot {
        let row = crate::store::TimelineRow {
            seq,
            instance_id: "i".into(),
            kind: "attachment".into(),
            at: String::new(),
            payload: json!({"digest": "abc", "path": path, "mime": mime, "bytes": 3, "seconds": 1.2}),
        };
        MediaSlot {
            encoded: Some("eHl6".into()),
            disposition: "included",
            ..MediaSlot::from_row(&row, after).unwrap()
        }
    }

    /// 三种接口的媒体段，插在说明行之后；工具模式放在工具结果后面的 user 内容里。
    #[test]
    fn native_media_wire_formats_keep_order_and_tool_result() {
        use ProviderKind::{Anthropic, Openai, Responses};
        let png = json!({"url": "data:image/png;base64,eHl6"});
        let source = |m: &str| json!({"type": "base64", "media_type": m, "data": "eHl6"});
        let pdf = "data:application/pdf;base64,eHl6";
        for (kind, mime, path, want) in [
            (
                Openai,
                "image/png",
                "/a/b.png",
                json!({"type": "image_url", "image_url": png}),
            ),
            (
                Openai,
                "audio/wav",
                "/a/b.wav",
                json!({"type": "input_audio", "input_audio": {"data": "eHl6", "format": "wav"}}),
            ),
            (
                Openai,
                "audio/mpeg",
                "/a/b",
                json!({"type": "input_audio", "input_audio": {"data": "eHl6", "format": "mp3"}}),
            ),
            (
                Openai,
                "application/pdf",
                "/a/合同.PDF",
                json!({"type": "file", "file": {"filename": "合同.PDF", "file_data": pdf}}),
            ),
            (
                Anthropic,
                "image/jpeg",
                "/a/b",
                json!({"type": "image", "source": source("image/jpeg")}),
            ),
            (
                Anthropic,
                "application/pdf",
                "/a/b",
                json!({"type": "document", "source": source("application/pdf")}),
            ),
            (
                Responses,
                "image/png",
                "/a/b",
                json!({"type": "input_image", "image_url": "data:image/png;base64,eHl6", "detail": "auto"}),
            ),
            (
                Responses,
                "audio/mpeg",
                "/a/b",
                json!({"type": "input_audio", "audio_url": "data:audio/mpeg;base64,eHl6"}),
            ),
            (
                Responses,
                "application/pdf",
                "/a/b",
                json!({"type": "input_file", "filename": "b.pdf", "file_data": pdf}),
            ),
        ] {
            let mut output = Message::user("prefix\n[附件 a1]\nsuffix");
            output
                .media
                .push(slot(1, "prefix\n[附件 a1]\n".len(), mime, path));
            let mut req = ChatRequest {
                system: "system".into(),
                messages: vec![output.clone()],
                max_tokens: 10,
                bash_tool: false,
            };
            let last = |v: &Value| {
                let list = if kind == Responses {
                    "input"
                } else {
                    "messages"
                };
                v[list].as_array().unwrap().last().unwrap()["content"].clone()
            };
            let content = last(&wire_body(kind, "sample", &req));
            assert_eq!(content[0]["text"], "prefix\n[附件 a1]\n");
            assert_eq!(content[1], want, "{kind:?} {mime}");
            assert_eq!(content[2]["text"], "suffix");

            req.bash_tool = true;
            req.messages[0].call = Some("call_1".into());
            let v = wire_body(kind, "sample", &req);
            let content = last(&v);
            let at = usize::from(kind == Anthropic);
            assert_eq!(content.as_array().unwrap().len(), at + 1);
            let mut block = content[at].clone();
            block.as_object_mut().unwrap().remove("cache_control");
            assert_eq!(block, want, "{kind:?} {mime}");
            assert_eq!(v.to_string().matches("eHl6").count(), 1);

            req.reject_media(&[(1, "页数太多".to_string())].into_iter().collect());
            let v = wire_body(kind, "sample", &req).to_string();
            assert!(!v.contains("eHl6"));
            assert!(
                v.contains("[a1 未附带（提供方拒绝：页数太多），重新附带: agent attach --id a1]")
            );
            assert_eq!(req.messages[0].text, output.text);
            assert_eq!(req.media_dispositions()[0]["disposition"], "rejected");
        }
    }

    #[test]
    fn which_errors_reject_media() {
        use MediaKind::{Audio, Image, Pdf};
        let of = |status, body: Value, kinds: &[MediaKind]| {
            media_rejection(status, &body.to_string(), kinds).map(|r| r.reason)
        };
        let msg = |m: &str| json!({"error": {"type": "invalid_request_error", "message": m}});
        for (m, kind) in [
            (
                "messages.0.content.1.image.source.base64: image dimensions exceed max",
                Image,
            ),
            ("A maximum of 100 PDF pages may be provided.", Pdf),
            (
                "messages.0.content.1.document.source.base64.data: The document is password protected",
                Pdf,
            ),
            ("Invalid file data: expected a base64-encoded PDF", Pdf),
            ("The audio duration is too long", Audio),
        ] {
            assert_eq!(of(400, msg(m), &[kind]).as_deref(), Some(m));
        }
        assert_eq!(
            of(
                400,
                json!({"error": {"code": "invalid_image_format"}}),
                &[Image]
            )
            .as_deref(),
            Some("invalid_image_format")
        );
        assert_eq!(of(413, json!("太大"), &[Pdf]).as_deref(), Some("HTTP 413"));

        // 没有附带附件、没有附带提到的类型、上下文超长、别的参数错误和限流都不算。
        let pages = msg("A maximum of 100 PDF pages may be provided.");
        assert_eq!(of(400, pages.clone(), &[]), None);
        assert_eq!(of(400, pages.clone(), &[Image]), None);
        assert_eq!(of(429, pages, &[Pdf]), None);
        for m in [
            "This model's maximum context length is 8192 tokens, including the file",
            "prompt is too long: 250000 tokens > 200000 maximum (file)",
            "Invalid value for temperature. See the documentation for details.",
        ] {
            assert_eq!(of(400, msg(m), &[Image, Audio, Pdf]), None, "{m}");
        }

        // 原因里不留文件内容。
        let m = format!(
            "invalid image\n[data:image/png;base64,{}] rest",
            "A1b2".repeat(40)
        );
        let why = of(400, msg(&m), &[Image]).unwrap();
        assert!(
            !why.contains("A1b2") && !why.contains(['\n', '[', ']']),
            "{why}"
        );
        assert!(why.ends_with("rest"));
        assert_eq!(without_base64(&"页 ".repeat(300)).chars().count(), 200);
    }

    /// 三类一起附带时只去掉说明里点名的；没有点名时一类一类去掉。
    #[test]
    fn which_media_to_drop() {
        use MediaKind::{Audio, Image, Pdf};
        let set = [(1, Pdf), (2, Image), (3, Audio), (4, Image)];
        let all = [Pdf, Image, Audio];
        let of = |status, m: &str| {
            let e = json!({"error": {"type": "invalid_request_error", "message": m}});
            media_rejection(status, &e.to_string(), &all).map(|r| r.pick(&set))
        };
        for (status, m, ids) in [
            (400, "Audio input is not supported by this model.", vec![3]),
            (400, "A maximum of 100 PDF pages may be provided.", vec![1]),
            (400, "Image and audio: unsupported", vec![2, 3, 4]),
            // “expected”后面是可以用的类型。
            (
                400,
                "Invalid value: 'file'. Supported values are: 'text', 'image_url'.",
                vec![1],
            ),
            (
                400,
                "Invalid 'messages 23'. Content blocks are expected to be either text or image_url type.",
                vec![3],
            ),
            (413, "", vec![1, 2, 3, 4]),
            (
                500,
                "image input is not supported - hint: mmproj",
                vec![2, 4],
            ),
        ] {
            assert_eq!(of(status, m), Some(ids), "{m}");
        }
        for (status, m) in [
            (500, "The server had an error processing the image"),
            (503, "Overloaded"),
            (400, "unknown variant `image_url`, expected `text`"),
        ] {
            assert_eq!(of(status, m), None, "{m}");
        }
        // 依次去掉录音、PDF、图片。
        let why = MediaRejection {
            reason: String::new(),
            kinds: vec![],
            sure: true,
        };
        assert_eq!(why.pick(&set), [3]);
        assert_eq!(why.pick(&set[..2]), [1]);
        assert_eq!(why.pick(&set[1..2]), [2]);
        assert!(why.pick(&[]).is_empty());

        for (body, reason) in [
            (
                r#"{"message": "x is not a multimodal model"}"#,
                "x is not a multimodal model",
            ),
            (r#"{"error": "no image"}"#, "no image"),
            ("<html>", "HTTP 400"),
        ] {
            assert_eq!(error_reason(400, body), reason);
        }
    }

    /// 只附带型号接受的类型，按个数和大小从最新的取，按类型估算 token。
    #[test]
    fn media_budget_by_kind() {
        let fx = crate::testutil::fixture();
        let mut req = ChatRequest {
            system: String::new(),
            messages: vec![Message::user("x")],
            max_tokens: 10,
            bash_tool: false,
        };
        for (i, (mime, bytes)) in [
            ("application/pdf", b"%PDF-1.4 a".to_vec()),
            ("audio/mpeg", b"b".to_vec()),
            ("application/pdf", vec![b'c'; 900]),
            ("image/png", b"d".to_vec()),
        ]
        .into_iter()
        .enumerate()
        {
            let digest = crate::util::sha256_hex(&bytes);
            let n = bytes.len();
            let payload =
                json!({"digest": digest, "path": "f", "mime": mime, "bytes": n, "seconds": 2.5});
            let row = fx
                .store
                .record_media(&fx.id, fx.epoch, &digest, Some(&bytes), payload)
                .unwrap();
            req.messages[0].media.push(MediaSlot {
                seq: i as i64,
                ..MediaSlot::from_row(&row, 1).unwrap()
            });
        }
        let conn = |rest: &str| {
            let text = format!(
                "[[model_connections]]\nname = \"c\"\nmodels = [\"m\", \"n\"]\n\
                 media = {{ m = [\"audio\", \"pdf\"], n = [\"image\"] }}\n{rest}"
            );
            crate::config::Config::parse(&text)
                .unwrap()
                .model_connections[0]
                .clone()
        };
        let mut sent = |rest: &str, model: &str| {
            let c = conn(rest);
            let excluded = Rejected::new();
            let n = req.project_media(&fx.store, &c, model, &excluded);
            let ids: Vec<i64> = req.included_media().map(|i| i.seq).collect();
            assert_eq!(n, ids.len());
            (ids, req.media_tokens(&c))
        };
        assert_eq!(sent("", "m"), (vec![0, 1, 2], 1 + 75 + 9));
        assert_eq!(sent("", "n"), (vec![3], 1600));
        assert_eq!(sent("max_request_attachments = 2\n", "m").0, [1, 2]);
        // 900 字节的那份放不下，较早的小文件仍然附带。
        assert_eq!(sent("max_request_attachment_bytes = 1000\n", "m").0, [0, 1]);
        let custom = "[model_connections.media_limits.audio]\ntokens_per_second = 1\n";
        assert_eq!(sent(custom, "m").1, 1 + 3 + 9);
    }

    #[test]
    fn native_media_retention_and_missing_payload_are_independent_of_history() {
        let fx = crate::testutil::fixture();
        let image = image::RgbImage::from_pixel(1, 1, image::Rgb([10, 20, 30]));
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        let digest = crate::util::sha256_hex(&png);
        fx.store
            .conn()
            .execute(
                "INSERT INTO attachments(digest,mime,size,created_at,purged_at)
             VALUES (?1,'image/png',?2,'2000-01-01T00:00:00Z',NULL)",
                crate::db::params![digest, png.len() as i64],
            )
            .unwrap();
        let row = fx.store.record_media(
            &fx.id, fx.epoch, &digest, Some(&png),
            json!({"digest":digest,"path":"fixture.png","mime":"image/png","bytes":png.len(),"width":1,"height":1}),
        ).unwrap();
        fx.store
            .purge_im_media(&digest, "2026-12-20T00:00:00Z")
            .unwrap();
        assert_eq!(fx.store.native_media(&digest).unwrap(), Some(png));
        assert_eq!(
            fx.store
                .native_media_info("another-instance", &digest)
                .unwrap(),
            None
        );
        let mut c = ModelConnection {
            name: "synthetic".into(),
            models: vec!["synthetic".into()],
            kind: ProviderKind::Openai,
            base_url: None,
            api_key_env: None,
            api_key_file: None,
            http_proxy: None,
            context_tokens: 1000,
            max_output_tokens: 10,
            bash_tool_models: vec![],
            bash_text_models: vec![],
            media: Default::default(),
            media_limits: Default::default(),
            max_request_attachments: None,
            max_request_attachment_bytes: None,
        };
        c.media.insert("synthetic".into(), vec![MediaKind::Image]);
        let mut req = ChatRequest {
            system: "system".into(),
            messages: super::super::context::transcript("", &[row]),
            max_tokens: 10,
            bash_tool: false,
        };
        assert_eq!(
            req.project_media(&fx.store, &c, "synthetic", &Default::default()),
            1
        );
        let exact_before = wire_body(c.kind, "synthetic", &req);
        assert_eq!(
            req.project_media(&fx.store, &c, "synthetic", &Default::default()),
            1
        );
        assert_eq!(wire_body(c.kind, "synthetic", &req), exact_before);
        std::fs::remove_file(crate::im::attach::stored_path(fx.store.data_dir(), &digest)).unwrap();
        assert_eq!(
            req.project_media(&fx.store, &c, "synthetic", &Default::default()),
            0
        );
        assert_eq!(req.media_dispositions()[0]["disposition"], "unavailable");
        assert!(req.messages[0].text.contains("fixture.png"));
    }

    fn script(o: &Outcome) -> Option<&Script> {
        match &o.kind {
            Kind::Script(s) => Some(s),
            _ => None,
        }
    }

    fn body(o: &Outcome) -> Option<&str> {
        script(o).map(|s| s.body.as_str())
    }

    fn conflict(o: &Outcome) -> bool {
        matches!(o.kind, Kind::Conflict(_))
    }

    #[test]
    fn quota_and_retry_headers_are_not_all_short_term_rate_limits() {
        assert!(quota_exhausted(
            r#"{"error":{"code":"insufficient_quota"}}"#
        ));
        assert!(!quota_exhausted(r#"{"error":{"type":"rate_limit_error"}}"#));
        let now = std::time::UNIX_EPOCH;
        assert_eq!(retry_after("300", now), Some(Duration::from_secs(300)));
        assert_eq!(
            retry_after("Thu, 01 Jan 1970 00:05:00 GMT", now),
            Some(Duration::from_secs(300))
        );
        assert_eq!(retry_after("no", now), None);
    }

    #[test]
    fn incomplete_or_ambiguous_output_cannot_dispatch_a_script() {
        let choice = json!({"message":{"content":"echo partial"},"finish_reason":"stop"});
        assert!(conflict(&parse_openai(
            &json!({"choices":[choice,choice]}),
            false
        )));
        let partial = json!({"message":{"content":"echo partial"},"finish_reason":null});
        assert!(conflict(&parse_openai(
            &json!({"choices":[partial]}),
            false
        )));
        let anthropic =
            json!({"stop_reason":"pause_turn","content":[{"type":"text","text":"echo partial"}]});
        assert!(conflict(&parse_anthropic(&anthropic, false)));
        for status in ["failed", "cancelled", "in_progress"] {
            let mut v = resp(vec![msg(None, json!([text_part("echo partial")]))]);
            v["status"] = json!(status);
            assert!(conflict(&parse_responses(&v, false)));
            v["status"] = json!("completed");
            v["output"][0]["status"] = json!(status);
            assert!(conflict(&parse_responses(&v, false)));
        }
        let tool = resp(vec![
            json!({"type":"function_call","name":"bash","arguments":r#"{"script":"ls"}"#}),
        ]);
        assert!(conflict(&parse_responses(&tool, true)));
    }

    #[test]
    fn parses_both_shapes() {
        let o = parse_openai(
            &json!({
                "choices": [{"message": {"content": "echo hi\n"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 3}
            }),
            false,
        );
        assert_eq!(body(&o), Some("echo hi\n"));
        assert_eq!(o.usage.output_tokens, Some(3));
        let o = parse_openai(
            &json!({"choices": [{"message": {"content": "ec"}, "finish_reason": "length"}]}),
            false,
        );
        assert!(matches!(o.kind, Kind::Truncated));
        let o = parse_anthropic(
            &json!({
                "content": [{"type": "text", "text": "ls"}, {"type": "text", "text": " -l"}],
                "stop_reason": "end_turn"
            }),
            false,
        );
        assert_eq!(body(&o), Some("ls -l"));
        let o = parse_anthropic(&json!({"content": [], "stop_reason": "refusal"}), false);
        assert!(matches!(o.kind, Kind::Refused));
        assert!(is_loopback("http://127.0.0.1:9/v1"));
        assert!(!is_loopback("https://api.example.test/v1"));
    }

    fn msg(phase: Option<&str>, parts: Value) -> Value {
        let mut v = json!({"type": "message", "role": "assistant", "content": parts});
        if let Some(p) = phase {
            v["phase"] = json!(p);
        }
        v
    }

    fn resp(output: Vec<Value>) -> Value {
        json!({
            "status": "completed",
            "output": output,
            "output_text": "不应读取这个聚合字段",
            "usage": {"input_tokens": 7, "output_tokens": 2}
        })
    }

    fn text_part(t: &str) -> Value {
        json!({"type": "output_text", "text": t})
    }

    /// 三种接口的缓存命中数；Anthropic 的 input_tokens 不含命中和写入的部分，要加回来。
    #[test]
    fn usage_reports_cached_tokens() {
        let of = |o: Outcome| (o.usage.input_tokens, o.usage.cached_tokens);
        let v = json!({"choices": [], "usage": {"prompt_tokens": 900, "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 768}}});
        assert_eq!(of(parse_openai(&v, true)), (Some(900), Some(768)));
        let v = json!({"output": [], "usage": {"input_tokens": 900, "output_tokens": 5,
            "input_tokens_details": {"cached_tokens": 512}}});
        assert_eq!(of(parse_responses(&v, true)), (Some(900), Some(512)));
        let v = json!({"content": [], "usage": {"input_tokens": 20, "output_tokens": 5,
            "cache_read_input_tokens": 700, "cache_creation_input_tokens": 180}});
        assert_eq!(of(parse_anthropic(&v, true)), (Some(900), Some(700)));
        let v = json!({"content": [], "usage": {"input_tokens": 20, "output_tokens": 5}});
        assert_eq!(of(parse_anthropic(&v, true)), (Some(20), None));
    }

    /// 01：没有阶段字段时取唯一的 message 项，片段按顺序拼接，不用聚合字段。
    #[test]
    fn responses_without_phase() {
        let o = parse_responses(
            &resp(vec![
                json!({"type": "reasoning", "summary": []}),
                msg(None, json!([text_part("echo "), text_part("hi\n")])),
            ]),
            false,
        );
        let s = script(&o).unwrap();
        assert_eq!(s.body, "echo hi\n");
        assert_eq!(s.phase, None);
        assert_eq!(o.usage.input_tokens, Some(7));
        assert_eq!(o.commentary, None);

        let two = parse_responses(
            &resp(vec![
                msg(None, json!([text_part("a")])),
                msg(None, json!([text_part("b")])),
            ]),
            false,
        );
        assert!(conflict(&two));
        let none = parse_responses(&resp(vec![]), false);
        assert!(matches!(none.kind, Kind::Empty));
    }

    /// 三种接口：回答里有提供方专用的推理时整段原样重放；没有就用中性内容。
    #[test]
    fn native_output_is_replayed_as_it_came() {
        let send = |kind, native: Option<Value>| {
            let mut req = replay_request(true);
            req.messages[1].native = native;
            wire_body(kind, "m", &req)
        };
        let args = r#"{"script": "ls\n"}"#;

        // Responses：说明文字、阶段都在；去掉 ID 和 null；没有加密内容的推理不带。
        let call = json!({"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "bash", "arguments": args});
        let item = json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "x", "status": null});
        let plain = json!({"type": "reasoning", "id": "rs_2", "summary": []});
        let note = msg(Some("commentary"), json!([text_part("先看看目录")]));
        let v = resp(vec![item, plain.clone(), note.clone(), call.clone()]);
        let b = send(
            ProviderKind::Responses,
            native_output(ProviderKind::Responses, &v),
        );
        assert_eq!(
            b["input"].as_array().unwrap()[1..4],
            [
                json!({"type": "reasoning", "summary": [], "encrypted_content": "x"}),
                note,
                json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": args}),
            ]
        );
        assert_eq!(b["input"][4]["type"], "function_call_output");
        let v = resp(vec![plain, call]);
        assert_eq!(native_output(ProviderKind::Responses, &v), None);

        let content = json!([
            {"type": "thinking", "thinking": "", "signature": "s"},
            {"type": "text", "text": "先看看目录"},
            {"type": "tool_use", "id": "c1", "name": "bash", "input": {"script": "ls\n"}},
        ]);
        let v = json!({"content": content});
        let b = send(
            ProviderKind::Anthropic,
            native_output(ProviderKind::Anthropic, &v),
        );
        assert_eq!(
            b["messages"][1],
            json!({"role": "assistant", "content": content})
        );
        assert_eq!(b["messages"][2]["content"][0]["tool_use_id"], "c1");
        let v = json!({"content": [{"type": "text", "text": "ls"}]});
        assert_eq!(native_output(ProviderKind::Anthropic, &v), None);

        let message = json!({"role": "assistant", "content": null, "reasoning_content": "想一想",
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": args}}]});
        let v = json!({"choices": [{"message": message}]});
        let b = send(
            ProviderKind::Openai,
            native_output(ProviderKind::Openai, &v),
        );
        assert_eq!(b["messages"][2]["reasoning_content"], "想一想");
        assert_eq!(b["messages"][2]["tool_calls"], message["tool_calls"]);
        assert_eq!(b["messages"][3]["tool_call_id"], "c1");
        let v = json!({"choices": [{"message": {"role": "assistant", "content": "ls"}}]});
        assert_eq!(native_output(ProviderKind::Openai, &v), None);
    }

    /// 换到 Anthropic 时，窗口里别家给的调用 ID 改成它接受的字符，调用和结果仍然对应。
    #[test]
    fn foreign_call_ids_fit_anthropic() {
        let mut req = replay_request(true);
        for m in &mut req.messages[1..3] {
            m.call = Some("functions.bash:0".into());
        }
        let b = anthropic_body("m", &req);
        assert_eq!(b["messages"][1]["content"][0]["id"], "functions_bash_0");
        assert_eq!(
            b["messages"][2]["content"][0]["tool_use_id"],
            "functions_bash_0"
        );
    }

    /// 01：有阶段字段时 final_answer 是脚本，commentary 只记录。
    #[test]
    fn responses_with_phase() {
        let o = parse_responses(
            &resp(vec![
                msg(Some("commentary"), json!([text_part("先看看目录")])),
                msg(Some("final_answer"), json!([text_part("ls\n")])),
            ]),
            false,
        );
        let s = script(&o).unwrap();
        assert_eq!(s.body, "ls\n");
        assert_eq!(s.phase.as_deref(), Some("final_answer"));
        assert_eq!(o.commentary.as_deref(), Some("先看看目录"));

        let only_commentary = parse_responses(
            &resp(vec![msg(Some("commentary"), json!([text_part("想一想")]))]),
            false,
        );
        assert!(matches!(only_commentary.kind, Kind::Empty));
        assert_eq!(only_commentary.commentary.as_deref(), Some("想一想"));

        let two = parse_responses(
            &resp(vec![
                msg(Some("final_answer"), json!([text_part("a")])),
                msg(Some("final_answer"), json!([text_part("b")])),
            ]),
            false,
        );
        assert!(conflict(&two));
    }

    #[test]
    fn responses_incomplete_refusal_and_stray_calls() {
        let trunc = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []});
        assert!(matches!(
            parse_responses(&trunc, false).kind,
            Kind::Truncated
        ));
        let filt = json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}, "output": []});
        assert!(matches!(parse_responses(&filt, false).kind, Kind::Refused));
        let other =
            json!({"status": "incomplete", "incomplete_details": {"reason": "x"}, "output": []});
        assert!(conflict(&parse_responses(&other, false)));
        let refused = resp(vec![msg(
            None,
            json!([{"type": "refusal", "refusal": "不行"}]),
        )]);
        assert!(matches!(
            parse_responses(&refused, false).kind,
            Kind::Refused
        ));
        let stray = resp(vec![
            json!({"type": "function_call", "call_id": "c", "name": "bash", "arguments": "{}"}),
        ]);
        assert!(conflict(&parse_responses(&stray, false)));
        let builtin = resp(vec![json!({"type": "web_search_call", "id": "w"})]);
        assert!(conflict(&parse_responses(&builtin, true)));
    }

    #[test]
    fn only_a_complete_answer_without_calls_is_a_reply() {
        let answer = "cat hello.txt\n";
        let chat = |reason: &str| {
            json!({"choices": [{
                "message": {"role":"assistant", "content":answer, "tool_calls":[]}, "finish_reason":reason
            }]})
        };
        let text = msg(Some("final_answer"), json!([text_part(answer)]));
        let note = msg(Some("commentary"), json!([text_part("正在查看")]));
        let claude = json!({"content":[{"type":"text","text":answer}],"stop_reason":"end_turn"});
        for out in [
            parse_openai(&chat("stop"), true),
            parse_responses(&resp(vec![note.clone(), text.clone()]), true),
            parse_responses(&resp(vec![msg(None, json!([text_part(answer)]))]), true),
            parse_anthropic(&claude, true),
        ] {
            assert!(matches!(&out.kind, Kind::Reply { text, .. } if text == answer));
            assert_eq!(out.into_plain_text().as_deref(), Some(answer));
        }
        assert!(matches!(
            parse_responses(&resp(vec![note]), true).kind,
            Kind::Empty
        ));
        assert!(conflict(&parse_responses(
            &resp(vec![text.clone(), text]),
            true
        )));
        for reason in ["length", "content_filter", "tool_calls", "unknown"] {
            assert!(
                parse_openai(&chat(reason), true)
                    .into_plain_text()
                    .is_none()
            );
        }
        for (field, value) in [
            ("function_call", json!({"name":"bash"})),
            ("tool_calls", json!({"not":"an array"})),
            (
                "tool_calls",
                json!([{"type":"custom","id":"id","function":{"name":"bash","arguments":"{}"}}]),
            ),
            ("role", json!("tool")),
            ("refusal", json!("declined")),
        ] {
            let mut v = chat("stop");
            v["choices"][0]["message"][field] = value;
            assert!(parse_openai(&v, true).into_plain_text().is_none());
        }
        let mut invalid = claude;
        invalid["stop_reason"] = json!("tool_use");
        assert!(conflict(&parse_anthropic(&invalid, true)));
    }

    /// 01：工具模式下恰好一次 bash 调用才执行；伴随调用的文本只记录。三种接口一致。
    #[test]
    fn tool_calls_in_all_three_shapes() {
        let args = r#"{"script":"echo hi\n"}"#;
        let oa = |calls: Value, content: Value| {
            parse_openai(
                &json!({"choices": [{"message": {"content": content, "tool_calls": calls}, "finish_reason": "tool_calls"}]}),
                true,
            )
        };
        let call = |id: &str, name: &str, a: &str| json!({"id": id, "type": "function", "function": {"name": name, "arguments": a}});
        let o = oa(json!([call("c1", "bash", args)]), json!("我来看看"));
        let s = script(&o).unwrap();
        assert_eq!(
            (s.body.as_str(), s.call.as_deref()),
            ("echo hi\n", Some("c1"))
        );
        assert_eq!(o.text.as_deref(), Some("我来看看"));
        assert!(conflict(&oa(json!(null), json!("没有对应调用"))));
        assert!(conflict(&oa(
            json!([call("a", "bash", args), call("b", "bash", args)]),
            json!(null)
        )));
        assert!(conflict(&oa(json!([call("a", "sh", args)]), json!(null))));
        assert!(conflict(&oa(
            json!([call("a", "bash", "not json")]),
            json!(null)
        )));
        assert!(conflict(&oa(
            json!([call("a", "bash", r#"{"script":"x","cwd":"/"}"#)]),
            json!(null)
        )));
        assert!(conflict(&oa(
            json!([call("a", "bash", r#"{"script":1}"#)]),
            json!(null)
        )));
        // 未开启工具却收到了调用，不能把附带文字当脚本。
        let plain = parse_openai(
            &json!({"choices": [{"finish_reason":"stop", "message": {"content": "ls", "tool_calls": [call("a", "bash", args)]}}]}),
            false,
        );
        assert!(conflict(&plain));

        let an = parse_anthropic(
            &json!({"content": [
                {"type": "text", "text": "先列目录"},
                {"type": "tool_use", "id": "tu1", "name": "bash", "input": {"script": "ls\n"}}
            ], "stop_reason": "tool_use"}),
            true,
        );
        let s = script(&an).unwrap();
        assert_eq!((s.body.as_str(), s.call.as_deref()), ("ls\n", Some("tu1")));
        assert_eq!(an.text.as_deref(), Some("先列目录"));
        let two = parse_anthropic(
            &json!({"content": [
                {"type": "tool_use", "id": "a", "name": "bash", "input": {"script": "a"}},
                {"type": "tool_use", "id": "b", "name": "bash", "input": {"script": "b"}}
            ], "stop_reason": "tool_use"}),
            true,
        );
        assert!(conflict(&two));

        let rs = parse_responses(
            &resp(vec![
                msg(Some("commentary"), json!([text_part("说明")])),
                json!({"type": "function_call", "id": "fc_1", "call_id": "call_9", "name": "bash", "arguments": args}),
            ]),
            true,
        );
        let s = script(&rs).unwrap();
        assert_eq!(
            (s.body.as_str(), s.call.as_deref(), s.phase.as_deref()),
            ("echo hi\n", Some("call_9"), None)
        );
        assert_eq!(rs.commentary.as_deref(), Some("说明"));
        assert_eq!(rs.text, None);
        assert!(matches!(
            parse_responses(&resp(vec![]), true).kind,
            Kind::Empty
        ));
    }

    fn replay_request(tool: bool) -> ChatRequest {
        ChatRequest {
            system: "sys".into(),
            messages: vec![
                Message::user("$ "),
                Message {
                    call: Some("c1".into()),
                    ..Message::assistant("ls\n")
                },
                Message {
                    call: Some("c1".into()),
                    ..Message::user("a b\n$ ")
                },
                Message {
                    phase: Some("final_answer".into()),
                    ..Message::assistant("pwd\n")
                },
                Message::user("/\n$ "),
            ],
            max_tokens: 100,
            bash_tool: tool,
        }
    }

    /// 带调用 ID 的脚本在开启工具时重放为工具调用，关闭时重放为普通文本。
    #[test]
    fn replays_tool_calls_and_phases() {
        let b = openai_body("m", &replay_request(true));
        let m = &b["messages"];
        assert_eq!(m[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(
            m[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"script":"ls\n"}"#
        );
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["tool_call_id"], "c1");
        assert_eq!(m[3]["content"], "a b\n$ ");
        assert_eq!(m[4], json!({"role": "assistant", "content": "pwd\n"}));
        assert_eq!(b["parallel_tool_calls"], false);
        assert_eq!(b["tools"][0]["function"]["name"], "bash");

        let b = openai_body("m", &replay_request(false));
        assert_eq!(
            b["messages"][2],
            json!({"role": "assistant", "content": "ls\n"})
        );
        assert_eq!(
            b["messages"][3],
            json!({"role": "user", "content": "a b\n$ "})
        );
        assert!(b.get("tools").is_none());

        let b = anthropic_body("m", &replay_request(true));
        let m = &b["messages"];
        assert_eq!(
            m[1]["content"][0],
            json!({"type": "tool_use", "id": "c1", "name": "bash", "input": {"script": "ls\n"}})
        );
        assert_eq!(m[2]["content"][0]["type"], "tool_result");
        assert_eq!(m[2]["content"][0]["tool_use_id"], "c1");
        assert_eq!(b["tool_choice"]["disable_parallel_tool_use"], true);
        // 系统提示词和对话末尾各一个缓存标记，其他消息不带。
        let mark = json!({"type": "ephemeral"});
        assert_eq!(b["system"][0]["cache_control"], mark);
        let last = m.as_array().unwrap().last().unwrap();
        let blocks = last["content"].as_array().unwrap();
        assert_eq!(blocks.last().unwrap()["cache_control"], mark);
        assert_eq!(b.to_string().matches("cache_control").count(), 2);

        let b = responses_body("m", &replay_request(true));
        let i = &b["input"];
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["store"], false);
        assert_eq!(b["max_output_tokens"], 100);
        assert_eq!(
            i[0]["content"][0],
            json!({"type": "input_text", "text": "$ "})
        );
        assert_eq!(
            i[1],
            json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": r#"{"script":"ls\n"}"#})
        );
        assert_eq!(
            i[2],
            json!({"type": "function_call_output", "call_id": "c1", "output": "a b\n$ "})
        );
        assert_eq!(i[3]["phase"], "final_answer");
        assert_eq!(
            i[3]["content"][0],
            json!({"type": "output_text", "text": "pwd\n"})
        );
        assert_eq!(b["tools"][0]["name"], "bash");

        let b = responses_body("m", &replay_request(false));
        assert_eq!(b["input"][1]["type"], "message");
        assert!(b["input"][1].get("phase").is_none());
        assert_eq!(b["input"][2]["role"], "user");
    }
}
