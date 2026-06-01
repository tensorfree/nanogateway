#![cfg(feature = "e2e_tests")]
#![expect(clippy::expect_used, clippy::panic)]

mod aliases;
mod auth;
mod cache;
mod claude_code;
mod codex_cli;
mod credentials;
mod docker_image;
mod examples;
mod helpers;
mod in_process_otel;
mod metrics;
mod models;
mod otel;
mod otel_exact_match;
mod providers;
mod proxy;
mod rate_limiting;
mod regions;
mod request_size_and_timeouts;
mod routes;
mod routing;
mod sdk_matrix;
mod upstream_errors;
