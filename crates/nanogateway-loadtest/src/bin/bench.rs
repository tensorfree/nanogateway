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
#![expect(
    clippy::disallowed_methods,
    reason = "bench reads NANOGATEWAY_BENCH_FILTER directly; EnvSource is for the gateway's own config loader, not bench harnesses"
)]

use nanogateway_loadtest::{bare_proxy, gateway, hammer, mock, profiles, tls};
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

    // Optional filter: run only profiles whose name matches the env var.
    // Useful for profiling a single scenario with samply / flamegraph.
    let filter = std::env::var("NANOGATEWAY_BENCH_FILTER").ok();
    let selected: Vec<&profiles::Profile> = profiles::ALL
        .iter()
        .copied()
        .filter(|p| filter.as_deref().is_none_or(|f| p.name == f))
        .collect();
    if let Some(f) = &filter {
        eprintln!("[bench] filter NANOGATEWAY_BENCH_FILTER={f}");
    }

    // Optional concurrency sweep: comma-separated list of concurrency values
    // that override the matched profile's `concurrency` for separate runs.
    // Example: `NANOGATEWAY_BENCH_SWEEP=10,100,1000,5000` runs the filtered
    // profile four times, once per value. Used to characterize the
    // overhead-vs-concurrency curve (find the contention knee).
    let sweep: Option<Vec<usize>> = std::env::var("NANOGATEWAY_BENCH_SWEEP")
        .ok()
        .map(|s| {
            s.split(',')
                .filter_map(|x| x.trim().parse::<usize>().ok())
                .collect()
        })
        .filter(|v: &Vec<usize>| !v.is_empty());
    if let Some(s) = &sweep {
        eprintln!("[bench] sweep NANOGATEWAY_BENCH_SWEEP={s:?}");
    }

    // Optional mock_sleep override. `NANOGATEWAY_BENCH_MOCK_SLEEP_MS=N`
    // forces the mock to sleep N ms per request, overriding the profile's
    // own `mock_sleep`. `N=0` means no sleep. Used together with the
    // concurrency sweep above to test how p99 overhead scales with
    // held-stream time vs. concurrency.
    let mock_sleep_override: Option<std::time::Duration> =
        std::env::var("NANOGATEWAY_BENCH_MOCK_SLEEP_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .map(std::time::Duration::from_millis);
    if let Some(d) = mock_sleep_override {
        eprintln!("[bench] mock_sleep_override NANOGATEWAY_BENCH_MOCK_SLEEP_MS={d:?}");
    }

    // Hypothesis-test knob: NANOGATEWAY_BENCH_BYPASS_GATEWAY=1 skips
    // `gateway::spawn` and points the hammer directly at the mock URL.
    // Used to isolate whether observed p99 overhead at concurrency comes
    // from the gateway code itself, or from the underlying runtime stack
    // (tokio scheduler wake-up + reqwest/hyper internals) that the
    // gateway-in-path measurement includes.
    let bypass_gateway = std::env::var("NANOGATEWAY_BENCH_BYPASS_GATEWAY")
        .ok()
        .is_some_and(|v| v != "0");
    if bypass_gateway {
        eprintln!("[bench] bypass NANOGATEWAY_BENCH_BYPASS_GATEWAY=1 (hammer → mock directly)");
    }

    // Hypothesis-test knob: NANOGATEWAY_BENCH_BARE_PROXY=1 substitutes
    // a minimum-viable axum+reqwest forwarder for the gateway. Same
    // hammer path (HTTP/1.1 inbound, HTTPS+h2 outbound), but without any
    // of nanogateway's LLM-aware code. Tells us how much of the observed
    // gateway overhead is general-gateway-category vs LLM-specific.
    let bare_proxy = std::env::var("NANOGATEWAY_BENCH_BARE_PROXY")
        .ok()
        .is_some_and(|v| v != "0");
    if bare_proxy {
        eprintln!("[bench] bare_proxy NANOGATEWAY_BENCH_BARE_PROXY=1 (hammer → bare-proxy → mock)");
    }
    if bypass_gateway && bare_proxy {
        return Err("NANOGATEWAY_BENCH_BYPASS_GATEWAY and NANOGATEWAY_BENCH_BARE_PROXY are mutually exclusive".into());
    }

    // Hammer client that trusts the mock's self-signed cert. Only used in
    // the bypass-gateway mode (the gateway-in-path mode keeps the standard
    // plaintext-to-gateway client). Built once to keep its connection
    // pool warm across all runs.
    let bypass_client: Client = Client::builder()
        .add_root_certificate(tls_material.reqwest_cert.clone())
        .pool_max_idle_per_host(20_000)
        .pool_idle_timeout(Some(std::time::Duration::from_secs(90)))
        .build()?;
    eprintln!("[bench] {n} profile(s) to run", n = selected.len());
    let mut failures: Vec<String> = Vec::new();

    for profile in selected {
        // When sweep is set, run this profile once per concurrency value;
        // otherwise just run it with its own configured concurrency.
        let concurrencies: Vec<usize> = sweep.clone().unwrap_or_else(|| vec![profile.concurrency]);

        for c in concurrencies {
            eprintln!();
            if sweep.is_some() {
                eprintln!("### {name} @ concurrency={c}", name = profile.name);
            } else {
                eprintln!("### {name}", name = profile.name);
            }
            eprintln!("    {desc}", desc = profile.description);
            let effective_sleep = match mock_sleep_override {
                Some(d) if d.is_zero() => None,
                Some(d) => Some(d),
                None => profile.mock_sleep,
            };
            eprintln!(
                "    concurrency={c} think_time={tt:?} mock_sleep={ms:?} streaming={st} warmup={w:?} duration={d:?}",
                tt = profile.think_time,
                ms = effective_sleep,
                st = profile.streaming,
                w = profile.warmup,
                d = profile.duration,
            );
            let mut mock_config =
                mock::MockConfig::new(tls_material.cert_pem.clone(), tls_material.key_pem.clone());
            mock_config.sleep = effective_sleep;
            let mock_h = mock::spawn(mock_config).await?;

            // Three modes:
            //  - gateway-in-path (default): nanogateway::spawn + hammer over HTTP/1.1
            //  - bare-proxy: bare_proxy::spawn + hammer over HTTP/1.1 (same path
            //    shape as gateway, but the in-process forwarder has zero LLM
            //    machinery — useful to attribute overhead between general-gateway
            //    work and LLM-specific work)
            //  - bypass: hammer → mock directly over HTTPS+h2 (intrinsic
            //    runtime stack ceiling; no proxy at all)
            #[derive(Default)]
            struct Path {
                gateway: Option<gateway::GatewayHandle>,
                bare: Option<bare_proxy::BareProxyHandle>,
                target: String,
                label: String,
            }
            let path: Path = if bypass_gateway {
                Path {
                    target: format!("{base}/v1/chat/completions", base = mock_h.url()),
                    label: "(BYPASS — no gateway)".to_owned(),
                    ..Default::default()
                }
            } else if bare_proxy {
                let h = bare_proxy::spawn(&mock_h.url(), tls_material.reqwest_cert.clone()).await?;
                let target = format!("{base}/v1/chat/completions", base = h.url());
                let label = format!("bare_proxy={u}", u = h.url());
                Path {
                    bare: Some(h),
                    target,
                    label,
                    ..Default::default()
                }
            } else {
                let h = gateway::spawn(
                    mock_h.addr(),
                    tls_material.reqwest_cert.clone(),
                    profile.special_routes,
                )
                .await?;
                let target = format!("{base}/v1/proxy/mock/v1/chat/completions", base = h.url());
                let label = format!("gateway={u}", u = h.url());
                Path {
                    gateway: Some(h),
                    target,
                    label,
                    ..Default::default()
                }
            };
            eprintln!(
                "    mock={mu} {label}",
                mu = mock_h.url(),
                label = path.label
            );
            let target = path.target.clone();

            let active_client = if bypass_gateway {
                bypass_client.clone()
            } else {
                client.clone()
            };
            let result = hammer::run(
                active_client,
                hammer::HammerConfig {
                    target,
                    concurrency: c,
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
            // (the action does the unit conversion for display). When sweep
            // is active, suffix the concurrency so each run is a distinct
            // metric name.
            let suffix = if sweep.is_some() {
                format!("_c{c}")
            } else {
                String::new()
            };
            let bencher = |label: &str, value_us: u64| {
                println!(
                    "test {prof}{suffix}_{label} ... bench: {ns} ns/iter (+/- 0)",
                    prof = profile.name,
                    ns = value_us.saturating_mul(1000),
                );
            };
            bencher("p99_e2e", e2e_p99);
            bencher("p99_overhead", oh_p99);
            bencher("p50_e2e", e2e_p50);
            bencher("p50_overhead", oh_p50);
            println!(
                "test {prof}{suffix}_rps ... bench: {rps} ns/iter (+/- 0)",
                prof = profile.name,
                rps = rps as u64,
            );

            if let Some(gw) = path.gateway {
                gw.shutdown().await;
            }
            if let Some(bp) = path.bare {
                bp.shutdown().await;
            }
            mock_h.shutdown().await;

            if result.err > 0 {
                failures.push(format!(
                    "{name} @ c={c}: err={err} (ok={ok})",
                    name = profile.name,
                    err = result.err,
                    ok = result.ok,
                ));
            }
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
