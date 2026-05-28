//! In-process gateway load testing harness.
//!
//! Three pieces, designed to compose in a single CI-driven binary:
//!
//! - [`mock`]: in-process OpenAI-shaped mock upstream. Supports unary
//!   (JSON) responses and SSE streaming responses (the default mode for
//!   LLM chat completions). Self-times each handler and echoes the elapsed
//!   time in the `x-mock-elapsed-us` header.
//! - [`gateway`]: spawns the real `nanogateway` in-process pointed at the
//!   mock, so the hammer measures request → gateway → mock → gateway →
//!   response (i.e. actual gateway overhead, not hammer↔mock ceiling).
//! - [`hammer`]: concurrent HDR-histogram-backed load tester. Uses a single
//!   persistent `reqwest::Client` so connections are reused across all
//!   profile runs — no TIME_WAIT thrash.
//!
//! See [`profiles`] for the catalog of named scenarios the bench drives.
//! The entry point is `src/bin/bench.rs`.

pub mod bare_proxy;
pub mod gateway;
pub mod hammer;
pub mod mock;
pub mod profiles;
pub mod tls;
