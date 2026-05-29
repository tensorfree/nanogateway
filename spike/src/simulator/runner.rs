//! ScenarioRunner — drives the Pipeline with a `RecordingExecutor` and diffs.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};

use super::scenario::Scenario;
use crate::config::provider::ConfigSnapshot;
use crate::layers::LayerDeps;
use crate::core::runtime::composer::Composer;
use crate::core::runtime::context::ActionContext;
use crate::core::runtime::executor::{Executor, RecordingExecutor};
use crate::core::runtime::pipeline::Pipeline;
use crate::core::runtime::stage::Stage;

/// The exact resolved Middleware chain for a call — base composition for its
/// route, refined for its context (FINDING F23) — flattened in execution order.
/// Pure, no HTTP: this is the low-level introspection the scenario `chain`
/// assertion checks against.
fn resolved_chain(composer: &Composer, ctx: &ActionContext) -> Vec<String> {
    let Some(base) = composer.base_composition(&ctx.route) else {
        return Vec::new();
    };
    let refined = composer.refine(base, ctx);
    Stage::ALL
        .iter()
        .flat_map(|stage| {
            refined
                .middlewares_at(*stage)
                .iter()
                .map(|mw| mw.name().to_string())
        })
        .collect()
}

pub struct ScenarioResult {
    pub name: String,
    pub passed: bool,
    pub diffs: Vec<String>,
    /// The resolved middleware chain (the composer's DAG traversal, refined per
    /// call) — the INSIDE view: exactly which middlewares ran, no server. Logged
    /// for every scenario.
    pub chain: Vec<String>,
}

pub struct ScenarioRunner {
    /// The shared minimal-baseline snapshot — merged with a scenario's
    /// `gateway:` *delta* when one is present.
    baseline_snapshot: ConfigSnapshot,
    /// The prebuilt baseline composer, reused by scenarios with no delta.
    baseline: Composer,
    /// Deps for building a per-scenario composer when a scenario supplies a
    /// `gateway:` delta (e.g. to add the VCR plugin).
    deps: LayerDeps,
}

impl ScenarioRunner {
    pub fn new(baseline_snapshot: ConfigSnapshot, baseline: Composer, deps: LayerDeps) -> Self {
        Self { baseline_snapshot, baseline, deps }
    }

    pub async fn run_directory(&self, dir: impl AsRef<Path>) -> Result<Vec<ScenarioResult>> {
        let mut results = Vec::new();
        let mut paths: Vec<_> = std::fs::read_dir(dir.as_ref())
            .with_context(|| format!("read_dir {}", dir.as_ref().display()))?
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().map(|s| s == "yaml" || s == "yml").unwrap_or(false))
            .map(|e| e.path())
            .collect();
        paths.sort();
        for path in paths {
            let content = std::fs::read_to_string(&path)?;
            let scenario: Scenario = serde_yaml::from_str(&content)
                .with_context(|| format!("parse {}", path.display()))?;
            results.push(self.run_one(scenario).await);
        }
        Ok(results)
    }

    async fn run_one(&self, scenario: Scenario) -> ScenarioResult {
        // Per-scenario gateway DELTA: merge it onto the baseline to add plugins
        // (VCR, …); otherwise the shared minimal baseline as-is. This is what
        // keeps VCR out of the baseline config — it appears only in scenarios
        // that exercise it, and only as a delta (never a re-listed chain).
        let composer = match &scenario.gateway {
            Some(delta) => {
                let merged = self.baseline_snapshot.with_delta(delta);
                // Build deps with the MERGED plugin config — otherwise a delta's
                // per-plugin config (e.g. recorder's `mode`) never reaches it.
                let deps = LayerDeps {
                    services: self.deps.services.clone(),
                    plugins: merged.plugins.clone(),
                };
                match Composer::build(&merged, &deps) {
                    Ok(c) => c,
                    Err(e) => {
                        return ScenarioResult {
                            name: scenario.name.clone(),
                            passed: false,
                            diffs: vec![format!("scenario gateway delta failed to build: {}", e)],
                            chain: vec![],
                        };
                    }
                }
            }
            None => self.baseline.clone(),
        };
        let mut ctx = scenario.build_context();

        // Low-level visibility (no HTTP): the EXACT resolved Middleware chain
        // for this {config, request}, after per-call refinement (FINDING F23).
        let chain = resolved_chain(&composer, &ctx);
        let mut chain_diffs = Vec::new();
        if let Some(expected_chain) = &scenario.expect.chain {
            if &chain != expected_chain {
                chain_diffs.push(format!(
                    "chain: expected {:?}, got {:?}",
                    expected_chain, chain
                ));
            }
        }

        let executor = RecordingExecutor::new();
        let pipeline = Pipeline::new(composer);

        let outcome = match pipeline.run(&mut ctx, &executor).await {
            Ok(o) => o,
            Err(e) => {
                return ScenarioResult {
                    name: scenario.name.clone(),
                    passed: false,
                    diffs: vec![format!("pipeline error: {}", e)],
                    chain,
                };
            }
        };

        let mut diffs = chain_diffs;

        if outcome.status != scenario.expect.status {
            diffs.push(format!(
                "status: expected {}, got {} ({})",
                scenario.expect.status,
                outcome.status,
                outcome.reason.clone().unwrap_or_default()
            ));
        }

        if let Some(needle) = &scenario.expect.reason_contains {
            let actual = outcome
                .reason
                .as_ref()
                .map(|r| r.as_str().to_owned())
                .unwrap_or_default();
            if !actual.contains(needle) {
                diffs.push(format!(
                    "reason: expected to contain {:?}, got {:?}",
                    needle, actual
                ));
            }
        }

        if !scenario.expect.middlewares_fired.is_empty() {
            let recorded = executor.recorded();
            // "Fired" = produced at least one Action of any kind (including
            // ContextUpdate, which is how dispatch Middlewares populate
            // UnifiedResponse). A Middleware that returned `vec![]` is silent.
            let fired: HashSet<&'static str> = recorded
                .iter()
                .map(|a| a.middleware)
                .collect();
            for expected in &scenario.expect.middlewares_fired {
                if !fired.contains(expected.as_str()) {
                    diffs.push(format!(
                        "middleware: expected '{}' to fire, but didn't (saw: {:?})",
                        expected, fired
                    ));
                }
            }
        }

        ScenarioResult {
            name: scenario.name.clone(),
            passed: diffs.is_empty(),
            diffs,
            chain,
        }
    }
}
