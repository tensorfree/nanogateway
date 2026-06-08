# Chapter 21 — Admission control

[← Tour home](README.md) · Prev: [Budgets](20-budget.md) · Next: [Concurrency](22-concurrency.md) · **Tests:** [`tests/chapter_21_admission.rs`](../tests/chapter_21_admission.rs) · **Design:** [`CONTROL-MODEL.md §1, §3a`](../CONTROL-MODEL.md)

> The rate-limit family protected the provider (ch15) and the tenant (ch19/20). **Admission**
> protects the **gateway itself** — at a new control point, *before identity*.

## Intro

**What we look at.** An IP/DDoS blocklist that rejects a blocked source **403** at the **pre-auth
door** — before we spend any work authenticating or routing.

**Concepts introduced:** the **`admission` control point** (CONTROL-MODEL.md §1) — the only point
*before* identity, because gateway self-protection can't wait for auth. Source IP from
`x-forwarded-for` (the Request has no connection IP — read it like a real gateway behind a proxy).

**Why it matters (architecture + product).** **Product:** basic abuse/DDoS protection. Architecturally
it's the proof that "reject at the very door" is the same `INGRESS`-reject shape `guard` uses — and a
reminder that *concurrency* (the other admission concern) is genuinely different (see below).

---

## Part 1 — what it does

```toml
[plugins.admission]
blocked_ips = ["203.0.113.7"]      # exact match; CIDR + a dynamic denylist service in production
# ip_header = "x-forwarded-for"    # default; first value = the originating client
```

**① Blocked → 403 at the door** (`a_blocked_source_is_rejected_403`, `a_blocked_source_is_served_403`
over the socket) · **② allowed → forwarded** (`an_allowed_source_is_forwarded`) · **③ no source
header → admitted** — we can't block what we can't identify; fails *open* on absence
(`an_unidentifiable_source_is_admitted`).

```yaml
request: { headers: { x-forwarded-for: "203.0.113.7, 10.0.0.1" }, … }
expect:  { reject: 403 }   # blocked source — no identity resolved, no dial
```

> **⭐ Feature — reject before any work.** A blocked source never reaches auth, routing, or the
> upstream — the cheapest possible rejection, at the pre-auth door.

### What you can build right now

✅ Source-IP blocklist → 403 pre-auth · ✅ served over the socket · ✅ fails open on an
unidentifiable source · ✅ one config line per blocked address.

---

## Part 2 — under the hood

`admission` (in `src/plugins/admission.rs`) is `Surface::Action` at `INGRESS` (pre-auth), reading the
client IP off `x-forwarded-for` and rejecting on a blocklist hit. Same shape as `guard`.

### Concurrency is the *other* admission concern — and it's **core**

A global **concurrency cap** (max in-flight requests — protecting the gateway's own capacity) is NOT
an `INGRESS` middleware, because a `Middleware` is **fire-once** (`fn(ctx) -> Vec<Action>`) and can't
**hold a slot across the whole request**. A true concurrency gauge must *acquire at the door, hold
across the dial, release on completion* — which gates **before a request is accepted** and so is a
**serve-level (core) admission hook**, plus it needs a **concurrent-request test harness** (every
current driver is sequential). That's a deliberate frozen-core addition (the next step), surfaced
honestly — not folded into this middleware.

| Piece | In the spike |
| --- | --- |
| Pre-auth IP blocklist → 403 | `src/plugins/admission.rs` |
| The admission control point | `CONTROL-MODEL.md §1` (the table's new top row) |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| exact-IP blocklist | **CIDR ranges + a dynamic denylist service** (abuse feeds, auto-ban) | the matcher behind the plugin |
| static config | denylist **pre-seeded / pushed** by a control plane | the config / a denylist service |
| IP filter only | **global concurrency cap** — the serve-level admission hook (core seam) + a concurrency `Meter` gauge | a new `AdmissionController` core contract |

**The architecture consequence.** "Reject at the door" is one `INGRESS` middleware — the early-chapter
additivity applied to abuse protection. But admission also surfaced a real boundary the spike exists
to find: a request-spanning resource (a concurrency slot) can't ride the fire-once middleware plane —
it needs a serve-level hook. Naming that honestly (rather than faking it in a middleware) is the
point.

## Next

The concurrency cap itself — a deliberate **serve-level admission** core seam — and then **provider
capacity & backpressure** (per-provider pools, honoring upstream `429/Retry-After`, circuit-breaking).
