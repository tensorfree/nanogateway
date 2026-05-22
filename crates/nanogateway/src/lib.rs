//! Library half of the `nanogateway` package.
//!
//! `src/main.rs` is the binary entrypoint; the proxy router lives here so
//! integration tests can build the gateway in-process. Specifically, the
//! span-leak verification at `tests/e2e/in_process_otel.rs` needs to install
//! its own `tracing` layer alongside the production OTel stack — that only
//! works when the test is in the same process as the request handler.

pub mod cache;
pub mod error;
pub mod gateway;
pub mod proxy;
pub mod rate_limiting;
pub mod strategy;
pub mod upstream;
pub mod valkey;
