//! Generic Server-Sent Events tokenizer per the [WHATWG SSE spec][spec].
//!
//! [spec]: https://html.spec.whatwg.org/multipage/server-sent-events.html
//!
//! We parse a buffered SSE payload (the tee'd response body from §7) into a
//! `Vec<SseEvent>`. The tokenizer is deliberately permissive — it follows
//! the spec's "ignore unknown fields" rule and skips comment lines (lines
//! beginning with `:`). Aggregation of OpenAI / Anthropic event semantics
//! is done by the per-provider parsers; this module is purely lexical.
//!
//! ## Format
//!
//! Events are separated by blank lines. Each event consists of one or more
//! `field: value` lines:
//!
//! ```text
//! event: message_start
//! data: {"type": "...", ...}
//!
//! data: {"type": "...", ...}
//! data: {"type": "...", ...}
//! ```
//!
//! Multiple `data:` lines within a single event are joined with `\n` per
//! spec. Other fields (`event`, `id`, `retry`) take the last value. Unknown
//! fields are silently ignored.

/// One parsed SSE event. `data` is the joined payload across all `data:`
/// lines in the event; `event` is the optional event-name field; `id` is
/// the optional last-event-id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

/// Parse a buffered SSE payload. Always returns successfully — non-UTF-8
/// bytes are best-effort decoded (lossy), and malformed lines are skipped.
/// The expected source is the tee'd response buffer (§7), so we accept
/// whatever bytes flowed through.
pub fn parse_events(bytes: &[u8]) -> Vec<SseEvent> {
    // Lossy UTF-8 decode: a malformed byte becomes U+FFFD. SSE bodies are
    // canonically UTF-8 (text/event-stream defaults to UTF-8 per spec); a
    // non-UTF-8 byte is almost certainly a transport bug.
    let text = String::from_utf8_lossy(bytes);
    let mut events = Vec::new();
    let mut current = SseEvent::default();
    let mut have_data = false;
    let mut have_field = false;

    // Split on `\n`; trim a trailing `\r` for CRLF line endings.
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if line.is_empty() {
            // Dispatch event on blank line.
            if have_field || have_data {
                events.push(std::mem::take(&mut current));
                have_data = false;
                have_field = false;
            }
            continue;
        }

        if line.starts_with(':') {
            // Comment line; ignore.
            continue;
        }

        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            // Per spec, a field with no colon has the whole line as the
            // field name and an empty value. We don't care about empty
            // values (no field of interest is meaningful empty), so skip.
            None => continue,
        };

        match field {
            "event" => {
                current.event = Some(value.to_owned());
                have_field = true;
            }
            "data" => {
                if have_data {
                    current.data.push('\n');
                }
                current.data.push_str(value);
                have_data = true;
            }
            "id" => {
                current.id = Some(value.to_owned());
                have_field = true;
            }
            // `retry` and unknown fields silently ignored.
            _ => {}
        }
    }

    // A trailing event without a final blank line is still emitted (some
    // upstreams omit the trailing `\n\n`).
    if have_field || have_data {
        events.push(current);
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_event_with_one_data_line() {
        let bytes = b"data: hello\n\n";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert!(events[0].event.is_none());
    }

    #[test]
    fn multiple_data_lines_joined_with_newline() {
        let bytes = b"data: line1\ndata: line2\ndata: line3\n\n";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2\nline3");
    }

    #[test]
    fn multiple_events_separated_by_blank_lines() {
        let bytes = b"data: a\n\ndata: b\n\ndata: c\n\n";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].data, "a");
        assert_eq!(events[1].data, "b");
        assert_eq!(events[2].data, "c");
    }

    #[test]
    fn event_field_takes_last_value() {
        let bytes = b"event: alpha\ndata: x\nevent: beta\n\n";
        let events = parse_events(bytes);
        assert_eq!(events[0].event.as_deref(), Some("beta"));
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn comment_lines_ignored() {
        let bytes = b": this is a comment\ndata: real\n\n";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "real");
    }

    #[test]
    fn unknown_fields_ignored() {
        let bytes = b"data: payload\nweather: sunny\nretry: 1000\n\n";
        let events = parse_events(bytes);
        assert_eq!(events[0].data, "payload");
    }

    #[test]
    fn crlf_line_endings_handled() {
        let bytes = b"event: m\r\ndata: hello\r\n\r\n";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("m"));
        assert_eq!(events[0].data, "hello");
    }

    #[test]
    fn missing_space_after_colon_ok() {
        let bytes = b"data:no-leading-space\n\n";
        let events = parse_events(bytes);
        assert_eq!(events[0].data, "no-leading-space");
    }

    #[test]
    fn trailing_event_without_blank_line() {
        let bytes = b"data: a\n\ndata: b";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].data, "b");
    }

    #[test]
    fn empty_input_yields_no_events() {
        assert!(parse_events(b"").is_empty());
        assert!(parse_events(b"\n\n\n").is_empty());
    }

    #[test]
    fn id_field_captured() {
        let bytes = b"id: 42\ndata: x\n\n";
        let events = parse_events(bytes);
        assert_eq!(events[0].id.as_deref(), Some("42"));
    }

    #[test]
    fn openai_done_sentinel_round_trips_as_data() {
        // OpenAI signals end-of-stream with `data: [DONE]`. Our tokenizer
        // produces it as just another event with data="[DONE]"; the
        // per-provider parser is responsible for skipping the sentinel.
        let bytes = b"data: {\"x\":1}\n\ndata: [DONE]\n\n";
        let events = parse_events(bytes);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"x\":1}");
        assert_eq!(events[1].data, "[DONE]");
    }
}
