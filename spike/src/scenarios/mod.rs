//! Simulator — scenarios are tests, tests are scenarios.
//!
//! Per properties.md → Simulation: one harness, two audiences. The gateway
//! team writes scenarios to test the gateway; customers write scenarios
//! alongside their config to validate it. *Same artifact shape, same harness,
//! same scenarios.* The Recording Executor records would-be Reactive +
//! Imperative Actions; the Runner diffs them against the scenario's expected
//! outcome.
//!
//! Action production separate from execution — the load-bearing commitment
//! that makes this work.

pub mod passthrough;
pub mod runner;
pub mod scenario;
