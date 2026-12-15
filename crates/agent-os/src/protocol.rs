//! 宿主与实例内 init 之间的帧协议（03），以及 CLI 与 init 之间的请求。
//! 见 `docs/implementation/runtime.md` 的“帧协议”。
//!
//! 帧：`u32 总长度 | u32 头长度 | 头（JSON） | 负载（原始字节）`，大端。

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 本实现支持的协议版本范围。
pub const VERSION_MIN: u32 = 1;
pub const VERSION_MAX: u32 = 1;
/// 帧总长度上限（不含长度字段本身）。
pub const MAX_FRAME: usize = 1 << 20;
/// 输出块的最大字节数。
pub const CHUNK: usize = 64 * 1024;

/// CLI 退出码：需要宿主的命令在未连接时“暂时不可用”。
pub const EXIT_UNAVAILABLE: i32 = 75;
/// CLI 退出码：请求已发出但没有收到结果。
pub const EXIT_UNKNOWN: i32 = 76;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn as_str(self) -> &'static str {
        match self {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        }
    }
}

/// 启动脚本的状态，握手时带回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BootState {
    None,
    Skipped,
    Running {
        job: String,
    },
    Exited {
        job: String,
        exit: Option<i32>,
        signal: Option<String>,
    },
}

/// init 报告的作业状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub job: String,
    pub kind: String,
    pub command: String,
    /// `running`、`backoff`、`exited`（顶层已退出、输出可能仍在继续）、`done`。
    pub state: String,
    pub run: u32,
    pub exit: Option<i32>,
    pub signal: Option<String>,
    pub next_block: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Msg {
    // ---- 握手 ----
    Hello {
        instance: String,
        epoch: i64,
        runsc_id: String,
        conn: u64,
        min: u32,
        max: u32,
    },
    HelloOk {
        version: u32,
        epoch: i64,
        boot: BootState,
    },
    HelloErr {
        reason: String,
        min: u32,
        max: u32,
    },

    // ---- 宿主派发 ----
    /// 负载为脚本原文。
    Dispatch {
        req: u64,
        job: String,
        epoch: i64,
        decision: i64,
    },
    /// `error` 为 `conflict`（同一作业 ID 已有不同的脚本）、`epoch`（代次不符）
    /// 或 `busy`（未确认的终态过多）时没有接收。
    Dispatched {
        req: u64,
        job: String,
        error: Option<String>,
        info: Option<JobInfo>,
    },
    Cancel {
        req: u64,
        job: String,
    },
    Query {
        req: u64,
        job: String,
    },
    JobState {
        req: u64,
        info: Option<JobInfo>,
    },

    // ---- 作业事件（init → 宿主，有序，直到确认） ----
    // `n` 是作业内的事件序号，从 1 递增；`ack` 按它累计确认。
    JobStarted {
        job: String,
        n: u64,
        kind: String,
        command: String,
        restart: bool,
    },
    /// 负载为输出数据。
    Output {
        job: String,
        n: u64,
        block: u64,
        stream: Stream,
    },
    Gap {
        job: String,
        n: u64,
        from: u64,
        to: u64,
    },
    TopExit {
        job: String,
        n: u64,
        exit: Option<i32>,
        signal: Option<String>,
        cursor: u64,
        /// 脚本未通过 `bash -n`，没有执行。
        syntax: bool,
    },
    RunExit {
        job: String,
        n: u64,
        run: u32,
        exit: Option<i32>,
        signal: Option<String>,
    },
    JobEnd {
        job: String,
        n: u64,
        final_block: u64,
    },
    /// 宿主已在一个事务中提交该作业序号不大于 `n` 的事件。
    Ack {
        job: String,
        n: u64,
    },

    // ---- 实例内 CLI 经宿主处理 ----
    /// 负载为 CLI 的 stdin。
    Call {
        req: u64,
        job: Option<String>,
        args: Vec<String>,
    },
    /// 负载为 stdout。`meta` 供 init 合并结果（例如 `job read` 的最后块号）。
    CallResult {
        req: u64,
        code: i32,
        stderr: String,
        meta: Option<serde_json::Value>,
    },

    // ---- CLI 与 init 之间 ----
    /// 负载为 stdin。
    Cli {
        args: Vec<String>,
        job: Option<String>,
        cwd: Option<String>,
    },
    /// 负载为 stdout。
    CliOut {
        code: i32,
        stderr: String,
    },

    Ping {
        n: u64,
    },
    Pong {
        n: u64,
    },
    Error {
        message: String,
    },
}

impl Msg {
    /// 控制帧优先发送；作业事件按序走数据队列。
    pub fn is_control(&self) -> bool {
        !matches!(
            self,
            Msg::Dispatch { .. }
                | Msg::JobStarted { .. }
                | Msg::Output { .. }
                | Msg::Gap { .. }
                | Msg::TopExit { .. }
                | Msg::RunExit { .. }
                | Msg::JobEnd { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub msg: Msg,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(msg: Msg) -> Self {
        Self {
            msg,
            payload: Vec::new(),
        }
    }

    pub fn with(msg: Msg, payload: Vec<u8>) -> Self {
        Self { msg, payload }
    }

    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        let head = serde_json::to_vec(&self.msg)?;
        let total = 4 + head.len() + self.payload.len();
        if total > MAX_FRAME {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "frame too large",
            ));
        }
        let mut out = Vec::with_capacity(4 + total);
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(head.len() as u32).to_be_bytes());
        out.extend_from_slice(&head);
        out.extend_from_slice(&self.payload);
        Ok(out)
    }
}

fn invalid(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string())
}

/// 读一帧。在帧边界遇到 EOF 返回 `Ok(None)`；帧中途断开或格式错误返回错误，
/// 已读的残片丢弃（03：脚本未收齐就断开时丢弃残片）。
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut len[got..]).await?;
        if n == 0 {
            if got == 0 {
                return Ok(None);
            }
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got += n;
    }
    let total = u32::from_be_bytes(len) as usize;
    if !(4..=MAX_FRAME).contains(&total) {
        return Err(invalid("bad frame length"));
    }
    let mut buf = vec![0u8; total];
    r.read_exact(&mut buf).await?;
    let head_len = u32::from_be_bytes(buf[..4].try_into().unwrap()) as usize;
    if head_len > total - 4 {
        return Err(invalid("bad header length"));
    }
    let msg: Msg =
        serde_json::from_slice(&buf[4..4 + head_len]).map_err(|_| invalid("bad header"))?;
    let payload = buf[4 + head_len..].to_vec();
    Ok(Some(Frame { msg, payload }))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, f: &Frame) -> std::io::Result<()> {
    let bytes = f.encode()?;
    w.write_all(&bytes).await?;
    w.flush().await
}

/// 选择双方共同支持的最高版本。
pub fn negotiate(min: u32, max: u32) -> Option<u32> {
    let lo = min.max(VERSION_MIN);
    let hi = max.min(VERSION_MAX);
    (lo <= hi).then_some(hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip_and_partial() {
        let f = Frame::with(
            Msg::Dispatch {
                req: 1,
                job: "j1".into(),
                epoch: 2,
                decision: 3,
            },
            b"echo \"hi\"\n\n".to_vec(),
        );
        let bytes = f.encode().unwrap();
        let mut r = &bytes[..];
        assert_eq!(read_frame(&mut r).await.unwrap(), Some(f));
        assert_eq!(read_frame(&mut r).await.unwrap(), None);
        // 中途断开：不能得到残缺的脚本。
        let mut r = &bytes[..bytes.len() - 3];
        assert!(read_frame(&mut r).await.is_err());
        let mut bad = (MAX_FRAME as u32 + 1).to_be_bytes().to_vec();
        bad.extend_from_slice(&[0; 8]);
        let mut r = &bad[..];
        assert!(read_frame(&mut r).await.is_err());
    }

    #[test]
    fn negotiation() {
        assert_eq!(negotiate(1, 5), Some(1));
        assert_eq!(negotiate(2, 5), None);
    }
}
