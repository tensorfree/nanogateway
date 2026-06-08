//! Rate-limit — the falsification test of Chapter 13, made behavioral (Chapter 15).
//!
//! `tool-governance.md`'s acid test: *"if an LLM rate-limit Middleware can't be used on an MCP
//! tool call without modification, transport and domain are still conflated."* The middleware reads
//! a **uniform call dimension** the gateway resolves for every traffic shape (the upstream the call
//! bound to) and counts against it — it never branches on LLM-vs-tool, so the SAME limiter governs
//! an LLM provider and an MCP server. (The finer per-deployment / per-tool key is `Target::key()`,
//! also uniform — see Chapter 13; this chapter limits at the coarser, always-present upstream scope.)
//!
//! The STATE is now the generic [`crate::meter::Meter`] — a rate limit is just `+1 per call,
//! compare to a cap` (CONTROL-MODEL.md §3a), so it needs no bespoke counter. Spike-minimal: a
//! window-less (permanent) count per scope. A real limiter passes a time `window` and swaps a
//! shared-store `Meter` (Redis) for fleet-wide limits — same seam, no new code here.

use serde::Deserialize;

/// The plugin's config slice (`[plugins.ratelimit]`): how many calls per scope before the
/// gateway rejects. Required — a rate-limit plugin with no limit is a misconfiguration.
#[derive(Debug, Clone, Deserialize)]
pub struct RateLimitConfig {
    pub limit: u32,
}
