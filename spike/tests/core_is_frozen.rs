//! Guard: `src/core/` is FROZEN. It must name **no concrete plugin or
//! provider** — the mechanical form of "this folder never changes when a
//! feature is added" (FINDING F15). The core knows `Stage` / `Capability` /
//! `Action`; it must never know `anthropic` or `rate-limit`.
//!
//! Doc comments that *mention* plugin names for illustration are fine — only
//! real code is checked (comments are stripped first).

use std::fs;
use std::path::{Path, PathBuf};

/// Concrete plugin/provider identifiers that must never appear in core code.
/// Provider names are matched bare; plugin layer names as quoted string
/// literals (so a generic identifier like `authorized_by` doesn't trip).
const FORBIDDEN: &[&str] = &[
    "anthropic",
    "openai",
    "github",
    "azure",
    "bedrock",
    "vertex",
    "\"rate-limit\"",
    "\"recorder\"",
    // The recorder's storage type — core must not import it (it leaked once via
    // `FetchRecording { key: crate::cassette::CassetteKey }`; the key is now an
    // opaque String). Bare match: any `crate::cassette` / `CassetteKey` in core code.
    "cassette",
    "\"pricing\"",
    "\"risk-score\"",
    "\"risk-gate\"",
    "\"cross-session\"",
    "\"dispatch-llm\"",
    "\"dispatch-mcp\"",
    "\"usage\"",
    "\"audit-emit\"",
    "\"authorize\"",
];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read core dir") {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().map(|e| e == "rs").unwrap_or(false) {
            out.push(path);
        }
    }
}

/// Drop `//` comments (full-line and trailing) so illustrative mentions of
/// plugin names in docs don't count — only real code does.
fn code_only(src: &str) -> String {
    src.lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn core_names_no_concrete_plugin_or_provider() {
    let mut files = Vec::new();
    rs_files(Path::new("src/core"), &mut files);
    assert!(!files.is_empty(), "no files under src/core — wrong working dir?");

    let mut violations = Vec::new();
    for f in &files {
        let code = code_only(&fs::read_to_string(f).unwrap()).to_lowercase();
        for needle in FORBIDDEN {
            if code.contains(&needle.to_lowercase()) {
                violations.push(format!("  {} names {}", f.display(), needle));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "src/core/ is FROZEN — it must name no concrete plugin or provider, but found:\n{}\n\
         A feature that forces a core edit means the design is wrong (see CORE.md).",
        violations.join("\n")
    );
}

/// Every `Capability("…")` literal defined in core must be `core.`-namespaced. This catches
/// the class of leak the substring grep missed: a *feature* capability token (e.g.
/// `Capability("usage.extracted")`) living in core. Feature tokens belong at the feature
/// boundary, not here — the composer resolves by string, so location is free, and a
/// `pricing`-requires-`usage` edge must not put a `usage` name in the frozen core.
#[test]
fn core_capability_tokens_are_core_namespaced() {
    let mut files = Vec::new();
    rs_files(Path::new("src/core"), &mut files);
    let mut violations = Vec::new();
    for f in &files {
        let code = code_only(&fs::read_to_string(f).unwrap());
        // Find each `Capability("X")` literal and check X starts with `core.`.
        for (idx, _) in code.match_indices("Capability(\"") {
            let after = &code[idx + "Capability(\"".len()..];
            let token: String = after.chars().take_while(|c| *c != '"').collect();
            if !token.starts_with("core.") {
                violations.push(format!("  {} defines a non-core Capability token {token:?}", f.display()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "core Capability tokens must be `core.`-namespaced (feature tokens live at the feature boundary):\n{}",
        violations.join("\n")
    );
}

/// Every `ContextValue::kind()` string must match WHERE its type is defined: a type in
/// `src/core/` returns a `core.*` kind; a type anywhere ELSE (a plugin / feature module) must
/// NOT claim `core.*`. This closes the gap the substring grep and the `Capability` guard both
/// miss — a `kind()` string that LIES about ownership (a plugin value wearing `core.usage`, or a
/// core type wearing `dispatch.fanout`). The namespace is how the architecture says "who owns
/// this value"; this makes that claim enforceable, not just convention.
#[test]
fn context_value_kinds_are_namespaced_by_location() {
    let mut files = Vec::new();
    rs_files(Path::new("src"), &mut files);
    assert!(!files.is_empty(), "no files under src — wrong working dir?");

    let mut violations = Vec::new();
    for f in &files {
        let in_core = f.to_string_lossy().contains("/core/");
        let src = fs::read_to_string(f).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            // Only `ContextValue::kind` impls have this exact signature WITH a body (`{`); the
            // trait declaration ends in `;` and is skipped.
            if !line.contains("fn kind(&self) -> &'static str") || !line.contains('{') {
                continue;
            }
            // The literal is after `{` on this line, or on the next non-empty line.
            let after_brace = line.split_once('{').map(|x| x.1).unwrap_or("");
            let kind = first_string_literal(after_brace)
                .or_else(|| lines.get(i + 1).and_then(|l| first_string_literal(l)));
            if let Some(kind) = kind {
                let is_core_kind = kind.starts_with("core.");
                if in_core && !is_core_kind {
                    violations.push(format!("  {} (core) → kind {kind:?} must be `core.*`", f.display()));
                } else if !in_core && is_core_kind {
                    violations.push(format!(
                        "  {} (plugin/feature) → kind {kind:?} must NOT claim `core.*` (use its own namespace)",
                        f.display()
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "ContextValue kind() namespacing — `core.*` iff defined under src/core/:\n{}",
        violations.join("\n")
    );
}

/// The first `"..."` literal in a line (kind strings carry no escaped quotes).
fn first_string_literal(s: &str) -> Option<String> {
    let start = s.find('"')?;
    let rest = &s[start + 1..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

// ══════════════════════════════════════════════════════════════════════════════════
// FROZEN CORE ENUMS — the additivity guard with teeth.
//
// The core's lifecycle is now COMPLETE; it must not grow per feature. These functions
// are never called — they exist ONLY to FAIL COMPILATION if a core enum gains a
// variant. Adding one makes the `match` below non-exhaustive → the test crate won't
// build → you cannot land a feature that silently extends the core.
//
// If you reached for a new variant, STOP and ride an OPEN seam instead:
//   • new context state   → `ContextUpdate::Extension(Arc<dyn ContextValue>)` (type-keyed),
//                            NOT a new `ContextUpdate` / `SourceKind` variant.
//   • new lifecycle point  → a `Stage` integer (`Stage(750)`, or a named const), NOT an
//                            enum variant — the Stage axis is deliberately open.
//   • new ordering dep     → a named `Capability` string, NOT a type.
//
// The closed sets below ARE the engine contract. Changing one is a deliberate core
// change (update the match AND justify it in CORE.md) — never an incidental feature edit.
// ══════════════════════════════════════════════════════════════════════════════════
#[allow(dead_code)]
mod frozen_enums {
    use spike::core::runtime::action::{
        ActionKind, ContextUpdate, DelegationSource, ImperativeAction, PolicyOutcome, ReactiveAction,
    };
    use spike::core::runtime::context::{Reconciliation, SourceKind};
    use spike::core::runtime::executor::ExecOutcome;
    use spike::core::runtime::middleware::{Category, Surface};
    use spike::core::runtime::policy::{TargetKindPattern, Verdict};

    // The TRAFFIC SHAPES the policy language can match — a closed set. Adding `A2a`/`VendorAgent`
    // here is a core change (the policy vocabulary grew), pinned so it can't slip in silently.
    fn target_kind_pattern(t: &TargetKindPattern) {
        match t {
            TargetKindPattern::Llm => {}
            TargetKindPattern::McpTool => {}
        }
    }
    // Authorization + policy outcomes — engine-contract enums consumed by audit.
    fn verdict(v: &Verdict) {
        match v {
            Verdict::Allow => {}
            Verdict::Deny { .. } => {}
        }
    }
    fn policy_outcome(o: &PolicyOutcome) {
        match o {
            PolicyOutcome::Passed => {}
            PolicyOutcome::Denied { .. } => {}
            PolicyOutcome::Picked { .. } => {}
            PolicyOutcome::Annotated { .. } => {}
        }
    }
    // The audit-replay anchor: who authorized an Action.
    fn delegation_source(d: &DelegationSource) {
        match d {
            DelegationSource::CustomerPolicy { .. } => {}
            DelegationSource::GatewayDefault { .. } => {}
        }
    }
    // The executor's per-Action control-flow result.
    fn exec_outcome(o: &ExecOutcome) {
        match o {
            ExecOutcome::Continue => {}
            ExecOutcome::Halt { .. } => {}
        }
    }

    // Fan-out reconciliation strategies — a CLOSED core set. Adding one (first-of-N's
    // `FirstSuccess`, `Quorum`, `AllSettled`) is a deliberate engine change, pinned here so it
    // can't slip in as an incidental feature edit (it's mechanism, not product policy).
    fn reconciliation(r: &Reconciliation) {
        match r {
            Reconciliation::CollectAll => {}
            Reconciliation::FirstSuccess { .. } => {}
        }
    }

    fn action_kind(k: &ActionKind) {
        match k {
            ActionKind::Context(_) => {}
            ActionKind::Reactive(_) => {}
            ActionKind::Imperative(_) => {}
        }
    }

    fn context_update(u: &ContextUpdate) {
        match u {
            ContextUpdate::Identity(..) => {}
            ContextUpdate::DelegationChain(..) => {}
            ContextUpdate::Workspace(..) => {}
            ContextUpdate::Target(..) => {}
            ContextUpdate::DispatchTarget(..) => {}
            ContextUpdate::Task(..) => {}
            ContextUpdate::Session(..) => {}
            ContextUpdate::TranslationVerdict(..) => {}
            ContextUpdate::AuthorizationDecision(..) => {}
            ContextUpdate::UnifiedCall(..) => {}
            ContextUpdate::UnifiedResponse(..) => {}
            ContextUpdate::Annotation { .. } => {}
            // The OPEN escape — every feature value rides here, type-keyed. This is the
            // one variant that lets the set above stay frozen.
            ContextUpdate::Extension(..) => {}
        }
    }

    fn reactive_action(a: &ReactiveAction) {
        match a {
            ReactiveAction::Resolve { .. } => {}
            ReactiveAction::Reject { .. } => {}
            ReactiveAction::Fulfill { .. } => {}
            ReactiveAction::RewriteCall(..) => {}
            ReactiveAction::RewriteRequest { .. } => {}
            ReactiveAction::Forward { .. } => {}
            ReactiveAction::FetchRecording { .. } => {}
            ReactiveAction::Continue => {}
        }
    }

    fn imperative_action(a: &ImperativeAction) {
        match a {
            ImperativeAction::EmitAudit(..) => {}
            ImperativeAction::PersistSession(..) => {}
            // The OPEN escape — a plugin's own imperative effect rides here.
            ImperativeAction::Custom(..) => {}
        }
    }

    fn source_kind(s: &SourceKind) {
        match s {
            SourceKind::Identity => {}
            SourceKind::Tenant => {}
            SourceKind::Workspace => {}
            SourceKind::Target => {}
            SourceKind::DispatchTarget => {}
            SourceKind::UnifiedCall => {}
            SourceKind::UnifiedResponse => {}
            SourceKind::Task => {}
            SourceKind::Session => {}
            SourceKind::TranslationVerdict => {}
            SourceKind::AuthorizationDecision => {}
            SourceKind::Tags => {}
            SourceKind::Annotations => {}
        }
    }

    fn surface(s: &Surface) {
        match s {
            Surface::Observability => {}
            Surface::Action => {}
            Surface::Both => {}
        }
    }

    fn category(c: &Category) {
        match c {
            Category::Policy => {}
            Category::Enrichment => {}
            Category::Transform => {}
            Category::Effect => {}
            Category::Observability => {}
            Category::Other => {}
        }
    }
}

/// A real (passing) test so the guard shows up green in the run and documents intent.
/// The actual enforcement is the exhaustive matches in `frozen_enums` above — they make
/// a core-enum addition a COMPILE error, not a runtime one. `Stage` is intentionally
/// ABSENT: it's an open integer axis, so adding a Stage is never a core edit.
#[test]
fn core_enums_are_frozen() {
    // If this test crate compiled, every frozen core enum still has exactly its
    // contracted variant set. The teeth are at compile time.
}
