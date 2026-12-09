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

use axum::body::{Body, BodyDataStream, Bytes};
use futures_util::{Stream, StreamExt};
use tokio::io::{AsyncRead, DuplexStream, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;

use crate::namespace::FileVersionId;
use crate::storage::pool::{Pool, PoolError};

/// Bytes the download pipe buffers between the read and the response.
const PIPE_BYTES: usize = 64 * 1024;

/// An upload body as a byte reader. A body error (for example the client
/// disconnecting) surfaces as a read error, which makes the write abort.
pub struct BodyReader {
    stream: BodyDataStream,
    chunk: Bytes,
    polled: bool,
    ended: bool,
}

impl BodyReader {
    pub fn new(body: Body) -> Self {
        Self {
            stream: body.into_data_stream(),
            chunk: Bytes::new(),
            polled: false,
            ended: false,
        }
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
            match ready!(this.stream.poll_next_unpin(cx)) {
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

impl ReadStream {
    pub fn new(
        pool: Arc<Pool>,
        version: FileVersionId,
        range: Range<u64>,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        let (mut sink, pipe) = tokio::io::duplex(PIPE_BYTES);
        let read: ReadFuture = Box::pin(async move {
            // `sink` is dropped when this future completes, which ends the pipe.
            pool.read(version, range, &mut sink).await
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
