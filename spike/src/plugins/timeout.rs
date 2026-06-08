//! Timeout — a per-call upstream **deadline**, chosen by CEL over the target.
//!
//! Different deployments warrant different patience: a fast embedding call and a long
//! `opus` completion shouldn't share one timeout. So the deadline is **policy** — a CEL
//! rule over `{provider, model}` picks a duration — set as a generic [`Deadline`] on the
//! context. The core's EFFECT (the upstream call in `serve`) **enforces** it: past the
//! deadline the call is cut off with a `504`. *Mechanism* lives in the core (`Deadline`);
//! *policy* lives here. First chapter where config-CEL drives behavior beyond authz — and
//! the first user of the core's in-flight-control primitive (cancel / budgets reuse it).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cel_interpreter::{Context as CelContext, Program, Value as CelValue};
use serde::Deserialize;

use crate::core::runtime::action::{Action, ActionKind, ContextUpdate};
use crate::core::runtime::context::{ActionContext, Deadline};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::PluginName;

/// `[plugins.timeout]` — an ordered list of rules; the first whose CEL matches wins.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TimeoutConfig {
    #[serde(default)]
    pub rules: Vec<TimeoutRule>,
}

/// One rule: a CEL predicate over `target.{provider,model}` and the deadline to apply.
#[derive(Debug, Clone, Deserialize)]
pub struct TimeoutRule {
    pub cel: String,
    /// A duration string — `"30s"`, `"500ms"`, `"2m"`.
    pub after: String,
}

/// A rule compiled at build: the CEL program + the parsed duration.
struct CompiledRule {
    program: Program,
    after: Duration,
}

struct TimeoutMiddleware {
    rules: Vec<CompiledRule>,
}

#[async_trait]
impl Middleware for TimeoutMiddleware {
    fn name(&self) -> &'static str {
        "timeout"
    }
    fn stage(&self) -> Stage {
        // After resolve (it needs the model) and before EFFECT (which enforces the
        // deadline). A pre-effect policy decision; the cut-off happens at the effect.
        Stage::PRE_EFFECT_POLICY
    }
    fn surface(&self) -> Surface {
        // It only SETS a deadline — it never rejects the call here; the EFFECT enforces it.
        Surface::Observability
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Action>> {
        // Need the resolved provider; the MODEL is optional. A byte-blind or malformed
        // request whose model couldn't be extracted must still hit a provider-wide rule —
        // so `target.model` is the empty string when absent, not a reason to skip.
        let Some(up) = ctx.upstream.as_ref() else { return Ok(vec![]) };
        let model = ctx.model.as_ref().map(|m| m.0.as_str()).unwrap_or("");
        let target = target_cel(&up.provider.0, model);
        for rule in &self.rules {
            let mut cel = CelContext::default();
            cel.add_variable_from_value("target", target.clone());
            match rule.program.execute(&cel) {
                Ok(CelValue::Bool(true)) => {
                    // First match wins — set the deadline as a generic `Deadline` on the
                    // open Extensions map; `serve` enforces it at the effect, naming no
                    // plugin.
                    return Ok(vec![Action::gateway(ActionKind::Context(ContextUpdate::Extension(Arc::new(Deadline(rule.after)))), "timeout")]);
                }
                Ok(_) => continue, // didn't match; try the next rule
                Err(e) => anyhow::bail!("timeout: CEL execution failed: {e}"),
            }
        }
        Ok(vec![]) // no rule matched → no deadline → the call runs untimed
    }
}

/// `target` — what's addressed, mirroring authz's vocabulary so one mental model spans both:
/// `{kind:"llm", provider, model}`.
fn target_cel(provider: &str, model: &str) -> CelValue {
    let mut m: HashMap<String, CelValue> = HashMap::new();
    m.insert("kind".to_string(), CelValue::from("llm"));
    m.insert("provider".to_string(), CelValue::from(provider.to_string()));
    m.insert("model".to_string(), CelValue::from(model.to_string()));
    m.into()
}

/// Parse a spike-simple duration: `"30s"`, `"500ms"`, `"2m"`. (No `humantime` dep; a real
/// build would use it for the long tail — `"1h30m"`, etc.)
fn parse_after(s: &str) -> anyhow::Result<Duration> {
    // Seconds/minutes via `f64` — `from_secs_f64` PANICS on a negative / NaN / infinite
    // value, so validate finiteness + non-negativity here and return a build error instead.
    fn secs(n: f64, s: &str) -> anyhow::Result<Duration> {
        if !n.is_finite() || n < 0.0 {
            anyhow::bail!("timeout: invalid duration {s:?} (must be a finite, non-negative number)");
        }
        Ok(Duration::from_secs_f64(n))
    }
    let s = s.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        Ok(Duration::from_millis(ms.trim().parse()?))
    } else if let Some(sec) = s.strip_suffix('s') {
        secs(sec.trim().parse()?, s)
    } else if let Some(min) = s.strip_suffix('m') {
        secs(min.trim().parse::<f64>()? * 60.0, s)
    } else {
        anyhow::bail!("timeout: unknown duration {s:?} (use e.g. \"30s\", \"500ms\", \"2m\")")
    }
}

/// Self-registration (F18). Compiles each rule's CEL + parses its duration at build, so a
/// bad CEL or duration fails fast — never at request time.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "timeout",
        |deps| {
            let cfg = deps.plugin_config::<TimeoutConfig>("timeout")?.unwrap_or_default();
            let mut rules = Vec::new();
            for rule in &cfg.rules {
                // The shared CEL helper catches the parser's panic-on-malformed-input, so a
                // bad rule is a graceful build refusal, never a panic.
                let program = crate::cel::compile(&rule.cel)?;
                let after = parse_after(&rule.after)?;
                rules.push(CompiledRule { program, after });
            }
            Ok(crate::plugins::PluginParts::middleware(Arc::new(TimeoutMiddleware { rules })))
        },
        |cfg| serde_json::to_string(&cfg.plugins.get(&PluginName::new("timeout"))).unwrap_or_default(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
