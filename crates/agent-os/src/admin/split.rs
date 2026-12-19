//! 管理页 TLS 监听上的 ALPN 分流（19）：ClientHello 带 `agent-os-node/1` 的连接
//! 改用节点的 TLS 配置握手并交给节点入口，其余照旧用管理页证书。

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum_server::accept::Accept;
use axum_server::tls_rustls::RustlsConfig;
use futures::future::BoxFuture;
use tokio::net::TcpStream;
use tokio_rustls::LazyConfigAcceptor;

use crate::node::hub::{AUTH_DEADLINE, NodeHub};

/// 与 axum-server 默认一致的管理页握手期限。
const HTTP_HANDSHAKE: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct SplitAcceptor {
    pub tls: RustlsConfig,
    pub hub: Option<Arc<NodeHub>>,
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "TLS 握手超时")
}

impl<S: Send + 'static> Accept<TcpStream, S> for SplitAcceptor {
    type Stream = tokio_rustls::server::TlsStream<TcpStream>;
    type Service = S;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, S)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let cfg = self.tls.get_inner();
        let hub = self.hub.clone();
        Box::pin(async move {
            let started = tokio::time::Instant::now();
            let lazy = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream);
            let start = tokio::time::timeout(HTTP_HANDSHAKE, lazy)
                .await
                .map_err(|_| timed_out())??;
            let node = start
                .client_hello()
                .alpn()
                .is_some_and(|mut a| a.any(|p| p == crate::node::ALPN));
            if let (true, Some(hub)) = (node, hub) {
                let Some(permit) = hub.permit() else {
                    return Err(io::Error::other("未认证的节点连接太多"));
                };
                let tls = tokio::time::timeout_at(
                    started + AUTH_DEADLINE,
                    start.into_stream(hub.tls_config()),
                )
                .await
                .map_err(|_| timed_out())??;
                crate::node::endpoint::tune(tls.get_ref().0);
                hub.serve_tls(tls, permit, started);
                // 连接已交给节点入口，不进入 HTTP。
                return Err(io::Error::other("节点连接"));
            }
            let tls = tokio::time::timeout(HTTP_HANDSHAKE, start.into_stream(cfg))
                .await
                .map_err(|_| timed_out())??;
            Ok((tls, service))
        })
    }
}
