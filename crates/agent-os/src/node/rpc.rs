//! Main 打开的流上的请求和答复（18、19 第 3 批）。见 docs/implementation/nodes.md 的“Main 打开的流”。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::memory::WireError as MemWire;
use crate::store::RuntimeSettings;
use crate::supervisor::DriverError;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Req {
    Launch {
        instance: String,
        epoch: i64,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
        workspace_id: String,
        runtime: RuntimeSettings,
        reset_system: bool,
        address: Option<String>,
    },
    State {
        #[serde(rename = "runsc_id")]
        runtime_id: String,
    },
    Kill {
        #[serde(rename = "runsc_id")]
        runtime_id: String,
        force: bool,
    },
    Destroy {
        instance: String,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
    },
    Stats {
        #[serde(rename = "runsc_id")]
        runtime_id: String,
    },
    Adopt {
        instance: String,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
    },
    Bridge {
        instance: String,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
    },
    Exec {
        instance: String,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
        #[serde(flatten)]
        purpose: Purpose,
    },
    Workspace {
        instance: String,
        workspace_id: String,
        #[serde(flatten)]
        action: WsAction,
    },
    /// 节点打开的流：把截获的连接交给 Main 对接（20，第 5 批）。
    Dial {
        instance: String,
        epoch: i64,
        address: std::net::Ipv4Addr,
        port: u16,
    },
    /// 硬件流（24）：A 导出，答复设备信息后转为 USB/IP 数据流。
    HwExport {
        hardware: String,
        key: String,
        instance: String,
        epoch: i64,
        /// 硬件名称（模拟设备的产品名）和启用参数（GPIO 的方向等）。
        name: String,
        params: Value,
        /// 实例在其他节点上。
        remote: bool,
        /// USB/IP 来源（第 5 批）：节点连接来源导入，代替本机的设备。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<crate::hardware::source::Registered>,
    },
    /// 探测 USB/IP 来源（第 5 批）。
    UsbipProbe {
        #[serde(flatten)]
        source: crate::hardware::source::Source,
    },
    /// 硬件流：B 挂入，答复后转为 USB/IP 数据流。
    HwAttach {
        instance: String,
        epoch: i64,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
        name: String,
        device: crate::hardware::host::DeviceInfo,
    },
    /// 硬件流：硬件和实例在同一节点，流关闭即断开。
    HwLocal {
        instance: String,
        epoch: i64,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
        name: String,
        key: String,
        params: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<crate::hardware::source::Registered>,
    },
    /// 断开本机的硬件流：离线时收回的授权在节点重连后生效；GPIO 输出立即置为安全值（24）。
    HwStop { key: String },
    /// 弹出挂进容器的 U 盘（24 第 4 批）。
    HwEject {
        instance: String,
        epoch: i64,
        #[serde(rename = "runsc_id")]
        runtime_id: String,
        name: String,
    },
    /// 硬件的连接状态和 GPIO 最近的写操作（24 第 3 批）。
    HwActivity { key: String },
    /// 启用硬件前在节点上重新识别并检查（24）。添加 GPIO 引脚和 I²C 地址时 `key` 为空，
    /// 带 `controller` 和 `line` 或 `address`。
    HardwareCheck {
        #[serde(default)]
        key: String,
        kind: crate::hardware::Kind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        controller: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        address: Option<u32>,
    },
    /// 机器此刻的处理器、内存、磁盘和负载（17）。
    Machine {},
    /// Main 打开的流：连接本机实例的端口（第 5 批）。
    Connect {
        instance: String,
        epoch: i64,
        address: std::net::Ipv4Addr,
        port: u16,
    },
}

impl Req {
    pub fn op(&self) -> &'static str {
        match self {
            Req::Launch { .. } => "launch",
            Req::State { .. } => "state",
            Req::Kill { .. } => "kill",
            Req::Destroy { .. } => "destroy",
            Req::Stats { .. } => "stats",
            Req::Adopt { .. } => "adopt",
            Req::Bridge { .. } => "bridge",
            Req::Exec { .. } => "exec",
            Req::Workspace { .. } => "workspace",
            Req::Dial { .. } => "dial",
            Req::Connect { .. } => "connect",
            Req::HardwareCheck { .. } => "hardware_check",
            Req::HwExport { .. } => "hw_export",
            Req::HwAttach { .. } => "hw_attach",
            Req::HwLocal { .. } => "hw_local",
            Req::HwStop { .. } => "hw_stop",
            Req::HwActivity { .. } => "hw_activity",
            Req::HwEject { .. } => "hw_eject",
            Req::UsbipProbe { .. } => "usbip_probe",
            Req::Machine {} => "machine",
        }
    }
}

/// `exec` 的用途。命令行由节点组装（自定：只有 Codex 执行流需要）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "purpose", rename_all = "snake_case")]
pub enum Purpose {
    CodexVersion { exec_server: String },
    CodexExec { exec_server: String, tag: String },
    CodexReap { tag: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WsAction {
    Create,
    List,
    Read {
        file: String,
    },
    Write {
        file: String,
        content: String,
        /// 为空时要求文件不存在。
        if_match: Option<String>,
    },
    Delete {
        file: String,
        version: String,
    },
    Snapshot {
        auto_memory: bool,
    },
    /// 即时消息附件的一块（22）。`data` 为 Base64，每块最多 4 MiB 原始字节。
    InboxPut {
        message_id: String,
        name: String,
        offset: u64,
        data: String,
        last: bool,
    },
    /// 工作区用量（16）。只读，不占用记忆写入锁和备份锁。
    Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ErrorBody {
    Failed { message: String },
    Unavailable { message: String },
    Invalid { message: String },
    Memory { error: MemWire },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Ok(Value),
    Error(ErrorBody),
}

impl Reply {
    pub fn invalid(m: impl Into<String>) -> Self {
        Reply::Error(ErrorBody::Invalid {
            message: format!("invalid_request：{}", m.into()),
        })
    }

    pub fn driver(e: DriverError) -> Self {
        Reply::Error(match e {
            DriverError::Unavailable(m) => ErrorBody::Unavailable { message: m },
            other => ErrorBody::Failed {
                message: other.to_string(),
            },
        })
    }
}

impl ErrorBody {
    pub fn into_driver(self) -> DriverError {
        match self {
            ErrorBody::Unavailable { message } => DriverError::Unavailable(message),
            ErrorBody::Failed { message } | ErrorBody::Invalid { message } => {
                DriverError::Failed(message)
            }
            ErrorBody::Memory { error } => DriverError::Failed(format!("{error:?}")),
        }
    }
}

/// 一帧 JSON：4 字节大端长度加内容，不超过 1 MiB。
pub async fn write_json<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    v: &T,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    if body.len() > super::wire::MAX_FRAME {
        return Err(std::io::Error::other("消息超过 1 MiB"));
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await?;
    w.flush().await
}

pub async fn read_json<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    r: &mut R,
) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let n = u32::from_be_bytes(len) as usize;
    if n > super::wire::MAX_FRAME {
        return Err(std::io::Error::other("消息超过 1 MiB"));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// 实例 ID：`inst-` 加 12 位（与 `util::random_id` 相同的字母表）。
pub fn valid_id(prefix: &str, s: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|b| {
        b.len() == 12
            && b.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    })
}

/// 校验 `aos-<instance>-e<epoch>`，返回代次。
pub fn runtime_epoch(instance: &str, runtime_id: &str) -> Option<i64> {
    let rest = runtime_id.strip_prefix("aos-")?.strip_prefix(instance)?;
    let e = rest.strip_prefix("-e")?;
    if e.is_empty() || !e.bytes().all(|b| b.is_ascii_digit()) || e.starts_with('0') {
        return None;
    }
    e.parse().ok()
}

/// 把 Codex 的命令行还原成用途；不是这三种形状时为空（远端不运行任意命令）。
pub fn purpose_of(argv: &[String]) -> Option<Purpose> {
    let a: Vec<&str> = argv.iter().map(String::as_str).collect();
    let var = crate::backend::codex::relay::TAG_VAR;
    match a.as_slice() {
        [exe, "--version"] => Some(Purpose::CodexVersion {
            exec_server: exe.to_string(),
        }),
        ["env", t, exe, "--listen", "stdio"]
        | ["env", t, exe, "exec-server", "--listen", "stdio"]
            if argv[2..] == crate::backend::codex::relay::exec_argv(exe) =>
        {
            let tag = t.strip_prefix(var)?.strip_prefix('=')?;
            Some(Purpose::CodexExec {
                exec_server: exe.to_string(),
                tag: tag.to_string(),
            })
        }
        ["sh", "-c", script] => {
            let tag = script
                .lines()
                .next()?
                .strip_prefix(&format!("t='{var}="))?
                .strip_suffix('\'')?;
            (crate::backend::codex::relay::reap_script(tag) == *script).then(|| {
                Purpose::CodexReap {
                    tag: tag.to_string(),
                }
            })
        }
        _ => None,
    }
}

fn valid_tag(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_exe(p: &str) -> bool {
    p.starts_with('/')
        && p.len() <= 256
        && !p.contains("/../")
        && !p.ends_with("/..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
}

impl Purpose {
    /// 校验并组装实例内的命令行。
    pub fn argv(&self) -> Result<Vec<String>, String> {
        use crate::backend::codex::relay;
        match self {
            Purpose::CodexVersion { exec_server } if valid_exe(exec_server) => {
                Ok(vec![exec_server.clone(), "--version".into()])
            }
            Purpose::CodexExec { exec_server, tag } if valid_exe(exec_server) && valid_tag(tag) => {
                Ok(relay::tagged(tag, &relay::exec_argv(exec_server)))
            }
            Purpose::CodexReap { tag } if valid_tag(tag) => {
                Ok(vec!["sh".into(), "-c".into(), relay::reap_script(tag)])
            }
            _ => Err("执行参数无效".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purposes_round_trip() {
        use crate::backend::codex::relay;
        let exe = "/opt/agent-os/bin/codex".to_string();
        let direct = "/opt/agent-os/bin/codex-exec-server".to_string();
        assert!(
            purpose_of(&relay::tagged(
                "tag",
                &[exe.clone(), "--listen".into(), "stdio".into()]
            ))
            .is_none()
        );
        assert!(
            purpose_of(&relay::tagged(
                "tag",
                &[
                    direct.clone(),
                    "exec-server".into(),
                    "--listen".into(),
                    "stdio".into()
                ]
            ))
            .is_none()
        );
        for argv in [
            vec![direct.clone(), "--version".into()],
            relay::tagged("tag", &[direct, "--listen".into(), "stdio".into()]),
            vec![exe.clone(), "--version".into()],
            relay::tagged(
                "t-1_x",
                &[
                    exe.clone(),
                    "exec-server".into(),
                    "--listen".into(),
                    "stdio".into(),
                ],
            ),
            vec!["sh".into(), "-c".into(), relay::reap_script("t-1_x")],
        ] {
            let p = purpose_of(&argv).expect("purpose");
            assert_eq!(p.argv().unwrap(), argv);
        }
        assert!(purpose_of(&["bash".into(), "-c".into(), "id".into()]).is_none());
        assert!(
            Purpose::CodexVersion {
                exec_server: "codex".into()
            }
            .argv()
            .is_err()
        );
        assert!(
            Purpose::CodexExec {
                exec_server: exe,
                tag: "a;b".into()
            }
            .argv()
            .is_err()
        );
    }

    #[test]
    fn ids() {
        assert!(valid_id("inst-", "inst-abcdefgh2345"));
        assert!(!valid_id("inst-", "inst-../etc/pass"));
        assert_eq!(
            runtime_epoch("inst-abcdefgh2345", "aos-inst-abcdefgh2345-e7"),
            Some(7)
        );
        assert_eq!(
            runtime_epoch("inst-abcdefgh2345", "aos-inst-other-e7"),
            None
        );
        assert_eq!(
            runtime_epoch("inst-abcdefgh2345", "aos-inst-abcdefgh2345-e07"),
            None
        );
    }
}
