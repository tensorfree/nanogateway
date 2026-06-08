//! Inside-mode overhead: the gateway's per-request chain evaluation, NO network.
//!
//!   cargo run --release --example overhead
//!
//! "Inside" = the REAL chain the HTTP server runs (composer-resolved plugin DAG
//! → Actions), minus execution. This is exactly the gateway's per-request
//! overhead on top of the upstream call. Run it N times, time it.

use std::hint::black_box;
use std::time::Instant;

use spike::config::manager::ConfigSnapshot;
use spike::gateway::Gateway;
use spike::samples;

#[tokio::main]
async fn main() {
    let cfg: ConfigSnapshot = toml::from_str("[providers.anthropic]\n").unwrap();
    let gw = Gateway::from_config(&cfg).unwrap();

    // `evaluate` consumes the request (moved into the context — never cloned), so
    // pre-build the batch OUTSIDE the timed loop; only the chain evaluation is timed.
    let n = 1000;
    let build = || samples::capital_of_japan().anthropic_proxy_request("sk-ant-test", false);
    for _ in 0..n {
        black_box(gw.evaluate(build()).await); // warm up
    }
    let reqs: Vec<_> = (0..n).map(|_| build()).collect();

    let t = Instant::now();
    for req in reqs {
        black_box(gw.evaluate(black_box(req)).await);
    }
    let elapsed = t.elapsed();

    println!(
        "inside-mode chain evaluation · {n} requests in {elapsed:?} → {:.3} µs/request",
        elapsed.as_secs_f64() * 1e6 / n as f64
    );
}
