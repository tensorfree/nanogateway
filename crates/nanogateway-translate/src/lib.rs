//! Cross-schema translation between LLM gateway request/response shapes.
//!
//! The gateway routes an inbound request — identified by its URL `kind_in`
//! ([`nanogateway_config::SpecialRouteKind`]) — through a routing entry to a
//! provider's `special_route` whose `kind_out` may differ. When `kind_in !=
//! kind_out`, a [`Translator`] reshapes the request body before it reaches
//! the upstream, and the 2xx response on the way back, so the client only
//! ever sees `kind_in`-shaped bytes.
//!
//! v1 surface: trait + registry + [`Identity`] (the `kind_in == kind_out`
//! passthrough that also absorbs today's `model` rewrite step). Non-Identity
//! translators land in a follow-up.
//!
//! The registry is the compile-time [`resolve`] function. A request whose
//! `(kind_in, kind_out)` pair has no entry is rejected by the gateway at
//! dispatch time; see [`resolve`] for the exact rule.

mod binding;
mod ctx;
mod error;
mod identity;
mod registry;
mod response;
mod rewrite;
mod sse;
mod translator;

pub use binding::Translation;
pub use ctx::TranslateCtx;
pub use error::TranslateError;
pub use identity::Identity;
pub use registry::resolve;
pub use response::{TranslatedJsonResponse, TranslatedRequest};
pub use rewrite::strip_gateway_prefix;
pub use sse::SseResponseTransducer;
pub use translator::Translator;
