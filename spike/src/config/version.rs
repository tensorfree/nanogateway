//! CompositionVersion — MVCC notes.
//!
//! Per properties.md → Hot reload: in-flight calls snapshot the
//! `Arc<Composition>` they entered with. New config produces a new
//! `Arc<Composition>` per route; calls already running keep their version
//! through completion. Old versions are released when refcount drops to zero.
//!
//! In this spike, `Arc<Composition>` *is* the version primitive — Rust's
//! reference counting handles the MVCC semantics naturally:
//!
//!   * Composer rebuild → new `Composer` value with new `Arc<Composition>`s.
//!   * In-flight `Pipeline::run` holds an `Arc::clone()` for the call's lifetime.
//!   * When all calls referencing an old composition complete, the Arc drops
//!     to zero and Rust frees it.
//!
//! TODO for the real implementation:
//!   * plugin-drain on removal — track per-plugin refcounts so a plugin's
//!     resources (DB connections, etc.) are released only after all calls
//!     using it complete.
//!   * Per-Tenant atomicity — a config change scoped to one Tenant should
//!     swap that Tenant's compositions atomically without touching others.
//!     Spike: single Tenant; the registry would split per-Tenant in the real
//!     implementation.
//!   * Fail-fast on swap — if the new config produces an invalid DAG, the
//!     swap must not happen (old composition stays). Currently the Composer
//!     `build()` returns Err on bad config which the caller must check before
//!     swapping in — interface is correct; explicit "swap atomic" wrapper TBD.

// (no code in the spike — the MVCC pattern is implemented via Arc in composer.rs)
