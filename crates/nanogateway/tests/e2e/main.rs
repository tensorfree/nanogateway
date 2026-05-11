#![cfg(feature = "e2e_tests")]
#![expect(clippy::expect_used, clippy::panic)]

mod auth;
mod credentials;
mod dynamic;
mod helpers;
mod in_process_otel;
mod metrics;
mod models;
mod otel;
mod providers;
mod proxy;
mod rate_limit;
mod routes;
mod vcr;
mod wasm;
