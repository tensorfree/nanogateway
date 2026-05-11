//! VCR (cassette) plugin for the nanogateway.
//!
//! Replay-side: looks up cassettes by label + run-id; on hit returns
//! `Decision::Respond` with the recorded body (buffered or streaming).
//! Record-side: on miss / explicit `record` mode, observes the upstream
//! response via the chunk + end-of-stream callbacks and writes a JSON
//! cassette to the configured `BlobStore`.

mod cassette;
mod config;
mod factory;
mod plugin;
mod store_fs;

pub use cassette::{Cassette, MatchSpec, RecordedRequest, RecordedResponse, StreamChunk};
pub use config::{Mode, ReplayMissAction, StoreConfig, VcrConfig};
pub use factory::{VCR_ID, VcrFactory};
pub use plugin::{VcrPlugin, VcrPluginError};
pub use store_fs::{FileSystemBlobStore, FileSystemError};

/// Re-export shape the binary uses when matching the `store` config. We
/// expose `StoreConfig` directly so the binary can pattern-match without
/// re-declaring the enum.
pub mod config_for_binary {
    pub use crate::config::StoreConfig as Mirror;
}
