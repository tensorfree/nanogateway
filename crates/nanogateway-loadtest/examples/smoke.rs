// Quick smoke: spawn mock + in-process gateway, run one profile briefly,
// print stats. Verifies the full pipeline works before running the full bench.
//
// Run: cargo run --release -p nanogateway-loadtest --example smoke

#![expect(
    clippy::print_stdout,
    reason = "smoke example reports results to stdout"
)]
#![expect(clippy::unwrap_used, reason = "example; fail-fast on init is fine")]

use nanogateway_loadtest::{gateway, hammer, mock, profiles, tls};
use reqwest::Client;
use std::time::Duration;

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let profile = &profiles::FLOOR_OVERHEAD;

    let client = Client::builder()
        .pool_max_idle_per_host(2_000)
        .build()
        .unwrap();

    let tls_material = tls::generate().unwrap();

    let mut mock_config =
        mock::MockConfig::new(tls_material.cert_pem.clone(), tls_material.key_pem.clone());
    mock_config.sleep = profile.mock_sleep;
    let mock_h = mock::spawn(mock_config).await.unwrap();
    let gateway_h = gateway::spawn(
        mock_h.addr(),
        tls_material.reqwest_cert.clone(),
        profile.special_routes,
    )
    .await
    .unwrap();

    println!("profile : {n}", n = profile.name);
    println!("          {d}", d = profile.description);
    println!("mock    : {u}", u = mock_h.url());
    println!("gateway : {u}", u = gateway_h.url());

    let target = format!(
        "{base}/v1/proxy/mock/v1/chat/completions",
        base = gateway_h.url()
    );

    let result = hammer::run(
        client,
        hammer::HammerConfig {
            target,
            concurrency: profile.concurrency,
            duration: Duration::from_millis(800),
            warmup: Duration::from_millis(200),
            model: "gpt-4o-mini".to_owned(),
            streaming: profile.streaming,
            auth: None,
            think_time: profile.think_time,
        },
    )
    .await
    .unwrap();

    let rps = if result.wall_clock.as_secs_f64() > 0.0 {
        result.ok as f64 / result.wall_clock.as_secs_f64()
    } else {
        0.0
    };

    println!();
    println!("=== smoke results ===");
    println!(
        "measurement       : {ms}ms",
        ms = result.wall_clock.as_millis()
    );
    println!("ok                : {n}", n = result.ok);
    println!("err               : {n}", n = result.err);
    println!("rps               : {rps:.0}");
    println!("no-mock-header    : {n}", n = result.no_mock_header);
    println!();
    println!("end-to-end latency:");
    println!(
        "  p50  {v}μs   p99  {v2}μs   max  {mx}μs",
        v = result.total.value_at_percentile(50.0),
        v2 = result.total.value_at_percentile(99.0),
        mx = result.total.max(),
    );
    println!("gateway overhead (total - mock):");
    println!(
        "  p50  {v}μs   p99  {v2}μs   max  {mx}μs",
        v = result.overhead.value_at_percentile(50.0),
        v2 = result.overhead.value_at_percentile(99.0),
        mx = result.overhead.max(),
    );

    gateway_h.shutdown().await;
    mock_h.shutdown().await;
}
