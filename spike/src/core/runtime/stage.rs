//! Stage — the call's lifecycle position, as an OPEN integer axis.
//!
//! Per behavior.md the Stage *sequence* is invariant across traffic shapes. But the
//! sequence is **not a closed set**: a Stage is a position on a wide-spaced integer
//! line (**lower runs first**), and the canonical lifecycle points are **named
//! constants** on that line — not enum variants. This is deliberate, the same reasoning
//! as named-string Capabilities (never `TypeId`): a future out-of-tree / `.so` plugin
//! must be able to place itself at ANY position — even *between* two named Stages —
//! WITHOUT the core growing an enum variant. **Adding a Stage is "pick an integer,"
//! never a core edit.**
//!
//! Stage *is* priority. There is no separate `Priority` type: the one integer that
//! says *when in the call a Middleware runs* is the same integer the composer orders
//! by. A config override just moves that integer for one named Middleware; the
//! Capability DAG is the hard constraint that breaks ties among peers.
//!
//! The full behavior.md lifecycle (Stage −1 … 12) is named below, wide-spaced by 100
//! (the init.d / BASIC-line-number trick — room to slot between). The core defines this
//! complete set ONCE; it never changes.

use serde::{Deserialize, Serialize};

/// A position in the call's lifecycle — **lower runs first**. An open integer axis,
/// not an enum: any value is a valid position, so a plugin can slot between the named
/// Stages (e.g. `Stage(750)`) with no core change. `i64` so a pre-ingress Stage
/// (spawn-authority) can sit below `0`. This single integer is *both* "which Stage"
/// and "ordering priority" — they were always the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Stage(pub i64);

impl Stage {
    // ── The canonical behavior.md lifecycle (−1 … 12), wide-spaced by 100 ──────────
    /// −1 · spawn-authority — runs *before* the call's chain exists; gates whether an
    /// agent Identity may come into being. (No plugin occupies it in the spike yet; the
    /// position exists so one can be added with zero core change.)
    pub const SPAWN_AUTHORITY: Stage = Stage(-100);
    /// 0 · ingress — the call arrives; route + traffic shape established; base composition.
    pub const INGRESS: Stage = Stage(0);
    /// 1 · auth-resolve — credential → verified Identity (chain).
    pub const AUTH_RESOLVE: Stage = Stage(100);
    /// 2 · scope-resolve — Tenant + Workspace memberships. Composition refines here.
    pub const SCOPE_RESOLVE: Stage = Stage(200);
    /// 3 · trust-line — separate enforced auth-context Sources from advisory payload ones.
    pub const TRUST_LINE: Stage = Stage(300);
    /// 4 · work-setup — Task + Session minted.
    pub const WORK_SETUP: Stage = Stage(400);
    /// 5 · pre-effect policy — rate-limit / ACL / authorization (Allow/Deny gates).
    pub const PRE_EFFECT_POLICY: Stage = Stage(500);
    /// 6 · routing — a Choice Policy picks a Deployment.
    pub const ROUTING: Stage = Stage(600);
    /// 7 · translate — wire-format conversion + cross-Model translation.
    pub const TRANSLATE: Stage = Stage(700);
    /// 7.5 · fulfill — a cache / replay / mock plugin may serve a response BEFORE effect
    /// (a "fulfill" short-circuit). Named for convenience; it's just a position between
    /// translate and effect, not a special case — exactly what the open axis is for.
    pub const FULFILL: Stage = Stage(750);
    /// 8 · effect — the call is sent downstream (or a fulfilled response stands in).
    pub const EFFECT: Stage = Stage(800);
    /// 9 · response-stream — the response streams back; observability accumulates.
    pub const RESPONSE_STREAM: Stage = Stage(900);
    /// 10 · attribution — Tags reconciled, cost category finalized.
    pub const ATTRIBUTION: Stage = Stage(1000);
    /// 11 · audit-emit — both chains + every decision → the audit destination.
    pub const AUDIT_EMIT: Stage = Stage(1100);
    /// 12 · egress — final response returned to the caller.
    pub const EGRESS: Stage = Stage(1200);

    pub fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
