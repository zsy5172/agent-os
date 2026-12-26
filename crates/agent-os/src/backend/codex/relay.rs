//! 执行中继（13）：宿主回环地址上的 WebSocket 监听，每条连接在实例内启动一个
//! `codex-exec-server --listen stdio`，一条 WebSocket 消息对应一行 JSON-RPC。
//!
//! 只接受回环来源和当前绑定的令牌；撤销后关闭监听和全部连接，旧地址与令牌失效。
//! 中继不解释、不改写、不重放消息内容。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::supervisor::launcher::ExecIo;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, Version, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use futures::future::BoxFuture;
use futures::{SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::derive_accept_key,
    protocol::{
        Role, WebSocketConfig,
        frame::{
            Frame,
            coding::{Data, OpCode},
        },
    },
};

/// 中继的限额（自定，见实现文档）。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_message: usize,
    pub max_inbound: usize,
    pub write_timeout: Duration,
    pub stderr_cap: usize,
    /// 关闭 stdin 后等执行服务自行退出的时间，超时再结束宿主上的 `runsc exec`。
    pub exit_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_message: MAX_RESPONSE,
            max_inbound: MAX_COMMAND,
            write_timeout: Duration::from_secs(30),
            stderr_cap: 64 * 1024,
            exit_grace: Duration::from_secs(5),
        }
    }
}

// Limits cover serialized payloads in this process, not RSS, kernel buffers or Codex's
// independent receiving process. The number of authenticated pumps is bounded as
// tungstenite assembles inbound messages before returning them to the relay.
const MAX_COMMAND: usize = 16 * 1024 * 1024;
const MAX_RESPONSE: usize = 64 * 1024 * 1024;
const CONNECTIONS: usize = 16;
const LARGE_RESPONSES: usize = 2;
const SMALL_RESPONSE: usize = 256 * 1024;
const FRAME_BYTES: usize = 1024 * 1024;

struct Budget {
    connections: Arc<Semaphore>,
    large: Semaphore,
}

impl Budget {
    fn new(connections: usize, large: usize) -> Self {
        Self {
            connections: Arc::new(Semaphore::new(connections)),
            large: Semaphore::new(large),
        }
    }
}

fn host_budget() -> Arc<Budget> {
    static BUDGET: OnceLock<Arc<Budget>> = OnceLock::new();
    BUDGET
        .get_or_init(|| Arc::new(Budget::new(CONNECTIONS, LARGE_RESPONSES)))
        .clone()
}

/// 本机启动和远端 RPC 共用同一套参数。旧的 CLI 和包装脚本仍使用子命令。
pub(crate) fn exec_argv(exe: &str) -> Vec<String> {
    let mut args = vec![exe.to_owned()];
    if !std::path::Path::new(exe).ends_with("codex-exec-server") {
        args.push("exec-server".into());
    }
    args.extend(["--listen".into(), "stdio".into()]);
    args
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
/// 一次 `grep` 查全部进程：逐个进程启动子进程来查，进程多、机器慢时会超过 [`REAP_WAIT`]。
/// 第一行的写法不能变：发往远端节点时按它认出标记（`node::rpc::purpose_of`）。
pub fn reap_script(tag: &str) -> String {
    debug_assert!(
        tag.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    );
    format!(
        r#"t='{TAG_VAR}={tag}'
m=$(grep -lzxF "$t" /proc/[0-9]*/environ 2>/dev/null | tr -dc '0-9\n' | tr '\n' ' ')
k=
for p in $m; do
  pp=$(sed -n 's/^PPid:[[:space:]]*//p' "/proc/$p/status" 2>/dev/null)
  case " $m" in *" $pp "*) continue ;; esac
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
    budget: Arc<Budget>,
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
        Self::start_with_budget(label, opener, reaper, live, limits, host_budget()).await
    }

    async fn start_with_budget(
        label: &str,
        opener: Opener,
        reaper: Reaper,
        live: Live,
        limits: Limits,
        budget: Arc<Budget>,
    ) -> std::io::Result<Self> {
        if !(1..=MAX_COMMAND).contains(&limits.max_inbound)
            || !(1..=MAX_RESPONSE).contains(&limits.max_message)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "执行中继消息上限不合法",
            ));
        }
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
            budget,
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
    mut request: Request,
) -> Response {
    if !peer.ip().is_loopback() || !authorized(request.headers(), &s.token) {
        tracing::warn!(relay = %s.label, %peer, "拒绝执行中继连接：来源或令牌不符");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if *s.shutdown.borrow() || !(s.live)() {
        return StatusCode::GONE.into_response();
    }

    // axum's high-level WebSocket API can't send continuation frames. Validate
    // this HTTP/1.1 upgrade, then use the tungstenite framer on the upgraded IO.
    let headers = request.headers();
    let value = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(key) = value(header::SEC_WEBSOCKET_KEY).filter(|key| {
        base64::engine::general_purpose::STANDARD
            .decode(key)
            .is_ok_and(|bytes| bytes.len() == 16)
    }) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if request.version() != Version::HTTP_11
        || request.method() != axum::http::Method::GET
        || !headers.get_all(header::CONNECTION).iter().any(|v| {
            v.to_str().is_ok_and(|v| {
                v.split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
            })
        })
        || !value(header::UPGRADE).is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        || value(header::SEC_WEBSOCKET_VERSION) != Some("13")
        || request
            .extensions()
            .get::<hyper::upgrade::OnUpgrade>()
            .is_none()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let accept = derive_accept_key(key.as_bytes());
    let Ok(slot) = s.budget.connections.clone().try_acquire_owned() else {
        tracing::warn!(relay = %s.label, "执行中继已达到宿主连接上限");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let _slot = slot;
        let Ok(Ok(io)) = tokio::time::timeout(s.limits.write_timeout, upgrade).await else {
            return;
        };
        if *s.shutdown.borrow() || !(s.live)() {
            return;
        }
        let config = WebSocketConfig::default()
            .read_buffer_size(8 * 1024)
            .write_buffer_size(0)
            .max_write_buffer_size(FRAME_BYTES + 2048)
            .max_message_size(Some(s.limits.max_inbound))
            .max_frame_size(Some(s.limits.max_inbound));
        let socket =
            WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Server, Some(config)).await;
        s.active.fetch_add(1, Ordering::SeqCst);
        pump(socket, &s).await;
        s.active.fetch_sub(1, Ordering::SeqCst);
    });
    (
        StatusCode::SWITCHING_PROTOCOLS,
        [
            (header::CONNECTION, String::from("upgrade")),
            (header::UPGRADE, String::from("websocket")),
            (header::SEC_WEBSOCKET_ACCEPT, accept),
        ],
    )
        .into_response()
}

type Socket = WebSocketStream<TokioIo<Upgraded>>;

// Read until newline or the next reservation boundary, without copying any
// byte beyond that boundary. Do not publish a line truncated by EOF.
async fn read_part<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    line: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<Option<bool>> {
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return Ok(None);
        }
        let take = avail.len().min(limit - line.len());
        // A newline immediately after the last admissible byte still fits.
        let end = avail[..(take + 1).min(avail.len())]
            .iter()
            .position(|&b| b == b'\n');
        let n = end.unwrap_or(take);
        if n == 0 && end.is_none() {
            return Ok(Some(false));
        }
        let need = line.len() + n;
        if need > line.capacity() {
            // Avoid Vec's unconstrained doubling near the small-payload cap.
            let target = need.max(line.capacity() * 2).min(limit);
            line.reserve_exact(target - line.len());
        }
        line.extend_from_slice(&avail[..n]);
        reader.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(Some(true));
        }
    }
}

async fn send_line(
    tx: &mut futures::stream::SplitSink<Socket, Message>,
    line: String,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    if line.len() <= FRAME_BYTES {
        return tx.send(Message::text(line)).await;
    }
    // Use shared slices to avoid copying the payload for fragmentation. The
    // stock Codex client receives exactly one UTF-8 text/JSON message.
    let bytes = bytes::Bytes::from(line.into_bytes());
    for start in (0..bytes.len()).step_by(FRAME_BYTES) {
        let end = (start + FRAME_BYTES).min(bytes.len());
        let code = if start == 0 {
            Data::Text
        } else {
            Data::Continue
        };
        tx.send(Message::Frame(Frame::message(
            bytes.slice(start..end),
            OpCode::Data(code),
            end == bytes.len(),
        )))
        .await?;
    }
    Ok(())
}

async fn pump(socket: Socket, s: &Shared) {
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
    // One message per direction (including the frame being written), no
    // unbounded multi-frame queues. Both directions progress independently.
    let mut stdin = Some(stdin);
    let inbound = async {
        let w = stdin.as_mut().expect("stdin");
        while let Some(m) = ws_rx.next().await {
            let message = match m {
                Ok(m @ (Message::Text(_) | Message::Binary(_))) => m,
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                Ok(_) | Err(_) => break,
            };
            let bytes = match &message {
                Message::Text(t) => t.as_bytes(),
                Message::Binary(b) => b.as_ref(),
                _ => unreachable!(),
            };
            if bytes.contains(&b'\n') {
                tracing::warn!(relay = %label, "消息内含换行，断开");
                break;
            }
            let write = async {
                w.write_all(bytes).await?;
                w.write_all(b"\n").await?;
                w.flush().await
            };
            if !matches!(
                tokio::time::timeout(limits.write_timeout, write).await,
                Ok(Ok(()))
            ) {
                tracing::warn!(relay = %label, "执行服务长时间不读或写入失败，断开");
                break;
            }
        }
    };
    let downstream = async {
        let mut r = BufReader::new(stdout);
        loop {
            let small = limits.max_message.min(SMALL_RESPONSE);
            // Bound each small staging buffer, including the prefix of a
            // response that has to wait for a large reservation.
            let mut buf = Vec::new();
            match read_part(&mut r, &mut buf, small).await {
                Ok(Some(true)) => {
                    let Ok(line) = String::from_utf8(buf) else {
                        break;
                    };
                    if !matches!(
                        tokio::time::timeout(limits.write_timeout, send_line(&mut ws_tx, line))
                            .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                Ok(Some(false)) if small < limits.max_message => {
                    // Reserve the *whole* remainder capacity before copying any
                    // more. Incremental global permits could deadlock when
                    // several partially assembled lines wait for each other.
                    let transfer = async {
                        let _large = s.budget.large.acquire().await.ok()?;
                        buf.reserve_exact(limits.max_message - buf.len());
                        if !matches!(
                            read_part(&mut r, &mut buf, limits.max_message).await,
                            Ok(Some(true))
                        ) {
                            return None;
                        }
                        let line = String::from_utf8(buf).ok()?;
                        send_line(&mut ws_tx, line).await.ok()
                    };
                    if !matches!(
                        tokio::time::timeout(limits.write_timeout, transfer).await,
                        Ok(Some(()))
                    ) {
                        tracing::warn!(relay = %label, "执行服务大响应超限、未完成或等待超时，断开");
                        break;
                    }
                }
                Ok(None) => break,
                _ => {
                    tracing::warn!(relay = %label, "执行服务输出超过上限或读取失败，断开");
                    break;
                }
            }
        }
        let _ = tokio::time::timeout(limits.write_timeout, ws_tx.close()).await;
    };
    // 读固定大小的块，即使 stderr 永远没有换行也不会缓存整行。
    let errlog = async {
        let mut r = stderr;
        let mut buf = [0u8; 4096];
        let mut used = 0usize;
        while let Ok(n) = r.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let log = n.min(limits.stderr_cap.saturating_sub(used));
            if log > 0 {
                used += log;
                tracing::debug!(relay = %label, "exec-server: {}", String::from_utf8_lossy(&buf[..log]).trim_end());
            }
        }
        std::future::pending::<()>().await
    };
    let mut stop = s.shutdown.clone();
    let revoked = async move {
        let _ = stop.wait_for(|v| *v).await;
    };
    tokio::select! {
        _ = inbound => {}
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
                let t0 = std::time::Instant::now();
                let r = Command::new("sh")
                    .args(["-c", &reap_script(&tag)])
                    .status()
                    .await;
                eprintln!("清理脚本：{r:?}，用时 {:?}", t0.elapsed());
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
                max_inbound: 1024,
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

    async fn line(ws: &mut Client) -> tungstenite::Utf8Bytes {
        tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("response deadline")
            .expect("relay closed")
            .expect("websocket error")
            .into_text()
            .unwrap()
    }

    #[tokio::test]
    async fn fragmented_large_responses_share_budget_without_blocking_small_commands() {
        let budget = Arc::new(Budget::new(3, 1));
        let opener: Opener = Arc::new(|_| {
            Box::pin(async {
                let mut cmd = Command::new("sh");
                // Echo a large JSON line before the next small response on this
                // same ordered connection; never read the whole reply into the test child.
                let script = r#"while IFS= read -r line; do
                    if [ "$line" = big ]; then
                        printf '{"id":1,"result":"'
                        head -c 19922944 /dev/zero | tr '\000' x
                        printf '"}\n'
                    else
                        printf '%s\n' "$line"
                    fi
                done"#;
                cmd.args(["-c", script]);
                ExecIo::spawn(cmd).map_err(|e| e.to_string())
            })
        });
        let mut binds = Vec::new();
        for label in ["first", "second", "control"] {
            binds.push(
                Relay::start_with_budget(
                    label,
                    opener.clone(),
                    no_reaper(),
                    Arc::new(|| true),
                    Limits::default(),
                    budget.clone(),
                )
                .await
                .unwrap(),
            );
        }
        let mut peers = Vec::new();
        for bind in &binds {
            peers.push(connect(bind.url(), Some(bind.token())).await.unwrap());
        }
        let [first, second, control] = peers.as_mut_slice() else {
            unreachable!()
        };
        assert_eq!(budget.connections.available_permits(), 0);
        assert_eq!(
            status(
                connect(binds[2].url(), Some(binds[2].token()))
                    .await
                    .unwrap_err()
            ),
            503,
        );

        first.send(Message::text("big")).await.unwrap();
        first.send(Message::text("after-big")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while budget.large.available_permits() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first connection should hold the only large-response lease");

        second.send(Message::text("big")).await.unwrap();
        control.send(Message::text("small-command")).await.unwrap();
        assert_eq!(line(control).await, "small-command");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), second.next())
                .await
                .is_err()
        );

        for (i, ws) in [first, second].into_iter().enumerate() {
            // connect_async uses the stock client settings, including its
            // 16 MiB frame limit. The reassembled response is >16 MiB.
            let result = line(ws).await;
            let head = "{\"id\":1,\"result\":\"";
            assert!(result.starts_with(head));
            assert_eq!(result.len(), head.len() + 19 * 1024 * 1024 + 2);
            assert!(
                result[head.len()..result.len() - 2]
                    .bytes()
                    .all(|b| b == b'x')
            );
            assert!(result.ends_with("\"}"));
            if i == 0 {
                assert_eq!(line(ws).await, "after-big");
            }
        }
        assert_eq!(budget.large.available_permits(), 1);
    }

    #[tokio::test]
    async fn peer_disconnect_releases_reserved_capacity() {
        let budget = Arc::new(Budget::new(1, 1));
        let relay = Relay::start_with_budget(
            "t",
            cat_opener(),
            no_reaper(),
            Arc::new(|| true),
            Limits::default(),
            budget.clone(),
        )
        .await
        .unwrap();
        let mut first = connect(relay.url(), Some(relay.token())).await.unwrap();
        first.send(Message::text("hello")).await.unwrap();
        assert_eq!(line(&mut first).await, "hello");
        drop(first);
        tokio::time::timeout(Duration::from_secs(3), async {
            while budget.connections.available_permits() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disconnect must release the host slot");
        let mut next = connect(relay.url(), Some(relay.token())).await.unwrap();
        next.send(Message::text("new")).await.unwrap();
        assert_eq!(line(&mut next).await, "new");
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
        assert!(
            !alive(server),
            "执行服务应已结束：{}",
            std::fs::read_to_string(format!("/proc/{server}/status")).unwrap_or_default()
        );
        assert!(alive(command), "它启动的命令不动");
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &command.to_string()])
            .status();
    }
}
