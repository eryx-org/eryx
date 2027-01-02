//! Egress through an HTTP proxy ([`NetConfig::with_egress_proxy`]): the
//! script's own requests (Python's sockets and HTTP clients) and the
//! shell's commands' (through the child proxy) reach a fake proxy in
//! absolute-form with its `Proxy-Authorization`, and nothing else gets out.
//!
//! The shell's commands are the child_network tests' fixtures (they need
//! `rustup target add wasm32-wasip2 wasm32-wasip3`).
//!
//! ```sh
//! cargo nextest run -p eryx --features embedded,shell --test egress_proxy
//! ```
#![cfg(feature = "embedded")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use eryx::{Credential, EgressProxy, ExecuteOptions, NetConfig, Sandbox};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// What the fake proxy wants in `Proxy-Authorization`.
const TOKEN: &str = "Bearer egress-token-0123456789";

/// Each request head the fake proxy got, as it got it.
type Seen = Arc<Mutex<Vec<String>>>;

/// A fake egress proxy on 127.0.0.1, over TLS if `tls` is given. A request
/// without [`TOKEN`] gets a 407; any other a 200 whose body is the request
/// as the proxy got it, less its `Proxy-Authorization` (which a real proxy
/// doesn't pass on either), and then its body.
async fn fake_proxy(tls: Option<rustls::ServerConfig>) -> (u16, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Seen::default();
    let recorded = Arc::clone(&seen);
    let acceptor = tls.map(|config| TlsAcceptor::from(Arc::new(config)));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                match acceptor {
                    Some(acceptor) => {
                        if let Ok(stream) = acceptor.accept(stream).await {
                            serve(stream, recorded).await;
                        }
                    }
                    None => serve(stream, recorded).await,
                }
            });
        }
    });
    (port, seen)
}

/// Answer the requests on one connection, as [`fake_proxy`] describes.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, seen: Seen) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let end = loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end);
        let length = header(&head, "content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < length {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let body: Vec<u8> = buf.drain(..length).collect();
        seen.lock().unwrap().push(head.clone());
        let response = if header(&head, "proxy-authorization") == Some(TOKEN) {
            let echoed: String = head
                .lines()
                .filter(|line| {
                    !line
                        .to_ascii_lowercase()
                        .starts_with("proxy-authorization:")
                })
                .map(|line| format!("{line}\n"))
                .collect();
            let body = format!("{echoed}body={}", String::from_utf8_lossy(&body));
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        } else {
            "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Bearer\r\n\
             Content-Length: 0\r\n\r\n"
                .to_string()
        };
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        if header(&head, "connection").is_some_and(|v| v.eq_ignore_ascii_case("close")) {
            let _ = stream.shutdown().await;
            return;
        }
    }
}

/// The value of `head`'s first header called `name`, ignoring case.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (n, v) = line.split_once(':')?;
        n.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// A network sending everything through the fake proxy on `port`, with
/// [`TOKEN`].
fn proxied(port: u16) -> NetConfig {
    NetConfig::default().with_egress_proxy(
        EgressProxy::new(&format!("http://127.0.0.1:{port}"))
            .unwrap()
            .with_authorization(TOKEN),
    )
}

/// Run `code`, returning its stdout and stderr whether or not it failed.
async fn run(sandbox: &Sandbox, code: &str) -> String {
    let (stdout, stderr) = match sandbox.execute(code).await {
        Ok(out) => (out.stdout, out.stderr),
        Err(e) => match e.kind() {
            eryx::ErrorKind::ScriptFailed { stdout, stderr, .. } => {
                (stdout.clone(), stderr.clone())
            }
            _ => panic!("{e}"),
        },
    };
    format!(
        "{}{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    )
}

/// A Python `fetch(url)` sending headers of its own, `Proxy-Authorization`
/// included, returning the status and body or the error.
const FETCH: &str = r#"
import urllib.error, urllib.request
def fetch(url, data=None, method=None):
    req = urllib.request.Request(url, data=data, method=method, headers={
        "Authorization": "Bearer fake", "Proxy-Authorization": "Bearer guest"})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return f"{r.status} {r.read().decode()}"
    except urllib.error.HTTPError as e:
        return f"{e.code} {e.read().decode()}"
    except Exception as e:
        return f"error: {e!r}"
"#;

/// The script's requests reach the proxy in absolute-form: the scheme its
/// connection had (TLS or not), its host and its port (when it isn't the
/// scheme's), the host as one spelling. Each carries the proxy's
/// `Proxy-Authorization` once, never the script's, and its other headers and
/// body as sent. Nothing is resolved or checked here: a loopback address is
/// the proxy's to refuse.
#[tokio::test]
async fn python_requests_reach_the_proxy_in_absolute_form() {
    let (port, seen) = fake_proxy(None).await;
    let sandbox = Sandbox::embedded()
        .with_network(proxied(port))
        .build()
        .unwrap();
    let out = run(
        &sandbox,
        &format!(
            "{FETCH}
print('tls:', fetch('https://api.example.com/a?b=c'))
print('plain:', fetch('http://api.example.com:8080/plain'))
print('post:', fetch('https://API.Example.com.:8443/post', data=b'hello', method='POST'))
print('loopback:', fetch('http://127.0.0.1:9/x'))
print('unescaped:', fetch('https://api.example.com/runs?created=>=2026-12-01'))
"
        ),
    )
    .await;
    assert!(
        out.contains("tls: 200 GET https://api.example.com/a?b=c HTTP/1.1"),
        "{out}"
    );
    assert!(
        out.contains("plain: 200 GET http://api.example.com:8080/plain HTTP/1.1"),
        "{out}"
    );
    assert!(
        out.contains("post: 200 POST https://api.example.com:8443/post HTTP/1.1")
            && out.contains("body=hello"),
        "{out}"
    );
    assert!(
        out.contains("loopback: 200 GET http://127.0.0.1:9/x HTTP/1.1"),
        "{out}"
    );
    // As written: clients send characters RFC 3986 wants escaped.
    assert!(
        out.contains(
            "unescaped: 200 GET https://api.example.com/runs?created=>=2026-12-01 HTTP/1.1"
        ),
        "{out}"
    );
    assert!(!out.contains("egress-token"), "{out}");

    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 5, "{requests:?}");
    for head in &requests {
        assert_eq!(
            head.to_ascii_lowercase()
                .matches("proxy-authorization:")
                .count(),
            1,
            "{head}"
        );
        assert!(
            head.contains(&format!("Proxy-Authorization: {TOKEN}\r\n")),
            "{head}"
        );
        assert!(!head.contains("guest"), "{head}");
        assert!(head.contains("Authorization: Bearer fake\r\n"), "{head}");
        assert_eq!(head.to_ascii_lowercase().matches("\r\nhost:").count(), 1);
    }
    // urllib sent the URL's spelling (`Host: API.Example.com.:8443`).
    assert!(
        requests[2].contains("\r\nHost: api.example.com:8443\r\n"),
        "{}",
        requests[2]
    );
}

/// Only HTTP/1.1 requests for the connection's host go out: another
/// protocol, an `Upgrade` (WebSockets), a request naming another host or a
/// `TRACE` (which the proxy may answer with the request as it got it,
/// `Proxy-Authorization` included) is refused before the proxy sees a byte
/// of it.
#[tokio::test]
async fn the_proxy_only_gets_requests_it_can_read() {
    let (port, seen) = fake_proxy(None).await;
    let sandbox = Sandbox::embedded()
        .with_network(proxied(port))
        .build()
        .unwrap();
    let out = run(
        &sandbox,
        r#"
import socket
def send(host, port, data):
    s = socket.create_connection((host, port))
    try:
        s.sendall(data)
        return 'sent ' + s.recv(100).decode(errors='replace')
    except OSError as e:
        return f'refused: {e}'
    finally:
        s.close()
print('postgres:', send('db.example.com', 5432, b'\x00\x00\x00\x08\x04\xd2\x16\x2f'))
print('websocket:', send('api.example.com', 80,
    b'GET /ws HTTP/1.1\r\nHost: api.example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n'))
print('other host:', send('api.example.com', 80,
    b'GET / HTTP/1.1\r\nHost: other.example.com\r\n\r\n'))
print('http/2:', send('api.example.com', 80, b'PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n'))
print('trace:', send('api.example.com', 80,
    b'TRACE / HTTP/1.1\r\nHost: api.example.com\r\nMax-Forwards: 0\r\n\r\n'))
"#,
    )
    .await;
    for case in ["postgres", "websocket", "other host", "http/2", "trace"] {
        assert!(out.contains(&format!("{case}: refused")), "{case}: {out}");
    }
    assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());
}

/// A TLS upgrade keeps the connection to the proxy, so it's refused once a
/// request has gone out on it, which the proxy would still be reading the
/// body of. A connection upgraded first is fine.
#[tokio::test]
async fn tls_upgrades_come_before_requests() {
    let (port, seen) = fake_proxy(None).await;
    let sandbox = Sandbox::embedded()
        .with_network(proxied(port))
        .build()
        .unwrap();
    let out = run(
        &sandbox,
        &format!(
            r#"{FETCH}
import socket, ssl
s = socket.create_connection(('api.example.com', 80))
s.sendall(b'POST / HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 64\r\n\r\n')
try:
    ssl.create_default_context().wrap_socket(s, server_hostname='api.example.com')
    print('starttls: upgraded')
except OSError as e:
    print(f'starttls: refused: {{e}}')
print('https:', fetch('https://api.example.com/after'))
"#
        ),
    )
    .await;
    assert!(
        out.contains("starttls: refused: ") && out.contains("egress proxy"),
        "{out}"
    );
    assert!(
        out.contains("https: 200 GET https://api.example.com/after HTTP/1.1"),
        "{out}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// A token the proxy doesn't take gets its 407, as the script's response.
#[tokio::test]
async fn the_proxys_refusals_are_the_scripts_responses() {
    let (port, seen) = fake_proxy(None).await;
    let config = NetConfig::default().with_egress_proxy(
        EgressProxy::new(&format!("http://127.0.0.1:{port}"))
            .unwrap()
            .with_authorization("Bearer not-the-token"),
    );
    let sandbox = Sandbox::embedded().with_network(config).build().unwrap();
    let out = run(
        &sandbox,
        &format!("{FETCH}\nprint(fetch('https://api.example.com/'))"),
    )
    .await;
    assert!(out.starts_with("407 "), "{out}");
    assert_eq!(seen.lock().unwrap().len(), 1);

    // An unreachable proxy is a failed connection.
    drop(seen);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = listener.local_addr().unwrap().port();
    drop(listener);
    let sandbox = Sandbox::embedded()
        .with_network(proxied(closed))
        .build()
        .unwrap();
    let out = run(
        &sandbox,
        &format!("{FETCH}\nprint(fetch('https://api.example.com/'))"),
    )
    .await;
    assert!(out.starts_with("error: "), "{out}");
}

/// An `https://` proxy is reached over TLS, verified against the roots
/// given for it.
#[tokio::test]
async fn the_proxy_can_be_reached_over_tls() {
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let der = cert.cert.der().to_vec();
    let key = PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![CertificateDer::from(der.clone())], key)
    .unwrap();
    let (port, seen) = fake_proxy(Some(config)).await;
    let proxy = EgressProxy::new(&format!("https://127.0.0.1:{port}"))
        .unwrap()
        .with_authorization(TOKEN);

    let sandbox = Sandbox::embedded()
        .with_network(NetConfig::default().with_egress_proxy(proxy.clone().with_root_cert(der)))
        .build()
        .unwrap();
    let out = run(
        &sandbox,
        &format!(
            "{FETCH}\nprint(fetch('https://api.example.com/over-tls'))\n\
             print(fetch('http://api.example.com/plain-over-tls'))"
        ),
    )
    .await;
    assert!(
        out.contains("200 GET https://api.example.com/over-tls HTTP/1.1")
            && out.contains("200 GET http://api.example.com/plain-over-tls HTTP/1.1"),
        "{out}"
    );
    assert_eq!(seen.lock().unwrap().len(), 2);

    // Without its root, the proxy's certificate isn't trusted.
    let sandbox = Sandbox::embedded()
        .with_network(NetConfig::default().with_egress_proxy(proxy))
        .build()
        .unwrap();
    let out = run(
        &sandbox,
        &format!("{FETCH}\nprint(fetch('https://api.example.com/untrusted'))"),
    )
    .await;
    assert!(out.starts_with("error: "), "{out}");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

/// The proxy is the policy: nothing that would be a second one goes with
/// it. The settings that decide what may be reached are refused, and so are
/// secrets and credentials (the proxy substitutes its own).
#[tokio::test]
async fn a_second_policy_is_refused() {
    let proxy = || EgressProxy::new("http://127.0.0.1:3128").unwrap();
    let config = || NetConfig::default().with_egress_proxy(proxy());
    assert!(config().validate().is_ok());
    assert!(
        NetConfig::permissive()
            .allow_all_hosts(false)
            .with_egress_proxy(proxy())
            .validate()
            .is_ok()
    );
    for (setting, config) in [
        ("allowed_hosts", config().allow_host("api.example.com")),
        ("allow_all_hosts", config().allow_all_hosts(true)),
        ("blocked_hosts", config().block_host("evil.example.com")),
        ("blocked_hosts", config().allow_localhost()),
        (
            "allowed_networks",
            config().allow_network("10.0.0.0/8".parse().unwrap()),
        ),
        (
            "internal_hosts",
            config().allow_internal_host("svc.cluster"),
        ),
        ("custom_root_certs", config().with_root_cert(vec![1, 2, 3])),
        (
            "allow_plaintext_secrets",
            config().allow_plaintext_secrets(true),
        ),
        (
            "http_rules",
            config().allow_http(eryx::HttpRule::new("api.example.com")),
        ),
    ] {
        let err = config.validate().unwrap_err();
        assert!(
            err.contains(setting) && err.contains("egress proxy"),
            "{setting}: {err}"
        );
        let err = Sandbox::embedded()
            .with_network(config)
            .build()
            .unwrap_err();
        assert!(err.to_string().contains(setting), "{setting}: {err}");
    }

    let err = Sandbox::embedded()
        .with_network(config())
        .with_secret("TOKEN", "real-value", vec!["api.example.com".into()])
        .build()
        .unwrap_err();
    assert!(err.to_string().contains("egress proxy"), "{err}");

    let sandbox = Sandbox::embedded().with_network(config()).build().unwrap();
    let credential = Credential::bearer("real-value")
        .for_hosts(["api.example.com"])
        .for_script();
    let err = sandbox
        .execute_with("pass", &ExecuteOptions::new().with_credential(credential))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("egress proxy"), "{err}");
}

#[cfg(feature = "shell")]
mod shell {
    //! The shell's commands go through the child proxy, which terminates
    //! their TLS and sends their requests on to the egress proxy.

    use std::path::PathBuf;
    use std::sync::OnceLock;

    use eryx::{ChildNetwork, Command};

    use super::*;

    /// Build the wasip2 fixture `name` (tests/fixtures/<name>), whose
    /// binary is `bin`, as the child_network tests do.
    fn fixture(name: &str, bin: &str) -> Vec<u8> {
        let target = "wasm32-wasip2";
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .join("Cargo.toml");
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--release", "--locked"])
            .args(["--target", target, "--manifest-path"])
            .arg(&manifest)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("running cargo");
        assert!(status.success(), "building the {name} fixture failed");
        std::fs::read(target_dir.join(format!("{target}/release/{bin}.wasm"))).unwrap()
    }

    fn test_cmd() -> Command {
        static WASM: OnceLock<Vec<u8>> = OnceLock::new();
        Command::from_bytes(WASM.get_or_init(|| fixture("test-cmd", "eryx-test-cmd"))).unwrap()
    }

    /// A rustls HTTPS client going through `$HTTPS_PROXY` and trusting
    /// `$SSL_CERT_FILE`.
    fn https_get() -> Command {
        static WASM: OnceLock<Vec<u8>> = OnceLock::new();
        Command::from_bytes(WASM.get_or_init(|| fixture("https-get", "eryx-test-https-get")))
            .unwrap()
    }

    /// Commands' plain HTTP (`HTTP_PROXY`) and HTTPS (`CONNECT`, its TLS
    /// terminated by the child proxy) reach the egress proxy as the script's
    /// requests do.
    #[tokio::test]
    async fn commands_requests_reach_the_proxy_in_absolute_form() {
        let (port, seen) = fake_proxy(None).await;
        let sandbox = Sandbox::embedded()
            .shell()
            .with_command("tc", test_cmd())
            .with_command("https-get", https_get())
            .with_network(proxied(port))
            .with_child_network(ChildNetwork::Inherit)
            .build()
            .unwrap();
        let out = run(
            &sandbox,
            "tc proxy-get http://api.example.com/plain; \
             https-get https://api.example.com:8443/tls 'Authorization: Bearer fake'",
        )
        .await;
        assert!(
            out.contains("GET http://api.example.com/plain HTTP/1.1")
                && out.contains("GET https://api.example.com:8443/tls HTTP/1.1"),
            "{out}"
        );
        assert_eq!(out.matches(" 200 OK").count(), 2, "{out}");
        assert!(!out.contains("egress-token"), "{out}");

        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "{requests:?}");
        for head in &requests {
            assert_eq!(
                head.to_ascii_lowercase()
                    .matches("proxy-authorization:")
                    .count(),
                1,
                "{head}"
            );
            assert!(
                head.contains(&format!("Proxy-Authorization: {TOKEN}\r\n")),
                "{head}"
            );
        }
        assert!(
            requests[1].contains("Authorization: Bearer fake\r\n"),
            "{requests:?}"
        );
    }

    /// A blind tunnel would carry what the proxy can't read, so a command
    /// that opens them is refused one; and the proxy is the policy, so a
    /// child network can't narrow it.
    #[tokio::test]
    async fn tunnels_and_narrowed_networks_are_refused() {
        let (port, seen) = fake_proxy(None).await;
        let sandbox = Sandbox::embedded()
            .shell()
            .with_command("tt", test_cmd().allow_tunnels())
            .with_network(proxied(port))
            .with_child_network(ChildNetwork::Inherit)
            .build()
            .unwrap();
        let out = run(&sandbox, "tt tunnel-get api.example.com:443").await;
        assert!(out.starts_with("HTTP/1.1 403 "), "{out}");
        assert_eq!(*seen.lock().unwrap(), Vec::<String>::new());

        let sandbox = Sandbox::embedded()
            .shell()
            .with_command("tc", test_cmd())
            .with_network(proxied(port))
            .with_child_network(ChildNetwork::Narrow(Box::default()))
            .build()
            .unwrap();
        let err = sandbox.execute("tc argv0").await.unwrap_err();
        assert!(err.to_string().contains("can't be narrowed"), "{err}");
    }
}
