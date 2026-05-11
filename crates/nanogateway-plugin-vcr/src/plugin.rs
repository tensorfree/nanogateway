//! [`VcrPlugin`] — record-and-replay against a [`BlobStore`].
//!
//! Three phases:
//! - **`PostAuth`** — look up a cassette by `{tenant}/{run_id}/{label}.json`.
//!   Hit: recompute the request hash, compare to stored hash, replay on
//!   match or fail with drift on mismatch. Miss (in `record` or `auto`
//!   mode): mark this request as "record this response" via a tag.
//! - **`OnResponseEnd`** — fires after the stream completes. If the
//!   request was marked for recording, build the cassette JSON from the
//!   buffered response body + metadata and write it via `BlobStore::put`.
//!
//! Cassette key layout: `{tenant}/{run_id}/{label}.json`. Tenant defaults
//! to `"default"`; multi-team customers populate `Identity.team_id` and
//! get isolation for free.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, StatusCode};
use nanogateway_plugin::{
    BlobError, BlobStore, Decision, Phase, Plugin, RequestCtx, ResponseBody, ResponseSummary,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::cassette::{
    Cassette, CassetteError, MatchSpec, RecordedRequest, RecordedResponse, SCHEMA_VERSION,
};
use crate::config::{Mode, ReplayMissAction, VcrConfig};

const HDR_RUN_ID: &str = "x-nanogateway-vcr-run-id";
const HDR_CASSETTE: &str = "x-nanogateway-vcr-cassette";
const HDR_MODE: &str = "x-nanogateway-vcr-mode";

const TAG_RECORD_KEY: &str = "vcr.record_key";
const TAG_RECORD_REQUEST_HASH: &str = "vcr.record_request_hash";
const TAG_RECORD_LABEL: &str = "vcr.record_label";
const TAG_RECORD_RUN_ID: &str = "vcr.record_run_id";
const TAG_RECORD_METHOD: &str = "vcr.record_method";
const TAG_RECORD_PATH: &str = "vcr.record_path";
const TAG_RECORD_REQUEST_BODY: &str = "vcr.record_request_body";
/// Set to `"overwrite"` when the request came in via `Mode::ReRecord`,
/// driving `on_response_end` to use `put` instead of `put_if_absent`.
const TAG_RECORD_OVERWRITE: &str = "vcr.record_overwrite";

const PHASES: &[Phase] = &[Phase::PostAuth, Phase::OnResponseEnd];

pub struct VcrPlugin {
    id: String,
    config: VcrConfig,
    store: Arc<dyn BlobStore>,
    /// `true` when the gateway operator opted into recording via
    /// `NANOGATEWAY_VCR_ALLOW_RECORD=true`. Local-dev gateways set this;
    /// CI / production gateways don't. Record-mode requests against a
    /// gateway with `allow_record=false` are rejected with 403 to make
    /// the "CI never writes" contract enforceable at the gateway,
    /// independent of BlobStore credentials.
    allow_record: bool,
}

#[derive(Debug, Error)]
pub enum VcrPluginError {
    #[error("VCR cassette store error: {0}")]
    Store(#[from] BlobError),
    #[error("VCR cassette format error: {0}")]
    Cassette(#[from] CassetteError),
}

impl VcrPlugin {
    pub fn new(
        id: impl Into<String>,
        config: VcrConfig,
        store: Arc<dyn BlobStore>,
        allow_record: bool,
    ) -> Self {
        Self {
            id: id.into(),
            config,
            store,
            allow_record,
        }
    }

    /// Expose the underlying [`BlobStore`] so the binary can hand it to
    /// the admin router for cassette deletion. Cassette write/delete is
    /// gated identically (same env var); see [`crate::config`].
    pub fn store(&self) -> Arc<dyn BlobStore> {
        Arc::clone(&self.store)
    }
}

#[async_trait]
impl Plugin for VcrPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn phases(&self) -> &[Phase] {
        PHASES
    }

    fn wants_buffered_request(&self) -> bool {
        true
    }

    fn wants_buffered_response(&self) -> bool {
        true
    }

    async fn on_request(&self, ctx: &mut RequestCtx, _phase: Phase) -> Decision {
        let Some(run_id) = read_header(ctx, HDR_RUN_ID) else {
            // No run-id → not a VCR-aware request. Pass through.
            return Decision::Continue;
        };
        let mode_header = read_header(ctx, HDR_MODE);
        // No explicit mode but run-id is present → default to replay.
        let mode = mode_header
            .as_deref()
            .and_then(|s| Mode::from_header(Some(s)))
            .unwrap_or(Mode::Replay);
        if mode == Mode::Passthrough {
            return Decision::Continue;
        }

        // Record-mode gating: env-var must allow it AND the caller must
        // name the cassette. Two locks so a CI gateway can't be tricked
        // into writing by a stray header, AND so a dev can't record
        // un-deletable cassettes by forgetting the label header.
        if mode.is_recording() {
            if !self.allow_record {
                return Decision::Respond {
                    status: StatusCode::FORBIDDEN,
                    headers: Vec::new(),
                    body: ResponseBody::Buffered(Bytes::from_static(
                        b"VCR recording is disabled on this gateway. \
                         Set NANOGATEWAY_VCR_ALLOW_RECORD=true to enable.",
                    )),
                };
            }
            if read_header(ctx, HDR_CASSETTE).is_none() {
                return Decision::Respond {
                    status: StatusCode::BAD_REQUEST,
                    headers: Vec::new(),
                    body: ResponseBody::Buffered(Bytes::from_static(
                        b"VCR record requires X-Nanogateway-VCR-Cassette \
                         (auto-naming is disabled to keep cassettes deletable).",
                    )),
                };
            }
        }

        // Label: required for record (checked above), auto-derived for
        // replay so unlabeled requests can still find cassettes (e.g.
        // historical recordings before the label requirement landed).
        let label = read_header(ctx, HDR_CASSETTE)
            .unwrap_or_else(|| format!("auto-{}", short_hash(ctx.request.path.as_bytes())));

        let tenant = ctx
            .identity
            .team_id
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        let storage_key = format!("{tenant}/{run_id}/{label}.json");

        let body_for_hash = ctx
            .request
            .body
            .as_ref()
            .cloned()
            .unwrap_or_else(Bytes::new);
        let request_hash = hash_request(
            ctx.request.method.as_str(),
            &ctx.request.path,
            &body_for_hash,
        );

        match mode {
            Mode::Replay => match self.store.get(&storage_key).await {
                Ok(Some(blob)) => {
                    return match Cassette::from_bytes(&blob.bytes) {
                        Ok(cassette) => replay_decision(&cassette, &storage_key, &request_hash),
                        Err(err) => internal_error(format!(
                            "cassette at {storage_key} failed to parse: {err}"
                        )),
                    };
                }
                Ok(None) => {
                    return on_replay_miss(self.config.on_replay_miss, &storage_key);
                }
                Err(err) => {
                    return internal_error(format!(
                        "VCR store unavailable looking up {storage_key}: {err}"
                    ));
                }
            },
            Mode::Record => {
                // Conflict check: refuse to silently clobber an existing
                // cassette. The dev either uses `re_record` to overwrite
                // explicitly or deletes the old cassette via the admin
                // API first.
                match self.store.get(&storage_key).await {
                    Ok(Some(_)) => {
                        return Decision::Respond {
                            status: StatusCode::CONFLICT,
                            headers: Vec::new(),
                            body: ResponseBody::Buffered(Bytes::from(format!(
                                "Cassette already exists at {storage_key}. \
                                 Use mode=re_record to overwrite, or DELETE \
                                 /v1/cassettes/{run_id}/{label} via the admin API."
                            ))),
                        };
                    }
                    Ok(None) => {
                        // Clear path — fall through to record.
                    }
                    Err(err) => {
                        return internal_error(format!(
                            "VCR store unavailable checking {storage_key}: {err}"
                        ));
                    }
                }
            }
            Mode::ReRecord => {
                // Explicit overwrite — no conflict check. on_response_end
                // calls `put` (not `put_if_absent`) for this request.
            }
            Mode::Passthrough => {
                // Handled in the early-return at the top of this method.
                // The match is exhaustive; this arm is a defensive no-op
                // in case the early-return logic is ever changed.
                return Decision::Continue;
            }
        }

        // Record path: stash metadata in tags so on_response_end can
        // finalize. ctx.request.body is already buffered (we set
        // wants_buffered_request = true).
        let body_str = std::str::from_utf8(&body_for_hash)
            .map(|s| s.to_owned())
            .unwrap_or_default();
        ctx.tags.insert(TAG_RECORD_KEY.to_owned(), storage_key);
        ctx.tags
            .insert(TAG_RECORD_REQUEST_HASH.to_owned(), request_hash);
        ctx.tags.insert(TAG_RECORD_LABEL.to_owned(), label);
        ctx.tags.insert(TAG_RECORD_RUN_ID.to_owned(), run_id);
        ctx.tags.insert(
            TAG_RECORD_METHOD.to_owned(),
            ctx.request.method.as_str().to_owned(),
        );
        ctx.tags
            .insert(TAG_RECORD_PATH.to_owned(), ctx.request.path.clone());
        ctx.tags
            .insert(TAG_RECORD_REQUEST_BODY.to_owned(), body_str);
        if matches!(mode, Mode::ReRecord) {
            ctx.tags
                .insert(TAG_RECORD_OVERWRITE.to_owned(), "overwrite".to_owned());
        }

        Decision::Continue
    }

    async fn on_response_end(&self, ctx: &mut RequestCtx, summary: &ResponseSummary<'_>) {
        let Some(storage_key) = ctx.tags.get(TAG_RECORD_KEY).cloned() else {
            // Not a recording session.
            return;
        };
        let request_hash = ctx
            .tags
            .get(TAG_RECORD_REQUEST_HASH)
            .cloned()
            .unwrap_or_default();
        let method = ctx.tags.get(TAG_RECORD_METHOD).cloned().unwrap_or_default();
        let path = ctx.tags.get(TAG_RECORD_PATH).cloned().unwrap_or_default();
        let request_body_str = ctx
            .tags
            .get(TAG_RECORD_REQUEST_BODY)
            .cloned()
            .unwrap_or_default();

        // Only buffered responses are recorded in v2.0. Streaming
        // capture is planned as a follow-up (chunk subscription + a
        // `stream` field on RecordedResponse — see cassette.rs).
        let Some(buffered_body) = summary.body else {
            tracing::warn!(
                key = %storage_key,
                "VCR record skipped: response was not buffered (streaming capture is a follow-up)"
            );
            return;
        };
        let response_body_str = std::str::from_utf8(buffered_body)
            .map(|s| s.to_owned())
            .unwrap_or_default();

        let mut response_headers = HashMap::new();
        for (k, v) in summary.headers.iter() {
            if let Ok(s) = v.to_str() {
                response_headers.insert(k.as_str().to_owned(), s.to_owned());
            }
        }

        let mut metadata = HashMap::new();
        metadata.insert("recorded_at".to_owned(), chrono::Utc::now().to_rfc3339());
        metadata.insert(
            "gateway_version".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        metadata.insert("bytes_seen".to_owned(), summary.bytes_seen.to_string());

        let cassette = Cassette {
            schema_version: SCHEMA_VERSION,
            match_spec: MatchSpec {
                method,
                path,
                request_hash,
            },
            request: RecordedRequest {
                headers: HashMap::new(),
                body: request_body_str,
            },
            response: RecordedResponse {
                status: summary.status.as_u16(),
                headers: response_headers,
                body: Some(response_body_str),
                stream: None,
            },
            metadata: metadata.clone(),
        };

        let bytes = match cassette.to_bytes() {
            Ok(b) => Bytes::from(b),
            Err(err) => {
                tracing::error!(error = ?err, "VCR cassette serialise failed");
                return;
            }
        };
        let overwrite = ctx
            .tags
            .get(TAG_RECORD_OVERWRITE)
            .is_some_and(|v| v == "overwrite");
        let write_result = if overwrite {
            // ReRecord: always overwrite.
            self.store.put(&storage_key, bytes, metadata).await
        } else {
            // Record: PUT-IF-ABSENT. The PostAuth check already
            // rejected if a cassette existed; the put_if_absent is a
            // belt-and-suspenders against a racing recorder writing
            // between our get-check and our write.
            match self
                .store
                .put_if_absent(&storage_key, bytes, metadata)
                .await
            {
                Ok(true) => Ok(()),
                Ok(false) => {
                    tracing::warn!(
                        key = %storage_key,
                        "VCR record race: cassette appeared between conflict check and write; \
                         keeping the winner's version. Use mode=re_record to overwrite."
                    );
                    Ok(())
                }
                Err(err) => Err(err),
            }
        };
        if let Err(err) = write_result {
            tracing::error!(error = ?err, key = %storage_key, "VCR cassette write failed");
        } else {
            tracing::info!(key = %storage_key, "VCR cassette written");
        }
    }
}

fn read_header(ctx: &RequestCtx, name: &str) -> Option<String> {
    ctx.request
        .headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_owned())
}

fn hash_request(method: &str, path: &str, body: &Bytes) -> String {
    let mut h = Sha256::new();
    h.update(method.as_bytes());
    h.update(b"\n");
    h.update(path.as_bytes());
    h.update(b"\n");
    h.update(body);
    let digest = h.finalize();
    format!("sha256:{}", to_hex(&digest))
}

fn short_hash(input: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(input);
    let digest = h.finalize();
    to_hex(&digest[..6])
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn replay_decision(cassette: &Cassette, key: &str, request_hash: &str) -> Decision {
    if cassette.match_spec.request_hash != request_hash {
        let body = format!(
            "VCR drift on cassette {key}: stored hash {} != current hash {request_hash}",
            cassette.match_spec.request_hash
        );
        tracing::warn!(key = %key, "VCR drift detected");
        return Decision::Respond {
            status: StatusCode::BAD_GATEWAY,
            headers: vec![drift_header()],
            body: ResponseBody::Buffered(Bytes::from(body)),
        };
    }
    let response = &cassette.response;
    let body_bytes = response
        .body
        .as_deref()
        .map(|s| Bytes::from(s.to_owned()))
        .unwrap_or_default();
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::OK);
    let mut headers: Vec<(HeaderName, HeaderValue)> = Vec::new();
    for (k, v) in &response.headers {
        // Skip hop-by-hop / framing headers — the gateway sets these.
        if matches!(
            k.to_lowercase().as_str(),
            "content-length" | "transfer-encoding" | "connection"
        ) {
            continue;
        }
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) else {
            continue;
        };
        headers.push((name, value));
    }
    headers.push(hit_header());
    Decision::Respond {
        status,
        headers,
        body: ResponseBody::Buffered(body_bytes),
    }
}

fn on_replay_miss(action: ReplayMissAction, key: &str) -> Decision {
    let message = format!("Cassette {key} not found. CI is replay-only; record locally first.");
    match action {
        ReplayMissAction::Error502 => Decision::Respond {
            status: StatusCode::BAD_GATEWAY,
            headers: vec![miss_header()],
            body: ResponseBody::Buffered(Bytes::from(message)),
        },
        ReplayMissAction::Passthrough => Decision::Continue,
    }
}

fn internal_error(msg: String) -> Decision {
    Decision::Respond {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        headers: Vec::new(),
        body: ResponseBody::Buffered(Bytes::from(msg)),
    }
}

fn hit_header() -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("x-nanogateway-vcr-status"),
        HeaderValue::from_static("hit"),
    )
}

fn miss_header() -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("x-nanogateway-vcr-status"),
        HeaderValue::from_static("miss"),
    )
}

fn drift_header() -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("x-nanogateway-vcr-status"),
        HeaderValue::from_static("drift"),
    )
}
