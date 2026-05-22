//! Valkey-backed implementation of [`RateLimitBackend`]. Redis works too —
//! Valkey kept the Redis wire protocol, Lua scripting API, and client
//! libraries, so the same code path serves both — but Valkey is the primary
//! target.
//!
//! Uses a single Lua script (see `lua/consume.lua`) for both `consume`
//! (atomic, all-or-nothing) and `force_consume` (per-key, allowed to
//! overdraw). The script's first invocation runs `EVAL`; subsequent calls
//! re-use the cached SHA via `EVALSHA` automatically thanks to
//! [`redis::Script`].
//!
//! Connection pooling uses a [`redis::aio::MultiplexedConnection`], which
//! the `redis` crate makes cheap to clone — one OS-level connection serves
//! many concurrent requests via pipelining. (The `redis` crate is named
//! after the protocol it speaks; it talks to Valkey unchanged.)

use crate::backend::{
    BackendError, BucketParams, ConsumeReceipt, ConsumeRequest, RateLimitBackend,
};
use redis::aio::MultiplexedConnection;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::timeout;

const CONSUME_SCRIPT: &str = include_str!("lua/consume.lua");

/// Which semantics to run the shared `consume.lua` script under. The script
/// itself only sees a 0/1 flag on the wire — this enum keeps the two call
/// sites type-safe and exhaustive on the Rust side.
#[derive(Debug, Clone, Copy)]
enum Mode {
    /// All-or-nothing: every key must have enough balance, or nothing is
    /// debited.
    Atomic,
    /// Per-key debit, allowed to overdraw (balance can go negative).
    Force,
}

impl Mode {
    fn atomic_flag(self) -> u8 {
        match self {
            Self::Atomic => 1,
            Self::Force => 0,
        }
    }
}

/// Connection options for [`ValkeyBackend::connect`]. Populated by the binary
/// from `NANOGATEWAY_VALKEY_URL` / `NANOGATEWAY_VALKEY_CONNECTION_POOL_SIZE`
/// / `NANOGATEWAY_VALKEY_COMMAND_TIMEOUT_MS`. Kept env-free so the
/// rate-limiting crate stays independent of the gateway binary's startup.
#[derive(Debug, Clone)]
pub struct ValkeyConnectOptions {
    pub url: String,
    /// Reserved for a future pooled-connection wrapper; `MultiplexedConnection`
    /// pipelines through a single underlying socket today, so this is not
    /// load-bearing yet but the env var is plumbed for forward compatibility.
    pub pool_size: u32,
    pub command_timeout_ms: u64,
}

/// Valkey backend (also serves Redis via the shared wire protocol).
pub struct ValkeyBackend {
    conn: MultiplexedConnection,
    script: redis::Script,
    command_timeout: Duration,
    /// One-shot guard for the clock-skew warning: the first time the Lua
    /// script reports a stale-clock event we emit a single `tracing::error!`.
    /// Subsequent events stay silent — a continuous skew shouldn't drown the
    /// log stream, and the fix-in-place behaviour (preserve stored
    /// `last_window_index`, keep serving the request) doesn't require a
    /// per-event signal to be correct.
    stale_clock_logged: AtomicBool,
}

impl ValkeyBackend {
    /// Open the initial connection. Returns an error if the URL is malformed
    /// or the initial connect fails — startup callers translate either into
    /// a hard exit (fail-closed).
    pub async fn connect(opts: &ValkeyConnectOptions) -> Result<Self, BackendError> {
        let _ = opts.pool_size; // see field doc — reserved.
        let client = redis::Client::open(opts.url.as_str())
            .map_err(|e| BackendError::Unavailable(format!("invalid valkey url: {e}")))?;
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| BackendError::Unavailable(format!("valkey connect failed: {e}")))?;
        Ok(Self::from_shared(conn, opts.command_timeout_ms))
    }

    /// Build a backend over a pre-existing multiplexed connection. The
    /// gateway binary opens one shared Valkey connection at startup
    /// (`nanogateway::valkey::connect_shared`) and uses this constructor to
    /// hand a clone to the rate-limiter; the inference cache crate has the
    /// matching `ValkeyCacheBackend::from_shared` so both subsystems
    /// pipeline through the same socket.
    pub fn from_shared(conn: MultiplexedConnection, command_timeout_ms: u64) -> Self {
        Self {
            conn,
            script: redis::Script::new(CONSUME_SCRIPT),
            command_timeout: Duration::from_millis(command_timeout_ms),
            stale_clock_logged: AtomicBool::new(false),
        }
    }

    /// Issue a `PING` against the backend, honoring the same command
    /// timeout as `consume` / `force_consume`. Used by the gateway's
    /// `/ready` readiness probe — it is intentionally on the concrete
    /// backend rather than the [`RateLimitBackend`] trait because the
    /// trait scopes itself to token-bucket operations and a health probe
    /// is an orthogonal concern.
    pub async fn ping(&self) -> Result<(), BackendError> {
        let mut conn = self.conn.clone();
        timeout(
            self.command_timeout,
            redis::cmd("PING").query_async::<()>(&mut conn),
        )
        .await
        .map_err(|_| BackendError::Unavailable("valkey ping timed out".into()))?
        .map_err(|e| BackendError::Unavailable(format!("valkey ping failed: {e}")))?;
        Ok(())
    }

    /// Emit a single `tracing::error!` the first time any consume call
    /// observes a stale-clock receipt. Subsequent stale receipts are
    /// silently absorbed — they're a soft, recoverable condition (the Lua
    /// script preserves the stored `last_window_index` and the request
    /// still serves), and flooding the log on every event would obscure
    /// rather than illuminate.
    fn maybe_log_stale_clock(&self, receipts: &[ConsumeReceipt]) {
        let Some(first) = receipts.iter().find(|r| r.stale_clock) else {
            return;
        };
        if self
            .stale_clock_logged
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            tracing::error!(
                target: "nanogateway::rate_limiting",
                path = %first.label.path,
                resource = ?first.label.resource,
                interval = ?first.label.interval,
                key = %first.key,
                "rate limiter detected non-monotonic now_window_index vs. stored last_window_index; \
                 this gateway's clock is behind a peer. Continuing without refill and preserving \
                 the stored index to prevent double-refill on the next monotonic call. \
                 This log fires once per process; investigate clock sync if requests keep slowing."
            );
        }
    }

    async fn run(
        &self,
        requests: Vec<ConsumeRequest>,
        mode: Mode,
    ) -> Result<Vec<ConsumeReceipt>, BackendError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let mut invocation = self.script.prepare_invoke();
        for r in &requests {
            invocation.key(&r.key);
        }
        for r in &requests {
            let BucketParams {
                capacity,
                refill_rate,
                now_window_index,
                ttl_secs,
            } = r.bucket;
            invocation
                .arg(r.requested)
                .arg(capacity)
                .arg(refill_rate)
                .arg(now_window_index)
                .arg(ttl_secs);
        }
        invocation.arg(mode.atomic_flag());

        let mut conn = self.conn.clone();
        let raw: Vec<String> = timeout(self.command_timeout, invocation.invoke_async(&mut conn))
            .await
            .map_err(|_| BackendError::Unavailable("valkey command timed out".into()))?
            .map_err(|e: redis::RedisError| BackendError::Other(format!("valkey script: {e}")))?;

        if raw.len() != requests.len() {
            return Err(BackendError::Other(format!(
                "valkey script returned {} rows, expected {}",
                raw.len(),
                requests.len()
            )));
        }

        let mut out = Vec::with_capacity(raw.len());
        for (row, req) in raw.into_iter().zip(requests.into_iter()) {
            let (success, remaining, stale_clock) = parse_row(&row)?;
            out.push(ConsumeReceipt {
                key: req.key,
                success,
                remaining,
                stale_clock,
                label: req.label,
            });
        }
        self.maybe_log_stale_clock(&out);
        Ok(out)
    }
}

/// Parse `"<success>:<remaining>:<stale>"` as emitted by `consume.lua`.
/// Rejects the legacy 2-field form so a Rust/Lua version mismatch fails
/// loudly instead of silently dropping the stale-clock signal.
fn parse_row(row: &str) -> Result<(bool, u64, bool), BackendError> {
    let mut parts = row.splitn(4, ':');
    let s = parts
        .next()
        .ok_or_else(|| BackendError::Other(format!("malformed row from valkey: {row:?}")))?;
    let r = parts
        .next()
        .ok_or_else(|| BackendError::Other(format!("malformed row from valkey: {row:?}")))?;
    let stale = parts
        .next()
        .ok_or_else(|| BackendError::Other(format!("malformed row from valkey: {row:?}")))?;
    if parts.next().is_some() {
        return Err(BackendError::Other(format!(
            "malformed row from valkey (too many fields): {row:?}"
        )));
    }
    let success = match s {
        "1" => true,
        "0" => false,
        _ => {
            return Err(BackendError::Other(format!(
                "bad success value in row: {row:?}"
            )));
        }
    };
    let remaining: u64 = r
        .parse()
        .map_err(|e| BackendError::Other(format!("bad remaining in row {row:?}: {e}")))?;
    let stale_clock = match stale {
        "1" => true,
        "0" => false,
        _ => {
            return Err(BackendError::Other(format!(
                "bad stale flag in row: {row:?}"
            )));
        }
    };
    Ok((success, remaining, stale_clock))
}

impl RateLimitBackend for ValkeyBackend {
    async fn consume(
        &self,
        requests: Vec<ConsumeRequest>,
    ) -> Result<Vec<ConsumeReceipt>, BackendError> {
        self.run(requests, Mode::Atomic).await
    }

    async fn force_consume(
        &self,
        requests: Vec<ConsumeRequest>,
    ) -> Result<Vec<ConsumeReceipt>, BackendError> {
        self.run(requests, Mode::Force).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_row_success() {
        assert_eq!(parse_row("1:42:0").unwrap(), (true, 42, false));
        assert_eq!(parse_row("0:0:0").unwrap(), (false, 0, false));
        assert_eq!(parse_row("1:7:1").unwrap(), (true, 7, true));
        assert_eq!(parse_row("0:3:1").unwrap(), (false, 3, true));
    }

    #[test]
    fn parses_row_invalid() {
        assert!(parse_row("nope").is_err());
        // Legacy 2-field form must be rejected so a Rust/Lua mismatch is
        // loud, not silent.
        assert!(parse_row("1:42").is_err());
        assert!(parse_row("1:notanumber:0").is_err());
        assert!(parse_row("2:5:0").is_err());
        assert!(parse_row("1:5:2").is_err());
        assert!(parse_row("1:5:x").is_err());
        // Extra trailing field — keeps the wire format strict so future
        // additions force a version bump.
        assert!(parse_row("1:5:0:9").is_err());
    }

    #[test]
    fn lua_script_is_nonempty() {
        // Compile-time include should not yield an empty script. `redis.call`
        // is the Lua-side API name shared by Valkey and Redis — Valkey didn't
        // rename it.
        assert!(CONSUME_SCRIPT.contains("redis.call"));
    }
}
