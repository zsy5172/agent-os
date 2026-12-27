//! 适配器接口（22 的“能力声明”，im-entry.md 的“适配器接口”）。入口层只按能力和错误类别处理，
//! 不写平台分支。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWrite;

/// 窗口外能否直接发到会话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proactive {
    Always,
    /// 该会话里用户发过消息后可以。来信都来自用户消息，所以对绑定的会话等同 `Always`。
    AfterContact,
    Never,
}

/// 原地更新已发出的消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    None,
    /// 编辑，每条最多 `max` 次。
    Edit {
        max: u32,
    },
    /// 流式刷新，首条发出后 `window` 内可以刷新。
    Stream {
        window: Duration,
    },
}

#[derive(Debug, Clone)]
pub struct Capabilities {
    pub group: bool,
    pub reply_window: Option<Duration>,
    pub proactive: Proactive,
    pub update: Update,
    pub max_text_bytes: usize,
    /// 发送接口按请求键去重的有效期和请求键长度上限。
    pub idempotent_send: Option<(Duration, usize)>,
    /// 每会话在滚动的一秒内可发送的请求数。
    pub per_second: Option<u32>,
    /// 每会话的发送上限：每分钟、每小时。适配器自己计数时入口层不再计数。
    pub rate: Option<(u32, u32)>,
    /// 单个附件的平台上限。
    pub max_file_bytes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    P2p,
    Group,
}

impl ChatKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChatKind::P2p => "p2p",
            ChatKind::Group => "group",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachKind {
    Image,
    File,
    Audio,
    Video,
}

impl AttachKind {
    pub fn label(&self) -> &'static str {
        match self {
            AttachKind::Image => "图片",
            AttachKind::File => "文件",
            AttachKind::Audio => "语音",
            AttachKind::Video => "视频",
        }
    }
}

/// 一个附件引用。`resource` 可以持久化，`ephemeral` 是临时下载地址和密钥这类只在内存里的
/// 凭据，不写数据库（im-entry.md“数据表”）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub kind: AttachKind,
    pub file_name: Option<String>,
    pub resource: serde_json::Value,
    #[serde(skip)]
    pub ephemeral: Option<serde_json::Value>,
    /// 不能下载的附件（表情包、合并转发等），只写一行说明。
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "value")]
pub enum Quote {
    /// 被引用的平台消息 ID。
    Platform(String),
    /// 平台只给出被引用的内容。
    Summary(String),
}

#[derive(Debug, Clone)]
pub struct InboundMessage {
    pub chat_key: String,
    pub chat_kind: ChatKind,
    pub sender_id: String,
    pub sender_is_bot: bool,
    pub mentions_bot: bool,
    pub text: String,
    pub quote: Option<Quote>,
    pub attachments: Vec<AttachmentRef>,
    pub platform_msg_id: String,
    /// 回复这条消息要带的平台令牌（企业微信的 `req_id`）。
    pub reply_token: Option<String>,
}

#[derive(Debug, Clone)]
pub enum InboundEvent {
    Message(InboundMessage),
    /// 机器人进群或第一次收到私聊。
    ChatSeen {
        chat_key: String,
        kind: ChatKind,
    },
    /// 机器人被移出群。
    ChatLeft {
        chat_key: String,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SinkError(pub String);

/// 适配器把收到的事件交给入口层。返回 `Ok` 后适配器才向平台确认。
#[async_trait]
pub trait InboundSink: Send + Sync {
    async fn deliver(&self, ev: InboundEvent) -> Result<(), SinkError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMode {
    /// 回复原消息。
    Reply,
    /// 直接发到会话。
    Direct,
    /// 更新已发出的消息（编辑或刷新流式消息）。
    Update,
}

#[derive(Debug, Clone)]
pub struct SendRequest {
    pub outbox_id: i64,
    pub chat_key: String,
    pub chat_kind: ChatKind,
    pub reply_to_msg_id: String,
    pub reply_token: Option<String>,
    pub mode: SendMode,
    pub text: String,
    pub idem_key: Option<String>,
    /// `Update` 时要更新的平台消息 ID。
    pub update_target: Option<String>,
    /// 这是一条进度（流式消息未结束）还是最终消息。
    pub is_progress: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SendOutcome {
    pub platform_msg_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("平台限流")]
    RateLimited { retry_after: Option<Duration> },
    #[error("平台拒绝：{code}")]
    Permanent { code: String },
    #[error("更新次数或时限已用尽")]
    UpdateExhausted,
    #[error("发出后结果不明：{0}")]
    Unknown(String),
    #[error("暂时失败：{0}")]
    Transient(String),
    /// 连接被同一凭据的其他客户端替换，不自动重连。
    #[error("连接被其他客户端替换")]
    Replaced,
    /// 凭据错误，不自动重连。
    #[error("凭据被拒绝：{0}")]
    Auth(String),
}

/// 连接任务向网关报告状态。
pub trait StatusSink: Send + Sync {
    fn set(&self, state: &str, error: Option<String>);
}

#[async_trait]
pub trait Adapter: Send + Sync {
    fn capabilities(&self) -> &Capabilities;
    /// 维持长连接，直到出错或被取消。断线自动重连由网关负责。
    async fn run(
        &self,
        sink: Arc<dyn InboundSink>,
        status: Arc<dyn StatusSink>,
    ) -> Result<(), AdapterError>;
    /// 取回一个附件，写进 `dest`，返回平台在下载时给出的文件名。超过 `limit` 字节时返回
    /// `Permanent { code: "too_large" }`。
    async fn fetch(
        &self,
        platform_msg_id: &str,
        r: &AttachmentRef,
        limit: i64,
        dest: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> Result<Option<String>, AdapterError>;
    async fn send(&self, req: &SendRequest) -> Result<SendOutcome, AdapterError>;
}

/// 按入口设置创建适配器。
pub struct EntryConfig {
    pub name: String,
    pub public_id: String,
    pub secret: String,
}

pub trait AdapterFactory: Send + Sync {
    fn create(&self, cfg: EntryConfig) -> Arc<dyn Adapter>;
}
