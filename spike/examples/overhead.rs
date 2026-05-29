//! Inside-mode overhead: the gateway's per-request chain evaluation, NO network.
//!
//!   cargo run --release --example overhead
//!
//! "Inside" = the REAL chain the HTTP server runs (composer-resolved plugin DAG
//! → Actions), minus execution. This is exactly the gateway's per-request
//! overhead on top of the upstream call. Run it N times, time it.

use std::hint::black_box;
use std::time::Instant;

use spike::passthrough::Gateway;
use spike::samples;

#[tokio::main]
async fn main() {
    let gw = Gateway::with_providers(&["anthropic"]);
    let req = samples::capital_of_japan().anthropic_proxy_request("sk-ant-test", false);

    let n = 1000;
    for _ in 0..n {
        black_box(gw.evaluate(black_box(&req)).await); // warm up
    }

    let t = Instant::now();
    for _ in 0..n {
        black_box(gw.evaluate(black_box(&req)).await);
    }
    let elapsed = t.elapsed();

    println!(
        "inside-mode chain evaluation · {n} requests in {elapsed:?} → {:.3} µs/request",
        elapsed.as_secs_f64() * 1e6 / n as f64
    );
}
