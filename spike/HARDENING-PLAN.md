# Hardening & architecture-completion plan (priority order)

The plan to take the spike from "wide proof, green" to "core proven complete + no known correctness
bugs," combining the **architecture stress-tests** (close the unproven areas) with the **15 review
findings**. Ordered by priority. `Rn` = review finding; `An` = architecture audit item.

Legend: 🔴 correctness/safety · 🟠 calcifying core shape · 🟣 architecture stress-test · 🟡 contract/accounting · ⚪ hardening/docs.

> **Status (live).** ✅ DONE: P0 entirely (R1 retarget-body, R2 three-views, R3 slot-to-EOF,
> R4 loser-detach, R5 ingress-413); R6 (routing precedence + shadow detection); R7 (refine keystone
> protection); R9 (shared `Attribution`); R10 (honest admission-scope docs); R11 (`RoutingState`
> type-map); R13 (catch_all guard); R14 (doc-drift, folded per-commit); R15 (generic 502); and
> **Meter v2** (R8 true atomic reservation + R12 injectable clock + A4 async-store note). Plus two
> refactors the review surfaced: a generic **CEL vocabulary** (`CelEnv`) and the shared
> **`Attribution`** value (a provenance field is now one edit, not every-plugin).
>
> 🔶 REMAINING — **ONE** item, deliberately deferred to its chapter: R10's **scoped-lease plane**
> (per-tenant/model concurrency). The analysis (CONTROL-MODEL.md §3b) shows it needs a **3rd core
> seam** (a post-auth `LeaseProvider` that returns a body-held slot) — it can't be a middleware
> (leaks on stream-error) nor the pre-identity admission door. The `Meter` half is built; the seam
> is the centerpiece of the **provider-capacity chapter (2.1)**, built deliberately there with its
> own frozen-core documentation, not bolted on.

---

## P0 — Correctness & safety bugs (these are *wrong today*; fix first)

- **0.1 🔴 R5 — ingress oversized body truncates to empty.** `server.rs:158` `unwrap_or_default()`
  turns an over-cap/failed body read into an empty body that gets forwarded. **Fix:** fallible body
  read at ingress → clean **413** before gateway evaluation. *(small)*
- **0.2 🔴 R2 — response-view split (DLP boundary).** `translate`+`sanitize` together, and **fan-out
  losers** (`gateway.rs:844`), let raw PII reach post-effect/export. **Fix:** three explicit views —
  *raw/accounting*, *delivered/client*, *safe/observability* — and **redact before export for every
  completed candidate, including fan-out losers** (route losers through the transform/redaction
  plane, not raw collected bytes). *(medium — delivery plane; supersedes the partial
  `post_effect_sees_delivered` fix)*
- **0.3 🔴 R3 — concurrency slot released too early.** `gateway.rs:451` drops the admission slot when
  `serve` returns, not when the streamed body finishes — long SSE stops counting as in-flight at
  headers. **Fix:** move the `AdmissionSlot`s into the returned `BodyStream`; drop on EOF/error/drop.
  **Test:** A holds an undrained stream while B must get 503. *(medium — delivery plane)*
- **0.4 🔴 R4 — fan-out loser post-effects block the winner.** `gateway.rs:844` awaits losers inline
  before serving the winner → a slow sink delays/hangs the client. **Fix:** detach/enqueue loser
  post-effects like the normal delivery path; keep a separate completion test seam. *(small-medium)*
- **0.5 🔴 R1 — fallback/fan-out retarget the model/upstream but not the BODY.** `resolve.rs:71`:
  attempt 2 can be authorized/priced as `openai/gpt-5` while the provider receives the original
  Anthropic body/model. **Fix:** per attempt, canonicalize the original request, override the target
  model, **re-serialize through the target adapter** — or reject a cross-wire/model retarget unless a
  translation rule proves the rewrite. Add `body_contains`/negative-body assertions to ch10/11.
  *(medium — dispatch + translate; couples with P2 routing)*

## P1 — Lock the calcifying core shapes (decide NOW, before building on them)

- **1.1 🟠 R11 / A-routing-state — `RoutingState` is an empty core trait.** Adding health/load/cost
  methods later **edits core + breaks implementors**. **Fix:** make it an **open typed service /
  type-map** (or define stable query traits now). **Blocks provider-capacity (2.1).** *(small-medium core)*
- **1.2 🟠 R6 — non-middleware planes are first-wins by incidental order.** Sorting made it
  deterministic, but fallback+fanout on one primary, multiple selectors, and transform order have no
  **contract**. **Fix:** per-plane **priority / exclusive / build-time conflict error** (two
  strategies match the same primary without explicit precedence → fail the build). *(medium)*
- **1.3 🟠 Meter v2 (R8 + R12 + A4-async) — decide the Meter's full shape ONCE.** Today: sync trait,
  `std::time::Instant`, "reserve" is a stale read. **Fix as one design:** (a) **true reservation** —
  estimate + atomic hold pre-dispatch, settle actual + refund delta post (R8); (b) **configured time
  windows + an injectable/tokio clock** so window tests are deterministic (R12); (c) confirm the
  trait survives an **async store** backend (Redis/Postgres), since a real backend is async (A4).
  **Blocks distributed limits + honest rate-limit windows.** *(medium-large)*

## P2 — Architecture stress-tests (close the unproven areas — the spike's remaining purpose)

- **2.1 🟣 A1 — provider capacity & backpressure.** Health-aware routing on the new `RoutingState`
  (1.1) + **circuit-break** open/half-open per provider + per-provider concurrency/connection pools +
  **honor upstream `429`/`Retry-After`** (the gateway as a shock absorber). Closes v2-plan B8/B9/B10.
  *(large; needs 1.1)*
- **2.2 🟣 A2 — managed agent (Indirect observe→control).** Observe a session SSE event stream →
  `Cancel` via the session API (DELETE/archive/StopWork). Proves the `Surface` observe-vs-control
  split + session lifecycle state. *(large)*
- **2.3 🟣 A3 — `Stream→Stream` prototype.** A thin *real* streaming transform/observe on `Unified`
  (the frontier the spike currently buffers around). Even minimal — enough to learn whether it rides
  the transform plane or needs a new streaming plane. Resolves the streaming half of R2/R3. *(large / uncertain — this is where a 3rd core seam would show up if any)*

## P3 — Contracts & accounting (medium)

- **3.1 🟡 R7 — refine bypass-safety.** `[[refine]]` can drop `authorize`; unknown names silently
  no-op; no trace. **Fix:** validate `drop` names (error on unknown), make security-critical
  middleware (`authorize`/`credentials`/admission) **structurally un-droppable**, emit
  `refine.trace/v1`. *(medium — the F24 contract)*
- **3.2 🟡 R9 — per-attempt accounting.** `attempt` is on the context but `UsageRecord`/`CostRecord`/
  `AuditRecord` carry only `call_id` → fan-out/fallback rows can't be reconciled/deduped. **Fix:** add
  `attempt`/`attempt_id` to those records + their extension JSON. *(small-medium)*
- **3.3 🟡 R10 — scoped in-flight limits + honest admission docs.** Serve-level admission can't express
  tenant/model/user concurrency (runs pre-identity); IP "admission" is actually an INGRESS middleware
  and route lookup happens first (`gateway.rs:375`), despite docs saying "before routing." **Fix:**
  document the split honestly, and add a **scoped lease plane after auth/resolve** for
  tenant/model concurrency. *(medium; overlaps 1.1/2.1)*

## P4 — Hardening & honesty (low)

- **4.1 ⚪ R15 — leaky upstream errors.** `forward.rs:254` returns detailed network/client errors to
  the caller. **Fix:** generic **502** to the client; log/export the detail internally. *(small)*
- **4.2 ⚪ R13 — `catch_all` is ungoverned.** **Fix:** require `allow_ungoverned_catch_all = true` +
  a startup warning / audit marker. *(small)*
- **4.3 ⚪ R14 — doc drift.** `ACHIEVEMENTS.md` stale; `CORE.md` omits newer frozen enums
  (verify `Reconciliation`); sanitize docs still claim "raw-preserved" (now conditional); stale plugin
  comments. *(small — the ch16 dangling ref is already fixed by the Refine chapter)*

## P5 — MVP productization (separate track — after the core is proven complete)

The `[routing.*]` recursive-strategy redesign + builtin special-route catalog + model-field
addressing; zero-config provider defaults (env auto-enable); workspaces + admin-port (3001) key
management; model/route/workspace allow-deny lists; Prometheus export; first-class caching. *(each
rides a proven seam; this is assembly/ergonomics, not architecture — do it once the core is final.)*

---

### Sequencing notes
- **P0 first** (correctness/safety — needed before any external share).
- **P1 before P2** — `RoutingState` (1.1) blocks provider-capacity (2.1); the Meter shape (1.3) blocks
  distributed limits. Lock the seams before building on them.
- **P2 is the real test** — if a 3rd deliberate core seam is needed, it surfaces in 2.1/2.2/2.3
  (especially `Stream→Stream`). Closing these = "core proven complete."
- **P5 is productization** — deliberately last; it's assembling proven seams, not validating them.
