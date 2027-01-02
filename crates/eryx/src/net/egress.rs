//! Egress through an HTTP proxy ([`NetConfig::with_egress_proxy`]): every
//! request the host frames goes to the proxy, in absolute-form, instead of
//! to the host the code named, and the proxy decides what it may reach.
//!
//! The code's TLS ends on the host as it always does (`eryx:net`'s TLS is
//! the host's, and the child proxy terminates its children's), so the host
//! has every request in the clear and knows where it was going: what
//! changes is only what it connects to. Each of the code's connections gets
//! one connection to the proxy, and each request on it is rewritten to name
//! its scheme, host and port and to carry the proxy's `Proxy-Authorization`.
//!
//! [`NetConfig::with_egress_proxy`]: super::NetConfig::with_egress_proxy

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::count::{Denial, refuse};
use super::policy::Wire;
use super::{
    TcpError, absolute_form, normalize_host, plain_authority, raw_path_and_query, request_line,
};

/// An HTTP proxy every connection's requests go to instead of their hosts,
/// which decides what they may reach: see
/// [`NetConfig::with_egress_proxy`](super::NetConfig::with_egress_proxy).
///
/// It's reached over plain TCP (`http://`) or TLS (`https://`), verified
/// against the system roots and any given with
/// [`with_root_cert`](Self::with_root_cert), and is sent HTTP/1.1 only.
///
/// ```
/// use eryx::{EgressProxy, NetConfig};
///
/// let proxy = EgressProxy::new("https://egress.internal:8443")?
///     .with_authorization("Bearer <token>");
/// let config = NetConfig::default().with_egress_proxy(proxy);
/// assert!(config.validate().is_ok());
/// # Ok::<(), String>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct EgressProxy {
    /// Whether it's reached over TLS.
    tls: bool,
    /// Its host, without IPv6 brackets.
    host: String,
    port: u16,
    /// The `Proxy-Authorization` value every request carries, if any.
    authorization: Option<String>,
    /// Certificates (DER) its TLS certificate may chain to, besides the
    /// system roots.
    root_certs: Vec<Vec<u8>>,
}

impl EgressProxy {
    /// The proxy at `url`: `http://host[:port]` or `https://host[:port]`
    /// (port 80 or 443 by default), with nothing after the authority but an
    /// optional `/`.
    ///
    /// # Errors
    ///
    /// Describes a URL of another shape, without repeating it, since one
    /// may hold a password: credentials in it (`user:password@`, as an
    /// `HTTP_PROXY` URL may have) are refused, for the `Proxy-Authorization`
    /// to carry instead (see [`with_authorization`](Self::with_authorization)).
    pub fn new(url: &str) -> Result<Self, String> {
        let invalid =
            || "egress proxy URL isn't http://host[:port] or https://host[:port]".to_owned();
        let (tls, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(invalid());
        };
        if rest
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|a| a.contains('@'))
        {
            return Err(
                "egress proxy URL can't hold credentials (user:password@): send them as its \
                 Proxy-Authorization instead"
                    .into(),
            );
        }
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let authority = rest
            .parse::<http::uri::Authority>()
            .ok()
            .filter(|a| a.as_str() == rest && plain_authority(a))
            .ok_or_else(invalid)?;
        let host = authority.host();
        let host = host.strip_circumfix('[', ']').unwrap_or(host).to_owned();
        let port = authority.port_u16().unwrap_or(if tls { 443 } else { 80 });
        Ok(Self {
            tls,
            host,
            port,
            authorization: None,
            root_certs: Vec::new(),
        })
    }

    /// Send `value` as every request's `Proxy-Authorization` (e.g. `Bearer
    /// <token>`). The code never sees it, and any `Proxy-Authorization` it
    /// sends is dropped. It's a credential: [`Debug`] never shows it.
    ///
    /// Responses reach the code as the proxy sends them, so the proxy has
    /// to keep it to itself: it's the proxy's to consume, not to pass on
    /// (RFC 9110 section 11.7.2). A `TRACE`, which the proxy may answer with
    /// the request as it got it, is refused.
    #[must_use]
    pub fn with_authorization(mut self, value: impl Into<String>) -> Self {
        self.authorization = Some(value.into());
        self
    }

    /// Trust `cert_der` (a DER certificate) for the proxy's TLS, besides the
    /// system roots. Only an `https://` proxy has TLS to verify: an
    /// `http://` one with a root certificate fails validation, rather than
    /// leave whoever gave it thinking the connection is verified.
    #[must_use]
    pub fn with_root_cert(mut self, cert_der: impl Into<Vec<u8>>) -> Self {
        self.root_certs.push(cert_der.into());
        self
    }

    /// Trust every certificate in `pem` for the proxy's TLS, besides the
    /// system roots.
    ///
    /// # Errors
    ///
    /// Fails if the proxy is an `http://` one, with no TLS to verify, or if
    /// `pem` holds no certificate, or one that doesn't parse.
    pub fn with_root_certs_pem(mut self, pem: &[u8]) -> Result<Self, String> {
        if !self.tls {
            return Err(PLAIN_WITH_ROOTS.into());
        }
        let before = self.root_certs.len();
        for cert in CertificateDer::pem_slice_iter(pem) {
            let cert = cert.map_err(|e| format!("egress proxy CA certificate: {e}"))?;
            self.root_certs.push(cert.as_ref().to_vec());
        }
        if self.root_certs.len() == before {
            return Err("egress proxy CA: no PEM certificate found".into());
        }
        Ok(self)
    }

    /// Its URL, `http://host:port` or `https://host:port`.
    #[must_use]
    pub fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        match self.host.parse::<Ipv6Addr>() {
            Ok(_) => format!("{scheme}://[{}]:{}", self.host, self.port),
            Err(_) => format!("{scheme}://{}:{}", self.host, self.port),
        }
    }

    /// Whether its requests carry a `Proxy-Authorization`.
    #[must_use]
    pub fn has_authorization(&self) -> bool {
        self.authorization.is_some()
    }

    /// Fail if the authorization can't be a header value: empty, or with a
    /// control character (a CR or LF would end the header, letting it add
    /// others); or if an `http://` proxy has root certificates, which it
    /// would never use.
    pub(super) fn validate(&self) -> Result<(), String> {
        if !self.tls && !self.root_certs.is_empty() {
            return Err(PLAIN_WITH_ROOTS.into());
        }
        if let Some(value) = &self.authorization
            && (value.trim().is_empty() || value.chars().any(|c| c.is_control() && c != '\t'))
        {
            return Err(
                "egress proxy authorization must be a non-empty header value, \
                 without control characters"
                    .into(),
            );
        }
        Ok(())
    }
}

/// What root certificates for an `http://` proxy are told.
const PLAIN_WITH_ROOTS: &str =
    "root certificates are for an https:// egress proxy: an http:// one has no TLS to verify";

impl std::fmt::Debug for EgressProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the authorization.
        f.debug_struct("EgressProxy")
            .field("url", &self.url())
            .field(
                "authorization",
                &self.authorization.as_ref().map(|_| "[REDACTED]"),
            )
            .field("root_certs", &self.root_certs.len())
            .finish()
    }
}

/// An [`EgressProxy`], ready to dial.
pub(super) struct Egress {
    proxy: EgressProxy,
    /// For an `https://` proxy.
    tls: Option<TlsConnector>,
    /// What each request's `Proxy-Authorization` is.
    authorization: Option<Arc<str>>,
}

impl std::fmt::Debug for Egress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Egress")
            .field("proxy", &self.proxy)
            .finish_non_exhaustive()
    }
}

impl Egress {
    /// # Errors
    ///
    /// Fails if `proxy` is invalid or one of its root certificates doesn't
    /// parse.
    pub(super) fn new(proxy: &EgressProxy) -> Result<Self, String> {
        proxy.validate()?;
        let tls = if proxy.tls {
            let mut roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for der in &proxy.root_certs {
                roots
                    .add(CertificateDer::from(der.clone()))
                    .map_err(|e| format!("egress proxy root certificate: {e}"))?;
            }
            let mut config = ClientConfig::builder_with_provider(super::policy::crypto_provider())
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Some(TlsConnector::from(Arc::new(config)))
        } else {
            None
        };
        Ok(Self {
            proxy: proxy.clone(),
            tls,
            authorization: proxy.authorization.as_deref().map(Arc::from),
        })
    }

    /// A new connection to the proxy, made (and its TLS shaken hands) within
    /// `timeout`.
    pub(super) async fn dial(&self, timeout: Duration) -> Result<Wire, TcpError> {
        let proxy = &self.proxy;
        let unreachable = |e: TcpError| {
            tracing::warn!(proxy = %proxy.url(), error = %e, "egress proxy unreachable");
            e
        };
        let tcp = tokio::time::timeout(
            timeout,
            TcpStream::connect((proxy.host.as_str(), proxy.port)),
        )
        .await
        .map_err(|_| unreachable(TcpError::TimedOut))?
        .map_err(|e| {
            unreachable(match e.kind() {
                std::io::ErrorKind::ConnectionRefused => TcpError::ConnectionRefused,
                std::io::ErrorKind::ConnectionReset => TcpError::ConnectionReset,
                std::io::ErrorKind::TimedOut => TcpError::TimedOut,
                _ => TcpError::IoError(format!("egress proxy: {e}")),
            })
        })?;
        // Request heads are written whole, and their bodies after them.
        let _ = tcp.set_nodelay(true);
        let Some(connector) = &self.tls else {
            return Ok(Wire::Tcp(tcp));
        };
        let name = ServerName::try_from(proxy.host.clone())
            .map_err(|e| TcpError::IoError(format!("egress proxy name: {e}")))?;
        let tls = tokio::time::timeout(timeout, connector.connect(name, tcp))
            .await
            .map_err(|_| unreachable(TcpError::TimedOut))?
            .map_err(|e| unreachable(TcpError::IoError(format!("egress proxy TLS: {e}"))))?;
        Ok(Wire::Tls(Box::new(tls)))
    }

    /// How the requests on a connection to `host` on `port`, made `over_tls`
    /// or not, go to the proxy.
    pub(super) fn forward(&self, host: &str, port: u16, over_tls: bool) -> Forward {
        let (scheme, default_port) = if over_tls {
            ("https", 443)
        } else {
            ("http", 80)
        };
        let authority = destination_authority(host, port, default_port);
        Forward {
            origin: authority.as_ref().map(|a| format!("{scheme}://{a}")),
            authority,
            authorization: self.authorization.clone(),
        }
    }
}

/// How the requests on one connection go to the egress proxy: see
/// [`Forward::absolute_form`].
#[derive(Clone)]
pub(super) struct Forward {
    /// `scheme://host[:port]` of the connection's destination, if its host
    /// can be put in a URL (connecting checked it can).
    origin: Option<String>,
    /// Its `host[:port]`, every request's `Host`.
    authority: Option<String>,
    authorization: Option<Arc<str>>,
}

impl std::fmt::Debug for Forward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the authorization.
        f.debug_struct("Forward")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl Forward {
    /// A request's header block (which the framer has checked: a valid
    /// request line, headers that frame it unambiguously and name only the
    /// connection's host) as the proxy gets it: its target in absolute-form
    /// on the connection's origin (RFC 9112 section 3.2.2), so the scheme,
    /// host and port are the connection's whatever the request said; the
    /// connection's `Host` in place of any it had, since that section has a
    /// request's `Host` be its target's authority, and the code's could
    /// spell the host another way or name another port; without the headers
    /// addressed to a proxy (`Proxy-Authorization`, `Proxy-Connection`); and
    /// with the proxy's `Proxy-Authorization`.
    ///
    /// # Errors
    ///
    /// Refuses a target that isn't a path or an absolute URL (`OPTIONS *`),
    /// which absolute-form can't carry, and a `TRACE`, which the proxy may
    /// answer with the request as it got it, its `Proxy-Authorization`
    /// included (RFC 9110 section 9.3.8).
    pub(super) fn absolute_form(&self, headers: &[u8]) -> Result<Vec<u8>, TcpError> {
        let text = String::from_utf8_lossy(headers);
        let (Some(origin), Some(authority)) = (&self.origin, &self.authority) else {
            return Err(refuse(
                Denial::HostMismatch,
                "the connection's host can't be named in a URL".into(),
            ));
        };
        let malformed = || refuse(Denial::MalformedHttp, "malformed HTTP request line".into());
        let (method, target) = request_line(&text).ok_or_else(malformed)?;
        // Methods are case-sensitive, but a lenient proxy may take `trace`.
        if method.eq_ignore_ascii_case("TRACE") {
            return Err(refuse(
                Denial::TraceRefused,
                "TRACE requests can't be sent through the egress proxy, which may echo them back \
                 with its Proxy-Authorization"
                    .into(),
            ));
        }
        let version = text
            .lines()
            .next()
            .and_then(|line| line.rsplit(' ').next())
            .ok_or_else(malformed)?;
        let path = match absolute_form(target) {
            // As written: the parse escapes some characters (see
            // parse_target), and the server gets the target the rules checked.
            Some(uri) => match raw_path_and_query(target, &uri).ok_or_else(malformed)? {
                "" => "/".to_owned(),
                query if query.starts_with('?') => format!("/{query}"),
                path => path.to_owned(),
            },
            None if target.starts_with('/') => target.to_owned(),
            None => {
                return Err(refuse(
                    Denial::MalformedHttp,
                    format!("{method} {target} can't be sent through the egress proxy"),
                ));
            }
        };
        let mut out = String::with_capacity(text.len() + origin.len() + 64);
        out.push_str(&format!(
            "{method} {origin}{path} {version}\r\nHost: {authority}\r\n"
        ));
        for line in text.lines().skip(1).filter(|line| !line.is_empty()) {
            let name = line.split(':').next().unwrap_or_default().trim();
            if ["host", "proxy-authorization", "proxy-connection"]
                .iter()
                .any(|own| name.eq_ignore_ascii_case(own))
            {
                continue;
            }
            out.push_str(line);
            out.push_str("\r\n");
        }
        if let Some(authorization) = &self.authorization {
            out.push_str("Proxy-Authorization: ");
            out.push_str(authorization);
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        Ok(out.into_bytes())
    }
}

/// `host` on `port` as the authority of a URL whose scheme's default port is
/// `default_port`, if it's a host name or an address: lowercase, without a
/// trailing dot, an address in its canonical form (an IPv6 one in
/// brackets), and `:port` unless it's the default. The proxy matches what it
/// may reach against this, so it's spelled one way.
pub(super) fn destination_authority(host: &str, port: u16, default_port: u16) -> Option<String> {
    let host = normalize_host(host);
    let host = if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else if host.parse::<Ipv4Addr>().is_ok() || is_dns_name(&host) {
        host
    } else {
        return None;
    };
    let authority = if port == default_port {
        host
    } else {
        format!("{host}:{port}")
    };
    // What a `Host` header has to be too (see `request_body`).
    authority
        .parse::<http::uri::Authority>()
        .ok()
        .filter(|a| a.as_str() == authority && plain_authority(a))
        .map(|_| authority)
}

/// Whether `host` is a DNS name: dot-separated labels of letters, digits,
/// `-` and `_`, of at most 63 bytes each and 253 in all.
fn is_dns_name(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn proxy_urls_are_an_origin_only() {
        let proxy = EgressProxy::new("https://egress.internal:8443").unwrap();
        assert_eq!(proxy.url(), "https://egress.internal:8443");
        assert_eq!(
            EgressProxy::new("http://127.0.0.1/").unwrap().url(),
            "http://127.0.0.1:80"
        );
        assert_eq!(
            EgressProxy::new("https://[::1]").unwrap().url(),
            "https://[::1]:443"
        );
        for url in [
            "egress.internal:8443",
            "socks5://egress.internal",
            "https://",
            "https://user:pw@egress.internal",
            "https://egress.internal/path",
            "https://egress.internal?q",
            "https://egress.internal:99999",
            "HTTPS://egress.internal",
        ] {
            assert!(EgressProxy::new(url).is_err(), "{url}");
        }
        // Never echoed: a URL of HTTP_PROXY's shape may hold a password.
        for url in [
            "https://user:hunter2@egress.internal:8443",
            "http://hunter2@egress.internal",
            "socks5://user:hunter2@egress.internal",
            "https://egress.internal/?token=hunter2",
        ] {
            let err = EgressProxy::new(url).unwrap_err();
            assert!(!err.contains("hunter2"), "{err}");
        }
        let err = EgressProxy::new("https://user:hunter2@egress.internal").unwrap_err();
        assert!(err.contains("Proxy-Authorization"), "{err}");
    }

    #[test]
    fn authorization_is_a_header_value_never_shown() {
        let proxy = EgressProxy::new("http://127.0.0.1:3128")
            .unwrap()
            .with_authorization("Bearer secret-token");
        assert!(proxy.validate().is_ok());
        assert!(proxy.has_authorization());
        let debug = format!("{proxy:?}");
        assert!(
            !debug.contains("secret-token") && debug.contains("[REDACTED]"),
            "{debug}"
        );
        let egress = Egress::new(&proxy).unwrap();
        let forward = egress.forward("api.test", 443, true);
        assert!(!format!("{egress:?}{forward:?}").contains("secret-token"));

        for value in ["", " ", "Bearer a\r\nX-Evil: 1", "Bearer a\nb", "a\0b"] {
            let proxy = EgressProxy::new("http://127.0.0.1:3128")
                .unwrap()
                .with_authorization(value);
            assert!(proxy.validate().is_err(), "{value:?}");
            assert!(Egress::new(&proxy).is_err(), "{value:?}");
        }
    }

    #[test]
    fn pem_roots_must_hold_a_certificate() {
        let cert = rcgen::generate_simple_self_signed(vec!["egress.internal".into()]).unwrap();
        let proxy = EgressProxy::new("https://egress.internal")
            .unwrap()
            .with_root_certs_pem(cert.cert.pem().as_bytes())
            .unwrap();
        assert_eq!(proxy.root_certs, vec![cert.cert.der().to_vec()]);
        assert!(Egress::new(&proxy).is_ok());
        assert!(
            EgressProxy::new("https://egress.internal")
                .unwrap()
                .with_root_certs_pem(b"not a certificate")
                .is_err()
        );

        // An http:// proxy has no TLS for them to verify, so they're refused
        // rather than ignored.
        let plain = || EgressProxy::new("http://egress.internal:3128").unwrap();
        let err = plain()
            .with_root_certs_pem(cert.cert.pem().as_bytes())
            .unwrap_err();
        assert!(err.contains("https://"), "{err}");
        let plain = plain().with_root_cert(cert.cert.der().to_vec());
        assert!(plain.validate().is_err());
        assert!(Egress::new(&plain).is_err());
    }

    #[test]
    fn destinations_are_spelled_one_way() {
        let cases = [
            ("api.test", 443, 443, Some("api.test")),
            ("API.Test.", 443, 443, Some("api.test")),
            ("api.test", 8443, 443, Some("api.test:8443")),
            ("api.test", 443, 80, Some("api.test:443")),
            ("203.0.113.10", 80, 80, Some("203.0.113.10")),
            ("::1", 443, 443, Some("[::1]")),
            ("[::1]", 8080, 443, Some("[::1]:8080")),
            ("::ffff:203.0.113.10", 443, 443, Some("203.0.113.10")),
            ("my_host.internal", 443, 443, Some("my_host.internal")),
            ("", 443, 443, None),
            ("api.test/ HTTP/1.1\r\nX: y", 443, 443, None),
            ("api..test", 443, 443, None),
            ("user@api.test", 443, 443, None),
            ("api.test:443", 443, 443, None),
            ("api test", 443, 443, None),
        ];
        for (host, port, default, expected) in cases {
            assert_eq!(
                destination_authority(host, port, default).as_deref(),
                expected,
                "{host:?} {port}"
            );
        }
    }

    fn forward(authorization: Option<&str>, over_tls: bool, port: u16) -> Forward {
        let mut proxy = EgressProxy::new("http://127.0.0.1:3128").unwrap();
        if let Some(authorization) = authorization {
            proxy = proxy.with_authorization(authorization);
        }
        Egress::new(&proxy)
            .unwrap()
            .forward("api.test", port, over_tls)
    }

    fn rewrite(forward: &Forward, head: &str) -> Result<String, TcpError> {
        forward
            .absolute_form(head.as_bytes())
            .map(|out| String::from_utf8(out).unwrap())
    }

    #[test]
    fn requests_go_in_absolute_form_with_the_proxys_authorization() {
        let https = forward(Some("Bearer t0k3n"), true, 443);
        assert_eq!(
            rewrite(
                &https,
                "GET /a/b?c=d HTTP/1.1\r\nHost: api.test\r\nAuthorization: Bearer fake\r\n\r\n"
            )
            .unwrap(),
            "GET https://api.test/a/b?c=d HTTP/1.1\r\nHost: api.test\r\n\
             Authorization: Bearer fake\r\nProxy-Authorization: Bearer t0k3n\r\n\r\n"
        );
        // The code's own proxy headers are dropped, whatever their case.
        assert_eq!(
            rewrite(
                &https,
                "POST /x HTTP/1.1\r\nproxy-authorization: Bearer guest\r\n\
                 Proxy-Connection: keep-alive\r\nHost: api.test\r\nContent-Length: 2\r\n\r\n"
            )
            .unwrap(),
            "POST https://api.test/x HTTP/1.1\r\nHost: api.test\r\nContent-Length: 2\r\n\
             Proxy-Authorization: Bearer t0k3n\r\n\r\n"
        );
        // A request without a Host gets the connection's.
        assert_eq!(
            rewrite(&https, "GET / HTTP/1.0\r\n\r\n").unwrap(),
            "GET https://api.test/ HTTP/1.0\r\nHost: api.test\r\n\
             Proxy-Authorization: Bearer t0k3n\r\n\r\n"
        );
        // An absolute-form target keeps only its path: the scheme, host and
        // port are the connection's.
        let http = forward(None, false, 8080);
        assert_eq!(
            rewrite(
                &http,
                "GET https://api.test:9999/p?q HTTP/1.1\r\nHost: api.test:8080\r\n\r\n"
            )
            .unwrap(),
            "GET http://api.test:8080/p?q HTTP/1.1\r\nHost: api.test:8080\r\n\r\n"
        );
        assert_eq!(
            rewrite(
                &http,
                "GET http://api.test:8080 HTTP/1.1\r\nHost: api.test\r\n\r\n"
            )
            .unwrap(),
            "GET http://api.test:8080/ HTTP/1.1\r\nHost: api.test:8080\r\n\r\n"
        );
        // The code's `Host` never goes on, however it spells the host or
        // whichever port it names: it's the target's authority, as RFC 9112
        // section 3.2.2 has it.
        for host in ["API.TEST.", "api.test:22", "api.test:443"] {
            assert_eq!(
                rewrite(
                    &https,
                    &format!("GET /x HTTP/1.1\r\nhost: {host}\r\nAccept: */*\r\n\r\n")
                )
                .unwrap(),
                "GET https://api.test/x HTTP/1.1\r\nHost: api.test\r\nAccept: */*\r\n\
                 Proxy-Authorization: Bearer t0k3n\r\n\r\n",
                "{host}"
            );
        }
        // Characters clients send unescaped go on as written.
        assert_eq!(
            rewrite(
                &https,
                "GET /r/<o>/runs?created=>=2026-12-01 HTTP/1.1\r\nHost: api.test\r\n\r\n"
            )
            .unwrap(),
            "GET https://api.test/r/<o>/runs?created=>=2026-12-01 HTTP/1.1\r\nHost: api.test\r\n\
             Proxy-Authorization: Bearer t0k3n\r\n\r\n"
        );
        assert_eq!(
            rewrite(
                &http,
                "GET http://api.test:8080?q=\"`>` HTTP/1.1\r\nHost: api.test:8080\r\n\r\n"
            )
            .unwrap(),
            "GET http://api.test:8080/?q=\"`>` HTTP/1.1\r\nHost: api.test:8080\r\n\r\n"
        );
        assert!(rewrite(&http, "OPTIONS * HTTP/1.1\r\nHost: api.test\r\n\r\n").is_err());
        assert!(rewrite(&http, "GET relative HTTP/1.1\r\n\r\n").is_err());
    }

    /// The proxy may answer a `TRACE` with the request as it got it (RFC 9110
    /// section 9.3.8), its `Proxy-Authorization` included.
    #[test]
    fn traces_are_refused() {
        let https = forward(Some("Bearer t0k3n"), true, 443);
        for method in ["TRACE", "trace"] {
            let head = format!("{method} / HTTP/1.1\r\nHost: api.test\r\nMax-Forwards: 0\r\n\r\n");
            let err = rewrite(&https, &head).unwrap_err();
            assert!(err.to_string().contains("TRACE"), "{err}");
        }
    }
}
