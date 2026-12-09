//! Lingering close for refused uploads (ADR 0011 section 4).
//!
//! A response sent while the client is still sending its body, followed by
//! closing the connection, can be lost: the unread bytes make the close a
//! TCP reset, which can discard the response before the client reads it.
//! Clients that send the whole body before reading (rclone) then see a
//! broken connection instead of the status, or hang when something between
//! them and the server does not pass the reset on (Windows clients through
//! WSL2's localhost forwarding). As nginx and Apache do, the server reads
//! and discards the rest of the body first, for a bounded time, then
//! answers; the connection can then even be reused.
//!
//! Only after authentication: an unauthenticated client gets no reading on
//! its behalf.

use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use futures_util::StreamExt;

/// The longest a refused body is read in total (nginx's `lingering_time`).
pub const LINGER_TOTAL: Duration = Duration::from_secs(30);

/// The longest the client may pause sending (nginx's `lingering_timeout`).
pub const LINGER_IDLE: Duration = Duration::from_secs(5);

/// Whether the client waits for `100 Continue` before sending its body.
pub fn expects_continue(headers: &HeaderMap) -> bool {
    headers
        .get(header::EXPECT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("100-continue"))
}

/// Reads and discards what is left of `body`, within [`LINGER_TOTAL`] and
/// [`LINGER_IDLE`]. Returns whether the body ended (an error ends it too).
/// Leftover data is dropped with the stream; hyper then closes the
/// connection as before.
pub async fn discard(body: BodyDataStream) -> bool {
    discard_within(body, LINGER_TOTAL, LINGER_IDLE).await
}

async fn discard_within(mut body: BodyDataStream, total: Duration, idle: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + total;
    loop {
        let wait = (tokio::time::Instant::now() + idle).min(deadline);
        match tokio::time::timeout_at(wait, body.next()).await {
            Ok(Some(Ok(_))) => {}
            Ok(None | Some(Err(_))) => return true,
            Err(_) => return false,
        }
    }
}

/// `response` for a request refused before its body was read: the body is
/// discarded first, unless the client waits for `100 Continue` (reading
/// would ask it to send what it offered to hold back).
pub async fn refuse(headers: &HeaderMap, body: Body, response: Response) -> Response {
    if !expects_continue(headers) {
        discard(body.into_data_stream()).await;
    }
    response
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use axum::body::Bytes;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counted(chunks: usize, then_pending: bool) -> (Body, Arc<AtomicUsize>) {
        let read = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&read);
        let stream = futures_util::stream::iter(0..chunks)
            .map(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::io::Error>(Bytes::from_static(&[0; 1024]))
            })
            .chain(futures_util::stream::poll_fn(move |_| {
                if then_pending {
                    std::task::Poll::Pending
                } else {
                    std::task::Poll::Ready(None)
                }
            }));
        (Body::from_stream(stream), read)
    }

    #[tokio::test]
    async fn the_rest_of_a_body_is_read_to_its_end() {
        let (body, read) = counted(500, false);
        assert!(discard(body.into_data_stream()).await);
        assert_eq!(read.load(Ordering::SeqCst), 500);
    }

    const MS: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn a_stalled_body_is_given_up_after_the_idle_time() {
        let (body, read) = counted(3, true);
        let started = std::time::Instant::now();
        assert!(!discard_within(body.into_data_stream(), 2000 * MS, 100 * MS).await);
        assert_eq!(read.load(Ordering::SeqCst), 3);
        let took = started.elapsed();
        assert!(took >= 100 * MS && took < 1000 * MS, "{took:?}");
    }

    #[tokio::test]
    async fn a_slow_body_is_given_up_after_the_total_time() {
        // A chunk every 40 ms: never idle for 100 ms, stopped at 300 ms.
        let stream = futures_util::stream::unfold((), |()| async {
            tokio::time::sleep(40 * MS).await;
            Some((Ok::<_, std::io::Error>(Bytes::from_static(b"x")), ()))
        });
        let started = std::time::Instant::now();
        let body = Body::from_stream(stream).into_data_stream();
        assert!(!discard_within(body, 300 * MS, 100 * MS).await);
        let took = started.elapsed();
        assert!(took >= 300 * MS && took < 1500 * MS, "{took:?}");
    }

    #[tokio::test]
    async fn a_client_waiting_for_continue_is_not_read() {
        let (body, read) = counted(10, false);
        let mut headers = HeaderMap::new();
        headers.insert(header::EXPECT, "100-Continue".parse().unwrap());
        let response = refuse(&headers, body, Response::default()).await;
        assert_eq!(response.status(), 200);
        assert_eq!(read.load(Ordering::SeqCst), 0);
        let (body, read) = counted(10, false);
        refuse(&HeaderMap::new(), body, Response::default()).await;
        assert_eq!(read.load(Ordering::SeqCst), 10);
    }
}
