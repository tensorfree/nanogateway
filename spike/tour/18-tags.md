# Chapter 18 — Tags

[← Tour home](README.md) · Prev: [Guard](17-guard.md) · Next: [Quotas](19-quota.md) · **Tests:** [`tests/chapter_18_tags.rs`](../tests/chapter_18_tags.rs)

> The attribution sibling of `usage`/`pricing`. Tags are client-supplied advisory labels (team, env,
> feature) — and they ride the *same* open seam every plugin value uses.

## Intro

**What we look at.** Carrying untrusted, client-supplied labels for cost attribution — *without* ever
letting them become a governance key.

**Concept:** the difference between an **advisory tag** (unbounded, untrusted, for the customer's own
attribution) and a **bounded dimension** (Chapter 14 — keys policy and metrics). Tags ride the open
`Extensions` seam as a named value.

**Why it matters (architecture + product).** **Product:** "attribute this spend to `team=payments`."
Architecturally it's a one-file enricher that reuses the `ContextValue`/Extensions pattern — and a
reminder to keep untrusted input *off* the policy path.

---

## Part 1 — what it does

### Start from the scenarios (this is the product)

```toml
[providers.openai]
[plugins.tags]
```

**① Tags parsed and carried** — one header → a `tags.value/v1` value the post-effect plane (usage /
audit) can read · **② opt-in** — no header → no value (not an empty one), like `usage` on a
usage-less answer:

```yaml
request: { headers: { x-tz-tags: "team=payments,env=prod" } }
expect:  { extension: { kind: "tags.value/v1", value: { team: payments, env: prod } } }
```

Both are real tests in [`tests/chapter_18_tags.rs`](../tests/chapter_18_tags.rs)
(`tags_are_parsed_and_carried`, `no_header_means_no_tags_value`).

```mermaid
flowchart LR
  h["x-tz-tags: team=payments,env=prod"] --> t["tags @ INGRESS<br/>parse → RequestTags (named type)"]
  t --> e["Extension tags.value/v1 (open seam)"]
  e --> r["read by usage / audit — for ATTRIBUTION"]
  e -. "NEVER a governance key (untrusted, unbounded)" .-> x([⛔ not on the policy path])
```

> **⭐ Feature — cost attribution labels, kept off the policy path.** Tags are unbounded/untrusted, so
> they're carried for *attribution* only — never as a governance key (that's the bounded audit
> *dimensions* of Chapter 14). The distinction is deliberate: a client can't escalate via a label.

### What you can build right now

✅ Client cost-attribution labels (`team`, `env`, …) carried for downstream attribution · ✅ opt-in
(absent header → no value) · ✅ readable by usage/audit via the typed Extension.

---

## Part 2 — under the hood

`tags` (in `src/plugins/tags.rs`) is a pure `INGRESS` enricher (never blocks): parse one header into a
**named** `RequestTags` (a newtype over the key→value map — never a naked `BTreeMap` at a call site)
and put it on the open `Extensions` map as a `ContextValue` (`tags.value/v1`) — the same wrapper
pattern `UsageValue`/`AuditValue` use. Advisory means lenient: malformed pairs are skipped, never
rejected.

| Piece | In the spike |
| --- | --- |
| Parse + carry advisory tags (`tags.value/v1`) | `src/plugins/tags.rs` |

## From spike to production

| Stubbed / open | Production build | Behind the seam |
| --- | --- | --- |
| value-on-context only | **surface tags on the usage/audit/cost row** — slice spend by `team`/`env` | the value is on the open seam; a sink reads it by type |
| one header format | richer ingestion (multiple headers, allow-listed keys, defaults) | the `tags` plugin's parse |

**The architecture consequence.** Tags are a one-file enricher on the same Extensions/`ContextValue`
seam usage and audit use — so "attribute spend by team" is a downstream sink reading the value by
type, no engine change. The discipline that matters is keeping untrusted labels *off* the governance
path; the architecture makes that a clean separation (tags = a feature value, dimensions = bounded
policy keys), not a convention you have to remember.

## Next

The **rate-limit family** continues — per-tenant **Quotas & fairness** on the generic `Meter`:
**[Chapter 19 — Quotas →](19-quota.md)**.
