//! Meta-config — the **bootstrap**: *where the gateway's config comes from*, and how
//! to serve. Distinct from the runtime config (`ConfigSnapshot`: providers, users,
//! authz, credentials). One small file answers the chicken-and-egg root — "where do I
//! read my real config?" — instead of a pile of `SPIKE_*` flags.
//!
//! ```toml
//! # gateway.meta.toml
//! addr     = "127.0.0.1:8787"
//! env_file = "~/Development/.env"     # optional: load secrets for credential injection
//!
//! [config]
//! source      = "watched-file"        # file | watched-file
//! path        = "dogfood.toml"
//! interval_ms = 500
//! ```
//!
//! The factory [`ConfigSource::into_manager`] turns the meta's `[config]` block into a
//! live [`ConfigManager`] — adding a source kind (github, db, control-plane) is a new
//! enum arm + one factory line, not surgery in `main`.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use super::file::{FileConfigManager, WatchedFileConfigManager};
use super::manager::ConfigManager;

/// Where the runtime config comes from — the selectable `ConfigManager` source.
/// `#[serde(tag = "source")]`: `source = "watched-file"` picks the variant.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "source", rename_all = "kebab-case")]
pub enum ConfigSource {
    /// Read a file once (static); the degenerate one-event stream.
    File { path: String },
    /// Poll a file's mtime and hot-reload on change.
    WatchedFile {
        path: String,
        #[serde(default = "default_interval")]
        interval_ms: u64,
    },
    // Future kinds slot in here — `Github { repo, ... }`, `ControlPlane { url, ... }` —
    // each a new arm in `into_manager`, nothing else changing.
}

impl Default for ConfigSource {
    fn default() -> Self {
        ConfigSource::File { path: "config.toml".to_string() }
    }
}

impl ConfigSource {
    /// **The factory:** meta-config → the live config manager.
    pub fn into_manager(self) -> Box<dyn ConfigManager> {
        match self {
            ConfigSource::File { path } => Box::new(FileConfigManager::new(path)),
            ConfigSource::WatchedFile { path, interval_ms } => {
                Box::new(WatchedFileConfigManager::new(path, Duration::from_millis(interval_ms)))
            }
        }
    }
}

fn default_interval() -> u64 {
    500
}

fn default_addr() -> String {
    "127.0.0.1:8787".to_string()
}

/// The whole bootstrap: the config source + the listen address + an optional secret
/// `env_file`. Loaded once at startup.
#[derive(Debug, Clone, Deserialize)]
pub struct MetaConfig {
    #[serde(default = "default_addr")]
    pub addr: String,
    /// A `.env` file to load into the process environment at boot, so credential
    /// plugins (which read the environment) resolve their secrets. A leading `~/`
    /// expands to `$HOME`.
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub config: ConfigSource,
}

impl Default for MetaConfig {
    fn default() -> Self {
        Self { addr: default_addr(), env_file: None, config: ConfigSource::default() }
    }
}

impl MetaConfig {
    /// Resolve the bootstrap: the file named by `SPIKE_META` if set, else `gateway.meta.toml`
    /// if present, else the built-in defaults (read `config.toml` once, serve on :8787).
    pub fn load() -> Self {
        let path = std::env::var("SPIKE_META")
            .ok()
            .or_else(|| Path::new("gateway.meta.toml").exists().then(|| "gateway.meta.toml".to_string()));
        let Some(path) = path else { return Self::default() };
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("meta-config: failed to parse {path}: {e} — using defaults");
                Self::default()
            }),
            Err(e) => {
                eprintln!("meta-config: cannot read {path}: {e} — using defaults");
                Self::default()
            }
        }
    }

    /// Load secrets from `env_file` into the process environment, so credential plugins
    /// resolve them. Does NOT clobber an already-set var (explicit env wins). Logs the
    /// names loaded (never the values). Called once at boot, before any task spawns.
    pub fn load_secrets(&self) {
        let Some(raw) = &self.env_file else { return };
        let path = match raw.strip_prefix("~/") {
            Some(rest) => match std::env::var("HOME") {
                Ok(home) => format!("{home}/{rest}"),
                Err(_) => raw.clone(),
            },
            None => raw.clone(),
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            eprintln!("meta-config: env_file {path} not found — skipping secret load");
            return;
        };
        let mut loaded = Vec::new();
        for line in text.lines() {
            let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let (k, v) = (k.trim(), v.trim().trim_matches(|c| c == '"' || c == '\''));
                if std::env::var(k).is_err() {
                    std::env::set_var(k, v);
                    loaded.push(k.to_string());
                }
            }
        }
        if !loaded.is_empty() {
            println!("nanogateway: loaded {} secret(s) from {path}: {loaded:?}", loaded.len());
        }
    }
}
