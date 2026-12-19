//! WebSocket 与字节流的适配（19）：二进制消息按序拼接，不假设消息与 TLS 记录对应。

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use futures::{Sink, Stream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// 单条消息和帧的上限（自定）。
pub const MAX_MESSAGE: usize = 1 << 20;
/// 每次写入拆成的最大消息（自定）。
const CHUNK: usize = 64 * 1024;

pub enum Event {
    Data(Bytes),
    Skip,
    Close,
    Invalid,
}

pub trait WsMessage: Sized {
    fn binary(b: Bytes) -> Self;
    fn event(self) -> Event;
}

impl WsMessage for axum::extract::ws::Message {
    fn binary(b: Bytes) -> Self {
        Self::Binary(b)
    }
    fn event(self) -> Event {
        use axum::extract::ws::Message as M;
        match self {
            M::Binary(b) => Event::Data(b),
            M::Ping(_) | M::Pong(_) => Event::Skip,
            M::Close(_) => Event::Close,
            M::Text(_) => Event::Invalid,
        }
    }
}

impl WsMessage for tokio_tungstenite::tungstenite::Message {
    fn binary(b: Bytes) -> Self {
        Self::Binary(b)
    }
    fn event(self) -> Event {
        use tokio_tungstenite::tungstenite::Message as M;
        match self {
            M::Binary(b) => Event::Data(b),
            M::Ping(_) | M::Pong(_) | M::Frame(_) => Event::Skip,
            M::Close(_) => Event::Close,
            M::Text(_) => Event::Invalid,
        }
    }
}

/// `M` 是底层 WebSocket 库的消息类型。
pub struct WsIo<S, M> {
    inner: S,
    buf: Bytes,
    eof: bool,
    _m: std::marker::PhantomData<fn() -> M>,
}

impl<S, M> WsIo<S, M> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            buf: Bytes::new(),
            eof: false,
            _m: std::marker::PhantomData,
        }
    }
}

fn other(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

impl<S, M, E> AsyncRead for WsIo<S, M>
where
    S: Stream<Item = Result<M, E>> + Unpin,
    M: WsMessage,
    E: std::fmt::Display,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            if !self.buf.is_empty() {
                let n = self.buf.len().min(out.remaining());
                out.put_slice(&self.buf.split_to(n));
                return Poll::Ready(Ok(()));
            }
            if self.eof {
                return Poll::Ready(Ok(()));
            }
            match ready!(Pin::new(&mut self.inner).poll_next(cx)) {
                Some(Ok(m)) => match m.event() {
                    Event::Data(b) => self.buf = b,
                    Event::Skip => {}
                    Event::Close => self.eof = true,
                    Event::Invalid => {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "节点入口只接受二进制消息",
                        )));
                    }
                },
                Some(Err(e)) => return Poll::Ready(Err(other(e))),
                None => self.eof = true,
            }
        }
    }
}

impl<S, M, E> AsyncWrite for WsIo<S, M>
where
    S: Sink<M, Error = E> + Unpin,
    M: WsMessage,
    E: std::fmt::Display,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        ready!(Pin::new(&mut self.inner).poll_ready(cx)).map_err(other)?;
        let n = data.len().min(CHUNK);
        Pin::new(&mut self.inner)
            .start_send(M::binary(Bytes::copy_from_slice(&data[..n])))
            .map_err(other)?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx).map_err(other)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx).map_err(other)
    }
}
