//! Adapter over [`aws_smithy_eventstream::frame::MessageFrameDecoder`]
//! for `application/vnd.amazon.eventstream` (Bedrock `ConverseStream`).
//!
//! The AWS SDK already ships a battle-tested decoder for this binary
//! framing (prelude + CRC + headers + payload + CRC) — there's no
//! reason to maintain our own. This module exists only to:
//!
//! 1. Iterate the decoder over a flat `&[u8]` (since the aggregator
//!    receives the buffered response body all at once, not as a
//!    streaming `Buf`).
//! 2. Project each decoded [`aws_smithy_types::event_stream::Message`]
//!    down to the slice the aggregator actually consumes — the string
//!    headers (Bedrock's `:event-type` / `:message-type` /
//!    `:content-type` are all strings) plus the raw payload bytes.
//!
//! Non-string header types (i32, timestamp, UUID, ...) surface as
//! [`EventStreamError::NonStringHeader`]. Bedrock's `ConverseStream`
//! wire contract only uses string headers; anything else either means
//! we're decoding the wrong service's stream or AWS shipped a new
//! header — both worth seeing on the span rather than silently
//! dropping.

use aws_smithy_eventstream::frame::{DecodedFrame, MessageFrameDecoder};
use aws_smithy_types::event_stream::HeaderValue;
use bytes::Buf;
use std::collections::HashMap;

/// Errors surfaced by [`decode_all`]. Either the smithy decoder
/// rejected a frame (CRC mismatch, malformed header, ...), the input
/// ended mid-frame, or a frame carried a header in a value type the
/// Bedrock wire contract doesn't use.
#[derive(Debug)]
pub enum EventStreamError {
    /// The smithy decoder returned an error on a frame.
    Decode(aws_smithy_eventstream::error::Error),
    /// Input ended with bytes that don't make up a complete frame —
    /// a truncated tail. The smithy decoder reports this as
    /// `Incomplete` without distinguishing "clean EOF" from "EOF
    /// mid-frame", so we surface it ourselves.
    Truncated,
    /// A header in a non-string `HeaderValue` variant (int / timestamp
    /// / uuid / ...). The Bedrock `ConverseStream` wire contract only
    /// uses string headers (`:event-type`, `:message-type`,
    /// `:content-type`, `:exception-type`). A non-string value either
    /// means we're parsing a different AWS service's event-stream or
    /// AWS shipped a new header on the Bedrock path — surface it
    /// rather than silently drop, so the gap doesn't go unseen.
    NonStringHeader { name: String },
}

impl std::fmt::Display for EventStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventStreamError::Decode(e) => write!(f, "decode: {e}"),
            EventStreamError::Truncated => f.write_str("truncated frame"),
            EventStreamError::NonStringHeader { name } => {
                write!(f, "non-string header value: {name}")
            }
        }
    }
}

/// One decoded event-stream frame. Bedrock only emits string-typed
/// headers; a non-string header on a Bedrock stream is treated as an
/// error by [`decode_all`] (see [`EventStreamError::NonStringHeader`]),
/// so by the time a frame surfaces here every header is a `String`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamFrame {
    pub headers: HashMap<String, String>,
    pub payload: Vec<u8>,
}

impl EventStreamFrame {
    /// Convenience: look up the `:event-type` header, which names the
    /// event variant (e.g. `"messageStart"`).
    pub fn event_type(&self) -> Option<&str> {
        self.headers.get(":event-type").map(String::as_str)
    }

    /// Convenience: look up the `:message-type` header. `"event"` is
    /// normal data; `"exception"` is an error frame.
    pub fn message_type(&self) -> Option<&str> {
        self.headers.get(":message-type").map(String::as_str)
    }
}

/// Decode every complete frame from `bytes`. On any frame-level error,
/// decoding stops and returns the frames parsed so far along with the
/// error — the aggregator can then surface what it has plus the parse
/// error.
pub fn decode_all(bytes: &[u8]) -> (Vec<EventStreamFrame>, Option<EventStreamError>) {
    let mut decoder = MessageFrameDecoder::new();
    let mut buf = bytes;
    let mut frames = Vec::new();
    loop {
        // Snapshot before the call: `decode_frame` advances `buf` as it
        // consumes bytes — including a partial prelude it stashes in
        // internal state — so checking `has_remaining()` *after* the
        // call would miss the "input ended exactly at a prelude
        // boundary" truncation case (buf is empty, but the decoder is
        // mid-frame). The reliable signal is whether we *entered* the
        // call with any bytes: in single-shot mode (the whole body in
        // one buffer) an `Incomplete` after non-empty input always
        // means the input doesn't carry a full frame.
        let had_bytes = buf.has_remaining();
        match decoder.decode_frame(&mut buf) {
            Ok(DecodedFrame::Complete(msg)) => {
                let mut headers = HashMap::with_capacity(msg.headers().len());
                for header in msg.headers() {
                    // Bedrock's `ConverseStream` wire contract uses
                    // string headers only. Anything else (int /
                    // timestamp / uuid / ...) is a wire-format anomaly
                    // worth surfacing — either we're decoding a
                    // different service's event-stream by mistake, or
                    // AWS added a new header we should learn about.
                    // Silently skipping would hide that gap from the
                    // span.
                    let HeaderValue::String(s) = header.value() else {
                        return (
                            frames,
                            Some(EventStreamError::NonStringHeader {
                                name: header.name().as_str().to_owned(),
                            }),
                        );
                    };
                    headers.insert(header.name().as_str().to_owned(), s.as_str().to_owned());
                }
                frames.push(EventStreamFrame {
                    headers,
                    payload: msg.payload().to_vec(),
                });
            }
            Ok(DecodedFrame::Incomplete) => {
                let err = had_bytes.then_some(EventStreamError::Truncated);
                return (frames, err);
            }
            Err(e) => return (frames, Some(EventStreamError::Decode(e))),
        }
    }
}

// =============================================================================
// Test helpers
// =============================================================================

#[cfg(test)]
pub(super) mod test_helpers {
    //! Frame builders for the unit tests below. Backed by
    //! [`aws_smithy_eventstream::frame::write_message_to`] so the
    //! encoder and decoder come from the same crate — no chance of
    //! drift between a hand-rolled encoder and the real wire format.

    use aws_smithy_eventstream::frame::write_message_to;
    use aws_smithy_types::event_stream::{Header, HeaderValue, Message};

    /// Build one event-stream frame with `:event-type` + `:message-type`
    /// = `event` string headers and a UTF-8 JSON payload. Returns the
    /// raw bytes ready to concatenate or send over the wire.
    pub fn build_event_frame(event_type: &str, payload_json: &str) -> Vec<u8> {
        build_frame(
            &[(":event-type", event_type), (":message-type", "event")],
            payload_json.as_bytes(),
        )
    }

    /// Lower-level builder: arbitrary list of string headers + raw
    /// payload bytes. Used by tests that need to construct exception
    /// frames or frames with custom headers.
    pub fn build_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut msg = Message::new(payload.to_vec());
        for (name, value) in headers {
            msg = msg.add_header(Header::new(
                (*name).to_owned(),
                HeaderValue::String((*value).to_owned().into()),
            ));
        }
        let mut out = Vec::new();
        // `write_message_to` only fails on I/O errors; writing into a
        // `Vec` is infallible.
        write_message_to(&msg, &mut out).expect("writing to a Vec cannot fail");
        out
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn decode_one_minimal_event_frame() {
        let bytes = build_event_frame("messageStart", r#"{"role":"assistant"}"#);
        let (frames, err) = decode_all(&bytes);
        assert!(err.is_none(), "unexpected error: {err:?}");
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!(f.event_type(), Some("messageStart"));
        assert_eq!(f.message_type(), Some("event"));
        assert_eq!(f.payload, br#"{"role":"assistant"}"#);
    }

    #[test]
    fn decode_multiple_concatenated_frames() {
        let mut bytes = build_event_frame("messageStart", r#"{"role":"assistant"}"#);
        bytes.extend(build_event_frame(
            "contentBlockDelta",
            r#"{"contentBlockIndex":0,"delta":{"text":"hi"}}"#,
        ));
        bytes.extend(build_event_frame(
            "messageStop",
            r#"{"stopReason":"end_turn"}"#,
        ));
        let (frames, err) = decode_all(&bytes);
        assert!(err.is_none());
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].event_type(), Some("messageStart"));
        assert_eq!(frames[1].event_type(), Some("contentBlockDelta"));
        assert_eq!(frames[2].event_type(), Some("messageStop"));
    }

    #[test]
    fn decode_exception_frame() {
        // Exception frames use `:message-type = "exception"` and a
        // different `:exception-type` tag instead of `:event-type`.
        let frame = build_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "throttlingException"),
                (":content-type", "application/json"),
            ],
            br#"{"message":"slow down"}"#,
        );
        let (frames, err) = decode_all(&frame);
        assert!(err.is_none());
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].message_type(), Some("exception"));
        assert_eq!(
            frames[0].headers.get(":exception-type").map(String::as_str),
            Some("throttlingException"),
        );
    }

    #[test]
    fn truncated_frame_returns_error() {
        let mut bytes = build_event_frame("messageStart", r#"{"role":"x"}"#);
        // Lop off the trailing message CRC + a few payload bytes so
        // the decoder reports the leftover as incomplete.
        bytes.truncate(bytes.len() - 5);
        let (frames, err) = decode_all(&bytes);
        assert!(frames.is_empty());
        assert!(err.is_some(), "expected truncation error");
    }

    #[test]
    fn corrupt_message_crc_returns_error() {
        let mut bytes = build_event_frame("messageStart", r#"{"role":"x"}"#);
        // Corrupt one byte of the message CRC (last 4 bytes).
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let (frames, err) = decode_all(&bytes);
        assert!(frames.is_empty());
        assert!(err.is_some(), "expected CRC mismatch error");
    }

    #[test]
    fn non_string_header_returns_error() {
        // Regression: Bedrock's wire contract is string-headers-only.
        // If a non-string header arrives (here, a synthetic int) we
        // surface it as `NonStringHeader` instead of silently dropping
        // — silent drop hides either a misrouted decode path or a new
        // AWS header we haven't accounted for.
        use aws_smithy_eventstream::frame::write_message_to;
        use aws_smithy_types::event_stream::{Header, HeaderValue, Message};

        let msg = Message::new(b"{}".to_vec())
            .add_header(Header::new(
                ":event-type",
                HeaderValue::String("foo".into()),
            ))
            .add_header(Header::new(":sequence", HeaderValue::Int32(42)));
        let mut bytes = Vec::new();
        write_message_to(&msg, &mut bytes).expect("writing to Vec cannot fail");

        let (frames, err) = decode_all(&bytes);
        assert!(frames.is_empty());
        assert!(
            matches!(
                err,
                Some(EventStreamError::NonStringHeader { ref name }) if name == ":sequence"
            ),
            "expected NonStringHeader for `:sequence`, got {err:?}",
        );
    }

    #[test]
    fn truncated_exactly_after_prelude_returns_error() {
        // Regression: `MessageFrameDecoder` consumes the 12-byte
        // prelude into internal state when it can't yet decode a full
        // frame. If we trusted only `buf.has_remaining()` after the
        // call, a stream that ended exactly at the prelude boundary
        // would look like a clean EOF — and the aggregator would
        // mislabel a cut-off response as a successful Stop. We pre-
        // snapshot `has_remaining()` so this case surfaces as
        // truncation instead.
        let mut bytes = build_event_frame("messageStart", r#"{"role":"x"}"#);
        bytes.truncate(12);
        let (frames, err) = decode_all(&bytes);
        assert!(frames.is_empty());
        assert!(
            matches!(err, Some(EventStreamError::Truncated)),
            "expected Truncated, got {err:?}",
        );
    }
}
