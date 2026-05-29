//! nanogateway v3-spike — the gateway binary.
//!
//! This file is deliberately tiny and **stable**. Adding a feature never
//! touches it: a new Layer is a new file in `src/layers/` + one arm in
//! `layers/mod.rs::instantiate` + a `config.yaml` entry. A new *config source*
//! is a new `impl ConfigProvider`, injected at the one seam below. The loop
//! never changes.
//!
//! ## The gateway loop is config-event-driven
//!
//! `main` does not "read config." It subscribes to a `ConfigProvider`'s event
//! stream and rebuilds the Composer on every event:
//!
//! ```text
//! provider.subscribe() ──▶ [snapshot] ──▶ Composer::build ──▶ swap composition ──▶ serve
//!                          [snapshot] ──▶ Composer::build ──▶ swap composition ──▶ serve
//!                          (channel closes) ──▶ loop ends
//! ```
//!
//! The provider is **dependency-injected** (`select_provider`). Whether config
//! comes from a file, a file *watcher*, a GitHub poll, a DB change-feed, or a
//! REST/gRPC control-plane push — `main` is identical. The static-file case is
//! the degenerate one-event stream; the loop exits when the channel closes.
//!
//! Runtime singletons (fixture store, session registry) are built ONCE and
//! survive config reloads — you don't drop active sessions on a config change.
//! Only the config-derived parts (plugins, composition) rebuild per event.

use std::sync::Arc;

use anyhow::Result;
use spike::config::file::{FileConfigProvider, WatchedFileConfigProvider};
use spike::config::provider::ConfigProvider;
use spike::layers::cross_session::SessionRegistry;
use spike::layers::LayerDeps;
use spike::core::runtime::composer::Composer;
use spike::core::runtime::services::Services;
use spike::scenarios::runner::ScenarioRunner;
use spike::vcr::store::{FixtureStore, FixtureStoreHandle, MemoryFixtureStore};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    println!("nanogateway v3-spike — booting");

    // ── The single dependency-injection seam for config ──────────────────
    // Swap this and the rest of the gateway is unchanged.
    let provider = select_provider();
    let mut events = provider.subscribe();

    // ── Runtime singletons: built ONCE, survive every config reload ───────
    // The composition root constructs the concrete shared services and registers
    // them by type (FINDING F19). Plugins fetch them via `deps.services`; the
    // core deps struct names none of them.
    let session_registry = SessionRegistry::default();
    let fixture_store: Arc<dyn FixtureStore> = Arc::new(MemoryFixtureStore::default());
    let mut services = Services::new();
    services.insert(Arc::new(session_registry)); // shared cross-call session state
    services.insert(Arc::new(FixtureStoreHandle(fixture_store))); // cassette/cache store

    // ── The config-event loop ─────────────────────────────────────────────
    let mut generation = 0usize;

    while let Some(snapshot) = events.recv().await {
        generation += 1;

        // Config-derived deps rebuild per event; singletons persist.
        // The cassette/cache store is shared infra (in-memory for the spike);
        // its backend is not a core-config concern — the core names no plugin.
        let deps = LayerDeps {
            services: services.clone(),
            plugins: snapshot.plugins.clone(),
        };

        // Fail-fast: a bad config (missing/circular Capability) is REJECTED.
        // A real gateway holds the serving composition in an ArcSwap; `continue`
        // here leaves the previously-installed one live (no half-loaded state).
        let composer = match Composer::build(&snapshot, &deps) {
            Ok(composer) => {
                println!(
                    "\nconfig gen {}: {} plugins → {} routes resolved",
                    generation,
                    snapshot.enable.len(),
                    composer.route_count()
                );
                composer // MVCC: this new composition is what we now serve
            }
            Err(e) => {
                eprintln!(
                    "config gen {} REJECTED (previous composition stays live): {}",
                    generation, e
                );
                continue;
            }
        };

        // "Serve" — the spike runs the scenario suite as a stand-in for live
        // traffic. A real gateway serves HTTP here against `composer`. The
        // baseline snapshot rides along so scenarios can merge their deltas.
        serve_scenarios(snapshot, composer, deps).await?;
    }

    Ok(())
}

/// Dependency injection: choose where config comes from. Real deployments
/// would select based on env / CLI / discovery. Default: static file (one
/// event). `SPIKE_CONFIG_WATCH=1` → live file-watch (N events, hot reload).
fn select_provider() -> Box<dyn ConfigProvider> {
    if std::env::var("SPIKE_CONFIG_WATCH").is_ok() {
        println!("config source: watched file (hot-reload live)");
        Box::new(WatchedFileConfigProvider::new(
            "config.toml",
            std::time::Duration::from_millis(500),
        ))
    } else {
        println!("config source: static file (one-event stream)");
        Box::new(FileConfigProvider::new("config.toml"))
    }
}

/// The spike's stand-in for "serve traffic": run the scenario suite against
/// the current composition and report. (A real gateway serves HTTP here.)
async fn serve_scenarios(
    snapshot: spike::config::provider::ConfigSnapshot,
    composer: Composer,
    deps: LayerDeps,
) -> Result<()> {
    let runner = ScenarioRunner::new(snapshot, composer, deps);
    let results = runner.run_directory("scenarios").await?;
    let passed = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    println!("scenarios: {}/{} passed", passed, total);
    for r in &results {
        let mark = if r.passed { "✓" } else { "✗" };
        println!("  {} {}", mark, r.name);
        for line in &r.diffs {
            println!("      {}", line);
        }
    }
    if passed < total {
        std::process::exit(1);
    }
    Ok(())
}
