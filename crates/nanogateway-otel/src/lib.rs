//! OTel GenAI exporter for nanogateway.
//!
//! v1 surface (PR 2 of 12 — see `docs/otel-genai-exports.md` §16):
//!
//! - [`Loose<T>`](loose::Loose) — always-success carrier for the loose-parsing
//!   pipeline. Failures accumulate in a side-channel `Vec<ParseError>`.
//! - [`LooseParseFromBytes`](extractor::LooseParseFromBytes) +
//!   [`IntoGenAi`](extractor::IntoGenAi) — the two parser stages.
//! - [`LooseExtractor`](extractor::LooseExtractor) — the proxy-facing dispatch
//!   trait; built-ins are [`TypedExtractor`](extractor::TypedExtractor)
//!   compositions of the two stages.
//! - [`RequestParts`](parts::RequestParts) /
//!   [`ResponseParts`](parts::ResponseParts) — OTel-shaped output of the
//!   pipeline that span emission code reads when populating `gen_ai.*`
//!   attributes.
//!
//! Parsers (`parsers::openai_chat`, `parsers::anthropic_messages`) are
//! placeholders in this PR and will be filled in PRs 7, 9, and 10. Subscriber
//! wiring, the response-stream tee, the trace-context middleware, and the
//! exporter pipeline land in subsequent PRs.

pub mod extractor;
pub mod loose;
pub mod parsers;
pub mod parts;

pub use extractor::{IntoGenAi, LooseExtractor, LooseParseFromBytes, TypedExtractor};
pub use loose::{Loose, ParseError, ParseErrorKind, ParseStage};
pub use parts::{RequestParts, ResponseParts, SamplingParams, TokenUsage};
