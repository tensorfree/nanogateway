// Gateway-overhead bench. Single CI-driven binary, no Criterion.
//
// Spawns the real `nanogateway` in-process per profile, pointed at an
// in-process mock upstream. Hammers the gateway with a persistent
// `reqwest::Client` (no Client churn → no TIME_WAIT thrash). Emits
// bencher-format lines on stdout (for github-action-benchmark with
// `tool: 'cargo'`) and human-readable detail on stderr.
//
// Run: cargo run --release -p nanogateway-loadtest --bin bench

#![expect(
    clippy::print_stdout,
    reason = "bench emits bencher-format lines on stdout for CI scrapers"
)]
#![expect(
    clippy::print_stderr,
    reason = "human-readable per-profile detail goes to stderr"
)]

use nanogateway_loadtest::{gateway, hammer, mock, profiles, tls};
use reqwest::Client;
use std::error::Error;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    // Single persistent client for the entire process run. The connection
    // pool stays warm across profile runs — no Client teardown, no
    // TIME_WAIT thrash on the hammer → gateway leg.
    let client = Client::builder()
        // Enough idle slots to cover the largest concurrency profile.
        .pool_max_idle_per_host(20_000)
        // Keep-alive ensures HTTP/1.1 connections are reused.
        .pool_idle_timeout(Some(std::time::Duration::from_secs(90)))
        .build()?;

    // Generate one self-signed cert for the whole run; both the TLS mock
    // and the gateway-side reqwest trust store use it.
    let tls_material = tls::generate()?;
    eprintln!("[bench] generated self-signed cert for 127.0.0.1");

    eprintln!("[bench] {} profiles to run", profiles::ALL.len());
    let mut failures: Vec<String> = Vec::new();

    for profile in profiles::ALL {
        eprintln!();
        eprintln!("### {name}", name = profile.name);
        eprintln!("    {desc}", desc = profile.description);
        eprintln!(
            "    concurrency={c} think_time={tt:?} mock_sleep={ms:?} streaming={st} warmup={w:?} duration={d:?}",
            c = profile.concurrency,
            tt = profile.think_time,
            ms = profile.mock_sleep,
            st = profile.streaming,
            w = profile.warmup,
            d = profile.duration,
        );

        let mut mock_config =
            mock::MockConfig::new(tls_material.cert_pem.clone(), tls_material.key_pem.clone());
        mock_config.sleep = profile.mock_sleep;
        let mock_h = mock::spawn(mock_config).await?;

        let gateway_h = gateway::spawn(mock_h.addr(), tls_material.reqwest_cert.clone()).await?;
        let target = format!(
            "{base}/v1/proxy/mock/v1/chat/completions",
            base = gateway_h.url()
        );
        eprintln!(
            "    mock={mu} gateway={gu}",
            mu = mock_h.url(),
            gu = gateway_h.url()
        );

        let result = hammer::run(
            client.clone(),
            hammer::HammerConfig {
                target,
                concurrency: profile.concurrency,
                duration: profile.duration,
                warmup: profile.warmup,
                model: "gpt-4o-mini".to_owned(),
                streaming: profile.streaming,
                auth: None,
                think_time: profile.think_time,
            },
        )
        .await?;

        let rps = if result.wall_clock.as_secs_f64() > 0.0 {
            result.ok as f64 / result.wall_clock.as_secs_f64()
        } else {
            0.0
        };
        let e2e_p50 = result.total.value_at_percentile(50.0);
        let e2e_p99 = result.total.value_at_percentile(99.0);
        let e2e_p999 = result.total.value_at_percentile(99.9);
        let e2e_max = result.total.max();
        let oh_p50 = result.overhead.value_at_percentile(50.0);
        let oh_p99 = result.overhead.value_at_percentile(99.0);
        let oh_p999 = result.overhead.value_at_percentile(99.9);
        let oh_max = result.overhead.max();
        let ok = result.ok;
        let err = result.err;
        let no_mock_header = result.no_mock_header;

        eprintln!("    ok={ok} err={err} rps={rps:.0} no_mock_header={no_mock_header}");
        eprintln!(
            "    e2e:      p50={e2e_p50}μs  p99={e2e_p99}μs  p99.9={e2e_p999}μs  max={e2e_max}μs"
        );
        eprintln!(
            "    overhead: p50={oh_p50}μs  p99={oh_p99}μs  p99.9={oh_p999}μs  max={oh_max}μs"
        );

        // bencher-format: github-action-benchmark with `tool: 'cargo'`
        // expects this exact shape. The "ns/iter" unit is misleading — our
        // numbers are microseconds; we multiply by 1000 to report nanos
        // (the action does the unit conversion for display).
        let bencher = |label: &str, value_us: u64| {
            println!(
                "test {prof}_{label} ... bench: {ns} ns/iter (+/- 0)",
                prof = profile.name,
                ns = value_us.saturating_mul(1000),
            );
        };
        bencher("p99_e2e", e2e_p99);
        bencher("p99_overhead", oh_p99);
        bencher("p50_e2e", e2e_p50);
        bencher("p50_overhead", oh_p50);
        println!(
            "test {prof}_rps ... bench: {rps} ns/iter (+/- 0)",
            prof = profile.name,
            rps = rps as u64,
        );

        gateway_h.shutdown().await;
        mock_h.shutdown().await;

        if result.err > 0 {
            failures.push(format!(
                "{name}: err={err} (ok={ok})",
                name = profile.name,
                err = result.err,
                ok = result.ok,
            ));
        }
    }

    if !failures.is_empty() {
        eprintln!();
        eprintln!("FAILURES:");
        for f in &failures {
            eprintln!("  {f}");
        }
        std::process::exit(1);
    }

    Ok(())
}
