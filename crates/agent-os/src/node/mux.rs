//! yamux 连接的驱动：一个任务独占连接，其他任务通过句柄开流、通过通道收流（19）。

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};
use tokio_util::sync::{CancellationToken, DropGuard, WaitForCancellationFutureOwned};

pub use yamux::Mode;

/// 一个流，按 Tokio 的读写接口使用。连接结束时读到结尾，写入报错。
///
/// yamux 在本端主动关闭连接时不唤醒还在等数据的流，等着的任务会一直睡下去，占着的硬件、
/// 隧道也不释放。所以另用一个信号唤醒它们。读和写可能在两个任务里，各等各的。
pub struct Stream {
    inner: Compat<yamux::Stream>,
    read_gone: Pin<Box<WaitForCancellationFutureOwned>>,
    write_gone: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl Stream {
    fn new(s: yamux::Stream, gone: &CancellationToken) -> Self {
        Self {
            inner: s.compat(),
            read_gone: Box::pin(gone.clone().cancelled_owned()),
            write_gone: Box::pin(gone.clone().cancelled_owned()),
        }
    }

    /// 写入一侧：操作还没完成而连接已经结束时报错。
    fn or_gone<T>(
        &mut self,
        r: Poll<std::io::Result<T>>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<T>> {
        if r.is_pending() && self.write_gone.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(closed()));
        }
        r
    }
}

impl tokio::io::AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if r.is_pending() && self.read_gone.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(()));
        }
        r
    }
}

impl tokio::io::AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.or_gone(r, cx)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let r = Pin::new(&mut self.inner).poll_flush(cx);
        self.or_gone(r, cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let r = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.or_gone(r, cx)
    }
}

/// 每条连接最多的流数（自定）。
pub const MAX_STREAMS: usize = 256;

/// 关闭连接时等剩余数据发完的上限（自定）。网络已经不通时发不完，TCP 要十几分钟才放弃，
/// 期间连接上的流都不会结束，占着的硬件和隧道也不会释放。
const CLOSE_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

enum Cmd {
    Open(oneshot::Sender<std::io::Result<yamux::Stream>>),
    Close,
}

#[derive(Clone)]
pub struct Mux {
    cmd: mpsc::Sender<Cmd>,
    /// 连接结束的信号。
    gone: CancellationToken,
}

impl Mux {
    /// 在 `io` 上建立 yamux 连接，启动驱动任务。返回开流句柄、对端开的流和驱动任务。
    pub fn spawn<T>(io: T, mode: Mode) -> (Mux, mpsc::Receiver<Stream>, tokio::task::JoinHandle<()>)
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut cfg = yamux::Config::default();
        cfg.set_max_num_streams(MAX_STREAMS);
        cfg.set_max_connection_receive_window(Some(MAX_STREAMS * 256 * 1024));
        cfg.set_split_send_size(16 * 1024);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        // 一条连接最多这么多条流，接收方再慢也装得下，不会因为排不下而丢流。
        let (in_tx, in_rx) = mpsc::channel(MAX_STREAMS);
        let gone = CancellationToken::new();
        let driver = Driver {
            gone: gone.clone().drop_guard(),
            conn: yamux::Connection::new(io, cfg, mode),
            cmd: cmd_rx,
            waiting: VecDeque::new(),
            inbound: in_tx,
            closing: None,
        };
        let task = tokio::spawn(driver);
        (Mux { cmd: cmd_tx, gone }, in_rx, task)
    }

    pub async fn open(&self) -> std::io::Result<Stream> {
        let (tx, rx) = oneshot::channel();
        self.cmd.send(Cmd::Open(tx)).await.map_err(|_| closed())?;
        let s = rx.await.map_err(|_| closed())??;
        Ok(Stream::new(s, &self.gone))
    }

    /// 关闭连接和其上的所有流。对端没有反应时最多再等 [`CLOSE_WITHIN`]。
    pub async fn close(&self) {
        let _ = self.cmd.send(Cmd::Close).await;
    }
}

fn closed() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "节点连接已关闭")
}

struct Driver<T> {
    /// 驱动结束（含任务被中止）时唤醒连接上的所有流。
    gone: DropGuard,
    conn: yamux::Connection<T>,
    cmd: mpsc::Receiver<Cmd>,
    waiting: VecDeque<oneshot::Sender<std::io::Result<yamux::Stream>>>,
    inbound: mpsc::Sender<Stream>,
    /// 正在关闭：放弃等待的时刻。
    closing: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<T> Driver<T> {
    fn fail_waiting(&mut self) {
        for tx in self.waiting.drain(..) {
            let _ = tx.send(Err(closed()));
        }
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> Future for Driver<T> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let me = &mut *self;
        loop {
            if me.closing.is_none() {
                loop {
                    match me.cmd.poll_recv(cx) {
                        Poll::Ready(Some(Cmd::Open(tx))) => me.waiting.push_back(tx),
                        Poll::Ready(Some(Cmd::Close)) | Poll::Ready(None) => {
                            me.closing = Some(Box::pin(tokio::time::sleep(CLOSE_WITHIN)));
                            break;
                        }
                        Poll::Pending => break,
                    }
                }
            }
            if let Some(limit) = me.closing.as_mut() {
                let late = limit.as_mut().poll(cx).is_ready();
                me.fail_waiting();
                // 驱动结束时连接随之丢弃，上面的流由 `gone` 唤醒。
                if late {
                    return Poll::Ready(());
                }
                return me.conn.poll_close(cx).map(|_| ());
            }
            while !me.waiting.is_empty() {
                match me.conn.poll_new_outbound(cx) {
                    Poll::Ready(Ok(s)) => {
                        if let Some(tx) = me.waiting.pop_front() {
                            let _ = tx.send(Ok(s));
                        }
                    }
                    Poll::Ready(Err(_)) => {
                        me.fail_waiting();
                        return Poll::Ready(());
                    }
                    Poll::Pending => break,
                }
            }
            match me.conn.poll_next_inbound(cx) {
                Poll::Ready(Some(Ok(s))) => {
                    // 接收方已经退出时丢弃（对端看到流被重置）。
                    let s = Stream::new(s, me.gone.token());
                    let _ = me.inbound.try_send(s);
                }
                Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                    me.fail_waiting();
                    return Poll::Ready(());
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    /// 对端不再收数据（网络断了）时，关闭仍要在时限内结束，流不能一直挂着。
    #[tokio::test]
    async fn close_gives_up_on_a_dead_peer() {
        let (a, b) = tokio::io::duplex(256);
        let (ma, _ia, ta) = Mux::spawn(a.compat(), Mode::Client);
        let mut s = ma.open().await.unwrap();
        // 没有人读另一端：写到缓冲区满为止。
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), async {
            loop {
                s.write_all(&[0u8; 4096]).await.unwrap();
                s.flush().await.unwrap();
            }
        })
        .await;
        // 关闭前就在等数据的任务也要醒来。
        let mut idle = ma.open().await.unwrap();
        let waiting = tokio::spawn(async move { idle.read(&mut [0u8; 1]).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        ma.close().await;
        tokio::time::timeout(CLOSE_WITHIN * 2, ta)
            .await
            .expect("关闭没有在时限内结束")
            .unwrap();
        let second = std::time::Duration::from_secs(1);
        let r = tokio::time::timeout(second, waiting).await;
        let r = r.expect("等数据的流没有醒来").unwrap();
        assert!(matches!(r, Ok(0) | Err(_)), "{r:?}");
        let r = tokio::time::timeout(second, s.read(&mut [0u8; 1])).await;
        assert!(matches!(r.unwrap(), Ok(0) | Err(_)));
        drop(b);
    }

    #[tokio::test]
    async fn opens_streams_both_ways() {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (ma, mut ia, _ta) = Mux::spawn(a.compat(), Mode::Client);
        let (mb, mut ib, tb) = Mux::spawn(b.compat(), Mode::Server);
        let mut s = ma.open().await.unwrap();
        s.write_all(b"ping").await.unwrap();
        s.flush().await.unwrap();
        let mut r = ib.recv().await.unwrap();
        let mut buf = [0u8; 4];
        r.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        let mut s2 = mb.open().await.unwrap();
        s2.write_all(b"pong").await.unwrap();
        s2.flush().await.unwrap();
        let mut r2 = ia.recv().await.unwrap();
        r2.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        ma.close().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), tb)
            .await
            .unwrap()
            .unwrap();
    }
}
