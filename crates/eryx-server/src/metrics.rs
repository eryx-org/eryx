//! Prometheus metrics: the exporter, with buckets for each histogram, and the
//! series registered at zero on startup.
//!
//! A counter that has never fired has no series, so `increase()` misses its
//! first event and a dashboard can't tell zero from absent. [`register_zero`]
//! registers every series whose labels are known up front.

use metrics_exporter_prometheus::{Matcher, NativeHistogramConfig, PrometheusBuilder};

use crate::proto::eryx::v1::FailureKind;

/// Executions finished, by `status` and `failure_kind`.
pub(crate) const EXECUTIONS_TOTAL: &str = "eryx_executions_total";
/// Callbacks invoked, by `callback` and `outcome`.
pub(crate) const CALLBACK_INVOCATIONS_TOTAL: &str = "eryx_callback_invocations_total";
/// Bytes executions' guests and their children sent and received over the
/// network, by `direction`.
const NET_BYTES_TOTAL: &str = "eryx_net_bytes_total";
/// Shell executions finished, by `exit_class`.
pub(crate) const SHELL_EXECUTIONS_TOTAL: &str = "eryx_shell_executions_total";

/// The `callback` label of a callback the operator didn't name in
/// `--metrics-callback-name`: clients declare callbacks, so their names
/// aren't a bounded set.
pub(crate) const OTHER_CALLBACK: &str = "other";

/// A callback invocation's `outcome` label values.
pub(crate) const CALLBACK_OUTCOMES: [&str; 5] =
    ["ok", "error", "suspend", "client_closed", "abandoned"];

/// The `exit_class` label values of [`SHELL_EXECUTIONS_TOTAL`]: an
/// [`exit_class`], or `none` for a script that ended without an exit status
/// (it timed out, ran out of fuel, ...).
const EXIT_CLASSES: [&str; 8] = ["0", "1", "2", "126", "127", "signal", "other", "none"];

/// Durations from 10ms to 10 minutes, for executions.
const EXECUTION_SECONDS: &[f64] = &[
    0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
];
/// Durations from 1ms to 10 minutes, for child commands: from `true` to a
/// build.
const COMMAND_SECONDS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
    120.0, 300.0, 600.0,
];
/// Durations from 1ms to 2 minutes, for round trips to the client.
const ROUND_TRIP_SECONDS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 120.0,
];
/// Durations from 100µs to 30s, for taking a sandbox from a pool.
const ACQUIRE_SECONDS: &[f64] = &[
    0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0,
];
/// Counts per execution, from 0 to 5000.
const PER_EXECUTION: &[f64] = &[
    0.0, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 5000.0,
];

/// Native histograms (with `--metrics-native-histograms`): a bucket factor
/// of 1.1, which the exporter rounds to schema 3 (buckets about 9% apart),
/// as the Prometheus Go client's `NativeHistogramBucketFactor` of 1.1 does;
/// at most 160 buckets, a range of about a million to one, past which the
/// exporter halves that series' resolution; and a zero bucket for values
/// below 1e-6 (under a microsecond, or a zero count).
const NATIVE_FACTOR: f64 = 1.1;
const NATIVE_MAX_BUCKETS: u32 = 160;
/// Fuel spans about seven decades (a million to ten trillion), about 188
/// buckets at schema 3.
const NATIVE_FUEL_MAX_BUCKETS: u32 = 320;
const NATIVE_ZERO_THRESHOLD: f64 = 1e-6;

/// Every histogram, for the native configuration.
/// `eryx_command_duration_seconds` is the eryx library's.
const HISTOGRAMS: [&str; 12] = [
    "eryx_execution_duration_seconds",
    "eryx_mount_request_duration_seconds",
    "eryx_disk_open_duration_seconds",
    "eryx_disk_store_duration_seconds",
    "eryx_disk_fs_memory_bytes",
    "eryx_callback_duration_seconds",
    "eryx_sandbox_pool_acquire_duration_seconds",
    "eryx_command_duration_seconds",
    "eryx_mount_requests_per_execution",
    "eryx_mount_accesses_reported",
    "eryx_execution_peak_memory_bytes",
    "eryx_execution_fuel_consumed",
];

/// The exporter, with each histogram's classic buckets, or with
/// `native_histograms`, every histogram a native one. Without either the
/// exporter makes summaries, which can't be aggregated across pods.
///
/// Native histograms are served only to a scraper that asks for protobuf,
/// and replace the classic ones: a text scrape doesn't have them (the
/// exporter can't send both).
///
/// # Errors
///
/// Returns an error if a bucket list or native configuration is invalid.
pub fn builder(native_histograms: bool) -> Result<PrometheusBuilder, String> {
    if native_histograms {
        let native = |max_buckets| {
            NativeHistogramConfig::new(NATIVE_FACTOR, max_buckets, NATIVE_ZERO_THRESHOLD)
                .map_err(str::to_owned)
        };
        return HISTOGRAMS
            .into_iter()
            .try_fold(PrometheusBuilder::new(), |builder, name| {
                let max_buckets = if name == "eryx_execution_fuel_consumed" {
                    NATIVE_FUEL_MAX_BUCKETS
                } else {
                    NATIVE_MAX_BUCKETS
                };
                Ok(builder.set_native_histogram_for_metric(
                    Matcher::Full(name.to_owned()),
                    native(max_buckets)?,
                ))
            });
    }
    // Powers of two, from 1 MiB to 16 GiB.
    let memory_bytes: Vec<f64> = (20..=34).map(|p| f64::from(2u32).powi(p)).collect();
    // Powers of ten, from a million to ten trillion instructions.
    let fuel: Vec<f64> = (6..=13).map(|p| 10f64.powi(p)).collect();
    let buckets: [(&str, &[f64]); 12] = [
        ("eryx_execution_duration_seconds", EXECUTION_SECONDS),
        ("eryx_command_duration_seconds", COMMAND_SECONDS),
        ("eryx_mount_request_duration_seconds", ROUND_TRIP_SECONDS),
        // A run's disks opening before its code, and storing its changes
        // after: as long as an execution may take.
        ("eryx_disk_open_duration_seconds", EXECUTION_SECONDS),
        ("eryx_disk_store_duration_seconds", EXECUTION_SECONDS),
        ("eryx_callback_duration_seconds", ROUND_TRIP_SECONDS),
        (
            "eryx_sandbox_pool_acquire_duration_seconds",
            ACQUIRE_SECONDS,
        ),
        ("eryx_mount_requests_per_execution", PER_EXECUTION),
        ("eryx_mount_accesses_reported", PER_EXECUTION),
        ("eryx_execution_peak_memory_bytes", &memory_bytes),
        ("eryx_disk_fs_memory_bytes", &memory_bytes),
        ("eryx_execution_fuel_consumed", &fuel),
    ];
    buckets
        .into_iter()
        .try_fold(PrometheusBuilder::new(), |builder, (name, values)| {
            builder.set_buckets_for_metric(Matcher::Full(name.to_owned()), values)
        })
        .map_err(|e| e.to_string())
}

/// Register the series whose labels are known up front at zero, with
/// `build_info`. `callbacks` are the names `--metrics-callback-name`
/// allows as the `callback` label.
pub fn register_zero(callbacks: &[String]) {
    metrics::gauge!("eryx_build_info", "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    metrics::gauge!("eryx_executions_in_flight").set(0.0);
    metrics::gauge!(crate::orca::STREAMS).set(0.0);
    metrics::counter!(EXECUTIONS_TOTAL, "status" => "success", "failure_kind" => "none")
        .increment(0);
    for kind in [
        FailureKind::ScriptFailed,
        FailureKind::Timeout,
        FailureKind::FuelExhausted,
        FailureKind::SandboxError,
        FailureKind::Cancelled,
        FailureKind::Suspended,
    ] {
        let failure_kind = failure_kind_label(kind);
        metrics::counter!(EXECUTIONS_TOTAL, "status" => "error", "failure_kind" => failure_kind)
            .increment(0);
    }
    metrics::counter!(EXECUTIONS_TOTAL, "status" => "cancelled", "failure_kind" => "cancelled")
        .increment(0);
    metrics::counter!(EXECUTIONS_TOTAL, "status" => "panic", "failure_kind" => "panic")
        .increment(0);
    metrics::counter!("eryx_executions_cancelled_total").increment(0);
    for exit_class in EXIT_CLASSES {
        metrics::counter!(SHELL_EXECUTIONS_TOTAL, "exit_class" => exit_class).increment(0);
    }
    let names = callbacks.iter().map(String::as_str);
    for callback in names.chain([OTHER_CALLBACK]) {
        for outcome in CALLBACK_OUTCOMES {
            metrics::counter!(
                CALLBACK_INVOCATIONS_TOTAL,
                "callback" => callback.to_owned(),
                "outcome" => outcome
            )
            .increment(0);
        }
    }
    for direction in ["sent", "received"] {
        metrics::counter!(NET_BYTES_TOTAL, "direction" => direction).increment(0);
    }
    eryx::register_net_metrics();
    crate::mounts::register_zero();
    crate::disks::register_zero();
}

/// Count the bytes an execution's network handler saw, once it's done.
pub(crate) fn record_traffic(traffic: eryx::NetTraffic) {
    metrics::counter!(NET_BYTES_TOTAL, "direction" => "sent").increment(traffic.sent);
    metrics::counter!(NET_BYTES_TOTAL, "direction" => "received").increment(traffic.received);
}

/// The `failure_kind` label of an execution that failed with `kind`.
pub(crate) fn failure_kind_label(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Unspecified => "none",
        FailureKind::ScriptFailed => "script_failed",
        FailureKind::Timeout => "timeout",
        FailureKind::FuelExhausted => "fuel_exhausted",
        FailureKind::SandboxError => "sandbox_error",
        FailureKind::Cancelled => "cancelled",
        FailureKind::Suspended => "suspended",
    }
}

/// The `exit_class` label of a shell script that exited with `code`: the
/// codes the shell itself uses (`2` for misuse, `126` for a command that
/// can't run, `127` for one that isn't found), and `signal` for `128+n`.
pub(crate) fn exit_class(code: i32) -> &'static str {
    match code {
        0 => "0",
        1 => "1",
        2 => "2",
        126 => "126",
        127 => "127",
        129..=255 => "signal",
        _ => "other",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Every series dashboards need before its first event is rendered, and
    /// by default the histograms render as classic ones.
    #[test]
    fn zero_series_and_classic_histograms_render() {
        let recorder = builder(false).unwrap().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            register_zero(&["query".to_owned()]);
            metrics::histogram!("eryx_execution_duration_seconds").record(0.2);
            metrics::histogram!("eryx_command_duration_seconds", "command" => "rg", "outcome" => "ok")
                .record(0.002);
        });
        let rendered = handle.render();
        for series in [
            r#"eryx_executions_total{status="error",failure_kind="timeout"} 0"#,
            r#"eryx_executions_total{status="panic",failure_kind="panic"} 0"#,
            "eryx_executions_cancelled_total 0",
            r#"eryx_shell_executions_total{exit_class="127"} 0"#,
            r#"eryx_callback_invocations_total{callback="query",outcome="abandoned"} 0"#,
            r#"eryx_callback_invocations_total{callback="other",outcome="ok"} 0"#,
            r#"eryx_mount_limit_hits_total{limit="ops"} 0"#,
            r#"eryx_mount_nested_listings_rejected_total{reason="bad_name"} 0"#,
            "eryx_mount_access_reports_truncated_total 0",
            r#"eryx_disk_opens_total{store="s3",result="error"} 0"#,
            r#"eryx_disk_objects_total{store="s3",op="put"} 0"#,
            r#"eryx_disk_opens_total{store="gcs",result="ok"} 0"#,
            r#"eryx_disk_object_bytes_total{store="azure",op="put"} 0"#,
            r#"eryx_disk_object_bytes_total{store="server",op="get"} 0"#,
            r#"eryx_disk_store_failures_total{store="server"} 0"#,
            "eryx_disk_cache_hits_total 0",
            "eryx_executions_in_flight 0",
            "eryx_orca_streams 0",
            r#"eryx_net_bytes_total{direction="received"} 0"#,
            r#"eryx_net_denied_total{reason="host_not_allowed"} 0"#,
            r#"eryx_net_proxy_requests_total{result="refused"} 0"#,
            r#"eryx_net_proxy_requests_total{result="abandoned"} 0"#,
            r#"eryx_execution_duration_seconds_bucket{le="0.25"} 1"#,
            r#"eryx_command_duration_seconds_bucket{command="rg",outcome="ok",le="0.001"} 0"#,
            r#"eryx_command_duration_seconds_bucket{command="rg",outcome="ok",le="0.0025"} 1"#,
        ] {
            assert!(
                rendered.contains(series),
                "missing {series} in:\n{rendered}"
            );
        }
        assert!(
            rendered.contains(&format!(
                r#"eryx_build_info{{version="{}"}} 1"#,
                env!("CARGO_PKG_VERSION")
            )),
            "{rendered}"
        );
    }

    /// With native histograms, a text scrape still gets the counters but
    /// not the histograms.
    #[test]
    fn native_histograms_leave_text_scrapes() {
        let recorder = builder(true).unwrap().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            register_zero(&[]);
            metrics::histogram!("eryx_execution_duration_seconds").record(0.2);
        });
        let rendered = handle.render();
        assert!(
            rendered.contains("eryx_executions_cancelled_total 0"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("eryx_execution_duration_seconds"),
            "{rendered}"
        );
    }

    /// The parts of Prometheus' `MetricFamily` this checks (field numbers
    /// from its `metrics.proto`).
    #[derive(Clone, PartialEq, prost::Message)]
    struct Family {
        #[prost(string, optional, tag = "1")]
        name: Option<String>,
        #[prost(message, repeated, tag = "4")]
        metric: Vec<Metric>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct Metric {
        #[prost(message, optional, tag = "7")]
        histogram: Option<Histogram>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct Histogram {
        #[prost(uint64, optional, tag = "1")]
        sample_count: Option<u64>,
        #[prost(message, repeated, tag = "3")]
        bucket: Vec<Bucket>,
        #[prost(sint32, optional, tag = "5")]
        schema: Option<i32>,
        #[prost(double, optional, tag = "6")]
        zero_threshold: Option<f64>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct Bucket {}

    /// With native histograms, a protobuf scrape gets each histogram as a
    /// native one: a schema and a zero threshold, and no classic buckets.
    /// Without, the same scrape gets classic buckets.
    #[test]
    fn histograms_are_native_in_protobuf() {
        use prost::Message as _;

        let recorder = builder(true).unwrap().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            for name in [
                "eryx_execution_duration_seconds",
                "eryx_execution_peak_memory_bytes",
                "eryx_execution_fuel_consumed",
            ] {
                metrics::histogram!(name).record(0.2);
                metrics::histogram!(name).record(3.0);
            }
            metrics::counter!(EXECUTIONS_TOTAL, "status" => "success", "failure_kind" => "none")
                .increment(1);
        });
        let rendered = handle.render_protobuf();
        let mut buf = rendered.as_slice();
        let mut families = std::collections::HashMap::new();
        while !buf.is_empty() {
            let family = Family::decode_length_delimited(&mut buf).unwrap();
            families.insert(family.name.clone().unwrap_or_default(), family);
        }
        for name in [
            "eryx_execution_duration_seconds",
            "eryx_execution_peak_memory_bytes",
            "eryx_execution_fuel_consumed",
        ] {
            let histogram = families[name].metric[0].histogram.clone().unwrap();
            assert_eq!(histogram.sample_count, Some(2), "{name}");
            assert_eq!(histogram.schema, Some(3), "{name}");
            assert_eq!(
                histogram.zero_threshold,
                Some(NATIVE_ZERO_THRESHOLD),
                "{name}"
            );
            assert!(histogram.bucket.is_empty(), "{name}: classic buckets");
        }
        // Counters are there too, as ever.
        assert!(families.contains_key(EXECUTIONS_TOTAL));

        let classic = builder(false).unwrap().build_recorder();
        let handle = classic.handle();
        metrics::with_local_recorder(&classic, || {
            metrics::histogram!("eryx_execution_fuel_consumed").record(5e6);
        });
        let rendered = handle.render_protobuf();
        let family = Family::decode_length_delimited(rendered.as_slice()).unwrap();
        let histogram = family.metric[0].histogram.clone().unwrap();
        assert!(!histogram.bucket.is_empty());
        assert_eq!(histogram.schema, None);
    }

    /// With native histograms, the listener serves protobuf to a scraper
    /// that asks for it, and text to one that doesn't.
    #[tokio::test]
    async fn the_listener_negotiates_protobuf() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let (recorder, exporter) = builder(true)
            .unwrap()
            .with_http_listener(addr)
            .build()
            .unwrap();
        tokio::spawn(exporter);
        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!("eryx_execution_duration_seconds").record(0.2);
        });
        let get = |accept: &'static str| async move {
            // Bounded, so a listener that never came up fails the test.
            let connect = async {
                loop {
                    match tokio::net::TcpStream::connect(addr).await {
                        Ok(stream) => break stream,
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                    }
                }
            };
            let mut stream = tokio::time::timeout(std::time::Duration::from_secs(10), connect)
                .await
                .unwrap_or_else(|e| panic!("the metrics listener didn't come up: {e}"));
            let request = format!(
                "GET /metrics HTTP/1.1\r\nHost: x\r\nAccept: {accept}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            String::from_utf8_lossy(&response).into_owned()
        };
        let protobuf = get(
            "application/vnd.google.protobuf;proto=io.prometheus.client.MetricFamily;encoding=delimited",
        )
        .await;
        assert!(
            protobuf.contains("application/vnd.google.protobuf"),
            "{protobuf}"
        );
        assert!(
            protobuf.contains("eryx_execution_duration_seconds"),
            "{protobuf}"
        );
        let text = get("text/plain").await;
        assert!(text.contains("text/plain"), "{text}");
        assert!(!text.contains("eryx_execution_duration_seconds"), "{text}");
    }

    #[test]
    fn exit_classes() {
        let classes: Vec<_> = [0, 1, 2, 3, 126, 127, 128, 130, 255, 256, -1]
            .into_iter()
            .map(exit_class)
            .collect();
        assert_eq!(
            classes,
            [
                "0", "1", "2", "other", "126", "127", "other", "signal", "signal", "other", "other"
            ]
        );
        assert!(classes.iter().all(|class| EXIT_CLASSES.contains(class)));
    }
}
