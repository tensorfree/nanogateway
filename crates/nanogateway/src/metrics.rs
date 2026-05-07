use metrics::{Unit, describe_counter};
use metrics_exporter_prometheus::{BuildError, PrometheusBuilder, PrometheusHandle};

/// Install the Prometheus recorder, register the metrics exposed on
/// `/metrics`, and start a background task that runs the exporter's upkeep
/// loop (drains old per-request histograms, etc.).
pub fn setup_metrics() -> Result<PrometheusHandle, BuildError> {
    let metrics_handle = PrometheusBuilder::new().install_recorder()?;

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

    Ok(metrics_handle)
}
