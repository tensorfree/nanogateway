//! Usage — the post-effect enrichment sink (the response-side half of the
//! usage lifecycle; see `USAGE-COST-PLAN.md`).
//!
//! `usage` reads token counts off the **answer** at end-of-stream and emits
//! a [`UsageRecord`] to a [`UsageSink`]. The sink is a PORT (mirrors the directory /
//! credential / cache ports): an in-memory one for tests (readable after the body
//! drains), a log/metrics one in production. Pricing will add a parallel `CostSink`
//! fed from the same chain — usage → cost, one sink per stage.
//!
//! This is the *post-Forward* observable: usage doesn't exist on the decision path
//! (no answer yet), so it never appears in `evaluate`'s steps — it materializes here,
//! as a record, only once the call has actually answered.

use std::any::Any;

use serde::Serialize;

use crate::core::runtime::capability::Capability;
use crate::core::runtime::context::ContextValue;
use crate::domain::auth::IdentityId;
use crate::domain::cost::Usage;
use crate::domain::names::CallId;
use crate::domain::targets::ModelId;

/// The capability `usage` **provides** and `pricing` **requires** — the dependency edge
/// that forces `usage` to run before `pricing`. It lives HERE, at the usage feature
/// boundary, not in core: the core owns no feature-specific token. (Convention:
/// `namespace.concept` — the `usage` feature, not `core`.)
pub const USAGE_EXTRACTED: Capability = Capability("usage.extracted");

/// `Usage` as a context value carried on the OPEN `Extensions` map — the same path
/// `pricing`'s `Cost` rides. `Usage` is *observability*, a plugin-feature value, not
/// core auth/identity domain — so it lives in `Extensions`, NOT as a dedicated
/// `ContextUpdate` variant + `ctx.usage` field. `usage` puts it; `pricing`
/// (and later `audit`) reads it by type. This is why adding usage costs the core
/// nothing: the wrapper + `ContextValue` impl live here, in the feature's own module.
/// (`domain::cost::Usage` stays a pure data type — the lowest layer never depends on
/// the runtime; the wrapper is what bridges it onto the runtime's open seam.)
#[derive(Debug, Clone, Copy)]
pub struct UsageValue(pub Usage);

impl ContextValue for UsageValue {
    fn kind(&self) -> &'static str {
        // The `usage` feature's namespace (matching its `usage.extracted` capability) — NOT
        // `core.*`: `UsageValue` lives in this plugin module, so it carries the plugin's name,
        // like `pricing.cost`. (`Usage` itself is pure domain data; this wrapper is the feature.)
        "usage.value/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self.0).unwrap_or(serde_json::Value::Null)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One usage row — the materialized result of the post-effect `usage`
/// action, attributed to the Execution Context (who / which model). This is what a
/// test asserts to "see the post-Forward action": the tokens, against the caller.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UsageRecord {
    pub call_id: CallId,
    /// The resolved caller (when an auth plugin ran); `None` for an anonymous call.
    pub identity: Option<IdentityId>,
    pub tenant: Option<String>,
    /// The model the call requested (extracted by `resolve`); `None` for a byte-blind
    /// passthrough with no modeled format.
    pub model: Option<ModelId>,
    pub usage: Usage,
}

/// Where usage rows go. A port: the gateway depends only on the trait; the
/// composition root picks the impl. `Debug` so it can ride inside an
/// `ImperativeEffect` (which is `Debug`). Synchronous `record` — a row is a cheap
/// value; an async destination (Kafka, a DB) wraps its own runtime behind the impl.
pub trait UsageSink: Send + Sync + std::fmt::Debug {
    fn record(&self, record: UsageRecord);
}

/// Production floor — print the row as JSON. A real metrics/warehouse sink is the
/// same seam, behind the `UsageSink` trait.
#[derive(Debug, Default)]
pub struct LogUsageSink;

impl UsageSink for LogUsageSink {
    fn record(&self, record: UsageRecord) {
        println!("[usage] {}", serde_json::to_string(&record).unwrap_or_default());
    }
}
