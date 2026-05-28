//! VCR — record / replay for LLM and MCP traffic. **VCR is a cache** (F16).
//!
//! The CI testing pattern from `design/vcr-plugin.md`, adapted to the v3
//! Pipeline architecture. **Two Layers, one FixtureStore abstraction**, modeled
//! as cache-write + cache-read — no mode flag, no core knowledge of VCR:
//!
//! - `VcrReplayLayer` (`crate::layers::vcr_replay`) — a **cache read** at Stage
//!   `PreDispatch`. On a hit it emits `ReactiveAction::Fulfill { response }`;
//!   the Pipeline then skips Dispatch generically (a response already exists).
//!   On a miss it emits nothing and the call dispatches normally. It does NOT
//!   exclude `dispatch-llm` from the composition — dispatch is untouched and
//!   unaware (FINDING F15/F16).
//! - `VcrRecordLayer` (`crate::layers::vcr_record`) — a **cache write** at Stage
//!   `ResponseStream` (observability, non-blocking); persists the response to
//!   the store. Real dispatch runs normally; record is a pure observer.
//!
//! There is no `VcrMode` and no per-route VCR config: record vs replay is just
//! *which Layer is enabled*. A request enabling both is a self-populating cache
//! (miss → dispatch → record; later hit → replay). Selecting record/replay per
//! call (when both are enabled) is a per-call policy concern (header/workspace),
//! not a core route field — see FINDING F17.

pub mod cassette;
pub mod store;
