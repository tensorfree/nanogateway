This folder is the Cargo workspace root.

## Crates

- `nanogateway`: gateway binary
- `nanogateway-aws`: library for AWS credential resolution and SigV4 request signing
- `nanogateway-config`: library for loading the configuration (TOML), starting with built-in defaults and optionally user-provided overrides
- `nanogateway-translate`: library defining the cross-schema `Translator` trait, the compile-time registry, and the `Identity` passthrough (which absorbs today's model-rewrite step)

## Rust Development

- Use `cargo check` for quick verification, restrict further (e.g. `cargo check --package nanogateway-config`) if appropriate. For complex changes, you might want to run `cargo check --all-targets --all-features`.
- Once you're done with your work, make sure to:
  - Run `cargo fmt`.
  - Run `cargo clippy --all-targets --all-features -- -D warnings` to catch warnings and errors.
  - Run unit tests with `cargo test`.
- Place crate imports at the top of the file or module using `use crate::...`. Avoid imports inside functions or tests. Avoid long inline crate paths.
- Use `#[expect(clippy::...)]` instead of `#[allow(clippy::...)]`.
