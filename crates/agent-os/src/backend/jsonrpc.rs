//! 按行分隔的 JSON-RPC 客户端，用于 Codex app-server 的标准流（13）。
//!
//! Codex 的线上格式省略 `"jsonrpc": "2.0"`：请求 `{"id", "method", "params"}`，响应
//! `{"id", "result"}` 或 `{"id", "error"}`，通知没有 `id`。对方发来的请求（审批、
//! 向用户提问等）一律回错误：宿主设置了 `approvalPolicy = never`，不替实例做任何决定。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

/// 单行上限。`thread/read` 带回合时可能较大。
pub const MAX_LINE: usize = 64 * 1024 * 1024;
/// 通知的缓冲条数。订阅方落后时收到 `Lagged`，应改用 `thread/read` 对账。
const NOTIFY_BUFFER: usize = 8192;

#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    /// 对方返回的错误。
    Remote { code: i64, message: String },
    /// 连接已关闭，回执丢失。
    Closed,
    /// 等待回执超时，回执丢失。
    Timeout,
}

impl RpcError {
    /// 回执是否丢失（请求可能已经被对方执行）。
    pub fn lost(&self) -> bool {
        matches!(self, RpcError::Closed | RpcError::Timeout)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Remote { code, message } => write!(f, "{message} ({code})"),
            RpcError::Closed => f.write_str("连接已关闭"),
            RpcError::Timeout => f.write_str("等待回执超时"),
        }
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// 调用方可能在等发送队列或回执时取消整个 future。无论走哪条退出路径，
/// 关联的发送端都不能留在连接里等一个可能永远不会到达的回执。
struct PendingRequest<'a> {
    pending: &'a Pending,
    id: i64,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        lock(self.pending).remove(&self.id);
    }
}

/// 一条 JSON-RPC 连接。克隆共享同一连接。
#[derive(Clone)]
pub struct RpcClient {
    out: mpsc::Sender<String>,
    pending: Pending,
    next: Arc<AtomicI64>,
    notify: broadcast::Sender<Notification>,
    closed: watch::Receiver<bool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 读一行（不含换行），超过上限时报错。`None` 表示流结束，结尾不完整的一行丢弃。
pub(crate) async fn read_line<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<()>> {
    buf.clear();
    loop {
        let avail = r.fill_buf().await?;
        if avail.is_empty() {
            return Ok(None);
        }
        if let Some(i) = avail.iter().position(|b| *b == b'\n') {
            if buf.len() + i > max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "行超过上限",
                ));
            }
            buf.extend_from_slice(&avail[..i]);
            r.consume(i + 1);
            return Ok(Some(()));
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        r.consume(n);
        if buf.len() > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "行超过上限",
            ));
        }
    }
}

impl RpcClient {
    /// 在给定的读写两端上启动读写任务。
    pub fn spawn<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(1024);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (notify, _) = broadcast::channel(NOTIFY_BUFFER);
        let (closed_tx, closed_rx) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);

        // 写任务。
        let ctx = closed_tx.clone();
        let mut w = writer;
        let mut read_closed = closed_rx.clone();
        tokio::spawn(async move {
            let write = async {
                while let Some(line) = out_rx.recv().await {
                    if w.write_all(line.as_bytes()).await.is_err()
                        || w.write_all(b"\n").await.is_err()
                        || w.flush().await.is_err()
                    {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = write => {}
                _ = read_closed.changed() => {}
            }
            let _ = ctx.send(true);
            let _ = w.shutdown().await;
        });

        // 读任务。
        let p = pending.clone();
        let n = notify.clone();
        // 读任务不能自己维持写队列的生命周期。最后一个客户端退出后两端都应关闭。
        let reply = out_tx.downgrade();
        let mut write_closed = closed_rx.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(reader);
            let mut buf = Vec::new();
            loop {
                let line = tokio::select! {
                    _ = write_closed.changed() => break,
                    line = read_line(&mut r, &mut buf, MAX_LINE) => line,
                };
                match line {
                    Ok(Some(())) => {}
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("JSON-RPC 读取失败：{e}");
                        break;
                    }
                }
                if buf.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(v) = serde_json::from_slice::<Value>(&buf) else {
                    tracing::debug!("JSON-RPC 忽略无法解析的一行");
                    continue;
                };
                let method = v.get("method").and_then(Value::as_str);
                match (v.get("id"), method) {
                    (Some(id), Some(m)) => {
                        // 对方的请求：一律拒绝。
                        tracing::info!(method = m, "拒绝 app-server 的请求");
                        let resp = json!({"id": id, "error": {
                            "code": -32601,
                            "message": format!("agent-os 不处理 {m}"),
                        }});
                        let Some(out) = reply.upgrade() else { break };
                        if out.send(resp.to_string()).await.is_err() {
                            break;
                        }
                    }
                    (Some(id), None) => {
                        let Some(id) = id.as_i64() else { continue };
                        let res = if let Some(e) = v.get("error") {
                            Err(RpcError::Remote {
                                code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                                message: e
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                        } else {
                            Ok(v.get("result").cloned().unwrap_or(Value::Null))
                        };
                        if let Some(tx) = lock(&p).remove(&id) {
                            let _ = tx.send(res);
                        }
                    }
                    (None, Some(m)) => {
                        let _ = n.send(Notification {
                            method: m.to_string(),
                            params: v.get("params").cloned().unwrap_or(Value::Null),
                        });
                    }
                    (None, None) => {}
                }
            }
            let _ = closed_tx.send(true);
            for (_, tx) in lock(&p).drain() {
                let _ = tx.send(Err(RpcError::Closed));
            }
        });

        Self {
            out: out_tx,
            pending,
            next: Arc::new(AtomicI64::new(1)),
            notify,
            closed: closed_rx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.notify.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// 等到连接关闭。
    pub async fn closed(&self) {
        let mut c = self.closed.clone();
        let _ = c.wait_for(|v| *v).await;
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        if self.is_closed() {
            return Err(RpcError::Closed);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let _request = PendingRequest {
            pending: &self.pending,
            id,
        };
        let msg = json!({"id": id, "method": method, "params": params});
        let send_and_wait = async {
            self.out
                .send(msg.to_string())
                .await
                .map_err(|_| RpcError::Closed)?;
            rx.await.unwrap_or(Err(RpcError::Closed))
        };
        // 排队和等回执共用一个超时。对端发完最后一条响应随即关闭时，先取回执。
        tokio::select! {
            biased;
            result = tokio::time::timeout(timeout, send_and_wait) =>
                result.unwrap_or(Err(RpcError::Timeout)),
            _ = self.closed() => Err(RpcError::Closed),
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        let msg = json!({"method": method, "params": params});
        tokio::select! {
            biased;
            _ = self.closed() => Err(RpcError::Closed),
            sent = self.out.send(msg.to_string()) => sent.map_err(|_| RpcError::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn request_response_notification_and_server_request() {
        let (a, b) = duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let client = RpcClient::spawn(ar, aw);
        let mut notes = client.subscribe();
        let (br, mut bw) = tokio::io::split(b);
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(br);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["method"], "ping");
            assert!(v.get("jsonrpc").is_none());
            let id = v["id"].clone();
            bw.write_all(b"{\"method\":\"note\",\"params\":{\"x\":1}}\n")
                .await
                .unwrap();
            bw.write_all(b"{\"id\":99,\"method\":\"item/tool/requestUserInput\",\"params\":{}}\n")
                .await
                .unwrap();
            bw.write_all(format!("{{\"id\":{id},\"result\":{{\"ok\":true}}}}\n").as_bytes())
                .await
                .unwrap();
            // 下一行是客户端对服务端请求的拒绝。
            line.clear();
            r.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["id"], 99);
            assert_eq!(v["error"]["code"], -32601);
            line.clear();
            r.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            bw.write_all(
                format!(
                    "{{\"id\":{},\"error\":{{\"code\":-1,\"message\":\"no\"}}}}\n",
                    v["id"]
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(bw);
        });
        let r = client
            .request("ping", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        let n = notes.recv().await.unwrap();
        assert_eq!(n.method, "note");
        let e = client
            .request("fail", json!({}), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            e,
            RpcError::Remote {
                code: -1,
                message: "no".into()
            }
        );
        server.await.unwrap();
        client.closed().await;
        assert!(client.is_closed());
        let e = client
            .request("late", json!({}), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(e.lost());
    }

    #[tokio::test]
    async fn timeout_is_lost() {
        let (a, _b) = duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let client = RpcClient::spawn(ar, aw);
        let e = client
            .request("x", json!({}), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(e, RpcError::Timeout);
        assert!(e.lost());
    }

    #[tokio::test]
    async fn cancelled_request_releases_pending_entry() {
        let (a, mut peer) = duplex(1024);
        let (read, write) = tokio::io::split(a);
        let client = RpcClient::spawn(read, write);
        {
            let req = client.request("cancel", Value::Null, Duration::from_secs(60));
            tokio::pin!(req);
            let mut reader = BufReader::new(&mut peer);
            let mut buf = Vec::new();
            tokio::select! {
                _ = &mut req => panic!("没有收到回执"),
                line = read_line(&mut reader, &mut buf, 1024) => assert!(line.unwrap().is_some()),
            }
            assert_eq!(lock(&client.pending).len(), 1);
        }
        assert!(lock(&client.pending).is_empty());
        drop(client);
        let mut buf = Vec::new();
        let mut reader = BufReader::new(&mut peer);
        let eof = tokio::time::timeout(
            Duration::from_secs(1),
            read_line(&mut reader, &mut buf, 1024),
        );
        assert!(eof.await.unwrap().unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_write_wakes_pending_request_even_when_reader_is_open() {
        let (reader, _source) = duplex(1024);
        let (writer, sink) = duplex(1024);
        drop(sink);
        let client = RpcClient::spawn(reader, writer);
        let req = client.request("ping", Value::Null, Duration::from_secs(60));
        let result = tokio::time::timeout(Duration::from_secs(1), req)
            .await
            .unwrap();
        assert_eq!(result, Err(RpcError::Closed));
        assert!(lock(&client.pending).is_empty());
        assert_eq!(
            client.notify("ping", Value::Null).await,
            Err(RpcError::Closed)
        );
    }

    #[tokio::test]
    async fn request_deadline_includes_queue_wait() {
        let (a, _peer) = duplex(1);
        let (read, write) = tokio::io::split(a);
        let client = RpcClient::spawn(read, write);
        // 写任务会阻塞在第一行，之后的行填满整个队列。
        for _ in 0..=client.out.max_capacity() {
            client.notify("fill", Value::Null).await.unwrap();
        }
        let req = client.request("ping", Value::Null, Duration::from_millis(20));
        let result = tokio::time::timeout(Duration::from_secs(1), req)
            .await
            .unwrap();
        assert_eq!(result, Err(RpcError::Timeout));
        assert!(lock(&client.pending).is_empty());
    }

    #[tokio::test]
    async fn read_line_drops_partial_and_caps_length() {
        let data: &[u8] = b"abc\ndef";
        let mut r = BufReader::new(data);
        let mut buf = Vec::new();
        assert!(read_line(&mut r, &mut buf, 16).await.unwrap().is_some());
        assert_eq!(buf, b"abc");
        assert!(read_line(&mut r, &mut buf, 16).await.unwrap().is_none());
        let long: &[u8] = b"0123456789\n";
        let mut r = BufReader::new(long);
        assert!(read_line(&mut r, &mut buf, 4).await.is_err());
    }
}
