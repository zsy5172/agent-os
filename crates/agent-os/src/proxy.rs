//! 连接模型用的 HTTP 代理（runtime.md 的“代理”）。文本模型、语音模型和 Codex 的配置里都能写
//! `http_proxy`：不写时按环境变量，写空字符串时直连。

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, client_async_tls_with_config};

/// 代理对 `CONNECT` 的回应头上限。
const REPLY: usize = 16 * 1024;

/// `http_proxy` 的值，可能带用户名和密码，不出现在日志、接口和报错里。
#[derive(Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub struct HttpProxy(String);

impl std::fmt::Debug for HttpProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "直连"
        } else {
            "<代理>"
        })
    }
}

impl HttpProxy {
    pub fn direct() -> Self {
        Self(String::new())
    }

    /// 地址写错时在加载配置时报告，不带出原值。
    pub fn check(&self, at: &str) -> Result<()> {
        if !self.0.is_empty()
            && !reqwest::Url::parse(&self.0).is_ok_and(|u| {
                u.scheme() == "http"
                    && u.host_str().is_some_and(|h| !h.is_empty())
                    && u.path() == "/"
                    && u.query().is_none()
                    && u.fragment().is_none()
            })
        {
            bail!("{at} 的 http_proxy 要写成 http://主机:端口，写空字符串表示直连");
        }
        Ok(())
    }

    /// 代理地址，直连时为 `None`。
    pub fn url(&self) -> Option<&str> {
        (!self.0.is_empty()).then_some(self.0.as_str())
    }
}

/// 给 HTTP 客户端设置代理。`None` 时由 reqwest 读环境变量。
pub fn http(b: reqwest::ClientBuilder, p: Option<&HttpProxy>) -> Result<reqwest::ClientBuilder> {
    Ok(match p.map(HttpProxy::url) {
        None => b,
        Some(None) => b.no_proxy(),
        Some(Some(url)) => b
            .no_proxy()
            .proxy(reqwest::Proxy::all(url).map_err(|_| anyhow::anyhow!("http_proxy 无效"))?),
    })
}

/// 本机地址不经过代理。
pub fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn intercept(uri: &Uri, p: Option<&HttpProxy>) -> Result<Option<Intercept>> {
    let host = uri.host().context("地址缺少主机")?;
    if is_loopback(host) {
        return Ok(None);
    }
    let matcher = match p.map(HttpProxy::url) {
        None => Matcher::from_env(),
        Some(None) => return Ok(None),
        Some(Some(url)) => Matcher::builder().all(url.to_owned()).build(),
    };
    // 代理规则按 http 和 https 区分，WebSocket 用对应的那个。
    let scheme = match uri.scheme_str() {
        Some("wss") => "https",
        _ => "http",
    };
    let port = port(uri);
    let as_http: Uri = format!("{scheme}://{host}:{port}/").parse()?;
    Ok(matcher.intercept(&as_http))
}

fn port(uri: &Uri) -> u16 {
    uri.port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        })
}

/// 打开 WebSocket，需要时先让代理接通（`CONNECT`）。TLS 在代理之内，代理看不到内容。
pub async fn websocket(
    req: Request,
    config: Option<WebSocketConfig>,
    p: Option<&HttpProxy>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let uri = req.uri().clone();
    let host = uri.host().context("地址缺少主机")?;
    let port = port(&uri);
    let tcp = match intercept(&uri, p)? {
        None => TcpStream::connect((host.trim_matches(['[', ']']), port))
            .await
            .context("连不上服务器")?,
        Some(via) => tunnel(&via, host, port).await?,
    };
    tcp.set_nodelay(true)?;
    let (ws, _) = client_async_tls_with_config(req, tcp, config, None).await?;
    Ok(ws)
}

async fn tunnel(via: &Intercept, host: &str, port: u16) -> Result<TcpStream> {
    ensure!(
        via.uri().scheme_str() == Some("http"),
        "语音连接只支持 http:// 代理"
    );
    let at = via.uri().host().context("代理地址缺少主机")?;
    let mut tcp = TcpStream::connect((
        at.trim_matches(['[', ']']),
        via.uri().port_u16().unwrap_or(80),
    ))
    .await
    .context("连不上代理")?;
    let mut head =
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n").into_bytes();
    if let Some(auth) = via.basic_auth() {
        head.extend_from_slice(b"Proxy-Authorization: ");
        head.extend_from_slice(auth.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    tcp.write_all(&head).await?;
    // 逐字节读到空行为止：之后的字节属于隧道，不能多读。
    let reply = tokio::time::timeout(Duration::from_secs(30), async {
        let mut reply = Vec::with_capacity(256);
        while !reply.ends_with(b"\r\n\r\n") {
            ensure!(reply.len() < REPLY, "代理的回应过长");
            reply.push(tcp.read_u8().await.context("代理断开了连接")?);
        }
        Ok(reply)
    })
    .await
    .context("代理没有回应")??;
    let line = String::from_utf8_lossy(&reply);
    let status = line.split_whitespace().nth(1).unwrap_or_default();
    match status {
        s if s.len() == 3 && s.starts_with('2') => Ok(tcp),
        "407" => bail!("代理要求登录，检查 http_proxy 里的用户名和密码"),
        s => bail!("代理拒绝接通（{s}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    fn proxy(s: &str) -> HttpProxy {
        HttpProxy(s.into())
    }

    #[test]
    fn rejects_bad_addresses_without_repeating_them() {
        for ok in ["", "http://127.0.0.1:7890", "http://u:p@proxy.test:3128/"] {
            proxy(ok).check("[live]").unwrap();
        }
        for bad in [
            "127.0.0.1:7890",
            "socks5://h:1",
            "https://h:1",
            "http://",
            "http://u:hunter2@h:1/path",
        ] {
            let e = proxy(bad).check("[live]").unwrap_err().to_string();
            assert!(e.starts_with("[live] ") && !e.contains("hunter2"), "{e}");
        }
        assert!(!format!("{:?}", proxy("http://u:hunter2@h:1")).contains("hunter2"));
    }

    #[test]
    fn loopback_and_empty_go_direct() {
        let p = proxy("http://proxy.test:3128");
        let via = |u: &str, p: &HttpProxy| intercept(&u.parse().unwrap(), Some(p)).unwrap();
        assert!(via("ws://127.0.0.1:9/x", &p).is_none());
        assert!(via("ws://[::1]:9/x", &p).is_none());
        assert!(via("wss://api.example.test/x", &proxy("")).is_none());
        let hit = via("wss://api.example.test/x", &p).unwrap();
        assert_eq!(hit.uri().host(), Some("proxy.test"));
    }

    /// 收下一条 `CONNECT`，核对登录，再接到 `to`。返回请求头。
    async fn connect_proxy(l: TcpListener, to: std::net::SocketAddr, reply: &str) -> String {
        let (mut c, _) = l.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(c.read_u8().await.unwrap());
        }
        c.write_all(reply.as_bytes()).await.unwrap();
        if reply.contains(" 200 ") {
            let mut s = TcpStream::connect(to).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
        }
        String::from_utf8(head).unwrap()
    }

    #[tokio::test]
    async fn websocket_goes_through_connect() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = server.local_addr().unwrap();
        tokio::spawn(async move {
            let (c, _) = server.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(c).await.unwrap();
            // 紧跟在握手之后的第一帧不能丢。
            ws.send(Message::text("first")).await.unwrap();
            let m = ws.next().await.unwrap().unwrap();
            ws.send(m).await.unwrap();
        });
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = proxy(&format!("http://user:pa%40ss@{}", l.local_addr().unwrap()));
        let served = tokio::spawn(connect_proxy(
            l,
            to,
            "HTTP/1.1 200 Connection established\r\nVia: t\r\n\r\n",
        ));
        let req = "ws://live.example.test:8080/v1"
            .into_client_request()
            .unwrap();
        let mut ws = websocket(req, None, Some(&p)).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("first"));
        ws.send(Message::text("echo")).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("echo"));
        drop(ws);
        let head = served.await.unwrap();
        assert!(head.starts_with("CONNECT live.example.test:8080 HTTP/1.1\r\n"));
        // user:pa@ss
        assert!(head.contains("Proxy-Authorization: Basic dXNlcjpwYUBzcw==\r\n"));
    }

    #[tokio::test]
    async fn proxy_refusals_are_explained() {
        for (reply, want) in [
            ("HTTP/1.1 407 Auth\r\n\r\n", "要求登录"),
            ("HTTP/1.1 403 No\r\n\r\n", "403"),
        ] {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let p = proxy(&format!("http://{}", l.local_addr().unwrap()));
            let to = l.local_addr().unwrap();
            tokio::spawn(async move { connect_proxy(l, to, reply).await });
            let req = "wss://live.example.test/v1".into_client_request().unwrap();
            let e = websocket(req, None, Some(&p)).await.unwrap_err();
            assert!(e.to_string().contains(want), "{e}");
        }
    }
}
