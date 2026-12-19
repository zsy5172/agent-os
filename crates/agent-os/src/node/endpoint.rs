//! Main 地址：解析、校验、摘要和拨号（19）。拨号只负责取得双向字节流，上层会话另做节点 TLS。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// 列表最多几项，每项最长多少字符（自定）。
pub const MAX_ENDPOINTS: usize = 16;
pub const MAX_LEN: usize = 256;
/// 节点连接的 `TCP_NOTSENT_LOWAT`（自定）。
pub const NOTSENT_LOWAT: u32 = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Direct {
        host: String,
        port: u16,
    },
    Wss {
        host: String,
        port: u16,
        path: String,
    },
}

impl Endpoint {
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.is_empty() || s.len() > MAX_LEN {
            return Err(format!("地址长度须为 1 到 {MAX_LEN} 个字符"));
        }
        if !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(format!("{s}：只能包含可见 ASCII 字符"));
        }
        if let Some(rest) = s.strip_prefix("wss://") {
            let (auth, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, "/"),
            };
            if path.contains(['?', '#']) || auth.contains('@') {
                return Err(format!("{s}：不能带查询、片段或用户信息"));
            }
            let (host, port) = split_host(auth, Some(443)).map_err(|e| format!("{s}：{e}"))?;
            return Ok(Endpoint::Wss {
                host,
                port,
                path: path.to_string(),
            });
        }
        if s.contains("://") {
            return Err(format!("{s}：只支持 host:port 或 wss:// 地址"));
        }
        let (host, port) = split_host(s, None).map_err(|e| format!("{s}：{e}"))?;
        Ok(Endpoint::Direct { host, port })
    }

    fn authority(host: &str, port: u16) -> String {
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    }

    pub fn url(&self) -> String {
        match self {
            Endpoint::Direct { host, port } => Self::authority(host, *port),
            Endpoint::Wss { host, port, path } => {
                format!("wss://{}{path}", Self::authority(host, *port))
            }
        }
    }
}

fn split_host(auth: &str, default: Option<u16>) -> Result<(String, u16), String> {
    let (host, port) = if let Some(rest) = auth.strip_prefix('[') {
        let (h, after) = rest.split_once(']').ok_or("IPv6 地址缺少 ]")?;
        if h.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("IPv6 地址无效".into());
        }
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err("端口无效".into()),
        };
        (h.to_string(), port)
    } else {
        match auth.rsplit_once(':') {
            Some((h, _)) if h.contains(':') => return Err("IPv6 地址要写在 [] 里".into()),
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (auth.to_string(), None),
        }
    };
    if host.is_empty() {
        return Err("缺少主机".into());
    }
    if !host.contains(':') && host.parse::<IpAddr>().is_err() && !valid_dns(&host) {
        return Err("主机名无效".into());
    }
    let port = match (port, default) {
        (Some(p), _) => p.parse::<u16>().ok().filter(|p| *p > 0).ok_or("端口无效")?,
        (None, Some(d)) => d,
        (None, None) => return Err("需要端口".into()),
    };
    Ok((host, port))
}

fn valid_dns(h: &str) -> bool {
    h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// 校验整个列表：1 到 16 项，各自合法且不重复。
pub fn validate(list: &[String]) -> Result<(), String> {
    if list.is_empty() {
        return Err("至少需要一个地址".into());
    }
    if list.len() > MAX_ENDPOINTS {
        return Err(format!("最多 {MAX_ENDPOINTS} 个地址"));
    }
    for (i, s) in list.iter().enumerate() {
        Endpoint::parse(s)?;
        if list[..i].contains(s) {
            return Err(format!("{s} 重复"));
        }
    }
    Ok(())
}

/// 列表摘要：紧凑 JSON 的 SHA-256 十六进制。
pub fn digest(list: &[String]) -> String {
    let json = serde_json::to_vec(list).unwrap_or_default();
    hex::encode(Sha256::digest(json))
}

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type BoxIo = Box<dyn Io>;

/// 外层 WSS 的信任根：webpki 根证书加系统证书包（存在时）。
pub fn system_roots() -> rustls::RootCertStore {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for p in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
    ] {
        if let Ok(iter) = CertificateDer::pem_file_iter(p) {
            for c in iter.flatten() {
                let _ = roots.add(c);
            }
            break;
        }
    }
    roots
}

pub fn tune(s: &TcpStream) {
    let _ = s.set_nodelay(true);
    let _ = socket2::SockRef::from(s).set_tcp_notsent_lowat(NOTSENT_LOWAT);
}

/// 取得到这个地址的双向字节流。`timeout` 限制 TCP 连接和 WSS 升级。
pub async fn dial(
    ep: &Endpoint,
    roots: &Arc<rustls::RootCertStore>,
    timeout: Duration,
) -> std::io::Result<BoxIo> {
    let fut = async {
        match ep {
            Endpoint::Direct { host, port } => {
                let s = TcpStream::connect((host.as_str(), *port)).await?;
                tune(&s);
                Ok(Box::new(s) as BoxIo)
            }
            Endpoint::Wss { host, port, .. } => {
                let s = TcpStream::connect((host.as_str(), *port)).await?;
                let _ = s.set_nodelay(true);
                let mut cfg = rustls::ClientConfig::builder_with_provider(crate::tls::provider())
                    .with_safe_default_protocol_versions()
                    .map_err(std::io::Error::other)?
                    .with_root_certificates(roots.clone())
                    .with_no_client_auth();
                cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
                let name = rustls::pki_types::ServerName::try_from(host.clone())
                    .map_err(std::io::Error::other)?;
                let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
                    .connect(name, s)
                    .await?;
                let mut wcfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
                wcfg.max_message_size = Some(super::ws::MAX_MESSAGE);
                wcfg.max_frame_size = Some(super::ws::MAX_MESSAGE);
                let (ws, _) =
                    tokio_tungstenite::client_async_with_config(ep.url(), tls, Some(wcfg))
                        .await
                        .map_err(std::io::Error::other)?;
                Ok(
                    Box::new(super::ws::WsIo::<_, tokio_tungstenite::tungstenite::Message>::new(ws))
                        as BoxIo,
                )
            }
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "连接超时"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        assert_eq!(
            Endpoint::parse("192.168.1.10:7700").unwrap(),
            Endpoint::Direct {
                host: "192.168.1.10".into(),
                port: 7700
            }
        );
        assert_eq!(
            Endpoint::parse("[::1]:7700").unwrap().url(),
            "[::1]:7700".to_string()
        );
        assert_eq!(
            Endpoint::parse("wss://os.example.com/node/v1/connect").unwrap(),
            Endpoint::Wss {
                host: "os.example.com".into(),
                port: 443,
                path: "/node/v1/connect".into()
            }
        );
        for bad in [
            "",
            "host",
            "host:0",
            "host:x",
            "::1:7700",
            "https://a.b/c",
            "wss://a.b/c?x=1",
            "wss://u@a.b/",
            "bad_host:1",
            "a b:1",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "{bad}");
        }
        assert!(validate(&["a:1".into(), "a:1".into()]).is_err());
        assert!(validate(&[]).is_err());
        assert_ne!(digest(&["a:1".into()]), digest(&["a:2".into()]));
    }
}
