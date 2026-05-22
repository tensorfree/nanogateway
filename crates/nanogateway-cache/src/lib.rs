//! Inference response cache for nanogateway.
//!
//! Stores byte-identical upstream responses keyed by a hash of the outbound
//! upstream request (URL + filtered headers + body) so identical inbound
//! requests can be served from a fast store, skipping the upstream call
//! entirely.
//!
//! The crate is structured to mirror [`nanogateway_rate_limiting`]:
//!
//! - [`CacheBackend`] is the storage trait; [`ValkeyCacheBackend`] is the
//!   only MVP impl.
//! - [`build_cache_key`] is pure; the gateway computes the key at the
//!   upstream-send choke point in [`crate::backend`]-independent code.
//! - Configuration types live in [`nanogateway_config::CacheConfig`].
//!
//! Cache reads happen *before* the rate-limit pre-check, so cache hits do not
//! debit `requests_per_X` / `tokens_per_X` buckets. Cache writes happen *after*
//! the response has been fully forwarded to the client, via the same OTel
//! body-capture tee, so writes never add latency to the response path.

pub mod backend;
pub mod key;

pub use backend::{
    CacheBackend, CacheBackendError, CacheEntry,
    valkey::{ValkeyCacheBackend, ValkeyCacheConnectOptions},
};
pub use key::{CACHE_KEY_HEADER_DENYLIST, CACHE_KEY_PREFIX, build_cache_key};
