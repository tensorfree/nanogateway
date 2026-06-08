# Chapter 22 — Concurrency cap (a serve-level admission seam)

[← Tour home](README.md) · Prev: [Admission](21-admission.md) · **Tests:** [`tests/chapter_22_concurrency.rs`](../tests/chapter_22_concurrency.rs) · **Design:** [`CORE.md`](../CORE.md), [`CONTROL-MODEL.md §1`](../CONTROL-MODEL.md)

> The one limit that needs a **core change**: a global in-flight cap must hold a slot across the
> whole request — something a fire-once middleware structurally can't do.

## Intro

**What we look at.** A gateway-wide cap on concurrent in-flight requests — reject **503** at capacity
— and the **second deliberate core addition** the spike surfaced (after `RoutingStrategy`).

**Concepts introduced:** the **`AdmissionController`** core contract — `serve` runs it *before the
pipeline, before identity*, deciding whether a request is **accepted at all**, and an accepted
controller hands back a **slot** held for the request's lifetime (RAII release). Plus the suite's
first **concurrent-request** test driver.

**Why it matters (architecture + product).** **Product:** protect the gateway's own capacity (don't
fall over under load). Architecturally it's the spike doing its job: finding the *one* place the
middleware plane genuinely can't reach, and making a **deliberate, documented** core seam rather than
faking it.

---

## Part 1 — what it does

```toml
[plugins.concurrency]
max = 1          # max requests in flight, gateway-wide
```

**At capacity → 503, then the slot frees.** Request A passes admission (takes the only slot) and
parks at the dial; while it holds, request B is rejected **503** before any dial; releasing A frees
the slot (RAII drop) and a follow-up C is admitted again
(`at_capacity_the_next_request_is_rejected_503`). Tested with the suite's first **concurrent** driver
(`assert_concurrency_capped`) — every other driver is sequential.

> **⭐ Feature — gateway self-protection.** A request over the in-flight cap is shed at the door
> (503), before auth or any upstream work — the gateway stays up under load.

### What you can build right now

✅ Global in-flight cap → 503 · ✅ slot acquired at the door, held across the request, released on
completion · ✅ proven with a real concurrent-request test.

---

## Part 2 — under the hood

A `Middleware` is **fire-once** (`fn(ctx)->Vec<Action>`): it can reject, but it cannot **hold a slot
across the whole request**. A concurrency gauge must acquire-at-door / hold-across-dial /
release-on-completion — so it can't be a middleware. That's why the core gained one thing:

```mermaid
flowchart LR
  req[request] --> adm{"serve: AdmissionController.admit()"}
  adm -- "Rejected (at cap)" --> r503[503, no pipeline]
  adm -- "Accepted(slot)" --> hold["serve holds the slot…"]
  hold --> pipe[pipeline · dial · deliver]
  pipe --> drop["slot dropped on completion → release (-1)"]
```

- **`AdmissionController`** (`src/core/runtime/admission.rs`) — `async admit(&Request) -> Admit`
  (`Accepted(Option<Slot>)` | `Rejected{status,reason}`). `serve` runs registered controllers at the
  very top and holds returned slots until it returns.
- **`concurrency`** (`src/plugins/concurrency.rs`) — implements it on the generic `Meter`: atomic
  `+1` admit; over cap → `-1` + `Reject 503`; the slot's `Drop` does the `-1`.

| Piece | In the spike |
| --- | --- |
| The admission core contract | `src/core/runtime/admission.rs` (`AdmissionController` / `Admit`) |
| `serve` admission hook (RAII slot-holding) | `src/gateway.rs` (top of `serve`) |
| The concurrency cap plugin | `src/plugins/concurrency.rs` (Meter gauge) |
| Concurrent-request test driver | `scenarios::assert_concurrency_capped` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| global / IP cap | queueing (wait for a slot) vs shedding (503) | the trip-response axis on `AdmissionController` |
| single instance | **fleet-wide** in-flight accounting via a shared-store `Meter` | the `Meter` trait |

> **Done since:** the slot is now held until the **streamed body fully drains** (R3), not just
> across the dial — the `AdmissionSlot` rides the response body (`Response::hold`).

**Admission is pre-identity by construction (R10 — honest scope).** An `AdmissionController` gets
only `&Request` — it runs *before* auth and resolve — so it can express **global / per-IP** limits
but NOT per-**tenant**/per-**model** concurrency: the tenant and model aren't known yet. Scoped
in-flight limits are therefore *not* "just another `AdmissionController`"; they need a distinct
**after-auth lease plane** (acquire a `Meter`-backed lease once identity + target are resolved, hold
it to body-EOF like the admission slot). That plane isn't built yet — it rides with the
provider-capacity chapter, alongside per-provider pools.

**The architecture consequence.** This is the spike earning its keep: a feature that genuinely
*cannot* be a plugin on the existing planes forced a **deliberate, documented** core addition (the
2nd, with `RoutingStrategy`) — made cheaply now, before plugins calcify, and breaking none of the 4
frozen guards. Global/IP admission rules are additive on the `AdmissionController` contract; scoped
concurrency is the named next plane, not a core change.

## Next

**Provider capacity & backpressure** — per-provider pools, honoring the upstream's own
`429/Retry-After`, and circuit-breaking a failing provider.
