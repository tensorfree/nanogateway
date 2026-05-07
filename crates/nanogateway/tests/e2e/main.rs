#![cfg(feature = "e2e_tests")]
#![expect(clippy::expect_used, clippy::panic)]

mod credentials;
mod helpers;
mod in_process_otel;
mod metrics;
mod models;
mod otel;
mod providers;
mod proxy;
mod routes;
