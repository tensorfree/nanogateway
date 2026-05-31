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
    "\"extract-usage\"",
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
