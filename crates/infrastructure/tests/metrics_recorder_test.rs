//! Guards against `metrics` and `metrics-exporter-prometheus` drifting apart.
//!
//! If the two crates resolve to different `metrics` versions, everything still
//! compiles, but `counter!`/`gauge!` never reach the installed recorder and
//! `/metrics` renders empty.

use infrastructure::telemetry::metrics::install_prometheus_recorder;

#[test]
fn macro_metrics_reach_the_installed_prometheus_recorder() {
    let handle = install_prometheus_recorder();

    metrics::counter!("recorder_probe_total").increment(1);

    let rendered = handle.render();
    assert!(
        rendered.contains("recorder_probe_total"),
        "metric missing from render output: {rendered:?}"
    );
}
