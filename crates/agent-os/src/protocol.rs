//! 宿主与实例内 daemon 之间的帧协议（03），以及 CLI 与 daemon 之间的请求。
//! 见 `docs/implementation/runtime.md` 的“帧协议”。
//!
//! 帧：`u32 总长度 | u32 头长度 | 头（JSON） | 负载（原始字节）`，大端。

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 本实现支持的协议版本范围。
pub const VERSION_MIN: u32 = 3;
pub const VERSION_MAX: u32 = 3;
/// 帧总长度上限（不含长度字段本身）。
pub const MAX_FRAME: usize = 1 << 20;
/// 一次查询最多放多少正文，按写成 JSON 后的长度算（自定）。其余的留给下一次查询。
pub const MAX_REPLY: usize = MAX_FRAME / 2;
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

/// daemon 报告的作业状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub job: String,
    pub command: String,
    /// `running` 或 `exited`（顶层 Bash 已退出，作业结束）。
    pub state: String,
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
        runtime_id: String,
        conn: u64,
        min: u32,
        max: u32,
    },
    HelloOk {
        version: u32,
        epoch: i64,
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

    // ---- 作业事件（daemon → 宿主，有序，直到确认） ----
    // `n` 是作业内的事件序号，从 1 递增；`ack` 按它累计确认。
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
        /// 补读后仍有进程持有输出管道。之后的输出只排空，不保存（01）。
        #[serde(default)]
        late: bool,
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
    /// 负载为 stdout。`meta` 供 daemon 合并结果（例如 `job read` 的最后块号）。
    CallResult {
        req: u64,
        code: i32,
        stderr: String,
        meta: Option<serde_json::Value>,
    },

    // ---- CLI 与 daemon 之间 ----
    /// 负载为 stdin。
    Cli {
        args: Vec<String>,
        job: Option<String>,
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
            Msg::Dispatch { .. } | Msg::Output { .. } | Msg::Gap { .. } | Msg::TopExit { .. }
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

    /// 能不能放进一帧。
    pub fn fits(&self) -> bool {
        json_len(&self.msg) + self.payload.len() + 4 <= MAX_FRAME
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

/// 写成 JSON 后的字节数。
pub fn json_len(v: &impl Serialize) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX / 2, |b| b.len())
}

/// 从头取到 `MAX_REPLY` 为止，至少取一个。第二个值是后面还有没有。
pub fn fit<T>(mut items: Vec<T>, len: impl Fn(&T) -> usize) -> (Vec<T>, bool) {
    let mut total = 0;
    let keep = items
        .iter()
        .take_while(|i| {
            total += len(i);
            total <= MAX_REPLY
        })
        .count()
        .max(1);
    let more = items.len() > keep;
    items.truncate(keep);
    (items, more)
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

/// 选择双方共同支持的最高版本：`ours` 是本方范围，`theirs` 是对方在 `hello` 中给出的范围。
pub fn negotiate_between(ours: (u32, u32), theirs: (u32, u32)) -> Option<u32> {
    let lo = theirs.0.max(ours.0);
    let hi = theirs.1.min(ours.1);
    (lo <= hi).then_some(hi)
}

/// 本程序与对方范围的最高共同版本。
pub fn negotiate(min: u32, max: u32) -> Option<u32> {
    negotiate_between((VERSION_MIN, VERSION_MAX), (min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_stay_within_a_frame() {
        let big = "页\n".repeat(MAX_REPLY / 16);
        let (some, more) = fit(vec![&big; 9], json_len);
        assert!(more && some.len() > 1 && some.len() < 9);
        assert!(some.iter().map(json_len).sum::<usize>() <= MAX_REPLY);
        // 一个就超过时也要给，否则永远读不到后面。
        let huge = "x".repeat(MAX_REPLY + 1);
        assert_eq!(fit(vec![&huge; 2], |s| s.len()).0.len(), 1);
        assert!(!fit(vec!["a", "b"], |s| s.len()).1);
        assert!(fit(Vec::<&str>::new(), |s| s.len()).0.is_empty());

        let f = |n: usize| Frame::with(Msg::Ping { n: 1 }, vec![0; n]);
        let head = json_len(&f(0).msg) + 4;
        assert!(f(MAX_FRAME - head).fits() && f(MAX_FRAME - head).encode().is_ok());
        assert!(!f(MAX_FRAME - head + 1).fits() && f(MAX_FRAME - head + 1).encode().is_err());
    }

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
        assert_eq!(negotiate(1, 5), Some(3));
        assert_eq!(negotiate(1, 2), None);
        // 相隔多个发行版（A23）：宿主 3–7、老 daemon 3–3 时用 3；
        // 宿主 5–7 与 daemon 3–6 用 6；宿主 5–7 与 daemon 3–4 没有交集。
        assert_eq!(negotiate_between((3, 3), (3, 7)), Some(3));
        assert_eq!(negotiate_between((3, 6), (5, 7)), Some(6));
        assert_eq!(negotiate_between((5, 7), (3, 6)), Some(6));
        assert_eq!(negotiate_between((3, 4), (5, 7)), None);
        assert_eq!(negotiate_between((7, 9), (5, 7)), Some(7));
        assert_eq!(negotiate_between((2, 1), (1, 9)), None, "范围无效");
    }
}
