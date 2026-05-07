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
        .get(gw.url("/metrics"))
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
            .get(gw.url("/mock/health"))
            .send()
            .await
            .expect("mock request failed");
        assert_eq!(resp.status(), 200);
    }
    let resp = client
        .get(gw.url("/unknown_provider/foo"))
        .send()
        .await
        .expect("unknown-provider request failed");
    assert_eq!(resp.status(), 404);

    // Final scrape. `/metrics` itself is served by a dedicated route (not
    // `proxy_handler`), so scraping does not count toward the total. The
    // counter is now materialized, so the HELP/TYPE description registered
    // in `setup_metrics` is rendered alongside the value.
    let resp = client
        .get(gw.url("/metrics"))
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
    assert_eq!(parse_request_total(&scrape), n_proxied + 1);
}
