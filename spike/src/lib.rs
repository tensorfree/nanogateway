//! nanogateway v3-architecture spike — library crate.
//!
//! The gateway's building blocks live here so they can be driven from both
//! the thin binary (`main.rs`) and the integration tests (`tests/`).
//!
//! See `tour/` for the progressive walkthrough, `ACHIEVEMENTS.md` for the
//! commitment→code→test map, and `ADDING.md` for how to extend it.

pub mod auth;
pub mod cassette;
pub mod cel;
pub mod config;
pub mod credentials;
pub mod domain;
pub mod plugins;
pub mod pricing;
pub mod meter;
pub mod gateway;
pub mod core;
pub mod otel;
pub mod providers;
pub mod ratelimit;
pub mod samples;
pub mod scenarios;
pub mod server;
pub mod usage;
pub mod wire;
