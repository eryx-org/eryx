//! What eryx's store plugins for stores reached over HTTP share.
//!
//! A store plugin is a component that exports `eryx:object-store/objects`
//! (`crates/eryx-disk/wit/object-store.wit`). From one store reached over
//! HTTP to the next (S3, Cloud Storage, Azure Blob Storage), all that
//! differs is where an object is and what authorizes a request for it: a
//! signature, a token, a shared access signature. That is an
//! [`HttpStore`]. The rest is here: the export, each call's requests made
//! together over the host's `wasi:http` and made again if the store may
//! have failed by chance, and what went wrong, in words that never quote a
//! request (it carries the credentials) or the store's answer.
//!
//! A plugin implements [`HttpStore`] and exports it:
//!
//! ```ignore
//! type Plugin = eryx_store_http::Plugin<MyStore>;
//! eryx_store_http::bindings::export!(Plugin with_types_in eryx_store_http::bindings);
//! ```

use std::marker::PhantomData;
use std::time::{Duration, SystemTime};

use futures::StreamExt as _;
use wasip3::http::client;
use wasip3::http::types::{ErrorCode, Fields, Method, Request as HttpRequest, Response, Scheme};
use wasip3::wit_bindgen::StreamResult;
use wasip3::{wit_future, wit_stream};

/// The `eryx:object-store` bindings, and the `export!` macro a plugin
/// exports its [`Plugin`] with.
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../eryx-disk/wit/object-store.wit",
        world: "store-plugin",
        pub_export_macro: true,
        export_macro_name: "export",
    });
}

use bindings::exports::eryx::object_store::objects::{self, Error};

/// Tries for a request the store may have failed by chance.
const ATTEMPTS: u32 = 3;
/// Requests in flight at once, per call.
const PARALLEL: usize = 16;
/// The longest object fetched. The host has its own limit.
const MAX_OBJECT_BYTES: usize = 64 << 20;

/// What a request does with its object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Fetch it: a `GET`.
    Get,
    /// Store it: a `PUT` of its bytes.
    Put,
}

impl Access {
    /// The request's method.
    #[must_use]
    pub fn method(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
        }
    }
}

/// A request for one object, as its store takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// `https`, or else `http`.
    pub https: bool,
    /// The host, and the port if it isn't the scheme's: what `Host` says.
    pub authority: String,
    /// The path and query, encoded as they go in the request line.
    pub path_and_query: String,
    /// Headers beside `Host` and `Content-Length`.
    pub headers: Vec<(&'static str, String)>,
}

/// A kind of store reached over HTTP: where an object is, and what
/// authorizes a request for it.
pub trait HttpStore: Sized + 'static {
    /// The kind, which each refusal starts with: `s3`.
    const KIND: &'static str;

    /// The store a request's `config` describes. The refusal goes back to
    /// the client, so it must not quote `config`.
    ///
    /// # Errors
    ///
    /// If `config` doesn't describe a store of this kind.
    fn open(config: &[u8]) -> Result<Self, String>;

    /// The request that does `access` with the object `hash` names, made
    /// at `now`.
    ///
    /// # Errors
    ///
    /// If it can't be made. Nothing in the error may quote the config.
    fn request(&self, access: Access, hash: &[u8; 32], now: SystemTime) -> Result<Request, String>;
}

/// An [`HttpStore`] as the component exports it.
pub struct Plugin<S>(PhantomData<S>);

/// An [`HttpStore`] opened with a request's config: the component's
/// `store`.
pub struct Store<S>(S);

impl<S: HttpStore> objects::Guest for Plugin<S> {
    type Store = Store<S>;
}

impl<S: HttpStore> objects::GuestStore for Store<S> {
    fn open(config: Vec<u8>) -> Result<objects::Store, String> {
        match S::open(&config) {
            Ok(store) => Ok(objects::Store::new(Store(store))),
            Err(refusal) => Err(format!("{}: {refusal}", S::KIND)),
        }
    }

    async fn get_many(&self, hashes: Vec<Vec<u8>>) -> Vec<Result<Vec<u8>, Error>> {
        futures::stream::iter(hashes)
            .map(|hash| self.make_request(Access::Get, hash, None))
            .buffered(PARALLEL)
            .collect()
            .await
    }

    async fn put_many(&self, objects: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<Result<(), Error>> {
        futures::stream::iter(objects)
            .map(|(hash, data)| async move {
                self.make_request(Access::Put, hash, Some(data))
                    .await
                    .map(drop)
            })
            .buffered(PARALLEL)
            .collect()
            .await
    }
}

impl<S: HttpStore> Store<S> {
    /// Make one request, again if the store may have failed by chance.
    async fn make_request(
        &self,
        access: Access,
        hash: Vec<u8>,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let failed = |message: &str| Error::Failed(format!("{}: {message}", S::KIND));
        let hash: [u8; 32] = hash.try_into().map_err(|_| failed("a hash is 32 bytes"))?;
        let method = access.method();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let request = self
                .0
                .request(access, &hash, SystemTime::now())
                .map_err(|e| failed(&e))?;
            let (message, again) = match send(access, request, body.clone()).await {
                Ok((status, data)) => match answer(access, status) {
                    Answer::Done => return Ok(data),
                    Answer::NotFound => return Err(Error::NotFound),
                    // Not the body: it is the store's to word, and may
                    // quote the request.
                    Answer::Failed { again } => (format!("{method}: HTTP {status}"), again),
                },
                // The host's refusal is its policy: asking again won't
                // change it.
                Err(e) => {
                    let again = e != DENIED;
                    (format!("{method}: {e}"), again)
                }
            };
            if !again || attempt >= ATTEMPTS {
                return Err(Error::Failed(message));
            }
            let backoff = Duration::from_millis(100 << (2 * (attempt - 1)));
            wasip3::clocks::monotonic_clock::wait_for(backoff.as_nanos() as u64).await;
        }
    }
}

/// What a response's status means.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Done,
    /// The store has no such object. Only a fetch says so: a store that
    /// answers a `PUT` with 404 lacks the bucket or container, which is a
    /// failure.
    NotFound,
    /// It failed, and whether the store may have failed by chance.
    Failed {
        again: bool,
    },
}

fn answer(access: Access, status: u16) -> Answer {
    match status {
        200..300 => Answer::Done,
        404 if access == Access::Get => Answer::NotFound,
        _ => Answer::Failed {
            again: status >= 500 || status == 429,
        },
    }
}

/// What the host's refusal of a request reads as.
const DENIED: &str = "the host refused the request";

/// Send one request over the host's `wasi:http`: its status and body.
async fn send(
    access: Access,
    request: Request,
    body: Option<Vec<u8>>,
) -> Result<(u16, Vec<u8>), String> {
    let headers = Fields::new();
    for (name, value) in &request.headers {
        headers
            .append(name, value.as_bytes())
            .map_err(|_| "bad header")?;
    }
    if let Some(body) = &body {
        headers
            .set("content-length", &[body.len().to_string().into_bytes()])
            .map_err(|_| "bad header")?;
    }
    let (body_tx, contents) = match body {
        Some(body) => {
            let (tx, rx) = wit_stream::new();
            (Some((tx, body)), Some(rx))
        }
        None => (None, None),
    };
    let (trailers_tx, trailers) = wit_future::new(|| Ok(None));
    drop(trailers_tx);
    let (outgoing, _sent) = HttpRequest::new(headers, contents, trailers, None);
    let method = match access {
        Access::Get => Method::Get,
        Access::Put => Method::Put,
    };
    let scheme = if request.https {
        Scheme::Https
    } else {
        Scheme::Http
    };
    let set = |done: Result<(), ()>| done.map_err(|()| "bad request".to_string());
    set(outgoing.set_method(&method))?;
    set(outgoing.set_scheme(Some(&scheme)))?;
    set(outgoing.set_authority(Some(&request.authority)))?;
    set(outgoing.set_path_with_query(Some(&request.path_and_query)))?;

    let writing = async move {
        if let Some((mut tx, body)) = body_tx {
            tx.write_all(body).await;
        }
    };
    let (response, ()) = futures::join!(client::send(outgoing), writing);
    let response = response.map_err(|e| transport(&e))?;
    let status = response.get_status_code();
    let (done_tx, done) = wit_future::new(|| Ok(()));
    drop(done_tx);
    let (mut contents, _trailers) = Response::consume_body(response, done);
    let mut data = Vec::new();
    loop {
        if data.len() == data.capacity() {
            data.reserve(64 << 10);
        }
        let (result, read) = contents.read(data).await;
        data = read;
        if data.len() > MAX_OBJECT_BYTES {
            return Err("object too large".to_string());
        }
        match result {
            StreamResult::Complete(_) => {}
            StreamResult::Dropped | StreamResult::Cancelled => break,
        }
    }
    Ok((status, data))
}

/// What went wrong below HTTP, in a few words: never the request, which
/// carries the credentials.
fn transport(e: &ErrorCode) -> String {
    match e {
        ErrorCode::DnsTimeout | ErrorCode::ConnectionTimeout => "timed out".to_string(),
        ErrorCode::DnsError(_)
        | ErrorCode::DestinationNotFound
        | ErrorCode::DestinationUnavailable
        | ErrorCode::DestinationIpUnroutable
        | ErrorCode::ConnectionRefused => "could not connect".to_string(),
        ErrorCode::HttpRequestDenied => DENIED.to_string(),
        _ => "request failed".to_string(),
    }
}

/// A request's config, as JSON with `T`'s fields.
///
/// # Errors
///
/// If it isn't. The refusal names a missing field, and quotes nothing of
/// the config: serde's own words can, and the config holds credentials.
pub fn parse_config<T: serde::de::DeserializeOwned>(config: &[u8]) -> Result<T, String> {
    serde_json::from_slice(config).map_err(|e| {
        let (line, column) = (e.line(), e.column());
        // The field's name is the plugin's, not the config's.
        let message = e.to_string();
        if let Some((field, _)) = message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split_once('`'))
        {
            return format!("the config has no {field}");
        }
        match e.classify() {
            serde_json::error::Category::Data => format!(
                "the config has a field of the wrong type, or one this kind of store doesn't \
                 take (line {line}, column {column})"
            ),
            _ => format!("the config is not JSON (line {line}, column {column})"),
        }
    })
}

/// A service's URL from a request's config, checked: `http` or `https`, a
/// host and maybe a port, and maybe a path, with no user, query or
/// fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `https`, or else `http`.
    pub https: bool,
    /// The host, and the port if it isn't the scheme's: what `Host` says.
    pub authority: String,
    /// What follows the host, percent-encoded and without a `/` at its end:
    /// empty, or such as `/devstoreaccount1`.
    pub path: String,
}

impl Endpoint {
    /// `endpoint`, if it is a service's URL, with a path only if `path`.
    #[must_use]
    pub fn parse(endpoint: &str, path: bool) -> Option<Self> {
        let url = url::Url::parse(endpoint).ok()?;
        let https = match url.scheme() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let host = url.host_str().filter(|host| !host.is_empty())?;
        let base = url.path().trim_end_matches('/');
        let plain = url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (path || base.is_empty());
        if !plain {
            return None;
        }
        let authority = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        Some(Self {
            https,
            authority,
            path: base.to_string(),
        })
    }
}

/// Whether `name` can be a bucket's or a container's: one segment of a
/// URL's path, which an object's name follows.
#[must_use]
pub fn plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/')
}

/// An object's key in its store: `prefix`, then the hash in lowercase hex.
#[must_use]
pub fn key(prefix: &str, hash: &[u8; 32]) -> String {
    format!("{prefix}{}", hex::encode(hash))
}

/// Percent-encode a path as object stores want it in a URL: everything but
/// letters, digits, `-_.~` and the slashes between its parts.
#[must_use]
pub fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_is_a_service_url() {
        let parsed = |endpoint: &str, path: bool| Endpoint::parse(endpoint, path);
        assert_eq!(
            parsed("https://S3.eu-west-1.AmazonAWS.com/", false),
            Some(Endpoint {
                https: true,
                authority: "s3.eu-west-1.amazonaws.com".to_string(),
                path: String::new(),
            })
        );
        // The scheme's own port is not part of what `Host` says.
        assert_eq!(
            parsed("https://storage.googleapis.com:443", false)
                .unwrap()
                .authority,
            "storage.googleapis.com"
        );
        assert_eq!(
            parsed("http://[::1]:10000", false).unwrap().authority,
            "[::1]:10000"
        );
        assert_eq!(
            parsed("http://127.0.0.1:10000/devstoreaccount1/", true),
            Some(Endpoint {
                https: false,
                authority: "127.0.0.1:10000".to_string(),
                path: "/devstoreaccount1".to_string(),
            })
        );
        for endpoint in [
            "s3.amazonaws.com",
            "ftp://s3.amazonaws.com",
            "file:///etc/passwd",
            "https://",
            "https://user:pass@s3.amazonaws.com",
            "https://s3.amazonaws.com/?x=1",
            "https://s3.amazonaws.com/#x",
            "https://s3.amazonaws.com:99999",
        ] {
            assert_eq!(parsed(endpoint, true), None, "{endpoint}");
        }
        assert_eq!(parsed("https://s3.amazonaws.com/bucket", false), None);
    }

    #[test]
    fn a_refused_config_is_not_quoted() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Config {
            token: String,
            #[serde(default)]
            flag: bool,
        }
        let secret = "the-secret-token";
        for (config, refusal) in [
            (r#"{"flag": true}"#.to_string(), "the config has no token"),
            (
                format!(r#"{{"token": "{secret}", "flag": "{secret}"}}"#),
                "the config has a field of the wrong type, or one this kind of store doesn't \
                 take (line 1, column ",
            ),
            (
                format!(r#"{{"token": "{secret}", "{secret}": 1}}"#),
                "the config has a field of the wrong type",
            ),
            (
                format!(r#"{{"token": "{secret}""#),
                "the config is not JSON",
            ),
            (
                format!(r#""{secret}""#),
                "the config has a field of the wrong type",
            ),
        ] {
            let error = parse_config::<Config>(config.as_bytes()).unwrap_err();
            assert!(error.starts_with(refusal), "{config}: {error}");
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[test]
    fn only_a_fetch_finds_nothing_and_only_a_chance_failure_is_tried_again() {
        assert_eq!(answer(Access::Get, 200), Answer::Done);
        assert_eq!(answer(Access::Put, 201), Answer::Done);
        assert_eq!(answer(Access::Get, 404), Answer::NotFound);
        assert_eq!(answer(Access::Put, 404), Answer::Failed { again: false });
        assert_eq!(answer(Access::Get, 403), Answer::Failed { again: false });
        assert_eq!(answer(Access::Put, 429), Answer::Failed { again: true });
        assert_eq!(answer(Access::Get, 503), Answer::Failed { again: true });
    }

    #[test]
    fn keys_and_paths_are_as_stores_want_them() {
        assert_eq!(
            key("tenant 1/", &[0xab; 32]),
            format!("tenant 1/{}", "ab".repeat(32))
        );
        assert_eq!(
            encode_path("/disks/tenant 1/a+b"),
            "/disks/tenant%201/a%2Bb"
        );
        assert!(plain_name("disks"));
        for name in ["", ".", "..", "a/b"] {
            assert!(!plain_name(name), "{name:?}");
        }
    }
}
