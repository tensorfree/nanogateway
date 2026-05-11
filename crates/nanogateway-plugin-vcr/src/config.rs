//! `[plugins.vcr]` TOML configuration.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VcrConfig {
    /// What to do when `mode = replay` and a cassette is missing.
    /// `error_502` fails loud (CI default). `passthrough` falls back to
    /// upstream (not recommended for CI but useful for local dev).
    #[serde(default)]
    pub on_replay_miss: ReplayMissAction,

    /// Cap on per-chunk inter-chunk delays during streaming replay.
    /// Recorded delays larger than this are clamped so tests don't pay
    /// the full upstream wall-clock for soak/latency-recordings.
    #[serde(default = "default_max_chunk_delay_ms")]
    pub max_chunk_delay_ms: u64,

    /// Storage backend.
    pub store: StoreConfig,
}

fn default_max_chunk_delay_ms() -> u64 {
    5
}

/// Four modes; `record` and `re_record` differ on what happens when a
/// cassette already exists at the target key. Both require the gateway
/// to have `NANOGATEWAY_VCR_ALLOW_RECORD=true` (production / CI
/// gateways don't set it so any record-shaped request returns 403).
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Look up the cassette; on hit, replay; on miss, apply
    /// `on_replay_miss`. Default when a `X-Nanogateway-VCR-Run-Id`
    /// header is set but no `X-Nanogateway-VCR-Mode` is.
    #[default]
    Replay,
    /// Forward upstream and record the response. **Fails with HTTP 409
    /// if a cassette already exists at the target key** — the caller
    /// should either delete the old cassette via the admin API or use
    /// `re_record` to overwrite. Refusing the silent-overwrite case
    /// keeps tests honest: "I asked to record and got a cassette" means
    /// THIS response was recorded, not a stale one preserved from
    /// before.
    Record,
    /// Forward upstream and record, **overwriting any existing
    /// cassette**. Explicit re-record op for the "model upgraded, my
    /// fixtures are stale, refresh them all" workflow.
    ReRecord,
    /// Skip VCR entirely for this request.
    Passthrough,
}

impl Mode {
    pub fn from_header(value: Option<&str>) -> Option<Self> {
        match value? {
            "replay" => Some(Self::Replay),
            "record" => Some(Self::Record),
            "re_record" => Some(Self::ReRecord),
            "passthrough" => Some(Self::Passthrough),
            _ => None,
        }
    }

    /// `true` for both `record` and `re_record` — used to gate the
    /// `allow_record` env-var check and the label-required check.
    pub fn is_recording(self) -> bool {
        matches!(self, Self::Record | Self::ReRecord)
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayMissAction {
    #[default]
    #[serde(rename = "error_502")]
    Error502,
    Passthrough,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreConfig {
    InMemory,
    FileSystem { root: String },
}
