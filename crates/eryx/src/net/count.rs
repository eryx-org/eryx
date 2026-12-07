//! Network counters: connections made, connections that failed, requests
//! the policy refused and the child proxy's requests, each labelled from a
//! closed set (never a host, an address or a message).
//!
//! Recorded through the [`metrics`] facade, so they cost nothing without a
//! recorder. The bytes the guest and its children sent and received are the
//! execution's [`NetTraffic`](super::NetTraffic), for the caller to record.

use super::{TcpError, TlsError};

/// Connections dialled, by `transport` (`tcp`, or `tls` for a handshake
/// that completed on one). Through an egress proxy, each `tcp` one is to
/// the proxy, and the code's TLS upgrades aren't handshakes, so aren't
/// counted.
const CONNECTIONS_TOTAL: &str = "eryx_net_connections_total";
/// Dials and handshakes that failed, by `reason`.
const CONNECT_FAILURES_TOTAL: &str = "eryx_net_connect_failures_total";
/// Connections and requests the policy refused, by `reason`.
const DENIED_TOTAL: &str = "eryx_net_denied_total";
/// The child proxy's connections, by `result`.
const PROXY_REQUESTS_TOTAL: &str = "eryx_net_proxy_requests_total";

const TRANSPORTS: [&str; 2] = ["tcp", "tls"];
const CONNECT_FAILURES: [&str; 6] = [
    "refused",
    "reset",
    "timed_out",
    "host_not_found",
    "io",
    "tls_handshake",
];
/// The child proxy's `result`s: `ok`, the error it answered with, or
/// `abandoned` for a child that hung up while it waited for a slot.
pub(super) const PROXY_RESULTS: [&str; 8] = [
    "ok",
    "bad_request",
    "refused",
    "auth_required",
    "busy",
    "upstream_error",
    "io_error",
    "abandoned",
];

/// Why the policy refused a connection or a request: the `reason` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Denial {
    /// The host matches `blocked_hosts`.
    HostBlocked,
    /// The host (and port) isn't in `allowed_hosts`.
    HostNotAllowed,
    /// The host resolves only to blocked networks.
    BlockedNetwork,
    /// A TLS server name other than the host connected to.
    TlsNameMismatch,
    /// Not HTTP/1.1 where only HTTP/1.1 may be sent (HTTP rules, secrets,
    /// the proxy), or HTTP/2.
    NotHttp,
    /// An HTTP request that can't be checked: malformed, ambiguous or over
    /// the header limit.
    MalformedHttp,
    /// A request naming another host than the connection's.
    HostMismatch,
    /// No HTTP rule allows the request.
    HttpRuleDenied,
    /// A secret's placeholder where that secret isn't allowed.
    SecretDenied,
    /// A `CONNECT` or `Upgrade` where they can't be checked, would carry a
    /// credential or would go through an egress proxy, or a TLS upgrade
    /// through one after a request.
    UpgradeRefused,
    /// A `TRACE` through an egress proxy, which may answer it with the
    /// request as it got it, `Proxy-Authorization` included.
    TraceRefused,
    /// The child proxy refused a `CONNECT` tunnel: its host has HTTP rules
    /// or a credential, or the network goes through an egress proxy.
    TunnelRefused,
    /// A credential that's only sent over TLS, on plain HTTP.
    CredentialNeedsTls,
    /// The connection limit.
    ConnectionLimit,
    /// The byte limit.
    ByteLimit,
}

impl Denial {
    const ALL: [Denial; 15] = [
        Denial::HostBlocked,
        Denial::HostNotAllowed,
        Denial::BlockedNetwork,
        Denial::TlsNameMismatch,
        Denial::NotHttp,
        Denial::MalformedHttp,
        Denial::HostMismatch,
        Denial::HttpRuleDenied,
        Denial::SecretDenied,
        Denial::UpgradeRefused,
        Denial::TraceRefused,
        Denial::TunnelRefused,
        Denial::CredentialNeedsTls,
        Denial::ConnectionLimit,
        Denial::ByteLimit,
    ];

    fn label(self) -> &'static str {
        match self {
            Denial::HostBlocked => "host_blocked",
            Denial::HostNotAllowed => "host_not_allowed",
            Denial::BlockedNetwork => "blocked_network",
            Denial::TlsNameMismatch => "tls_name_mismatch",
            Denial::NotHttp => "not_http",
            Denial::MalformedHttp => "malformed_http",
            Denial::HostMismatch => "host_mismatch",
            Denial::HttpRuleDenied => "http_rule_denied",
            Denial::SecretDenied => "secret_denied",
            Denial::UpgradeRefused => "upgrade_refused",
            Denial::TraceRefused => "trace_refused",
            Denial::TunnelRefused => "tunnel_refused",
            Denial::CredentialNeedsTls => "credential_needs_tls",
            Denial::ConnectionLimit => "connection_limit",
            Denial::ByteLimit => "byte_limit",
        }
    }
}

/// Count a refusal for `reason`.
pub(crate) fn deny(reason: Denial) {
    metrics::counter!(DENIED_TOTAL, "reason" => reason.label()).increment(1);
}

/// The guest's error for a refusal for `reason`, counted.
pub(crate) fn refuse(reason: Denial, message: String) -> TcpError {
    deny(reason);
    TcpError::NotPermitted(message)
}

/// Count a dial's end. A refusal was counted where it was made.
pub(super) fn dialled<T>(result: &Result<T, TcpError>) {
    match result {
        Ok(_) => metrics::counter!(CONNECTIONS_TOTAL, "transport" => "tcp").increment(1),
        Err(e) => connect_failed(e),
    }
}

/// Count a TLS handshake's end.
pub(super) fn handshaken<T>(result: &Result<T, TlsError>) {
    match result {
        Ok(_) => metrics::counter!(CONNECTIONS_TOTAL, "transport" => "tls").increment(1),
        Err(TlsError::Tcp(e)) => connect_failed(e),
        Err(TlsError::HandshakeFailed(_) | TlsError::CertificateError(_)) => {
            metrics::counter!(CONNECT_FAILURES_TOTAL, "reason" => "tls_handshake").increment(1);
        }
        Err(TlsError::InvalidHandle) => {}
    }
}

fn connect_failed(e: &TcpError) {
    let reason = match e {
        TcpError::NotPermitted(_) | TcpError::InvalidHandle => return,
        TcpError::ConnectionRefused => "refused",
        TcpError::ConnectionReset => "reset",
        TcpError::TimedOut => "timed_out",
        TcpError::HostNotFound => "host_not_found",
        TcpError::IoError(_) => "io",
    };
    metrics::counter!(CONNECT_FAILURES_TOTAL, "reason" => reason).increment(1);
}

/// Count one of the child proxy's connections by its `result`, one of
/// [`PROXY_RESULTS`].
pub(super) fn proxied(result: &'static str) {
    debug_assert!(
        PROXY_RESULTS.contains(&result),
        "unregistered result {result}"
    );
    metrics::counter!(PROXY_REQUESTS_TOTAL, "result" => result).increment(1);
}

/// Register the network counters at zero for every label value, so a
/// dashboard can tell zero from absent and `increase()` sees the first of
/// each.
pub fn register_net_metrics() {
    for transport in TRANSPORTS {
        metrics::counter!(CONNECTIONS_TOTAL, "transport" => transport).increment(0);
    }
    for reason in CONNECT_FAILURES {
        metrics::counter!(CONNECT_FAILURES_TOTAL, "reason" => reason).increment(0);
    }
    for reason in Denial::ALL {
        metrics::counter!(DENIED_TOTAL, "reason" => reason.label()).increment(0);
    }
    for result in PROXY_RESULTS {
        metrics::counter!(PROXY_REQUESTS_TOTAL, "result" => result).increment(0);
    }
}
