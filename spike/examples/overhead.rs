//! Inside-mode overhead: the gateway's per-request decision with NO network.
//!
//!   cargo run --release --example overhead
//!
//! "Inside mode" is the decision the gateway produces (the Action) — which is
//! exactly the work it adds on top of the upstream call. Run it N times, time it.

use std::hint::black_box;
use std::time::Instant;

use spike::passthrough::Gateway;
use spike::samples;

fn main() {
    let gw = Gateway::with_providers(&["anthropic"]);
    // A valid request → exercises the full decision: route resolve + credential
    // check + upstream build (the Forward Action).
    let req = samples::capital_of_japan().anthropic_proxy_request("sk-ant-test", false);

    let n = 1000;
    for _ in 0..n {
        black_box(gw.decide(black_box(&req)));
    } // warm up

    let t = Instant::now();
    for _ in 0..n {
        black_box(gw.decide(black_box(&req)));
    }
    let elapsed = t.elapsed();

    println!(
        "inside-mode decision · {n} requests in {elapsed:?} → {:.3} µs/request",
        elapsed.as_secs_f64() * 1e6 / n as f64
    );
}
