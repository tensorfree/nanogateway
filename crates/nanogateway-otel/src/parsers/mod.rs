//! Per-provider parsers.
//!
//! Each submodule supplies three mirror types (request, non-streaming
//! response, streaming response) and `LooseParseFromBytes` +
//! `IntoGenAi<RequestParts | ResponseParts>` impls on each. The
//! `TypedExtractor` adapter from [`crate::extractor`] turns those into a
//! single `LooseExtractor` registered against a `SpecialRoute` variant.
//!
//! v1 ships parsers for OpenAI Chat Completions and Anthropic Messages — see
//! design doc §16, PRs 7–10. Bedrock Converse / Google `generate_content` /
//! OpenAI Responses parsers are v2.

pub mod anthropic_messages;
pub mod openai_chat;
