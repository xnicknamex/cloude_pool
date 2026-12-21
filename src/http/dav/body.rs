//! Bodies of the WebDAV handler: an upload body as `AsyncRead` for
//! [`Pool::write`], and a download stream that drives [`Pool::read`].
//!
//! Neither spawns a task. The download stream polls the read future itself
//! and hands out what it wrote into a bounded pipe, so a client that stops
//! reading stops the read (backpressure), and a dropped response drops the
//! read (cancellation). Only verified plaintext enters the pipe; an error
//! after the first bytes ends the stream with an error, so the connection
//! is cut short of its Content-Length instead of being padded.

use std::future::Future;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::{Body, BodyDataStream, Bytes};
use futures_util::{Stream, StreamExt};
use tokio::io::{AsyncRead, DuplexStream, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Sleep;

use crate::auth::Grant;
use crate::metadata::FenceRejected;
use crate::namespace::FileVersionId;
use crate::storage::pool::{Pool, PoolError};

/// Bytes the download pipe buffers between the read and the response.
const PIPE_BYTES: usize = 64 * 1024;

/// An upload body as a byte reader. A body error (for example the client
/// disconnecting) surfaces as a read error, which makes the write abort.
///
/// A client that sends nothing for `idle` while the reader waits for data
/// is a read error of kind `TimedOut` as well. Only waiting counts: while
/// the write does not ask for data (backpressure), no time is charged.
pub struct BodyReader {
    stream: BodyDataStream,
    chunk: Bytes,
    polled: bool,
    ended: bool,
    idle: Duration,
    /// Armed when a wait for data begins; cleared when data arrives.
    waiting: Option<Pin<Box<Sleep>>>,
    timed_out: bool,
}

impl BodyReader {
    pub fn new(body: Body, idle: Duration) -> Self {
        Self {
            stream: body.into_data_stream(),
            chunk: Bytes::new(),
            polled: false,
            ended: false,
            idle,
            waiting: None,
            timed_out: false,
        }
    }

    /// Whether the client stopped sending for longer than `idle`.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    /// Whether data was asked for; hyper has then sent `100 Continue`.
    pub fn polled(&self) -> bool {
        self.polled
    }

    /// Whether the body ended (or failed); it must not be polled again.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// What is left of the body (a partly read chunk is dropped).
    pub fn into_stream(self) -> BodyDataStream {
        self.stream
    }
}

impl AsyncRead for BodyReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.chunk.is_empty() {
                let n = this.chunk.len().min(out.remaining());
                out.put_slice(&this.chunk.split_to(n));
                return Poll::Ready(Ok(()));
            }
            this.polled = true;
            let next = match this.stream.poll_next_unpin(cx) {
                Poll::Ready(next) => {
                    this.waiting = None;
                    next
                }
                Poll::Pending => {
                    let idle = this.idle;
                    let waiting = this
                        .waiting
                        .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
                    ready!(waiting.as_mut().poll(cx));
                    this.waiting = None;
                    this.ended = true;
                    this.timed_out = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the client stopped sending the body",
                    )));
                }
            };
            match next {
                Some(Ok(bytes)) => this.chunk = bytes,
                Some(Err(e)) => {
                    this.ended = true;
                    return Poll::Ready(Err(io::Error::other(e)));
                }
                None => {
                    this.ended = true;
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}

type ReadFuture = Pin<Box<dyn Future<Output = Result<u64, PoolError>> + Send>>;

/// The plaintext of `range` of a committed version, as a body stream.
pub struct ReadStream {
    read: Option<ReadFuture>,
    pipe: DuplexStream,
    result: Option<Result<u64, PoolError>>,
    failure: Option<PoolError>,
    buf: Vec<u8>,
    done: bool,
    /// Held until the stream is dropped: bounds concurrent reads.
    _permit: OwnedSemaphorePermit,
}

/// How a download notices that its credential ended: every `every`, the
/// grant is checked on `reader`.
pub struct Revocation {
    pub reader: sqlx::SqlitePool,
    pub grant: Grant,
    pub every: Duration,
}

impl Revocation {
    /// Returns once the credential has ended. A failed check is retried at
    /// the next interval.
    async fn ended(self) {
        loop {
            tokio::time::sleep(self.every).await;
            let Ok(mut conn) = self.reader.acquire().await else {
                continue;
            };
            if let Ok(true) = self.grant.ended(&mut conn).await {
                return;
            }
        }
    }
}

impl ReadStream {
    /// A download that ends with an error once `revocation` finds its
    /// credential revoked or expired. It is checked only while the stream is
    /// polled: a client that stopped reading is ended by the stall limit.
    pub fn new(
        pool: Arc<Pool>,
        version: FileVersionId,
        range: Range<u64>,
        permit: OwnedSemaphorePermit,
        revocation: Revocation,
    ) -> Self {
        let (mut sink, pipe) = tokio::io::duplex(PIPE_BYTES);
        let read: ReadFuture = Box::pin(async move {
            // `sink` is dropped when this future completes, which ends the pipe.
            tokio::select! {
                result = pool.read(version, range, &mut sink) => result,
                () = revocation.ended() => {
                    Err(PoolError::Fenced(FenceRejected::CredentialInvalid))
                }
            }
        });
        Self {
            read: Some(read),
            pipe,
            result: None,
            failure: None,
            buf: vec![0; PIPE_BYTES],
            done: false,
            _permit: permit,
        }
    }

    /// The pool error that ended the stream, once it yielded its error.
    pub fn take_failure(&mut self) -> Option<PoolError> {
        self.failure.take()
    }
}

impl Stream for ReadStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        if let Some(read) = this.read.as_mut()
            && let Poll::Ready(result) = read.as_mut().poll(cx)
        {
            this.read = None;
            this.result = Some(result);
        }
        let mut buf = ReadBuf::new(&mut this.buf);
        match Pin::new(&mut this.pipe).poll_read(cx, &mut buf) {
            Poll::Ready(Ok(())) if !buf.filled().is_empty() => {
                Poll::Ready(Some(Ok(Bytes::copy_from_slice(buf.filled()))))
            }
            Poll::Ready(Ok(())) => {
                // End of the pipe: the read future has completed.
                this.done = true;
                match this.result.take() {
                    Some(Ok(_)) => Poll::Ready(None),
                    Some(Err(e)) => {
                        let message = e.to_string();
                        this.failure = Some(e);
                        Poll::Ready(Some(Err(io::Error::other(message))))
                    }
                    None => Poll::Ready(Some(Err(io::Error::other(
                        "the read ended without a result",
                    )))),
                }
            }
            Poll::Ready(Err(e)) => {
                this.done = true;
                Poll::Ready(Some(Err(e)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tokio::io::AsyncReadExt;

    const IDLE: Duration = Duration::from_secs(60);

    /// A body that sends `first` and then nothing, never ending.
    fn stalling(first: &'static [u8]) -> Body {
        let once =
            futures_util::stream::once(async move { Ok::<_, io::Error>(Bytes::from(first)) });
        Body::from_stream(once.chain(futures_util::stream::pending()))
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stops_arriving_times_out() {
        let mut reader = BodyReader::new(stalling(b"abc"), IDLE);
        let mut buf = [0; 3];
        reader.read_exact(&mut buf).await.unwrap();
        let started = tokio::time::Instant::now();
        let error = reader.read(&mut buf).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), IDLE);
        assert!(reader.timed_out() && reader.ended());
    }

    #[tokio::test(start_paused = true)]
    async fn time_the_reader_is_not_asked_for_data_is_not_charged() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(1);
        let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let mut reader = BodyReader::new(body, IDLE);
        tx.send(Ok(Bytes::from_static(b"a"))).await.unwrap();
        let mut buf = [0; 1];
        reader.read_exact(&mut buf).await.unwrap();
        // The write path is busy elsewhere (backpressure) for much longer
        // than the limit; then the client goes on, within the limit.
        tokio::time::sleep(IDLE * 5).await;
        let sender = tokio::spawn(async move {
            tokio::time::sleep(IDLE / 2).await;
            tx.send(Ok(Bytes::from_static(b"b"))).await.unwrap();
        });
        reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"b");
        sender.await.unwrap();
        assert!(!reader.timed_out());
    }
}
