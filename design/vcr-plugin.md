# VCR (Cassette) Plugin — Design

## 1. Motivation

LLM-backed tests are flaky, slow, and expensive: tokens cost money, providers rate-limit, jitter perturbs streaming, and model upgrades silently rewrite "golden" outputs. The VCR plugin records the first live response for a given request and replays it byte-for-byte thereafter. This delivers story **H3** and is the substrate for **H4** (capture N independent realisations of the same prompt and pin them all).

## 1b. The contract is HTTP headers

VCR is **header-driven**. Every interaction between client and plugin happens through three HTTP headers:

| Header | Purpose | Set by |
|---|---|---|
| `X-Nanogateway-VCR-Run-Id` | Scope: `{test_name}/{run_number}` (mandatory; absent → passthrough) | Test runner / client / manually |
| `X-Nanogateway-VCR-Cassette` | Label for this call. Auto-derived for replay; **required for record**. | Same |
| `X-Nanogateway-VCR-Mode` | `replay` (default when run-id is set), `record`, `re_record`, `passthrough` | Environment / per-request |

Any client in any language that can set headers can drive VCR. No SDK is load-bearing; a convenience wrapper (pytest plugin, jest setup) is a ~50-line helper, not part of the gateway contract.

## 2. Architectural picture

**The gateway both records and replays.** That choice diverges from an earlier draft (which proposed SDK-records / gateway-replays) for three reasons that proved load-bearing during implementation:

1. **Streaming response capture is hard outside the gateway.** A response-side SDK would have to re-implement chunk timing, content-type negotiation, and provider quirks (SSE vs. NDJSON vs. event-stream). The gateway already sees the response stream byte-for-byte — capturing it there is a `tee` channel, not a re-implementation.
2. **One mental model for users.** "The gateway is where tape-recording happens" matches the analogy to VCR.py / VCR.rb / Polly.js. Splitting record (SDK) from replay (gateway) confused everyone we walked through it.
3. **Operator control over recording.** With gateway-records, the operator (`NANOGATEWAY_VCR_ALLOW_RECORD=true` on dev gateways; unset everywhere else) decides who can write. The SDK can't be tricked into writing in CI; the env var on a CI gateway makes it physically impossible.

Three pieces compose:

- **`BlobStore` trait** — opaque storage for cassettes. Distinct from `StateBackend` (counter / KV) because cassettes are tens-of-KB to multi-MB blobs with structured metadata.
- **`Plugin` trait — streaming-aware.** The trait gained `Phase::OnResponseChunk` and `Phase::OnResponseEnd` to let VCR observe (and capture) response bytes. Other plugins that don't opt in (`wants_buffered_response = false`) pay nothing.
- **`VcrPlugin`** — Tier 2, in-tree (`crates/nanogateway-plugin-vcr`), config-toggleable. Runs in `PostAuth` (to handle replay short-circuit) and `OnResponseEnd` (to finalize a recording).

Per request, simplified:

1. Read `X-Nanogateway-VCR-Run-Id`; absent → passthrough.
2. Resolve mode (header > default Replay). Passthrough → continue.
3. If recording: enforce env-var gate + label requirement. Refuse loud.
4. Build `storage_key = {tenant}/{run_id}/{label}.json`. `tenant` defaults to `"default"`; multi-team customers populate `Identity.team_id` via auth and get isolation for free.
5. Replay: look up. Hit → `Decision::Respond` with the cassette response (drift-check the request hash first). Miss → `on_replay_miss` (default 502).
6. Record: check for conflict (refuse 409 for `record`, overwrite for `re_record`). Stash request metadata in `ctx.tags`. Continue upstream.
7. `OnResponseEnd`: if the request was marked for recording, serialise `(request, response)` to JSON and `put`/`put_if_absent` to the store.

## 3. `BlobStore` trait

Lives in `crates/nanogateway-plugin/src/blob.rs`:

```rust
#[async_trait]
pub trait BlobStore: Send + Sync + 'static {
    async fn put(&self, key: &str, blob: Bytes, metadata: HashMap<String, String>) -> Result<(), BlobError>;
    async fn put_if_absent(&self, key: &str, blob: Bytes, metadata: HashMap<String, String>) -> Result<bool, BlobError>;
    async fn get(&self, key: &str) -> Result<Option<Blob>, BlobError>;
    async fn delete(&self, key: &str) -> Result<(), BlobError>;
    async fn list(&self, prefix: &str) -> Result<Vec<String>, BlobError>;
    fn name(&self) -> &'static str;
}
```

Design choices: `bytes::Bytes` (zero-copy from the response path), free-form `HashMap<String, String>` metadata (serialises directly to S3 object-metadata or sibling JSON), no TTL (cassettes don't expire), no streaming reads/writes in v2.0 (`put_streaming` can be added non-breakingly).

Implementations shipped:
- **`InMemoryBlobStore`** — `tokio::sync::RwLock<HashMap<String, Blob>>`. Tests and default when no `[plugins.vcr.store]` is given.
- **`FileSystemBlobStore`** (in the VCR crate) — `{root}/{key}` with `key` interpreted as a path. Metadata in a sibling `.meta.json`. `put_if_absent` uses `OpenOptions::new().create_new(true)` for cross-process atomicity. `list` walks the prefix dir.

S3 / R2 / GCS implementations are planned customer-supplied Tier 3 plugins (a v2.1 deliverable, not v2.0 core).

## 4. Plugin trait — streaming-aware

The trait evolved during implementation to support gateway-side response capture:

```rust
pub enum Phase {
    PostAuth,        // request side, after auth has populated Identity
    OnResponseChunk, // each upstream chunk (only for plugins that opt in)
    OnResponseEnd,   // after the response stream completes
}

pub enum Decision {
    Continue,
    Respond { status: StatusCode, headers: Vec<(HeaderName, HeaderValue)>, body: ResponseBody },
}

pub enum ResponseBody {
    Buffered(Bytes),
    Stream(BoxStream<'static, Result<Bytes, std::io::Error>>),
}
```

Plugins opt into buffered request bodies (`wants_buffered_request -> bool`) and buffered response bodies (`wants_buffered_response -> bool`) independently. The chain middleware only buffers when a plugin asks. Streaming response observation is via a tee channel (`STREAM_CHANNEL_DEPTH = 8`); the caller gets the original stream unmodified, and observing plugins get a copy.

## 5. Cassette format

One cassette = one JSON file. `schema_version` is mandatory and checked on read.

```json
{
  "schema_version": 1,
  "match": {
    "method": "POST",
    "path": "/v1/messages",
    "request_hash": "sha256:8f3a...c1"
  },
  "request": {
    "method": "POST",
    "path": "/v1/messages",
    "headers": { "content-type": "application/json" },
    "body": "{\"model\":\"claude-opus-4-7\",...}"
  },
  "response": {
    "status": 200,
    "headers": { "content-type": "application/json" },
    "body": "{\"id\":\"msg_01...\",...}"
  },
  "metadata": {
    "recorded_at": "2026-05-11T12:34:56Z",
    "gateway_version": "0.0.0",
    "provider": "anthropic"
  }
}
```

Bodies are stored as UTF-8 strings (hard error on record if not valid UTF-8 — every provider we care about ships UTF-8). Streaming chunks land in a `response.stream` array on the cassette; replay re-emits as SSE with original timing capped at `max_chunk_delay_ms`.

## 6. Cassette identification — label + hash

Two values identify a cassette, and **both** matter:

- **Label** — stable human-author name supplied by the SDK / caller in `X-Nanogateway-VCR-Cassette`. Required for record (no auto-naming on the write path, so every cassette is deletable by name). Replay auto-derives `auto-{short_hash(path)}` if missing, so historical recordings keep working.
- **Request hash** — sha256 of `{method, path, body}`. Stored in the cassette's `match` block. On replay, recomputed and compared to the stored hash. Mismatch → loud error: `cassette {label}: request changed since recording`. UUID-in-prompt and similar non-determinism surface here.

**Storage key:** `{tenant}/{run_id}/{label}.json`. `tenant` is populated from `Identity.team_id` (set by the customer's auth plugin) or defaults to `"default"`.

## 7. Run scoping

H4: same test, N runs, N independent cassette sets. Test runner sets `X-Nanogateway-VCR-Run-Id: {test_name}/{run_number}` on every request. The plugin uses this verbatim as the prefix.

Examples:
- `tests/test_chat.py::test_basic/1`
- `e2e/agents/planner/run-2026-05-11-001`

If the header is absent, the plugin passes through — a non-VCR-aware client doesn't accidentally start writing cassettes.

## 8. Modes — explicit, no `auto`

Four modes; an earlier draft had an `auto` mode that conditionally recorded on miss. We dropped it: implicit recording was confusing in dev (developers couldn't tell when they were burning tokens) and dangerous in CI (env-var typo could turn the whole suite into a record run). Today every recording is explicit.

| Mode | What it does | Gating |
|---|---|---|
| `replay` (default) | Look up cassette. Hit → replay. Miss → `on_replay_miss` (default 502). | None. |
| `record` | Forward upstream and record. **409 if a cassette already exists at the key.** | `NANOGATEWAY_VCR_ALLOW_RECORD=true` AND label header present. |
| `re_record` | Forward upstream and record, overwriting any existing cassette. | Same as `record`. |
| `passthrough` | Skip VCR entirely. | None. |

**Why `record` returns 409 instead of silently overwriting:** "I asked to record and got a cassette" must mean THIS response was recorded, not a stale one preserved from before. To overwrite, the dev either uses `re_record` or deletes the cassette explicitly via `DELETE /v1/cassettes/{run_id}/{label}` on the admin port.

**Why label is required for record:** auto-derived labels (`auto-{hash(path)}`) drift across refactors and become un-deletable. Forcing the caller to name the cassette on the write path keeps the corpus inspectable.

## 9. The local-record / CI-replay-only contract

Recording happens **only on a developer's machine**. CI runs in **replay-only mode**. The gateway makes this enforceable independent of BlobStore credentials:

| Role | `VCR_MODE` env | `NANOGATEWAY_VCR_ALLOW_RECORD` | BlobStore credentials | Behavior on record-shaped request |
|---|---|---|---|---|
| Dev gateway | unset / `record` | `true` | read+write | records |
| CI gateway | `replay` | unset | read-only | **403 from the gateway**, even before BlobStore is touched |

Two locks: the env var and the read-only credentials. Either one alone is sufficient; both together make accidental CI writes impossible.

A typical local-dev flow:

```
$ NANOGATEWAY_VCR_ALLOW_RECORD=true cargo run
$ pytest --vcr-mode=record  # records the missing cassettes
$ pytest --vcr-mode=replay  # replays them, drift-checks against record hash
$ git add tests/cassettes/  # FileSystem backend; commit the cassettes
```

CI just runs `pytest --vcr-mode=replay` against a gateway with the env var unset.

## 10. Config schema

```toml
[plugins.vcr]
enabled = true
on_replay_miss = "error_502"            # error_502 | passthrough
max_chunk_delay_ms = 5                  # cap streaming-replay inter-chunk delay

[plugins.vcr.store]
type = "file_system"                    # in_memory | file_system
root = "tests/cassettes"                # file_system only
```

`enabled` is recognized by the plugin factory; the rest is deserialised into `VcrConfig`. S3 / R2 store backends are not in v2.0; they're planned as customer-supplied Tier 3 plugins so they don't pull AWS SDK weight into the gateway binary.

## 11. Admin surface

`DELETE /v1/cassettes/{run_id}/{label}` on the admin port. Gated by `NANOGATEWAY_VCR_ALLOW_RECORD` (same lock as record). Deletes both the cassette and any sibling `.meta.json`. Returns 404 if absent, 204 on success.

There is **no admin upload endpoint.** Recording is the gateway's job, triggered by the `X-Nanogateway-VCR-Mode: record` header on a proxy-port request — not a separate write channel.

## 12. Implementation phases

Reflecting what landed:

- **Phase 1 — Plugin trait evolution** (~150 LOC). `Decision::Respond` (renamed from `Reject`, body widened to `ResponseBody::{Buffered, Stream}`), `Phase::OnResponseChunk`/`OnResponseEnd`, owned `RequestSnapshot`, opt-in buffered request/response.
- **Phase 2 — `BlobStore` trait + `InMemoryBlobStore`** (~150 LOC). Trait in `nanogateway-plugin`; `put_if_absent` race-semantics tests.
- **Phase 3 — `FileSystemBlobStore`** (~220 LOC). Path-as-key, sibling `.meta.json`, `create_new` atomicity.
- **Phase 4 — `VcrPlugin`** (~600 LOC + tests). Modes, key derivation, drift detection, env-gating, label-required.
- **Phase 5 — Admin DELETE** (~80 LOC). Wired through `AdminState.vcr_store`.

Not in v2.0:
- S3 / R2 / GCS BlobStore implementations.
- pytest / jest convenience wrappers.
- Cassette browsing CLI (`BlobStore::list` is implemented, no CLI on top).
- Cassette compression.

## 13. Customer deployability

- **Multi-tenant isolation** via `Identity.team_id` → `{tenant}` storage prefix. Single-tenant deployments use `"default"`.
- **BlobStore portability**: trait is open; customers ship S3 / GCS / Azure as Tier 3 plugins without recompiling the gateway.
- **No phone-home.** Cassettes stay in the customer's storage.
- **Operability**: cassette hits/misses/drift surface via tags (`vcr.hit`, `vcr.miss`, `vcr.drift`) that the pricing/OTel plugins can pick up. Per-cassette Prometheus counters are planned, not shipped.

## 14. Foot-guns to know

- **Streaming bodies**: the gateway tees the response stream; observing plugins see a copy without buffering through the chain. Tee channel depth is 8 (`STREAM_CHANNEL_DEPTH`); slow consumers don't backpressure the caller, they get `lagged` and drop chunks.
- **Sensitive data in cassettes**: request bodies often contain PII or proprietary prompts. v2.0 ships no redaction; planned `[plugins.vcr.redact]` (JSON-pointer paths + header strip) lands in v2.1. Until then, don't enable VCR on prod gateways.
- **Concurrent writes**: parallel test workers on the same `(run_id, label)` race. `record` mode uses `put_if_absent`; the loser sees 409.
- **Cassette versioning**: `schema_version: 1` mandatory; unknown versions error rather than mis-deserialise.
- **Time-based fields in request bodies**: prompts like "current date is 2026-05-11" perturb the hash daily. The plugin doesn't autodetect; convention is for the test author to freeze time in their fixture.
- **Replay timing**: full-fidelity replay re-emits chunks with original `delay_ms`, which is slow. `max_chunk_delay_ms = 5` caps it.

## 15. What this does NOT cover

- **Eval over recorded runs (H5)** — depends on the Inference rollup data model.
- **Variant replay (H6)** — replaying a captured run against a different model/prompt; depends on this plugin landing plus the variant config schema.
- **Cassette browsing UI** — `BlobStore::list` enables a CLI, but no UI ships in v2.0.
- **Pre-record redaction** — body redaction lands in v2.1.

## 16. What this locks in

- **`BlobStore` trait shape** — caching (semantic + exact-match) will use the same trait. Reshaping it for TTL needs breaks VCR.
- **`Decision::Respond` semantics with streaming body** — short-circuit with a synthesised response, buffered OR streaming. Future plugins (caching, prerendered errors) reuse this without inventing new variants.
- **`Phase::OnResponseChunk` / `OnResponseEnd`** — gateway-side response observation. Any plugin that needs to see the response (redaction, OTel, audit) uses these.
- **`X-Nanogateway-*` header namespace** — sets the precedent for cross-cutting client-plugin signaling.
- **JSON-per-cassette with `schema_version`** — locks in human-readability and PR diff-ability; future msgpack is a version bump + translator.

## 17. TL;DR

Three pieces: a `BlobStore` trait (in-memory + filesystem in v2.0), the streaming-aware Plugin trait (already in the framework), and `VcrPlugin` (Tier 2, in-tree).

Contract: three HTTP headers — `X-Nanogateway-VCR-Run-Id`, `X-Nanogateway-VCR-Cassette`, `X-Nanogateway-VCR-Mode`. Any client in any language drives VCR.

Cassettes live at `{tenant}/{run_id}/{label}.json`. The gateway both records and replays; recording is gated by `NANOGATEWAY_VCR_ALLOW_RECORD=true` (so CI gateways physically can't write) and requires an explicit label (so every cassette is deletable by name).

Four modes — `replay` (default), `record` (refuses 409 on conflict), `re_record` (overwrites), `passthrough`. `record` and `re_record` are the only write modes; both are env-gated.

H3 and H4 unblocked; Plugin trait is now streaming-aware and future-proof for caching, audit, and response redaction.
