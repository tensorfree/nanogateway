use metrics::{Unit, describe_counter, describe_histogram};
use metrics_exporter_prometheus::{BuildError, Matcher, PrometheusBuilder, PrometheusHandle};

/// Histogram name recorded by [`tensorzero_overhead::OverheadTimingLayer`].
/// Wired into the upstream `tensorzero-otel` subscriber via
/// `ObservabilitySettings::overhead_metric_name` in `main.rs`, and registered
/// here with explicit Prometheus buckets + `# HELP` text so the metric reads
/// as a first-party `nanogateway_*` signal.
pub const OVERHEAD_HISTOGRAM_NAME: &str = "nanogateway_inference_latency_overhead_seconds";

/// Buckets (seconds) for the gateway-overhead histogram. Sized for typical
/// gateway-internal latency: sub-millisecond floor, with headroom for slow
/// auth lookups or contended async runtimes. The default Prometheus
/// representation in `metrics-exporter-prometheus` is a quantile *summary*
/// without explicit buckets — operators want a histogram for SLO alerting.
const OVERHEAD_BUCKETS: &[f64] = &[
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0,
];

/// Install the Prometheus recorder, register the metrics exposed on
/// `/metrics`, and start a background task that runs the exporter's upkeep
/// loop (drains old per-request histograms, etc.).
pub fn setup_metrics() -> Result<PrometheusHandle, BuildError> {
    let metrics_handle = PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Full(OVERHEAD_HISTOGRAM_NAME.to_owned()),
            OVERHEAD_BUCKETS,
        )?
        .install_recorder()?;

    let handle_clone = metrics_handle.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            handle_clone.run_upkeep();
        }
    });

    describe_counter!(
        "nanogateway_request_total",
        Unit::Count,
        "Requests handled by nanogateway",
    );
    describe_histogram!(
        OVERHEAD_HISTOGRAM_NAME,
        Unit::Seconds,
        "Gateway-internal latency (request wall time minus union of egress HTTP intervals).",
    );
    describe_counter!(
        "nanogateway_rate_limit_decisions_total",
        Unit::Count,
        "Rate-limit decisions, labeled by outcome \
         (allowed | exceeded | backend_error | post_consume_error | post_consume_skipped_no_usage). \
         `post_consume_skipped_no_usage` means a request matched a tokens_per_X rule but the response \
         carried no parseable usage, so no tokens were debited — alert on this for adversarial or \
         provider-shape-drift detection.",
    );

    Ok(metrics_handle)
}
