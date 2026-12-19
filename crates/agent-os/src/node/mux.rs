//! yamux 连接的驱动：一个任务独占连接，其他任务通过句柄开流、通过通道收流（19）。

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};

pub use yamux::Mode;

/// 一个流，按 Tokio 的读写接口使用。
pub type Stream = Compat<yamux::Stream>;

/// 每条连接最多的流数（自定）。
pub const MAX_STREAMS: usize = 256;

enum Cmd {
    Open(oneshot::Sender<std::io::Result<yamux::Stream>>),
    Close,
}

#[derive(Clone)]
pub struct Mux {
    cmd: mpsc::Sender<Cmd>,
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
        let (in_tx, in_rx) = mpsc::channel(16);
        let driver = Driver {
            conn: yamux::Connection::new(io, cfg, mode),
            cmd: cmd_rx,
            waiting: VecDeque::new(),
            inbound: in_tx,
            closing: false,
        };
        let task = tokio::spawn(driver);
        (Mux { cmd: cmd_tx }, in_rx, task)
    }

    pub async fn open(&self) -> std::io::Result<Stream> {
        let (tx, rx) = oneshot::channel();
        self.cmd.send(Cmd::Open(tx)).await.map_err(|_| closed())?;
        Ok(rx.await.map_err(|_| closed())??.compat())
    }

    /// 关闭连接和其上的所有流。
    pub async fn close(&self) {
        let _ = self.cmd.send(Cmd::Close).await;
    }
}

fn closed() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "节点连接已关闭")
}

struct Driver<T> {
    conn: yamux::Connection<T>,
    cmd: mpsc::Receiver<Cmd>,
    waiting: VecDeque<oneshot::Sender<std::io::Result<yamux::Stream>>>,
    inbound: mpsc::Sender<Stream>,
    closing: bool,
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
            if !me.closing {
                loop {
                    match me.cmd.poll_recv(cx) {
                        Poll::Ready(Some(Cmd::Open(tx))) => me.waiting.push_back(tx),
                        Poll::Ready(Some(Cmd::Close)) | Poll::Ready(None) => {
                            me.closing = true;
                            break;
                        }
                        Poll::Pending => break,
                    }
                }
            }
            if me.closing {
                me.fail_waiting();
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
                    // 接收方处理不过来时丢弃（对端看到流被重置）。
                    let _ = me.inbound.try_send(s.compat());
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
