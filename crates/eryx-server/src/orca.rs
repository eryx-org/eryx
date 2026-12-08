//! ORCA out-of-band load reports (`xds.service.orca.v3.OpenRcaService`), so
//! clients can weight servers by load (gRPC's `weighted_round_robin`)
//! instead of round-robining onto a server whose pool is full.
//!
//! Each `StreamCoreMetrics` stream gets an [`OrcaLoadReport`] at the interval
//! the client asks for (at least [`MIN_REPORT_INTERVAL`]):
//!
//! - `utilization`: each pool that has been created, as sandboxes in use over
//!   its size, keyed by language (`python`, `javascript`, `shell`) or
//!   `env:<name>` for an environment's pool. With a memory budget,
//!   `memory` is the share of it in use.
//! - `application_utilization`: the busiest pool, as `(in_use + 1) /
//!   (max_size + 1)`. 1.0 means a new call to that pool waits. The `+ 1`
//!   keeps an idle server above 0, because grpc-go ignores reports with a
//!   utilization of 0, which would leave an idle server at the mean weight
//!   rather than the highest one. With a memory budget
//!   (`--max-total-memory-bytes`), the budget's use counts as a pool too:
//!   `(used + store_start) / limit`, where `store_start` is what a new
//!   execution reserves to start, so 1.0 means a new call waits for memory.
//!   The busier of the two sets it, so a server short of either gets fewer
//!   calls.
//! - `rps_fractional`: always 1. grpc-go weights a server by `rps_fractional
//!   / application_utilization`. Each server takes only a few long calls a
//!   minute, so a measured rate would be mostly noise (and a rate of 0 drops
//!   the report). With 1, a server's weight depends only on its free
//!   capacity: an idle one with `max_size` 2 gets three times the calls of a
//!   full one.
//! - `eps`: the share of `Execute` calls that got no sandbox (`UNAVAILABLE`:
//!   the pool timed out or couldn't be created) over the last
//!   [`RATE_WINDOW`] of the stream. grpc-go reads `eps / rps_fractional` as
//!   the error ratio, and adds it times `errorUtilizationPenalty` to the
//!   utilization.
//! - `named_metrics`: `rps` and `eps`, the measured calls that asked for a
//!   sandbox and those that got none, per second over the same window.
//!
//! A stream ends with `UNAVAILABLE`, which grpc-go answers by opening a new
//! one at once, when the server starts draining (so the drain doesn't wait on
//! it) and after [`OrcaService::with_max_stream_age`]. The age counts from
//! when the stream opened, so a connection the server asked the client to
//! leave (`--max-connection-age-secs`) can stay open for up to one more age,
//! draining the stream; new calls already go to the new connection.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use eryx::SandboxPool;
use futures::Stream;
use tokio::time::Instant;
use tonic::{Request, Response, Status};

use proto::xds::data::orca::v3::OrcaLoadReport;
use proto::xds::service::orca::v3::OrcaLoadReportRequest;
use proto::xds::service::orca::v3::open_rca_service_server::{
    OpenRcaService, OpenRcaServiceServer,
};

/// Generated protobuf types for ORCA, vendored from cncf/xds.
#[allow(missing_docs)]
pub mod proto {
    /// The `xds` packages.
    pub mod xds {
        /// `xds.data`.
        pub mod data {
            /// `xds.data.orca`.
            pub mod orca {
                /// `xds.data.orca.v3`.
                pub mod v3 {
                    tonic::include_proto!("xds.data.orca.v3");
                }
            }
        }
        /// `xds.service`.
        pub mod service {
            /// `xds.service.orca`.
            pub mod orca {
                /// `xds.service.orca.v3`.
                pub mod v3 {
                    tonic::include_proto!("xds.service.orca.v3");
                }
            }
        }
    }
}

/// The shortest report interval served; shorter requests get this.
pub const MIN_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// How far back `eps` and the measured rates look.
pub const RATE_WINDOW: Duration = Duration::from_secs(30);

/// Gauge of the ORCA streams open: clients balancing on these reports.
pub const STREAMS: &str = "eryx_orca_streams";

/// Gauge of the last report's `application_utilization`.
pub const APPLICATION_UTILIZATION: &str = "eryx_orca_application_utilization";

/// Gauge of the last report's `rps_fractional`.
pub const RPS: &str = "eryx_orca_rps";

/// Gauge of the last report's `eps`.
pub const EPS: &str = "eryx_orca_eps";

/// Gauge of the last report's `utilization` map, one series per `name`.
pub const UTILIZATION: &str = "eryx_orca_utilization";

/// Set the report gauges to `report`. Streams report the same state, so the
/// last one to write wins.
fn record(report: &OrcaLoadReport) {
    metrics::gauge!(APPLICATION_UTILIZATION).set(report.application_utilization);
    metrics::gauge!(RPS).set(report.rps_fractional);
    metrics::gauge!(EPS).set(report.eps);
    for (name, value) in &report.utilization {
        metrics::gauge!(UTILIZATION, "name" => name.clone()).set(*value);
    }
}

/// Counts a stream as open while it lives.
struct Open;

impl Open {
    fn new() -> Self {
        metrics::gauge!(STREAMS).increment(1.0);
        Self
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        metrics::gauge!(STREAMS).decrement(1.0);
    }
}

/// A pool, possibly not created yet.
pub(crate) type PoolCell = Arc<tokio::sync::OnceCell<Arc<SandboxPool>>>;

/// The server's `Execute` counts, which the service bumps.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    started: AtomicU64,
    failed: AtomicU64,
}

impl Counters {
    /// Count an `Execute` call that is about to wait for a sandbox.
    pub(crate) fn started(&self) {
        self.started.fetch_add(1, Ordering::Relaxed);
    }

    /// Count an `Execute` call that got no sandbox.
    pub(crate) fn failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// Count an `Execute` call whose pool couldn't be created, as started
    /// and failed.
    pub(crate) fn no_pool(&self) {
        self.started();
        self.failed();
    }

    fn get(&self) -> (u64, u64) {
        (
            self.started.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
        )
    }
}

/// Serves `OpenRcaService`; made by
/// [`EryxService::orca`](crate::service::EryxService::orca).
#[derive(Debug, Clone)]
pub struct OrcaService {
    pub(crate) pools: Arc<[(String, PoolCell)]>,
    pub(crate) counters: Arc<Counters>,
    pub(crate) max_stream_age: Option<Duration>,
    pub(crate) shutdown: Option<tokio::sync::watch::Receiver<()>>,
}

impl OrcaService {
    /// End each stream after `age`, so it doesn't keep its connection open
    /// past the server's max connection age.
    #[must_use]
    pub fn with_max_stream_age(mut self, age: Duration) -> Self {
        self.max_stream_age = Some(age);
        self
    }

    /// End every stream once `shutdown`'s sender sends or is dropped.
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: tokio::sync::watch::Receiver<()>) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// Resolves when a stream opened now should end.
    fn stream_end(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let age = self.max_stream_age;
        let shutdown = self.shutdown.clone();
        Box::pin(async move {
            let aged = async {
                match age {
                    Some(age) => tokio::time::sleep(age).await,
                    None => std::future::pending().await,
                }
            };
            let stopped = async {
                match shutdown {
                    Some(mut shutdown) => {
                        let _ = shutdown.changed().await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = aged => {}
                () = stopped => {}
            }
        })
    }

    /// Wrap the service in a tonic server.
    #[must_use]
    pub fn into_server(self) -> OpenRcaServiceServer<Self> {
        OpenRcaServiceServer::new(self)
    }

    /// The report's pool fields, from the pools created so far.
    fn utilization(&self, report: &mut OrcaLoadReport) {
        let stats = self.pools.iter().filter_map(|(name, cell)| {
            let stats = cell.get()?.stats();
            Some((name.as_str(), stats.in_use, stats.in_use + stats.available))
        });
        (report.application_utilization, report.utilization) = utilization(stats);
        if let Some(budget) = eryx::MemoryBudget::global() {
            let (app, used) =
                memory_utilization(budget.used(), budget.store_start(), budget.limit());
            report.application_utilization = report.application_utilization.max(app);
            report.utilization.insert("memory".to_owned(), used);
        }
    }
}

/// The `application_utilization` and `utilization["memory"]` terms for a
/// memory budget of `limit` bytes, `used` of them in use, that a new
/// execution needs `start` of. The map's value is at most 1, as `cncf/xds`
/// requires of its entries.
fn memory_utilization(used: u64, start: u64, limit: u64) -> (f64, f64) {
    let limit = limit.max(1) as f64;
    let app = used.saturating_add(start) as f64 / limit;
    (app, (used as f64 / limit).min(1.0))
}

/// `application_utilization` and the `utilization` map for pools given as
/// `(name, in_use, max_size)`.
fn utilization<'a>(
    pools: impl IntoIterator<Item = (&'a str, usize, usize)>,
) -> (f64, HashMap<String, f64>) {
    let mut busiest = 0.0_f64;
    let mut each = HashMap::new();
    for (name, in_use, max) in pools {
        let max = max.max(1) as f64;
        let in_use = in_use as f64;
        busiest = busiest.max((in_use + 1.0) / (max + 1.0));
        each.insert(name.to_owned(), in_use / max);
    }
    (busiest, each)
}

/// `(when, started, failed)` samples over the last [`RATE_WINDOW`].
struct Rates(VecDeque<(Instant, u64, u64)>);

impl Rates {
    /// Add a sample, and return the calls started and failed per second
    /// since the oldest one in the window.
    fn sample(&mut self, now: Instant, (started, failed): (u64, u64)) -> (f64, f64) {
        self.0.push_back((now, started, failed));
        while self
            .0
            .get(1)
            .is_some_and(|&(t, ..)| now.duration_since(t) >= RATE_WINDOW)
        {
            self.0.pop_front();
        }
        let &(then, started_then, failed_then) = self.0.front().unwrap_or(&(now, started, failed));
        let secs = now.duration_since(then).as_secs_f64();
        if secs == 0.0 {
            return (0.0, 0.0);
        }
        (
            started.saturating_sub(started_then) as f64 / secs,
            failed.saturating_sub(failed_then) as f64 / secs,
        )
    }
}

/// A report's rate fields for `rps` calls per second that asked for a
/// sandbox, `eps` of which got none.
fn rated((rps, eps): (f64, f64)) -> OrcaLoadReport {
    OrcaLoadReport {
        rps_fractional: 1.0,
        eps: if rps > 0.0 { eps / rps } else { 0.0 },
        named_metrics: HashMap::from([("rps".to_owned(), rps), ("eps".to_owned(), eps)]),
        ..OrcaLoadReport::default()
    }
}

/// The interval to report at for a requested one: at least
/// [`MIN_REPORT_INTERVAL`], which an unset or negative one also gets.
fn report_interval(requested: Option<prost_types::Duration>) -> Duration {
    requested
        .and_then(|d| Duration::try_from(d).ok())
        .unwrap_or_default()
        .max(MIN_REPORT_INTERVAL)
}

#[tonic::async_trait]
impl OpenRcaService for OrcaService {
    type StreamCoreMetricsStream =
        Pin<Box<dyn Stream<Item = Result<OrcaLoadReport, Status>> + Send + 'static>>;

    async fn stream_core_metrics(
        &self,
        request: Request<OrcaLoadReportRequest>,
    ) -> Result<Response<Self::StreamCoreMetricsStream>, Status> {
        let mut ticks =
            tokio::time::interval(report_interval(request.into_inner().report_interval));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let state = (
            ticks,
            Rates(VecDeque::new()),
            self.clone(),
            self.stream_end(),
            Open::new(),
        );
        let stream = futures::stream::unfold(Some(state), |state| async move {
            let (mut ticks, mut rates, service, mut end, open) = state?;
            tokio::select! {
                now = ticks.tick() => {
                    let mut report = rated(rates.sample(now, service.counters.get()));
                    service.utilization(&mut report);
                    record(&report);
                    Some((Ok(report), Some((ticks, rates, service, end, open))))
                }
                () = &mut end => Some((
                    Err(Status::unavailable("load report stream ended; open a new one")),
                    None,
                )),
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn reports_set_the_gauges() {
        let recorder = crate::metrics::builder(false).unwrap().build_recorder();
        let handle = recorder.handle();
        let mut report = rated((2.0, 1.0));
        report.application_utilization = 0.75;
        report.utilization = HashMap::from([("python".to_owned(), 0.5)]);
        metrics::with_local_recorder(&recorder, || record(&report));
        let rendered = handle.render();
        for series in [
            "eryx_orca_application_utilization 0.75",
            "eryx_orca_rps 1",
            "eryx_orca_eps 0.5",
            r#"eryx_orca_utilization{name="python"} 0.5"#,
        ] {
            assert!(
                rendered.contains(series),
                "missing {series} in:\n{rendered}"
            );
        }
    }

    #[test]
    fn busiest_pool_sets_application_utilization() {
        let (app, each) = utilization([("python", 0, 2), ("shell", 2, 2), ("env:data", 1, 4)]);
        assert_eq!(app, 1.0, "a full pool means a new call waits");
        assert_eq!(each["python"], 0.0);
        assert_eq!(each["shell"], 1.0);
        assert_eq!(each["env:data"], 0.25);

        let (app, _) = utilization([("python", 1, 2), ("shell", 0, 2)]);
        assert_eq!(app, 2.0 / 3.0);
    }

    #[test]
    fn idle_server_reports_above_zero() {
        let (app, each) = utilization([("python", 0, 2)]);
        assert_eq!(app, 1.0 / 3.0);
        assert_eq!(each["python"], 0.0);
        // No pools at all (none created yet) reports nothing.
        assert_eq!(utilization([]).0, 0.0);
    }

    #[test]
    fn memory_counts_the_next_execution() {
        assert_eq!(memory_utilization(0, 100, 1000), (0.1, 0.0));
        assert_eq!(memory_utilization(900, 100, 1000), (1.0, 0.9));
        // Over the limit can't happen, but mustn't break the map's bound.
        let (app, used) = memory_utilization(1200, 100, 1000);
        assert!(app > 1.0);
        assert_eq!(used, 1.0);
    }

    #[test]
    fn interval_has_a_floor() {
        let d = |seconds, nanos| Some(prost_types::Duration { seconds, nanos });
        assert_eq!(report_interval(None), MIN_REPORT_INTERVAL);
        assert_eq!(report_interval(d(0, 10_000_000)), MIN_REPORT_INTERVAL);
        assert_eq!(report_interval(d(-5, 0)), MIN_REPORT_INTERVAL);
        assert_eq!(report_interval(d(2, 0)), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn streams_end_unavailable_at_shutdown() {
        let (stop, stopped) = tokio::sync::watch::channel(());
        let service = OrcaService {
            pools: Arc::new([]),
            counters: Arc::default(),
            max_stream_age: None,
            shutdown: None,
        }
        .with_shutdown(stopped);
        let mut reports = service
            .stream_core_metrics(Request::new(OrcaLoadReportRequest::default()))
            .await
            .unwrap()
            .into_inner();
        use futures::StreamExt;
        assert!(reports.next().await.unwrap().is_ok());
        drop(stop);
        let ended = reports.next().await.unwrap().unwrap_err();
        assert_eq!(ended.code(), tonic::Code::Unavailable);
        assert!(reports.next().await.is_none());
    }

    #[test]
    fn weight_depends_only_on_utilization() {
        let report = rated((4.0, 1.0));
        assert_eq!(report.rps_fractional, 1.0);
        assert_eq!(report.eps, 0.25, "the error ratio");
        assert_eq!(report.named_metrics["rps"], 4.0);
        assert_eq!(report.named_metrics["eps"], 1.0);
        // No calls in the window: still a usable report, with no errors.
        let quiet = rated((0.0, 0.0));
        assert_eq!((quiet.rps_fractional, quiet.eps), (1.0, 0.0));
    }

    #[test]
    fn rates_cover_the_window() {
        let t0 = Instant::now();
        let mut rates = Rates(VecDeque::new());
        assert_eq!(rates.sample(t0, (0, 0)), (0.0, 0.0));
        assert_eq!(
            rates.sample(t0 + Duration::from_secs(10), (20, 5)),
            (2.0, 0.5)
        );
        // 40s in, the 0s sample has left the window; the 10s one remains.
        let (rps, eps) = rates.sample(t0 + Duration::from_secs(40), (20, 5));
        assert_eq!((rps, eps), (0.0, 0.0));
        assert_eq!(rates.0.len(), 2);
    }
}
