//! Response-body tee per §7 of the design doc.
//!
//! Wraps an upstream byte stream so each chunk forwards to the client AND
//! accumulates into a buffer. When the stream ends — successfully, on
//! upstream error, or because the client disconnected — a oneshot fires
//! with the captured body for a separate parse-and-record task to consume.
//!
//! Three captured states (`CapturedBody`):
//!
//! - **`Full`** — stream ended normally; the buffer holds the full body.
//! - **`Dropped`** — accumulated bytes exceeded the configured cap; the
//!   buffer is dropped entirely. Callers record
//!   `nanogateway.otel.body_dropped = true` and skip content recording.
//! - **`ClientDisconnected`** — the wrapper was dropped before observing
//!   end-of-stream. Buffer holds whatever bytes flowed before disconnect;
//!   parsers may still recover useful data (a complete JSON response that
//!   arrived just before the client closed).
//!
//! The tee NEVER blocks the client — accumulation is synchronous in
//! `poll_next` and adds only memcpy overhead.

use bytes::Bytes;
use futures_util::Stream;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::oneshot;

/// Buffered upstream body, plus discriminant for the lifecycle state when
/// it terminated. Sent on the oneshot once the underlying stream ends or
/// the wrapper is dropped (whichever happens first).
#[derive(Debug)]
pub enum CapturedBody {
    /// Stream completed normally; full body is buffered.
    Full(Bytes),
    /// Cumulative bytes exceeded the cap. The buffer was dropped to keep
    /// memory bounded; record `nanogateway.otel.body_dropped = true`.
    /// `client_disconnected` is `true` when the wrapper was also dropped
    /// before observing end-of-stream — over-cap and disconnect aren't
    /// mutually exclusive, and the recording layer needs both signals.
    Dropped { client_disconnected: bool },
    /// The wrapper was dropped before the stream finished — the client
    /// closed the connection. Whatever was buffered up to that point is
    /// returned; some parsers can still recover useful content.
    ClientDisconnected { partial: Bytes },
}

impl CapturedBody {
    /// Bytes available for parsing, regardless of cause-of-end.
    /// Returns an empty slice when the buffer was dropped over cap.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Full(b) | Self::ClientDisconnected { partial: b } => b,
            Self::Dropped { .. } => &[],
        }
    }

    /// `true` iff the cap was exceeded.
    pub fn was_dropped(&self) -> bool {
        matches!(self, Self::Dropped { .. })
    }

    /// `true` iff the client closed before stream end (including the
    /// over-cap-and-disconnected case).
    pub fn client_disconnected(&self) -> bool {
        matches!(
            self,
            Self::ClientDisconnected { .. }
                | Self::Dropped {
                    client_disconnected: true
                }
        )
    }
}

/// Tee wrapper around a byte stream. Forwards chunks unchanged to the
/// consumer (axum's `Body::from_stream`) and accumulates a copy in a
/// bounded buffer for offline parsing.
pub struct TeeStream<S> {
    inner: S,
    buffer: Vec<u8>,
    cap: usize,
    over_cap: bool,
    finished: bool,
    completion: Option<oneshot::Sender<CapturedBody>>,
}

impl<S> TeeStream<S> {
    fn signal(&mut self, body: CapturedBody) {
        if let Some(tx) = self.completion.take() {
            // Receiver may have been dropped — ignore SendError.
            let _ = tx.send(body);
        }
    }
}

impl<S, E> Stream for TeeStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_next(cx);
        match &result {
            Poll::Ready(Some(Ok(bytes))) => {
                if !this.over_cap {
                    if this.buffer.len() + bytes.len() > this.cap {
                        // Drop everything; we'll fire `Dropped` on completion.
                        this.over_cap = true;
                        this.buffer.clear();
                        this.buffer.shrink_to_fit();
                    } else {
                        this.buffer.extend_from_slice(bytes);
                    }
                }
            }
            // Upstream error or end-of-stream: fire whatever we have. On
            // an error the reqwest stream surfaces it to the client too.
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                if !this.finished {
                    this.finished = true;
                    let body = if this.over_cap {
                        CapturedBody::Dropped {
                            client_disconnected: false,
                        }
                    } else {
                        CapturedBody::Full(Bytes::from(std::mem::take(&mut this.buffer)))
                    };
                    this.signal(body);
                }
            }
            Poll::Pending => {}
        }
        result
    }
}

impl<S> Drop for TeeStream<S> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // Stream ended via Drop, not via Ready(None) — the consumer (axum,
        // ultimately the client) gave up before the upstream finished
        // streaming. When over-cap, we still flag `client_disconnected`
        // so traces of over-cap responses where the client gave up mid-
        // stream stay distinguishable from over-cap responses that
        // finished normally upstream.
        let body = if self.over_cap {
            CapturedBody::Dropped {
                client_disconnected: true,
            }
        } else {
            CapturedBody::ClientDisconnected {
                partial: Bytes::from(std::mem::take(&mut self.buffer)),
            }
        };
        self.signal(body);
    }
}

/// Wrap an upstream byte stream with a tee.
///
/// Returns the wrapper (hand to `axum::body::Body::from_stream`) and a
/// receiver that resolves with [`CapturedBody`] when the stream terminates
/// for any reason. When the receiver's other end drops without firing,
/// `await` resolves to `Err(_)`; treat that as "no body recorded" and skip
/// content attributes.
pub fn tee_stream<S, E>(inner: S, cap: usize) -> (TeeStream<S>, oneshot::Receiver<CapturedBody>)
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    let (tx, rx) = oneshot::channel();
    let stream = TeeStream {
        inner,
        buffer: Vec::new(),
        cap,
        over_cap: false,
        finished: false,
        completion: Some(tx),
    };
    (stream, rx)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream::{self, StreamExt};

    fn ok_chunks(chunks: Vec<&'static [u8]>) -> impl Stream<Item = Result<Bytes, ()>> + Unpin {
        stream::iter(
            chunks
                .into_iter()
                .map(|b| Ok::<_, ()>(Bytes::from_static(b))),
        )
    }

    #[tokio::test]
    async fn forwards_and_captures_full_body() {
        let upstream = ok_chunks(vec![b"hello, ", b"world"]);
        let (mut tee, rx) = tee_stream(upstream, 1024);

        let mut forwarded = Vec::new();
        while let Some(chunk) = tee.next().await {
            forwarded.extend_from_slice(&chunk.unwrap());
        }
        drop(tee);

        let captured = rx.await.expect("oneshot fires");
        match captured {
            CapturedBody::Full(b) => assert_eq!(&b[..], b"hello, world"),
            other => panic!("expected Full, got {other:?}"),
        }
        assert_eq!(&forwarded[..], b"hello, world");
    }

    #[tokio::test]
    async fn drops_buffer_above_cap() {
        let upstream = ok_chunks(vec![b"aaaa", b"bbbb", b"cccc"]);
        // Cap of 6 — second chunk pushes over.
        let (mut tee, rx) = tee_stream(upstream, 6);

        let mut forwarded = Vec::new();
        while let Some(chunk) = tee.next().await {
            forwarded.extend_from_slice(&chunk.unwrap());
        }
        drop(tee);

        let captured = rx.await.unwrap();
        // Stream finished normally; the client did not disconnect.
        assert!(matches!(
            captured,
            CapturedBody::Dropped {
                client_disconnected: false
            }
        ));
        assert!(captured.was_dropped());
        assert!(!captured.client_disconnected());
        // Forwarded stream is unaffected — client still got everything.
        assert_eq!(&forwarded[..], b"aaaabbbbcccc");
    }

    #[tokio::test]
    async fn over_cap_with_client_disconnect_preserves_both_signals() {
        // Push past the cap, then drop without polling to end-of-stream:
        // the disconnect signal must survive alongside the over-cap drop.
        let upstream = ok_chunks(vec![b"aaaa", b"bbbb", b"cccc"]);
        let (mut tee, rx) = tee_stream(upstream, 6);

        // Pull two chunks — the second pushes over cap.
        let _ = tee.next().await.unwrap().unwrap();
        let _ = tee.next().await.unwrap().unwrap();
        // Drop before observing end-of-stream.
        drop(tee);

        let captured = rx.await.unwrap();
        assert!(matches!(
            captured,
            CapturedBody::Dropped {
                client_disconnected: true
            }
        ));
        assert!(captured.was_dropped());
        assert!(captured.client_disconnected());
    }

    #[tokio::test]
    async fn client_disconnect_yields_partial() {
        // Simulate disconnect by dropping the wrapper before pulling all chunks.
        let upstream = ok_chunks(vec![b"chunk1 ", b"chunk2 ", b"chunk3"]);
        let (mut tee, rx) = tee_stream(upstream, 1024);

        // Pull only the first chunk.
        let first = tee.next().await.unwrap().unwrap();
        assert_eq!(&first[..], b"chunk1 ");
        // Drop without polling further.
        drop(tee);

        let captured = rx.await.unwrap();
        match captured {
            CapturedBody::ClientDisconnected { partial } => {
                assert_eq!(&partial[..], b"chunk1 ");
            }
            other => panic!("expected ClientDisconnected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn upstream_error_signals_completion() {
        // Stream of [Ok, Err]. After the Err is observed, the tee signals with
        // whatever it captured up to that point.
        let stream = stream::iter(vec![
            Ok::<_, &'static str>(Bytes::from_static(b"partial")),
            Err::<Bytes, _>("upstream blew up"),
        ]);
        let (mut tee, rx) = tee_stream(stream, 1024);

        let _ok = tee.next().await.unwrap().unwrap();
        let err = tee.next().await.unwrap();
        assert!(err.is_err());
        // Even though the consumer keeps the wrapper alive, the error path
        // already signaled completion — the disconnect Drop branch is a no-op.
        drop(tee);

        let captured = rx.await.unwrap();
        match captured {
            CapturedBody::Full(b) => assert_eq!(&b[..], b"partial"),
            other => panic!("expected Full, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn empty_stream_signals_full_empty() {
        let upstream = ok_chunks(vec![]);
        let (mut tee, rx) = tee_stream(upstream, 1024);
        assert!(tee.next().await.is_none());
        drop(tee);
        match rx.await.unwrap() {
            CapturedBody::Full(b) => assert!(b.is_empty()),
            other => panic!("expected Full(empty), got {other:?}"),
        }
    }

    #[test]
    fn captured_body_helpers() {
        let full = CapturedBody::Full(Bytes::from_static(b"x"));
        assert_eq!(full.bytes(), b"x");
        assert!(!full.was_dropped());
        assert!(!full.client_disconnected());

        let dropped = CapturedBody::Dropped {
            client_disconnected: false,
        };
        assert_eq!(dropped.bytes(), b"");
        assert!(dropped.was_dropped());
        assert!(!dropped.client_disconnected());

        let dropped_disc = CapturedBody::Dropped {
            client_disconnected: true,
        };
        assert!(dropped_disc.was_dropped());
        assert!(dropped_disc.client_disconnected());

        let disc = CapturedBody::ClientDisconnected {
            partial: Bytes::from_static(b"abc"),
        };
        assert_eq!(disc.bytes(), b"abc");
        assert!(disc.client_disconnected());
    }
}
