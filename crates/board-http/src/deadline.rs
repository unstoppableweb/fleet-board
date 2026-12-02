//! A write deadline for every HTTP connection, on both listeners.
//!
//! hyper writes a response only as fast as the client reads it, and it does
//! not poll a response body while the socket is full. So a client that stops
//! reading holds its connection, and the buffers of its response, for as
//! long as it keeps the socket open: an `events/stream` that ended at its
//! send deadline (ADR 0002, "M2 Events") or an SSE event stream. Here a write
//! that makes no progress for [`WRITE_STALL_DEADLINE`] fails with
//! `TimedOut`, and hyper closes the connection. A client that reads, however
//! slowly, never meets the deadline: each byte written resets it.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

/// The longest a write may wait for a client that does not read.
pub(crate) const WRITE_STALL_DEADLINE: Duration = Duration::from_secs(60);

/// Connections closed because a write stalled (tests read it).
pub(crate) static STALLED_CLOSES: AtomicU64 = AtomicU64::new(0);

/// The TCP peers whose connection has a write pending now, once per pending
/// write (#174 re-check, item 3b: a test proves that the server waits on
/// its client). Built only with `test-support`.
#[cfg(feature = "test-support")]
pub(crate) static PENDING_PEERS: std::sync::Mutex<Vec<std::net::SocketAddr>> =
    std::sync::Mutex::new(Vec::new());

/// A listener whose connections have a write deadline.
pub(crate) struct DeadlineListener<L> {
    inner: L,
    deadline: Duration,
}

impl<L> DeadlineListener<L> {
    pub(crate) fn new(inner: L, deadline: Duration) -> Self {
        Self { inner, deadline }
    }
}

impl<L: axum::serve::Listener> axum::serve::Listener for DeadlineListener<L> {
    type Io = WriteDeadline<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, addr) = self.inner.accept().await;
        #[cfg(feature = "test-support")]
        let peer = (&io as &dyn std::any::Any)
            .downcast_ref::<tokio::net::TcpStream>()
            .and_then(|stream| stream.peer_addr().ok());
        let connection = WriteDeadline::new(io, self.deadline);
        #[cfg(feature = "test-support")]
        let connection = connection.with_peer(peer);
        (connection, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A connection whose writes fail after [`WRITE_STALL_DEADLINE`] (or the
/// deadline given) without progress.
pub(crate) struct WriteDeadline<T> {
    inner: T,
    deadline: Duration,
    /// Runs while a write is pending; any progress clears it.
    stalled: Option<Pin<Box<Sleep>>>,
    /// The TCP peer, for [`PENDING_PEERS`].
    #[cfg(feature = "test-support")]
    peer: Option<std::net::SocketAddr>,
}

impl<T> WriteDeadline<T> {
    fn new(inner: T, deadline: Duration) -> Self {
        Self {
            inner,
            deadline,
            stalled: None,
            #[cfg(feature = "test-support")]
            peer: None,
        }
    }

    /// The connection's TCP peer, for [`PENDING_PEERS`].
    #[cfg(feature = "test-support")]
    fn with_peer(mut self, peer: Option<std::net::SocketAddr>) -> Self {
        self.peer = peer;
        self
    }

    /// Clears the stall timer (the write made progress, failed, or the
    /// connection ends).
    fn clear(&mut self) {
        if self.stalled.take().is_some() {
            #[cfg(feature = "test-support")]
            if let (Some(peer), Ok(mut pending)) = (self.peer, PENDING_PEERS.lock())
                && let Some(at) = pending.iter().position(|p| *p == peer)
            {
                pending.swap_remove(at);
            }
        }
    }

    /// The result of a write: progress clears the stall timer; a pending
    /// write starts it, and fails once it fires.
    fn check<R>(
        &mut self,
        polled: Poll<io::Result<R>>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<R>> {
        if polled.is_ready() {
            self.clear();
            return polled;
        }
        if self.stalled.is_none() {
            #[cfg(feature = "test-support")]
            if let (Some(peer), Ok(mut pending)) = (self.peer, PENDING_PEERS.lock()) {
                pending.push(peer);
            }
        }
        let deadline = self.deadline;
        let timer = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(deadline)));
        match timer.as_mut().poll(cx) {
            Poll::Ready(()) => {
                self.clear();
                STALLED_CLOSES.fetch_add(1, Ordering::Relaxed);
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the client did not read the response in time",
                )))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteDeadline<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteDeadline<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.check(polled, cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.check(polled, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let polled = Pin::new(&mut self.inner).poll_flush(cx);
        self.check(polled, cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let polled = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.check(polled, cx)
    }
}

/// A connection that ends while a write is pending clears its entry.
#[cfg(feature = "test-support")]
impl<T> Drop for WriteDeadline<T> {
    fn drop(&mut self) {
        self.clear();
    }
}
