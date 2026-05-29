//! Chapter 1 — passthrough scenarios. The whole test is one line: the harness
//! lives in the library, the expectations live in the YAML. No plumbing here.

#[test]
fn passthrough() {
    spike::simulator::passthrough::check("scenarios/01-passthrough.yaml");
}
