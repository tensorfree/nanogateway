//! Meter — a generic keyed state primitive for limits (the rate-limit family).
//!
//! Rate limits, per-tenant quotas, concurrency gauges, and cost/token budgets are all the SAME
//! shape: *"add N to a running total for a key, and compare it to a cap."* This is that one
//! primitive — so a new limit is a **config + a key**, not a new service (CONTROL-MODEL.md §3a).
//!
//! - `+1` per request → a **rate / quota** counter.
//! - `+1` on acquire, `-1` on release → a **concurrency gauge** (in-flight slots).
//! - `+cost` / `+tokens` → a **budget accumulator** (reserve / settle).
//!
//! An optional **time window** scopes the value to the recent past (a true *rate*: "count within
//! the last D"); `None` is a persistent total (gauge / accumulator / lifetime quota). The window
//! is the seam where production swaps a sliding-window algorithm; `seed` is the **state ingestion**
//! the Service convention requires (pre-load "alice already used 9 of 10" without driving 9 calls).
//!
//! Spike-minimal **in-memory** backend; the SAME trait backs a shared store (Redis) for FLEET-wide
//! limits — the coordination seam in CONTROL-MODEL.md §3a (one gateway's counter vs the fleet's).

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A keyed numeric meter. `add` to count / acquire / spend; `current` to read; `seed` to pre-load
/// state (ingestion). `window` scopes the value to the recent past (rate); `None` is a persistent
/// total. The backend attaches no meaning to the key — the calling plugin owns the scoping
/// (`provider`, `tenant:acme`, `mcp:github:create_issue`, …).
pub trait Meter: Send + Sync + Debug {
    /// Add `delta` to `key` (within `window` if given) and return the resulting total.
    fn add(&self, key: &str, delta: i64, window: Option<Duration>) -> i64;
    /// The current total for `key` (within `window` if given), without changing it.
    fn current(&self, key: &str, window: Option<Duration>) -> i64;
    /// Pre-seed `key` to `value` — state ingestion for "already used N" tests / control-plane load.
    fn seed(&self, key: &str, value: i64);
}

/// Convenience built on the trait: count one event against `key` and report whether it is **within
/// `limit`** (the Nth event where N ≤ limit is allowed). The shape `ratelimit`/quotas use.
pub fn check_within(meter: &dyn Meter, key: &str, limit: i64, window: Option<Duration>) -> bool {
    meter.add(key, 1, window) <= limit
}

/// The spike's in-memory [`Meter`]. Window-less keys are a single running total; windowed keys keep
/// a timestamped log and sum only the entries inside the window (pruned on access). One instance
/// per gateway generation (held by a plugin) → totals persist across calls, like `ratelimit`'s
/// counter did. A real deployment swaps a Redis-backed `Meter` for fleet-wide totals.
#[derive(Debug, Default)]
pub struct InMemoryMeter {
    /// Window-less running totals.
    totals: Mutex<HashMap<String, i64>>,
    /// Windowed event logs: per key, the (when, delta) entries; summed within the window.
    windowed: Mutex<HashMap<String, Vec<(Instant, i64)>>>,
}

impl InMemoryMeter {
    pub fn new() -> Self {
        Self::default()
    }

    fn windowed_sum(log: &mut Vec<(Instant, i64)>, window: Duration, now: Instant) -> i64 {
        // Drop entries older than the window, then sum what remains.
        log.retain(|(t, _)| now.duration_since(*t) <= window);
        log.iter().map(|(_, d)| *d).sum()
    }
}

impl Meter for InMemoryMeter {
    fn add(&self, key: &str, delta: i64, window: Option<Duration>) -> i64 {
        match window {
            None => {
                let mut totals = self.totals.lock().unwrap_or_else(|p| p.into_inner());
                let n = totals.entry(key.to_string()).or_insert(0);
                *n += delta;
                *n
            }
            Some(w) => {
                let mut windowed = self.windowed.lock().unwrap_or_else(|p| p.into_inner());
                let log = windowed.entry(key.to_string()).or_default();
                log.push((Instant::now(), delta));
                Self::windowed_sum(log, w, Instant::now())
            }
        }
    }

    fn current(&self, key: &str, window: Option<Duration>) -> i64 {
        match window {
            None => *self
                .totals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(key)
                .unwrap_or(&0),
            Some(w) => {
                let mut windowed = self.windowed.lock().unwrap_or_else(|p| p.into_inner());
                match windowed.get_mut(key) {
                    Some(log) => Self::windowed_sum(log, w, Instant::now()),
                    None => 0,
                }
            }
        }
    }

    fn seed(&self, key: &str, value: i64) {
        self.totals.lock().unwrap_or_else(|p| p.into_inner()).insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Window-less: a persistent running total (the rate-limit / quota / gauge shape).
    #[test]
    fn add_accumulates_and_check_within_trips_at_the_limit() {
        let m = InMemoryMeter::new();
        assert!(check_within(&m, "acme", 2, None)); // 1 ≤ 2
        assert!(check_within(&m, "acme", 2, None)); // 2 ≤ 2
        assert!(!check_within(&m, "acme", 2, None)); // 3 > 2 — over
        assert_eq!(m.current("acme", None), 3);
        // A different key is independent.
        assert!(check_within(&m, "globex", 2, None));
    }

    /// Gauge: +1 acquire, -1 release — concurrency in-flight count.
    #[test]
    fn add_negative_releases_a_gauge_slot() {
        let m = InMemoryMeter::new();
        assert_eq!(m.add("slots", 1, None), 1); // acquire
        assert_eq!(m.add("slots", 1, None), 2); // acquire
        assert_eq!(m.add("slots", -1, None), 1); // release
        assert_eq!(m.current("slots", None), 1);
    }

    /// Ingestion: pre-seed "already used 9", then the 10th of a limit-10 is the last allowed.
    #[test]
    fn seed_pre_loads_state_for_existing_state_tests() {
        let m = InMemoryMeter::new();
        m.seed("alice", 9);
        assert!(check_within(&m, "alice", 10, None)); // the 10th — allowed
        assert!(!check_within(&m, "alice", 10, None)); // the 11th — over
    }
}
