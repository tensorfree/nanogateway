//! Rate limiting runtime for nanogateway.
//!
//! Configuration types live in [`nanogateway_config`]; this crate adds the
//! request-time tree walking, key serialization, storage backend trait, and
//! manager that orchestrates pre/post hooks.

pub mod align;
pub mod backend;
pub mod error;
pub mod manager;
pub mod scope;

pub use backend::{
    BackendError, BucketParams, ConsumeLabel, ConsumeReceipt, ConsumeRequest, RateLimitBackend,
};
pub use error::{Exceeded, RateLimitError};
pub use manager::{RateLimitManager, ResponseTokenUsage, Ticket};
pub use scope::{Authenticated, KEY_PREFIX, MatchedBucket, RequestContext, applicable_buckets};
