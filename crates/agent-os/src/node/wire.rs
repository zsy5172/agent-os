//! 节点会话的帧：4 字节大端长度加 UTF-8 JSON，单条不超过 1 MiB（自定）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME: usize = 1 << 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Msg {
    Join {
        protocol: Vec<u32>,
        invite_id: String,
        token: String,
        version: String,
        arch: String,
        hostname: String,
    },
    Joined {
        node_id: String,
        main_id: String,
    },
    Hello {
        protocol: Vec<u32>,
        node_id: String,
        version: String,
        arch: String,
        boot_id: String,
        endpoints_digest: String,
    },
    Welcome {
        protocol: u32,
        session_id: String,
        node_id: String,
        endpoints: Vec<String>,
        endpoints_digest: String,
        /// 节点已确认的实例网段（20，第 4 批）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subnet: Option<String>,
    },
    /// Main 提出候选网段，节点检查后答复 `subnet_result`。
    SubnetOffer {
        subnet: String,
    },
    SubnetResult {
        subnet: String,
        ok: bool,
        reason: String,
    },
    /// Main 确认网段。
    Subnet {
        subnet: String,
    },
    /// 受管子网表（20，第 5 批）。
    Subnets {
        revision: String,
        subnets: Vec<crate::relay::Managed>,
    },
    Report {
        version: String,
        arch: String,
        boot_id: String,
        base_systems: Vec<String>,
        checks: Vec<Check>,
        instances: Vec<Value>,
        /// 跨节点转发的状态（第 5 批）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay: Option<Value>,
        /// 识别到的硬件（24）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hardware: Option<Value>,
        /// 实例工具支持的宿主与 daemon 协议范围。协议 2 起。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_protocol: Option<(u32, u32)>,
    },
    Heartbeat {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoints_digest: Option<String>,
    },
    Endpoints {
        endpoints: Vec<String>,
        endpoints_digest: String,
    },
    Leave {},
    Left {},
    Closing {
        code: String,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl Msg {
    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Msg::Error {
            code: code.into(),
            message: message.into(),
        }
    }

    /// 日志里只写类型，不写内容（`join` 含令牌）。
    pub fn kind(&self) -> &'static str {
        match self {
            Msg::Join { .. } => "join",
            Msg::Joined { .. } => "joined",
            Msg::Hello { .. } => "hello",
            Msg::Welcome { .. } => "welcome",
            Msg::Report { .. } => "report",
            Msg::Heartbeat { .. } => "heartbeat",
            Msg::Endpoints { .. } => "endpoints",
            Msg::SubnetOffer { .. } => "subnet_offer",
            Msg::SubnetResult { .. } => "subnet_result",
            Msg::Subnet { .. } => "subnet",
            Msg::Subnets { .. } => "subnets",
            Msg::Leave {} => "leave",
            Msg::Left {} => "left",
            Msg::Closing { .. } => "closing",
            Msg::Error { .. } => "error",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("连接已关闭")]
    Closed,
    #[error("消息超过 1 MiB")]
    TooLarge,
    #[error("消息无效：{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub async fn write<W: AsyncWrite + Unpin>(w: &mut W, msg: &Msg) -> Result<(), WireError> {
    let body = serde_json::to_vec(msg).map_err(|e| WireError::Invalid(e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(WireError::TooLarge);
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg, WireError> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(WireError::Closed),
        Err(e) => return Err(e.into()),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(WireError::TooLarge);
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            WireError::Closed
        } else {
            e.into()
        }
    })?;
    serde_json::from_slice(&body).map_err(|e| WireError::Invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v0.3.0 的程序遇到不认识的字段会断开：协议 1 的消息必须保持这个样子。
    #[test]
    fn protocol_1_messages_are_fixed() {
        let report = Msg::Report {
            version: "0.3.0".into(),
            arch: "arm64".into(),
            boot_id: "b".into(),
            base_systems: vec!["debian-13".into()],
            checks: vec![],
            instances: vec![],
            relay: None,
            hardware: None,
            daemon_protocol: None,
        };
        let welcome = Msg::Welcome {
            protocol: 1,
            session_id: "ses-1".into(),
            node_id: "node-1".into(),
            endpoints: vec![],
            endpoints_digest: "d".into(),
            subnet: None,
        };
        let hello = Msg::Hello {
            protocol: vec![1],
            node_id: "node-1".into(),
            version: "0.3.0".into(),
            arch: "arm64".into(),
            boot_id: "b".into(),
            endpoints_digest: "d".into(),
        };
        for (msg, text) in [
            (
                report,
                r#"{"type":"report","version":"0.3.0","arch":"arm64","boot_id":"b","base_systems":["debian-13"],"checks":[],"instances":[]}"#,
            ),
            (
                welcome,
                r#"{"type":"welcome","protocol":1,"session_id":"ses-1","node_id":"node-1","endpoints":[],"endpoints_digest":"d"}"#,
            ),
            (
                hello,
                r#"{"type":"hello","protocol":[1],"node_id":"node-1","version":"0.3.0","arch":"arm64","boot_id":"b","endpoints_digest":"d"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&msg).unwrap(), text);
            assert_eq!(serde_json::from_str::<Msg>(text).unwrap(), msg);
        }
    }

    #[tokio::test]
    async fn round_trip_and_limits() {
        let (mut a, mut b) = tokio::io::duplex(1 << 21);
        let m = Msg::Heartbeat {
            endpoints_digest: Some("x".into()),
        };
        write(&mut a, &m).await.unwrap();
        assert_eq!(read(&mut b).await.unwrap(), m);
        a.write_all(&((MAX_FRAME as u32) + 1).to_be_bytes())
            .await
            .unwrap();
        assert!(matches!(read(&mut b).await, Err(WireError::TooLarge)));
        let (mut a, mut b) = tokio::io::duplex(1024);
        a.write_all(&3u32.to_be_bytes()).await.unwrap();
        a.write_all(b"{}x").await.unwrap();
        assert!(matches!(read(&mut b).await, Err(WireError::Invalid(_))));
        drop(a);
        assert!(matches!(read(&mut b).await, Err(WireError::Closed)));
    }
}
