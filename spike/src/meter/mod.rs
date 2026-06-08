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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The clock a windowed [`Meter`] reads "now" from — injected so window-expiry is **deterministic in
/// tests** (R12): production uses [`SystemClock`]; a test uses [`ManualClock`] it advances by hand
/// instead of sleeping. (The dual of a real time source; a distributed backend reads its store's
/// clock here.)
pub trait Clock: Send + Sync + Debug {
    fn now(&self) -> Instant;
}

/// Real wall-clock time.
#[derive(Debug, Default)]
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A test clock that only moves when you [`advance`](ManualClock::advance) it — so a windowed-rate
/// test asserts "the count expires after the window" WITHOUT a real `sleep` (fast + deterministic).
#[derive(Debug)]
pub struct ManualClock {
    base: Instant,
    offset: Mutex<Duration>,
}

impl Default for ManualClock {
    fn default() -> Self {
        Self { base: Instant::now(), offset: Mutex::new(Duration::ZERO) }
    }
}

impl ManualClock {
    pub fn new() -> Self {
        Self::default()
    }
    /// Move "now" forward by `d` — the test's substitute for waiting.
    pub fn advance(&self, d: Duration) {
        *self.offset.lock().unwrap_or_else(|p| p.into_inner()) += d;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + *self.offset.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A keyed numeric meter. `add` to count / acquire / spend; `current` to read; `seed` to pre-load
/// state (ingestion); `reserve` to atomically hold-or-refuse against a cap. `window` scopes the
/// value to the recent past (rate); `None` is a persistent total. The backend attaches no meaning to
/// the key — the calling plugin owns the scoping (`provider`, `tenant:acme`, `mcp:github:…`, …).
///
/// **Async-store readiness (A4):** the in-memory backend is synchronous; a real fleet-wide backend
/// (Redis/Postgres) is async. The request-path methods (`add`/`current`/`reserve`) are called from
/// async middleware, so an async backend wraps cleanly behind a thin facade (or the trait gains
/// `async` siblings). The ONE method that can't be async is the **gauge release** — `concurrency`
/// drops its slot in `Drop` (sync) — so a distributed gauge releases fire-and-forget there; the
/// reservation/quota path (this `reserve`) stays on the awaited request path. The sync trait is the
/// deliberate spike floor, not a dead end.
pub trait Meter: Send + Sync + Debug {
    /// Add `delta` to `key` (within `window` if given) and return the resulting total.
    fn add(&self, key: &str, delta: i64, window: Option<Duration>) -> i64;
    /// The current total for `key` (within `window` if given), without changing it.
    fn current(&self, key: &str, window: Option<Duration>) -> i64;
    /// Pre-seed `key` to `value` — state ingestion for "already used N" tests / control-plane load.
    fn seed(&self, key: &str, value: i64);
    /// **True reservation (R8).** Atomically add `amount` to `key` and KEEP it only if the new total
    /// is within `cap`; otherwise REFUND it and report refusal — in ONE locked step, so two
    /// concurrent reservations can't both read "under cap" and both slip past (the stale-read race a
    /// `current`-then-`add` has). `Ok(new_total)` = held; `Err(current_total)` = refused (nothing
    /// added). Settle later with `add(key, actual - amount, window)` to reconcile the estimate to the
    /// real cost. The default is NOT atomic — backends override it; provided only so trivial meters
    /// compile.
    fn reserve(&self, key: &str, amount: i64, cap: i64, window: Option<Duration>) -> Result<i64, i64> {
        let total = self.add(key, amount, window);
        if total <= cap {
            Ok(total)
        } else {
            self.add(key, -amount, window);
            Err(total - amount)
        }
    }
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
#[derive(Debug)]
pub struct InMemoryMeter {
    /// Window-less running totals.
    totals: Mutex<HashMap<String, i64>>,
    /// Windowed event logs: per key, the (when, delta) entries; summed within the window.
    windowed: Mutex<HashMap<String, Vec<(Instant, i64)>>>,
    /// "Now" source for window pruning — injectable so window tests are deterministic (R12).
    clock: Arc<dyn Clock>,
}

impl Default for InMemoryMeter {
    fn default() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }
}

impl InMemoryMeter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build with an explicit clock — production passes [`SystemClock`]; a test passes a
    /// [`ManualClock`] it advances to make window expiry deterministic (R12).
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self { totals: Mutex::new(HashMap::new()), windowed: Mutex::new(HashMap::new()), clock }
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
                let now = self.clock.now();
                let mut windowed = self.windowed.lock().unwrap_or_else(|p| p.into_inner());
                let log = windowed.entry(key.to_string()).or_default();
                log.push((now, delta));
                Self::windowed_sum(log, w, now)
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
                let now = self.clock.now();
                let mut windowed = self.windowed.lock().unwrap_or_else(|p| p.into_inner());
                match windowed.get_mut(key) {
                    Some(log) => Self::windowed_sum(log, w, now),
                    None => 0,
                }
            }
        }
    }

    fn seed(&self, key: &str, value: i64) {
        self.totals.lock().unwrap_or_else(|p| p.into_inner()).insert(key.to_string(), value);
    }

    fn reserve(&self, key: &str, amount: i64, cap: i64, window: Option<Duration>) -> Result<i64, i64> {
        // Window-less is the budget/quota path — do add-check-refund under ONE lock so it's truly
        // atomic (the default trait impl takes the lock twice and isn't). Windowed delegates to the
        // default (windowed reservations aren't used yet).
        let None = window else {
            let total = self.add(key, amount, window);
            return if total <= cap { Ok(total) } else { self.add(key, -amount, window); Err(total - amount) };
        };
        let mut totals = self.totals.lock().unwrap_or_else(|p| p.into_inner());
        let n = totals.entry(key.to_string()).or_insert(0);
        let proposed = *n + amount;
        if proposed <= cap {
            *n = proposed;
            Ok(proposed)
        } else {
            Err(*n) // refused — nothing held
        }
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

    /// Windowed rate with a MANUAL clock (R12): the count expires once "now" advances past the
    /// window — asserted by advancing the clock, NOT by sleeping (deterministic, instant).
    #[test]
    fn a_windowed_count_expires_when_the_clock_advances_past_the_window() {
        let clock = Arc::new(ManualClock::new());
        let m = InMemoryMeter::with_clock(clock.clone());
        let window = Some(Duration::from_secs(60));

        assert_eq!(m.add("ip", 1, window), 1);
        assert_eq!(m.add("ip", 1, window), 2); // two within the window
        clock.advance(Duration::from_secs(30));
        assert_eq!(m.current("ip", window), 2); // still inside the 60s window
        clock.advance(Duration::from_secs(31)); // now 61s past the first two entries
        assert_eq!(m.current("ip", window), 0); // both expired — the rate decayed to zero
    }

    /// True reservation (R8): `reserve` is atomic add-or-refuse. Two reservations that fit are held;
    /// the one that would breach the cap is REFUSED and adds nothing (no transient over-count to leak
    /// to a concurrent reader). Settle reconciles a held estimate to the real amount.
    #[test]
    fn reserve_holds_within_cap_and_refunds_over() {
        let m = InMemoryMeter::new();
        assert_eq!(m.reserve("acme", 600, 1000, None), Ok(600)); // held: 600 ≤ 1000
        assert_eq!(m.reserve("acme", 600, 1000, None), Err(600)); // 1200 > 1000 → refused, nothing held
        assert_eq!(m.current("acme", None), 600, "a refused reservation must add nothing");
        // Settle the first reservation: estimate 600 → actual 250 (refund 350).
        m.add("acme", 250 - 600, None);
        assert_eq!(m.current("acme", None), 250);
    }
}
