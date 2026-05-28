//! Cost & Usage — Tag, Usage, (TODO) CostCategory.
//!
//! Per cost-and-usage.md: Tag is client-supplied, advisory. `Usage` is the
//! *enrichment* fact extracted from a response — token counts. It is NOT part
//! of the call body; it's metadata the pipeline attaches by observing the
//! response. This is the heart of the gateway's real job: **enrichment**, not
//! transformation. (See `tour/02-enrichment.md`.)

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::names::{TagKey, TagValue};

/// Client-supplied tags on a call. Ordered by key for deterministic
/// serialization in audit envelopes and fixture replay.
pub type Tags = BTreeMap<TagKey, TagValue>;

/// Token usage — the canonical enrichment extracted from a response.
///
/// Wire-format-specific extraction (each Provider reports usage differently)
/// is the `extract-usage` Middleware's job; it normalizes into this one type.
/// Downstream Middlewares (`pricing`, `attribution`, `audit`) consume `Usage`
/// without knowing which vendor produced it — that's the enrichment contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub tokens_cached: u32,
}
