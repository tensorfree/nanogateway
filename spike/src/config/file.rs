//! File-based config providers — one-event (static) + watched (hot-reload).
//!
//! Per properties.md → Hot reload: *"The static 'no hot reload' case is a
//! degenerate event stream of length 1. There's no special path for static-
//! config gateways; they're the same architecture with a one-element provider."*
//!
//! `FileConfigManager`         — reads once, emits one event, closes.
//! `WatchedFileConfigManager`  — polls mtime; emits a new event whenever
//!                                the file changes. Same architecture, more events.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;

use super::provider::{ConfigManager, ConfigSnapshot};

pub struct FileConfigManager {
    path: PathBuf,
}

impl FileConfigManager {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self { path: path.as_ref().to_path_buf() }
    }
}

impl ConfigManager for FileConfigManager {
    /// Yields exactly one `ConfigSnapshot` (the parsed file) then closes the
    /// channel. The degenerate one-event stream — same shape as a hot-reload
    /// provider, fewer events. The gateway loop exits when the channel closes.
    fn subscribe(&self) -> mpsc::Receiver<ConfigSnapshot> {
        let (tx, rx) = mpsc::channel(4);
        let path = self.path.clone();
        tokio::spawn(async move {
            match parse(&path) {
                Ok(snapshot) => { let _ = tx.send(snapshot).await; }
                Err(e) => eprintln!("config: failed to parse {}: {}", path.display(), e),
            }
        });
        rx
    }
}

/// Hot-reload provider — polls the file's mtime and emits a new event on change.
///
/// Demonstrates F3 from PLAN.md. The same `ConfigSnapshot` shape flows;
/// downstream `Composer::build` produces a new `Arc<Composition>` per event,
/// and in-flight calls keep their old Arc via MVCC.
pub struct WatchedFileConfigManager {
    path: PathBuf,
    poll_interval: Duration,
}

impl WatchedFileConfigManager {
    pub fn new(path: impl AsRef<Path>, poll_interval: Duration) -> Self {
        Self { path: path.as_ref().to_path_buf(), poll_interval }
    }
}

impl ConfigManager for WatchedFileConfigManager {
    fn subscribe(&self) -> mpsc::Receiver<ConfigSnapshot> {
        let (tx, rx) = mpsc::channel(4);
        let path = self.path.clone();
        let interval = self.poll_interval;
        tokio::spawn(async move {
            let mut last_mtime: Option<std::time::SystemTime>;
            // Emit initial snapshot.
            match parse(&path) {
                Ok(snap) => {
                    last_mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
                    if tx.send(snap).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    eprintln!("watched-config: initial parse failed: {}", e);
                    return;
                }
            }
            // Then poll for changes.
            loop {
                tokio::time::sleep(interval).await;
                let mtime = match std::fs::metadata(&path).and_then(|m| m.modified()) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if Some(mtime) == last_mtime { continue; }
                last_mtime = Some(mtime);
                match parse(&path) {
                    Ok(snap) => {
                        if tx.send(snap).await.is_err() { return; }
                    }
                    Err(e) => eprintln!("watched-config: parse failed on change: {}", e),
                }
            }
        });
        rx
    }
}

fn parse(path: &Path) -> anyhow::Result<ConfigSnapshot> {
    let content = std::fs::read_to_string(path)?;
    // Gateway config is TOML — less whitespace bookkeeping than YAML for the
    // nested `[plugins.*]` / `[[providers]]` shape. (Scenario *fixtures* stay
    // YAML; they're test specs, not gateway config.)
    Ok(toml::from_str(&content)?)
}
