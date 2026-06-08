//! Shared CEL compilation.
//!
//! `cel-interpreter`'s parser (antlr4rust) **panics** on some malformed input instead of
//! returning `Err`. Every place that compiles a CEL rule from config — authz, credentials,
//! idp, timeout — must therefore go through this one helper, so a bad CEL rule is ALWAYS a
//! graceful **build** error, never a request-time (or boot-time) panic. (Centralized after
//! a review found the `catch_unwind` was applied in only one of four sites.)

use cel_interpreter::Program;

/// Compile a CEL source string, converting a parser panic into a build error.
pub fn compile(src: &str) -> anyhow::Result<Program> {
    std::panic::catch_unwind(|| Program::compile(src))
        .map_err(|_| anyhow::anyhow!("invalid CEL {src:?} (failed to parse)"))?
        .map_err(|e| anyhow::anyhow!("invalid CEL {src:?}: {e}"))
}
