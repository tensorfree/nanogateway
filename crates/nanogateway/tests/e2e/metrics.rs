use super::helpers::{http_client, start_gateway, start_mock_upstream, write_mock_provider_config};

/// Parse the current value of the `nanogateway_request_total` counter from a
/// Prometheus text-format scrape. Returns `0` if the counter is absent
/// (counters that have never been incremented don't appear in the output).
fn parse_request_total(scrape: &str) -> u64 {
    for line in scrape.lines() {
        if line.starts_with('#') {
            continue;
        }
        let Some((name_and_labels, value)) = line.rsplit_once(' ') else {
            continue;
        };
        let name = name_and_labels.split('{').next().unwrap_or("");
        if name != "nanogateway_request_total" {
            continue;
        }
        return value.trim().parse().expect("parse counter value");
    }
    0
}

/// Find a `<metric_suffix>{...}` line whose label set contains `label_match`,
/// and return the parsed numeric value. Suffix is appended to the histogram
/// base name (e.g. `_count`, `_sum`). Returns `None` if no matching line
/// exists in the scrape.
fn find_histogram_value(scrape: &str, suffix: &str, label_match: &str) -> Option<f64> {
    let prefix = format!("nanogateway_inference_latency_overhead_seconds{suffix}{{");
    for line in scrape.lines() {
        if !line.starts_with(&prefix) {
            continue;
        }
        if !line.contains(label_match) {
            continue;
        }
        let value = line.rsplit_once(' ')?.1.trim();
        return value.parse().ok();
    }
    None
}

#[tokio::test]
async fn test_metrics_endpoint_exposes_request_counter() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);
    let client = http_client();

    // Baseline scrape — the counter has not been touched yet, so it is
    // absent from the rendered output (the Prometheus exporter only
    // materializes a counter once it's been incremented). The endpoint
    // itself must still respond 200.
    let resp = client
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("metrics request failed");
    assert_eq!(resp.status(), 200);
    assert_eq!(parse_request_total(&resp.text().await.expect("body")), 0);

    // Drive the proxy with a mix of successful and error paths. Both should
    // increment the counter — `proxy_handler` increments before any
    // early-exit branch.
    let n_proxied: u64 = 3;
    for _ in 0..n_proxied {
        let resp = client
            .get(gw.url("/v1/proxy/mock/health"))
            .send()
            .await
            .expect("mock request failed");
        assert_eq!(resp.status(), 200);
    }
    let resp = client
        .get(gw.url("/v1/proxy/unknown_provider/foo"))
        .send()
        .await
        .expect("unknown-provider request failed");
    assert_eq!(resp.status(), 404);

    // `/v1/gateway/...` ingress must also bump the counter — the gateway-wide
    // total reflects all client-driven traffic, regardless of which URL
    // surface (`/v1/proxy/` vs `/v1/gateway/`) it lands on. A 404 (unknown
    // gateway route) still increments, mirroring the proxy-side behavior of
    // counting before any early-exit branch.
    let resp = client
        .get(gw.url("/v1/gateway/openai/v1/chat/completionz"))
        .send()
        .await
        .expect("unknown-gateway-route request failed");
    assert_eq!(resp.status(), 404);
    let n_gateway: u64 = 1;

    // Final scrape. `/metrics` itself is served by a dedicated route (not
    // `proxy_handler`), so scraping does not count toward the total. The
    // counter is now materialized, so the HELP/TYPE description registered
    // in `setup_metrics` is rendered alongside the value.
    let resp = client
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("metrics request failed");
    assert_eq!(resp.status(), 200);
    let scrape = resp.text().await.expect("read metrics body");
    assert!(
        scrape.contains("# HELP nanogateway_request_total"),
        "missing HELP line: {scrape}"
    );
    assert!(
        scrape.contains("# TYPE nanogateway_request_total counter"),
        "missing TYPE line: {scrape}"
    );
    assert_eq!(parse_request_total(&scrape), n_proxied + 1 + n_gateway);
}

/// Drives a single proxy request through a deliberately slow mock upstream
/// and verifies that the `nanogateway_inference_latency_overhead_seconds`
/// histogram (emitted by `tensorzero-overhead`) records the gateway-only
/// portion of the latency — *not* the upstream wait.
///
/// The mock's `/slow` route sleeps 1s before responding, so the request
/// takes >=1s wall-clock from the client. The histogram's `_sum` must stay
/// under 200ms, proving that the egress
/// (`tensorzero.overhead.external_span`-tagged) interval was subtracted
/// from the numerator by `OverheadTimingLayer`.
///
/// Also asserts:
/// - `# HELP` and `# TYPE … histogram` lines are rendered (description
///   registered in `setup_metrics`, bucket override turning the metric from
///   summary into a histogram).
/// - `_count` is exactly 1 — the polled-to-completion body fires
///   `mark_finished` once.
/// - The `gen_ai.provider.name` label (sanitized to `gen_ai_provider_name`
///   by the Prometheus exporter) is present and equals the route's first
///   path segment.
/// - Scraping `/metrics` does NOT increment the histogram — the middleware
///   is mounted on the proxy sub-router only.
#[tokio::test]
async fn test_metrics_endpoint_exposes_overhead_histogram() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);
    let client = http_client();

    let upstream_latency = std::time::Duration::from_secs(1);

    let drive_start = std::time::Instant::now();
    let resp = client
        .get(gw.url("/v1/proxy/mock/slow"))
        .send()
        .await
        .expect("mock request failed");
    assert_eq!(resp.status(), 200);
    // Read the body to completion so the OverheadBody wrapper observes
    // `Poll::Ready(None)` and fires `set_inference_latency_and_record`.
    let _ = resp.text().await.expect("read body");
    let drive_elapsed = drive_start.elapsed();
    // Sanity: the slow upstream actually slowed the request down. If this
    // fails, the `/slow` sleep didn't take — the rest of the assertions
    // would be meaningless.
    assert!(
        drive_elapsed >= upstream_latency,
        "expected at least the upstream sleep ({upstream_latency:?}) of wall time, got {drive_elapsed:?}",
    );

    let scrape = client
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("metrics request failed")
        .text()
        .await
        .expect("read metrics body");

    assert!(
        scrape.contains("# HELP nanogateway_inference_latency_overhead_seconds"),
        "missing HELP line: {scrape}"
    );
    assert!(
        scrape.contains("# TYPE nanogateway_inference_latency_overhead_seconds histogram"),
        "missing histogram TYPE line (likely defaulted to summary): {scrape}"
    );

    // The Prometheus exporter sanitizes label names (`gen_ai.provider.name`
    // → `gen_ai_provider_name`). The catch-all proxy route uses the first
    // path segment as the provider, so this should be `mock`.
    let label_match = "gen_ai_provider_name=\"mock\"";

    let count = find_histogram_value(&scrape, "_count", label_match)
        .unwrap_or_else(|| panic!("missing histogram _count line for {label_match}: {scrape}"));
    assert_eq!(
        count as u64, 1,
        "histogram _count should be 1; scrape: {scrape}",
    );

    let sum = find_histogram_value(&scrape, "_sum", label_match)
        .unwrap_or_else(|| panic!("missing histogram _sum line for {label_match}: {scrape}"));
    assert!(
        sum > 0.0,
        "overhead _sum should be strictly positive (got {sum}); scrape: {scrape}",
    );

    // Hard cap: the upstream slept ~1s, but the gateway's own work
    // (auth no-op, route match, span setup, frame forwarding) is on the
    // order of milliseconds even on a loaded CI runner. 200ms is a wide
    // margin against jitter, but tight enough that egress-subtraction
    // regressions (which would push `_sum` past ~1s) fail loudly.
    let overhead_budget_seconds = 0.2;
    assert!(
        sum < overhead_budget_seconds,
        "overhead _sum ({sum}s) should be under {overhead_budget_seconds}s — \
         egress subtraction may be broken; scrape: {scrape}",
    );

    // A second scrape must NOT increment the histogram — `/metrics` is on a
    // sibling Router that the overhead middleware does not wrap.
    let scrape2 = client
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("metrics request failed")
        .text()
        .await
        .expect("read metrics body");
    let count2 = find_histogram_value(&scrape2, "_count", label_match)
        .expect("histogram _count should still be present");
    assert_eq!(
        count2 as u64, 1,
        "scraping /metrics must not bump the overhead histogram; scrape: {scrape2}",
    );
}

fn parse_scrape(
    scrape: &str,
) -> std::collections::BTreeMap<String, std::collections::BTreeSet<Vec<(String, String)>>> {
    let mut out: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<Vec<(String, String)>>,
    > = std::collections::BTreeMap::new();
    for line in scrape.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let name_and_labels = line.rsplit_once(' ').map(|(l, _)| l).unwrap_or(line);
        let (name, labels_str) = match name_and_labels.split_once('{') {
            Some((n, rest)) => (n, rest.trim_end_matches('}')),
            None => (name_and_labels, ""),
        };
        let mut labels: Vec<(String, String)> = Vec::new();
        for kv in labels_str.split(',').filter(|s| !s.is_empty()) {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            labels.push((k.trim().to_owned(), v.trim().trim_matches('"').to_owned()));
        }
        labels.sort();
        out.entry(name.to_owned()).or_default().insert(labels);
    }
    out
}

#[tokio::test]
async fn test_metrics_endpoint_exposes_expected_metric_names_and_labels() {
    let mock_port = start_mock_upstream();
    let tmp = write_mock_provider_config(mock_port);
    let gw = start_gateway(Some(tmp.path()), vec![]);
    let client = http_client();

    let resp = client
        .post(gw.url("/v1/proxy/mock/v1/chat/completions"))
        .json(&serde_json::json!({"model": "gpt-4o-mini", "messages": []}))
        .send()
        .await
        .expect("mock request failed");
    assert_eq!(resp.status(), 200);
    let _ = resp.text().await.expect("read body");

    let scrape = client
        .get(gw.admin_url("/metrics"))
        .send()
        .await
        .expect("metrics request failed")
        .text()
        .await
        .expect("read metrics body");

    let got = parse_scrape(&scrape);

    let provider = ("gen_ai_provider_name".to_owned(), "mock".to_owned());
    let bucket_labels: Vec<Vec<(String, String)>> = [
        "0.0005", "0.001", "0.0025", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1",
        "+Inf",
    ]
    .into_iter()
    .map(|le| vec![provider.clone(), ("le".to_owned(), le.to_owned())])
    .collect();
    let expected: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<Vec<(String, String)>>,
    > = [
        ("nanogateway_request_total", vec![vec![]]),
        (
            "nanogateway_cache_decisions_total",
            vec![vec![("outcome".to_owned(), "skip".to_owned())]],
        ),
        (
            "nanogateway_inference_latency_overhead_seconds_bucket",
            bucket_labels,
        ),
        (
            "nanogateway_inference_latency_overhead_seconds_sum",
            vec![vec![provider.clone()]],
        ),
        (
            "nanogateway_inference_latency_overhead_seconds_count",
            vec![vec![provider]],
        ),
    ]
    .into_iter()
    .map(|(name, label_sets)| (name.to_owned(), label_sets.into_iter().collect()))
    .collect();

    assert_eq!(
        got, expected,
        "produced metric names/labels diverged from the hardcoded list; scrape: {scrape}",
    );
}
