//! 进程流（18、19 第 3 批）：`bridge` 和 `exec` 答复之后，同一个 yamux 流上按通道传
//! 标准输入、输出、错误、结束和退出码。见 docs/implementation/nodes.md 的“进程流”。

use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, watch};

use crate::supervisor::launcher::{BoxRead, BoxWrite, Proc};

pub const STDIN: u8 = 0;
pub const STDIN_CLOSE: u8 = 1;
pub const STDOUT: u8 = 2;
pub const STDERR: u8 = 3;
pub const EXIT: u8 = 4;
pub const KILL: u8 = 5;

/// 单帧数据上限（自定）。
pub const MAX_CHUNK: usize = 64 * 1024;
/// Main 端本地管道的容量（自定）。
const PIPE: usize = 64 * 1024;

pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    ch: u8,
    data: &[u8],
) -> std::io::Result<()> {
    debug_assert!(data.len() <= MAX_CHUNK);
    let mut buf = Vec::with_capacity(5 + data.len());
    buf.push(ch);
    buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
    buf.extend_from_slice(data);
    w.write_all(&buf).await?;
    w.flush().await
}

/// 读一帧。流正常结束时返回 `None`。
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if n > MAX_CHUNK {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "进程流的帧过大",
        ));
    }
    let mut data = vec![0u8; n];
    r.read_exact(&mut data).await?;
    Ok(Some((head[0], data)))
}

/// 远端进程的句柄。
pub struct RemoteProc {
    kill: mpsc::Sender<()>,
    exit: watch::Receiver<Option<Option<i32>>>,
}

#[async_trait]
impl Proc for RemoteProc {
    async fn kill(&mut self) -> std::io::Result<()> {
        let _ = self.kill.try_send(());
        let _ = self.wait().await;
        Ok(())
    }

    fn start_kill(&mut self) -> std::io::Result<()> {
        let _ = self.kill.try_send(());
        Ok(())
    }

    async fn wait(&mut self) -> std::io::Result<Option<i32>> {
        loop {
            if let Some(code) = *self.exit.borrow() {
                return Ok(code);
            }
            if self.exit.changed().await.is_err() {
                return Ok(self.exit.borrow().unwrap_or(None));
            }
        }
    }
}

pub struct RemoteIo {
    pub child: Box<dyn Proc>,
    pub stdin: BoxWrite,
    pub stdout: BoxRead,
    pub stderr: BoxRead,
}

/// Main 端：把进程流拆成本地管道。流结束而没有收到退出码时，退出码为空。
pub fn split<S>(stream: S) -> RemoteIo
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (rd, wr) = tokio::io::split(stream);
    let (stdin_user, mut stdin_task) = tokio::io::duplex(PIPE);
    let (stdout_user, mut stdout_task) = tokio::io::duplex(PIPE);
    let (stderr_user, mut stderr_task) = tokio::io::duplex(PIPE);
    let (kill_tx, mut kill_rx) = mpsc::channel::<()>(1);
    let (exit_tx, exit_rx) = watch::channel(None);
    let wr = Arc::new(Mutex::new(wr));

    // 标准输入和结束 → 流。
    let w = wr.clone();
    let writer = tokio::spawn(async move {
        let mut buf = vec![0u8; MAX_CHUNK];
        let mut stdin_open = true;
        loop {
            tokio::select! {
                n = stdin_task.read(&mut buf), if stdin_open => match n {
                    Ok(0) | Err(_) => {
                        stdin_open = false;
                        if write_frame(&mut *w.lock().await, STDIN_CLOSE, &[]).await.is_err() {
                            break;
                        }
                    }
                    Ok(n) => {
                        if write_frame(&mut *w.lock().await, STDIN, &buf[..n]).await.is_err() {
                            break;
                        }
                    }
                },
                k = kill_rx.recv() => {
                    if k.is_some() {
                        let mut g = w.lock().await;
                        let _ = write_frame(&mut *g, KILL, &[]).await;
                        let _ = g.shutdown().await;
                    }
                    break;
                }
            }
        }
    });

    // 流 → 标准输出、错误和退出码。
    tokio::spawn(async move {
        let mut rd = rd;
        let mut code = None;
        let mut out_open = true;
        let mut err_open = true;
        loop {
            match read_frame(&mut rd).await {
                Ok(Some((STDOUT, d))) => {
                    if out_open && stdout_task.write_all(&d).await.is_err() {
                        out_open = false;
                    }
                }
                Ok(Some((STDERR, d))) => {
                    if err_open && stderr_task.write_all(&d).await.is_err() {
                        err_open = false;
                    }
                }
                Ok(Some((EXIT, d))) => {
                    code = serde_json::from_slice::<serde_json::Value>(&d)
                        .ok()
                        .and_then(|v| v["code"].as_i64())
                        .map(|c| c as i32);
                    break;
                }
                _ => break,
            }
        }
        drop(stdout_task);
        drop(stderr_task);
        let _ = exit_tx.send(Some(code));
        writer.abort();
    });

    RemoteIo {
        child: Box::new(RemoteProc {
            kill: kill_tx,
            exit: exit_rx,
        }),
        stdin: Box::new(stdin_user),
        stdout: Box::new(stdout_user),
        stderr: Box::new(stderr_user),
    }
}

/// 节点端：在进程流上服务一个本机进程。`stderr` 为空时只转发标准输出。
pub async fn serve<S>(
    stream: S,
    mut child: Box<dyn Proc>,
    stdin: BoxWrite,
    stdout: BoxRead,
    stderr: Option<BoxRead>,
) where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (mut rd, wr) = tokio::io::split(stream);
    let wr = Arc::new(Mutex::new(wr));
    async fn pump(
        mut r: BoxRead,
        ch: u8,
        w: Arc<Mutex<tokio::io::WriteHalf<impl AsyncWrite + Send>>>,
    ) {
        let mut buf = vec![0u8; MAX_CHUNK];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if write_frame(&mut *w.lock().await, ch, &buf[..n])
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }
    let out = tokio::spawn(pump(stdout, STDOUT, wr.clone()));
    let err = stderr.map(|e| tokio::spawn(pump(e, STDERR, wr.clone())));
    // Main → 标准输入和结束。
    let (kill_tx, mut kill_rx) = mpsc::channel::<()>(1);
    let input = tokio::spawn(async move {
        let mut stdin = Some(stdin);
        loop {
            match read_frame(&mut rd).await {
                Ok(Some((STDIN, d))) => {
                    if let Some(w) = stdin.as_mut()
                        && (w.write_all(&d).await.is_err() || w.flush().await.is_err())
                    {
                        stdin = None;
                    }
                }
                Ok(Some((STDIN_CLOSE, _))) => {
                    if let Some(mut w) = stdin.take() {
                        let _ = w.shutdown().await;
                    }
                }
                // 结束请求、流断开或协议错误：结束进程。
                _ => {
                    let _ = kill_tx.send(()).await;
                    break;
                }
            }
        }
    });
    let code = tokio::select! {
        c = child.wait() => c.ok().flatten(),
        _ = kill_rx.recv() => {
            let _ = child.kill().await;
            child.wait().await.ok().flatten()
        }
    };
    let _ = out.await;
    if let Some(e) = err {
        let _ = e.await;
    }
    input.abort();
    let mut g = wr.lock().await;
    let body = serde_json::json!({ "code": code }).to_string();
    let _ = write_frame(&mut *g, EXIT, body.as_bytes()).await;
    let _ = g.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip_with_exit_code() {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "cat; echo err >&2; exit 3"]);
        let io = crate::supervisor::launcher::ExecIo::spawn(cmd).unwrap();
        tokio::spawn(serve(b, io.child, io.stdin, io.stdout, Some(io.stderr)));
        let mut r = split(a);
        r.stdin.write_all(b"hello").await.unwrap();
        r.stdin.shutdown().await.unwrap();
        drop(r.stdin);
        let mut out = String::new();
        r.stdout.read_to_string(&mut out).await.unwrap();
        let mut err = String::new();
        r.stderr.read_to_string(&mut err).await.unwrap();
        assert_eq!(out, "hello");
        assert_eq!(err, "err\n");
        assert_eq!(r.child.wait().await.unwrap(), Some(3));
    }

    #[tokio::test]
    async fn kill_ends_process() {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("60");
        let io = crate::supervisor::launcher::ExecIo::spawn(cmd).unwrap();
        tokio::spawn(serve(b, io.child, io.stdin, io.stdout, Some(io.stderr)));
        let mut r = split(a);
        tokio::time::timeout(std::time::Duration::from_secs(5), r.child.kill())
            .await
            .unwrap()
            .unwrap();
    }
}
