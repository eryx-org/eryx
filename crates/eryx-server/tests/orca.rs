//! ORCA load reports: `application_utilization` follows the pool as it fills
//! and empties.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use eryx::{PoolConfig, Sandbox, SandboxPool};
use eryx_server::orca::proto::xds::data::orca::v3::OrcaLoadReport;
use eryx_server::orca::proto::xds::service::orca::v3::OrcaLoadReportRequest;
use eryx_server::orca::proto::xds::service::orca::v3::open_rca_service_client::OpenRcaServiceClient;
use eryx_server::proto::eryx::v1::eryx_client::EryxClient;
use eryx_server::proto::eryx::v1::{
    CallbackDeclaration, CallbackResponse, ClientMessage, ExecuteRequest, callback_response,
    client_message, server_message,
};
use eryx_server::service::EryxService;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::Streaming;
use tonic::transport::{Channel, Server};

/// Read reports until one satisfies `done`, failing after 20 of them.
async fn report_until(
    reports: &mut Streaming<OrcaLoadReport>,
    done: impl Fn(&OrcaLoadReport) -> bool,
) -> OrcaLoadReport {
    for _ in 0..20 {
        let report = reports.message().await.unwrap().unwrap();
        if done(&report) {
            return report;
        }
    }
    panic!("no matching report");
}

#[tokio::test]
async fn utilization_follows_the_pool() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = PoolConfig::default().with_max_size(1).with_min_idle(1);
    let pool = Arc::new(SandboxPool::new(Sandbox::embedded(), config).await.unwrap());
    let service = EryxService::new(pool);
    let orca = service.orca().into_server();
    tokio::spawn(
        Server::builder()
            .add_service(orca)
            .add_service(service.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let channel = Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();

    let mut reports = OpenRcaServiceClient::new(channel.clone())
        .stream_core_metrics(OrcaLoadReportRequest {
            report_interval: Some(prost_types::Duration {
                seconds: 0,
                nanos: 1_000,
            }),
            request_cost_names: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    let idle = reports.message().await.unwrap().unwrap();
    assert_eq!(idle.utilization["python"], 0.0);
    assert_eq!(idle.application_utilization, 0.5, "(0 + 1) / (1 + 1)");

    // Hold the only sandbox in a callback the client hasn't answered.
    let (tx, rx) = mpsc::channel(4);
    tx.send(ClientMessage {
        message: Some(client_message::Message::ExecuteRequest(Box::new(
            ExecuteRequest {
                code: "await wait()".into(),
                callbacks: vec![CallbackDeclaration {
                    name: "wait".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ))),
    })
    .await
    .unwrap();
    let mut execution = EryxClient::new(channel)
        .execute(ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    let request_id = loop {
        if let Some(server_message::Message::CallbackRequest(req)) =
            execution.message().await.unwrap().unwrap().message
        {
            break req.request_id;
        }
    };

    let full = report_until(&mut reports, |r| r.application_utilization == 1.0).await;
    assert_eq!(full.utilization["python"], 1.0);
    assert_eq!(full.rps_fractional, 1.0);
    assert!(full.named_metrics["rps"] > 0.0, "the call was counted");
    assert_eq!(full.eps, 0.0);

    tx.send(ClientMessage {
        message: Some(client_message::Message::CallbackResponse(
            CallbackResponse {
                request_id,
                outcome: 0,
                result: Some(callback_response::Result::JsonResult("null".into())),
            },
        )),
    })
    .await
    .unwrap();
    while execution.message().await.unwrap().is_some() {}

    let released = report_until(&mut reports, |r| r.application_utilization < 1.0).await;
    assert_eq!(released.utilization["python"], 0.0);
    assert_eq!(released.application_utilization, 0.5);
}
