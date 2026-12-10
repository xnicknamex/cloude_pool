//! A bound on stalled writes: a connection whose client stops reading.
//!
//! [`StallGuard`] wraps a connection's socket. A write, flush, or shutdown
//! that makes no progress for `limit` fails with `TimedOut`; hyper then ends
//! the connection and drops the response, which cancels a streamed download
//! and frees its read slot (dav/body.rs).
//!
//! Reads are not timed here. hyper 1.13.1 leaves a read pending while a
//! handler runs, to notice a closed connection. In a test, one read was
//! pending for the whole of a 1.6 s COPY, so a read timer here would charge
//! the server's own work to the client. Whether it then cut the request off
//! would depend on when hyper polls the read again. Request bodies are timed
//! where they are read (`BodyReader`), and request heads by hyper's header
//! timeout.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

/// `inner`, with writes that fail once stalled for `limit`.
#[derive(Debug)]
pub struct StallGuard<IO> {
    inner: IO,
    limit: Duration,
    /// Armed when a write first returns `Pending`; cleared on progress.
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<IO> StallGuard<IO> {
    pub fn new(inner: IO, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            stalled: None,
        }
    }

    /// Passes `poll` through, timing how long it stays `Pending`.
    fn timed<T>(&mut self, cx: &mut Context<'_>, poll: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.stalled = None;
            return poll;
        }
        let limit = self.limit;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        match stalled.as_mut().poll(cx) {
            Poll::Ready(()) => {
                self.stalled = None;
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the client stopped reading",
                )))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for StallGuard<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for StallGuard<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.timed(cx, poll)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.timed(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_flush(cx);
        this.timed(cx, poll)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.timed(cx, poll)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const LIMIT: Duration = Duration::from_secs(120);

    #[tokio::test(start_paused = true)]
    async fn a_write_the_peer_never_reads_fails_after_the_limit() {
        let (near, _far) = tokio::io::duplex(16);
        let mut guarded = StallGuard::new(near, LIMIT);
        guarded.write_all(&[1; 16]).await.unwrap();
        let started = tokio::time::Instant::now();
        let error = guarded.write_all(&[2; 16]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn progress_restarts_the_limit() {
        let (near, mut far) = tokio::io::duplex(16);
        let mut guarded = StallGuard::new(near, LIMIT);
        let reader = tokio::spawn(async move {
            let mut got = Vec::new();
            let mut buf = [0; 16];
            // A slow reader: every pause is shorter than the limit, all of
            // them together much longer.
            for _ in 0..8 {
                tokio::time::sleep(LIMIT / 2).await;
                let n = far.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            got
        });
        guarded.write_all(&[7; 128]).await.unwrap();
        assert_eq!(reader.await.unwrap(), vec![7; 128]);
    }

    #[tokio::test(start_paused = true)]
    async fn reads_are_never_timed() {
        let (near, mut far) = tokio::io::duplex(16);
        let mut guarded = StallGuard::new(near, LIMIT);
        let late = tokio::spawn(async move {
            tokio::time::sleep(LIMIT * 10).await;
            far.write_all(b"late").await.unwrap();
            far
        });
        let mut buf = [0; 4];
        guarded.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"late");
        drop(late.await.unwrap());
    }
}
