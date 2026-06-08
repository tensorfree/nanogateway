//! # Chapter 22 — Concurrency cap: a serve-level admission seam (a deliberate core addition)
//!
//! Admission's *other* concern (Chapter 21 did IP/DDoS): a **global in-flight cap** protecting the
//! gateway's own capacity. This is the one thing the `Middleware` plane structurally cannot do — a
//! middleware is *fire-once* (`fn(ctx)->Vec<Action>`) and cannot **hold a slot across the whole
//! request**. So concurrency is a deliberate, documented **core seam** (the second after
//! `RoutingStrategy`, see CORE.md): a new `AdmissionController` contract that `serve` runs *before
//! the pipeline, before identity* — it gates whether a request is **accepted at all** — and an
//! accepted controller hands back a **slot** `serve` holds for the request's lifetime (RAII release).
//!
//! `concurrency` implements it on the generic `Meter` (atomic `+1` admit / `-1`-on-drop release);
//! over the cap → **503** before any work. Tested with the suite's first **concurrent-request**
//! driver (`assert_concurrency_capped`) — every other driver is sequential.

use spike::scenarios::{assert_concurrency_capped, assert_concurrency_held_until_body_eof};

/// **At capacity, the next request is rejected 503 — and the slot frees when the holder finishes.**
/// `max = 1`: request A takes the slot and parks at the dial; while it holds, request B is rejected
/// **503** before any dial; releasing A frees the slot and a follow-up C is admitted again. Proves
/// the request-spanning slot (acquire-at-door, hold-across-dial, release-on-completion) the
/// admission seam exists for.
#[tokio::test]
async fn at_capacity_the_next_request_is_rejected_503() {
    let config = r#"
[providers.anthropic]

[plugins.concurrency]
max = 1
"#;
    assert_concurrency_capped(config).await;
}

/// **The slot is held to the response body's EOF, not to headers.** A long stream must keep
/// counting as in-flight until its last byte — so while request A's body is still open, B is
/// rejected 503; draining A frees the slot. Proves the admission permit rides the returned body
/// (`Response::hold`), the fix for a slot that used to free the instant `serve` returned at headers.
#[tokio::test]
async fn the_slot_is_held_until_the_response_body_drains() {
    let config = r#"
[providers.anthropic]

[plugins.concurrency]
max = 1
"#;
    assert_concurrency_held_until_body_eof(config).await;
}
