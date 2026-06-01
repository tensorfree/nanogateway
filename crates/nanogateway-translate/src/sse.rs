use bytes::Bytes;

use crate::TranslateError;

/// Stateful transducer for translating SSE response streams.
///
/// The dispatcher creates one transducer per request via
/// [`Translator::streaming_response_transducer`](crate::Translator::streaming_response_transducer),
/// then drives it: every upstream chunk goes through `feed`, and at end of
/// stream `finish` flushes any buffered tail. Each call returns zero or
/// more output chunks shaped for `kind_in`; the dispatcher forwards them
/// to the client and writes them to the tee for cache/OTel.
///
/// Identity's transducer (private to this crate) returns each `feed` input
/// verbatim and emits nothing at `finish`. It is never reached on today's
/// hot path because `nanogateway::upstream::commit_attempt` short-circuits
/// Identity before touching the trait; it exists to keep the contract
/// honest for direct unit tests and future compositional use (v3).
pub trait SseResponseTransducer: Send {
    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Bytes>, TranslateError>;
    fn finish(&mut self) -> Result<Vec<Bytes>, TranslateError>;
}
