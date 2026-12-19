//! 执行中继（13）：宿主回环地址上的 WebSocket 监听，每条连接在实例内启动一个
//! `codex exec-server --listen stdio`，一条 WebSocket 消息对应一行 JSON-RPC。
//!
//! 只接受回环来源和当前绑定的令牌；撤销后关闭监听和全部连接，旧地址与令牌失效。
//! 中继不解释、不改写、不重放消息内容。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::future::BoxFuture;
use futures::{SinkExt, StreamExt};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use crate::backend::jsonrpc::read_line;
use crate::supervisor::launcher::ExecIo;

/// 中继的限额（自定，见实现文档）。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_message: usize,
    pub buffer: usize,
    pub write_timeout: Duration,
    pub stderr_cap: usize,
    /// 关闭 stdin 后等执行服务自行退出的时间，超时再结束宿主上的 `runsc exec`。
    pub exit_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_message: 16 * 1024 * 1024,
            buffer: 64,
            write_timeout: Duration::from_secs(30),
            stderr_cap: 64 * 1024,
            exit_grace: Duration::from_secs(5),
        }
    }
}

/// 为一条新连接在实例内启动执行服务。参数是这条连接的标记（见 [`tagged`]）。
pub type Opener = Arc<dyn Fn(String) -> BoxFuture<'static, Result<ExecIo, String>> + Send + Sync>;
/// 连接结束后按标记在实例内结束执行服务（见 [`reap_script`]）。
pub type Reaper = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

/// 实例内执行服务带的环境变量名，值为连接标记。
pub const TAG_VAR: &str = "AGENT_OS_RELAY";
/// 实例内结束执行服务的脚本最多等多久（自定）。
const REAP_WAIT: Duration = Duration::from_secs(10);

/// 带上连接标记的启动命令：`env AGENT_OS_RELAY=<标记> <argv…>`。`env` 用 exec 换成
/// 执行服务，进程号不变。
pub fn tagged(tag: &str, argv: &[String]) -> Vec<String> {
    let mut v = vec!["env".to_string(), format!("{TAG_VAR}={tag}")];
    v.extend_from_slice(argv);
    v
}

/// 在实例内结束执行服务的 `sh` 脚本：环境变量带本连接标记、父进程不带的进程就是执行
/// 服务本身（它启动的命令继承了标记，父进程也带，不动）。标记只含字母、数字、`-`、`_`。
pub fn reap_script(tag: &str) -> String {
    debug_assert!(
        tag.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    );
    format!(
        r#"t='{TAG_VAR}={tag}'
has() {{ tr '\0' '\n' < "/proc/$1/environ" | grep -qx "$t"; }} 2>/dev/null
k=
for d in /proc/[0-9]*; do
  p=${{d#/proc/}}
  has "$p" || continue
  pp=$(sed -n 's/^PPid:[[:space:]]*//p' "$d/status" 2>/dev/null)
  if [ -n "$pp" ] && has "$pp"; then continue; fi
  k="$k $p"
done
[ -z "$k" ] || kill -KILL $k 2>/dev/null
true
"#
    )
}

/// 绑定是否仍然有效（实例仍在该代次运行）。
pub type Live = Arc<dyn Fn() -> bool + Send + Sync>;

struct Shared {
    token: String,
    opener: Opener,
    reaper: Reaper,
    live: Live,
    limits: Limits,
    shutdown: watch::Receiver<bool>,
    active: AtomicUsize,
    label: String,
}

/// 一个实例代次的中继绑定。丢弃或撤销后不再接受连接。
pub struct Relay {
    url: String,
    token: String,
    shutdown: watch::Sender<bool>,
    shared: Arc<Shared>,
}

impl Relay {
    /// 在 `127.0.0.1:0` 上开始监听。
    pub async fn start(
        label: &str,
        opener: Opener,
        reaper: Reaper,
        live: Live,
        limits: Limits,
    ) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let token = {
            let mut b = [0u8; 32];
            rand::fill(&mut b[..]);
            hex::encode(b)
        };
        let (tx, rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            token: token.clone(),
            opener,
            reaper,
            live,
            limits,
            shutdown: rx.clone(),
            active: AtomicUsize::new(0),
            label: label.to_string(),
        });
        let app = axum::Router::new()
            .route("/", get(upgrade))
            .with_state(shared.clone());
        let mut stop = rx;
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = stop.wait_for(|v| *v).await;
            })
            .await;
        });
        Ok(Self {
            url: format!("ws://127.0.0.1:{}/", addr.port()),
            token,
            shutdown: tx,
            shared,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 当前连接数。
    pub fn active(&self) -> usize {
        self.shared.active.load(Ordering::SeqCst)
    }

    /// 撤销：关闭监听和全部连接，结束实例内的执行服务。
    pub fn revoke(&self) {
        let _ = self.shutdown.send(true);
    }

    pub fn revoked(&self) -> bool {
        *self.shutdown.borrow()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.revoke();
    }
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(v) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(given) = v.strip_prefix("Bearer ") else {
        return false;
    };
    given.as_bytes().ct_eq(token.as_bytes()).into()
}

async fn upgrade(
    State(s): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !peer.ip().is_loopback() || !authorized(&headers, &s.token) {
        tracing::warn!(relay = %s.label, %peer, "拒绝执行中继连接：来源或令牌不符");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if *s.shutdown.borrow() || !(s.live)() {
        return StatusCode::GONE.into_response();
    }
    let max = s.limits.max_message;
    ws.max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| async move {
            s.active.fetch_add(1, Ordering::SeqCst);
            pump(socket, &s).await;
            s.active.fetch_sub(1, Ordering::SeqCst);
        })
}

async fn pump(socket: WebSocket, s: &Shared) {
    let tag = crate::util::random_token(12);
    let io = match (s.opener)(tag.clone()).await {
        Ok(io) => io,
        Err(e) => {
            tracing::warn!(relay = %s.label, "无法启动实例内执行服务：{e}");
            return;
        }
    };
    let ExecIo {
        mut child,
        stdin,
        stdout,
        stderr,
    } = io;
    let limits = s.limits;
    let label = s.label.clone();
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (to_child, mut child_in) = mpsc::channel::<Vec<u8>>(limits.buffer);
    let (to_ws, mut ws_out) = mpsc::channel::<String>(limits.buffer);

    // WebSocket → 队列。
    let inbound = async {
        while let Some(m) = ws_rx.next().await {
            let bytes = match m {
                Ok(Message::Text(t)) => t.as_bytes().to_vec(),
                Ok(Message::Binary(b)) => b.to_vec(),
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                Ok(Message::Close(_)) | Err(_) => break,
            };
            if bytes.contains(&b'\n') {
                tracing::warn!(relay = %label, "消息内含换行，断开");
                break;
            }
            if to_child
                .send_timeout(bytes, limits.write_timeout)
                .await
                .is_err()
            {
                tracing::warn!(relay = %label, "执行服务长时间不读，断开");
                break;
            }
        }
    };
    // 队列 → 实例 stdin。
    let mut stdin = Some(stdin);
    let writer = async {
        let w = stdin.as_mut().expect("stdin");
        while let Some(b) = child_in.recv().await {
            let line = async {
                w.write_all(&b).await?;
                w.write_all(b"\n").await?;
                w.flush().await
            };
            match tokio::time::timeout(limits.write_timeout, line).await {
                Ok(Ok(())) => {}
                _ => break,
            }
        }
    };
    // 实例 stdout → 队列。
    let reader = async {
        // 拿走发送端：读完后队列关闭，发送方发完剩余消息再关连接。
        let to_ws = to_ws;
        let mut r = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            match read_line(&mut r, &mut buf, limits.max_message).await {
                Ok(Some(())) => {}
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(relay = %label, "执行服务输出有误（{e}），断开");
                    break;
                }
            }
            let Ok(text) = String::from_utf8(std::mem::take(&mut buf)) else {
                tracing::warn!(relay = %label, "执行服务输出不是 UTF-8，断开");
                break;
            };
            if to_ws
                .send_timeout(text, limits.write_timeout)
                .await
                .is_err()
            {
                break;
            }
        }
    };
    // 队列 → WebSocket。
    let sender = async {
        while let Some(t) = ws_out.recv().await {
            match tokio::time::timeout(limits.write_timeout, ws_tx.send(Message::Text(t.into())))
                .await
            {
                Ok(Ok(())) => {}
                _ => return,
            }
        }
        let _ = ws_tx.close().await;
    };
    let downstream = async { tokio::join!(reader, sender) };
    // stderr 记调试日志，有上限。
    let errlog = async {
        let mut r = BufReader::new(stderr);
        let mut line = String::new();
        let mut used = 0usize;
        while let Ok(n) = r.read_line(&mut line).await {
            if n == 0 {
                break;
            }
            if used < limits.stderr_cap {
                used += n;
                tracing::debug!(relay = %label, "exec-server: {}", line.trim_end());
            }
            line.clear();
        }
        std::future::pending::<()>().await
    };
    let mut stop = s.shutdown.clone();
    let revoked = async move {
        let _ = stop.wait_for(|v| *v).await;
    };
    tokio::select! {
        _ = inbound => {}
        _ = writer => {}
        _ = downstream => {}
        _ = errlog => {}
        _ = revoked => {}
    }
    // 先关 stdin，stdio 执行服务读到 EOF 就退出；超时再结束进程。
    drop(stdin.take());
    if tokio::time::timeout(limits.exit_grace, child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }
    // 宿主上的 `runsc exec` 退出不代表实例内的执行服务已结束（标准流由沙箱持有）：
    // 按标记在实例内结束它，已退出时什么也不做。
    if tokio::time::timeout(REAP_WAIT, (s.reaper)(tag))
        .await
        .is_err()
    {
        tracing::warn!(relay = %label, "在实例内结束执行服务超时");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::process::Command;
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    fn cat_opener() -> Opener {
        Arc::new(|_| {
            Box::pin(async { ExecIo::spawn(Command::new("cat")).map_err(|e| e.to_string()) })
        })
    }

    fn no_reaper() -> Reaper {
        Arc::new(|_| Box::pin(async {}))
    }

    /// 在宿主上运行结束脚本（测试里宿主就是“实例”）。
    fn host_reaper() -> Reaper {
        Arc::new(|tag| {
            Box::pin(async move {
                let _ = Command::new("sh")
                    .args(["-c", &reap_script(&tag)])
                    .status()
                    .await;
            })
        })
    }

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|s| {
            !s.lines()
                .any(|l| l.starts_with("State:") && l.contains('Z'))
        })
    }

    async fn connect(url: &str, token: Option<&str>) -> Result<Client, tungstenite::Error> {
        let mut req = url.into_client_request().unwrap();
        if let Some(t) = token {
            req.headers_mut()
                .insert("authorization", format!("Bearer {t}").parse().unwrap());
        }
        tokio_tungstenite::connect_async(req).await.map(|(s, _)| s)
    }

    fn status(e: tungstenite::Error) -> u16 {
        match e {
            tungstenite::Error::Http(r) => r.status().as_u16(),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn not_text(m: Option<Result<tungstenite::Message, tungstenite::Error>>) -> bool {
        !matches!(m, Some(Ok(tungstenite::Message::Text(_))))
    }

    #[tokio::test]
    async fn frames_lines_and_rejects_bad_tokens() {
        let live = Arc::new(AtomicBool::new(true));
        let l2 = live.clone();
        let relay = Relay::start(
            "t",
            cat_opener(),
            no_reaper(),
            Arc::new(move || l2.load(Ordering::SeqCst)),
            Limits {
                max_message: 1024,
                ..Limits::default()
            },
        )
        .await
        .unwrap();
        assert!(relay.url().starts_with("ws://127.0.0.1:"));
        assert_eq!(relay.token().len(), 64);
        // 没有令牌、错的令牌都拒绝。
        assert_eq!(status(connect(relay.url(), None).await.unwrap_err()), 401);
        assert_eq!(
            status(connect(relay.url(), Some("nope")).await.unwrap_err()),
            401
        );
        // 一条消息对应一行，回声原样返回。
        let mut ws = connect(relay.url(), Some(relay.token())).await.unwrap();
        ws.send(tungstenite::Message::text("{\"id\":1}"))
            .await
            .unwrap();
        ws.send(tungstenite::Message::binary(b"{\"id\":2}".to_vec()))
            .await
            .unwrap();
        let a = ws.next().await.unwrap().unwrap();
        let b = ws.next().await.unwrap().unwrap();
        assert_eq!(a.into_text().unwrap().as_str(), "{\"id\":1}");
        assert_eq!(b.into_text().unwrap().as_str(), "{\"id\":2}");
        // 消息内含换行：断开。
        ws.send(tungstenite::Message::text("a\nb")).await.unwrap();
        assert!(not_text(ws.next().await));
        // 超长消息：断开。
        let mut ws = connect(relay.url(), Some(relay.token())).await.unwrap();
        let _ = ws.send(tungstenite::Message::text("x".repeat(4096))).await;
        assert!(not_text(ws.next().await));
        // 实例不在该代次：410。
        live.store(false, Ordering::SeqCst);
        assert_eq!(
            status(connect(relay.url(), Some(relay.token())).await.unwrap_err()),
            410
        );
    }

    #[tokio::test]
    async fn revoke_closes_connections_and_listener() {
        let relay = Relay::start(
            "t",
            cat_opener(),
            no_reaper(),
            Arc::new(|| true),
            Limits::default(),
        )
        .await
        .unwrap();
        let mut ws = connect(relay.url(), Some(relay.token())).await.unwrap();
        ws.send(tungstenite::Message::text("ping")).await.unwrap();
        assert_eq!(
            ws.next()
                .await
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap()
                .as_str(),
            "ping"
        );
        assert_eq!(relay.active(), 1);
        let url = relay.url().to_string();
        let token = relay.token().to_string();
        relay.revoke();
        assert!(relay.revoked());
        let end = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap();
        assert!(not_text(end));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(connect(&url, Some(&token)).await.is_err());
    }

    #[tokio::test]
    async fn exec_exit_closes_the_socket_and_drops_partial_lines() {
        let opener: Opener = Arc::new(|_| {
            Box::pin(async {
                let mut c = Command::new("sh");
                c.args(["-c", "printf 'whole\\npartial'"]);
                ExecIo::spawn(c).map_err(|e| e.to_string())
            })
        });
        let relay = Relay::start(
            "t",
            opener,
            no_reaper(),
            Arc::new(|| true),
            Limits::default(),
        )
        .await
        .unwrap();
        let mut ws = connect(relay.url(), Some(relay.token())).await.unwrap();
        let a = ws.next().await.unwrap().unwrap();
        assert_eq!(a.into_text().unwrap().as_str(), "whole");
        assert!(not_text(ws.next().await));
    }

    /// 宿主上的进程（相当于 `runsc exec`）结束后，实例内的执行服务还活着、不读 stdin：
    /// 连接结束时按标记结束它，它启动的命令不动。
    #[tokio::test]
    async fn revoke_reaps_the_exec_server_left_in_the_instance() {
        let opener: Opener = Arc::new(|tag| {
            Box::pin(async move {
                // 外层 sh 相当于 runsc exec；后台的 sh 相当于实例内的执行服务（不读 stdin），
                // 它再启动一个命令。
                let script =
                    format!("env {TAG_VAR}={tag} sh -c 'sleep 1000 & echo \"$$ $!\"; wait' & wait");
                let mut c = Command::new("sh");
                c.args(["-c", &script]);
                ExecIo::spawn(c).map_err(|e| e.to_string())
            })
        });
        let relay = Relay::start(
            "t",
            opener,
            host_reaper(),
            Arc::new(|| true),
            Limits {
                exit_grace: Duration::from_millis(200),
                ..Limits::default()
            },
        )
        .await
        .unwrap();
        let mut ws = connect(relay.url(), Some(relay.token())).await.unwrap();
        let line = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let pids: Vec<u32> = line.split(' ').map(|p| p.parse().unwrap()).collect();
        let (server, command) = (pids[0], pids[1]);
        assert!(alive(server) && alive(command));
        relay.revoke();
        for _ in 0..200 {
            if !alive(server) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(server), "执行服务应已结束");
        assert!(alive(command), "它启动的命令不动");
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &command.to_string()])
            .status();
    }
}
