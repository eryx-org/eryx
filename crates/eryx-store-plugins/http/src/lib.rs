//! What eryx's store plugins share: the `objects` interface, and the GETs
//! and PUTs that move an object, over the host's `wasi:http` (which decides
//! where a plugin may connect).
//!
//! A plugin says where an object is and what goes with a request for it
//! ([`Target`]); a [`Store`] of it is what the host opens.
//!
//! ```ignore
//! struct Plugin;
//! impl eryx_store_http::Guest for Plugin {
//!     type Store = eryx_store_http::Store<MyCloud>;
//! }
//! eryx_store_http::export!(Plugin);
//! ```

#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../eryx-disk/wit/object-store.wit",
        world: "store-plugin",
        pub_export_macro: true,
        default_bindings_module: "eryx_store_http::bindings",
    });
}

use std::time::Duration;

use futures::StreamExt as _;
use wasip3::http::client;
use wasip3::http::types::{ErrorCode, Fields, Method, Request, Response};
use wasip3::wit_bindgen::StreamResult;
use wasip3::{wit_future, wit_stream};

pub use bindings::export;
use bindings::exports::eryx::object_store::objects::{self, GuestStore};
pub use bindings::exports::eryx::object_store::objects::{Error, Guest};
pub use wasip3::http::types::Scheme;

/// Tries for a request the store may have failed by chance.
const ATTEMPTS: u32 = 3;
/// Requests in flight at once, per call.
const PARALLEL: usize = 16;
/// The longest object fetched. The host has its own limit.
const MAX_OBJECT_BYTES: usize = 64 << 20;

/// A cloud's store: where an object is, and what goes with a request for it.
pub trait Target: Sized + 'static {
    /// The plugin's name, which starts its messages.
    const NAME: &'static str;

    /// The store a request's config names.
    ///
    /// # Errors
    ///
    /// A few words on what is wrong with it, never quoting it: it holds
    /// credentials.
    fn open(config: &[u8]) -> Result<Self, String>;

    /// The request that fetches (`put` false) or stores the object `hash`.
    ///
    /// # Errors
    ///
    /// If it can't be made: a failure, in words that don't quote it.
    fn request(&self, put: bool, hash: &[u8; 32]) -> Result<Prepared, Error>;
}

/// A request a [`Target`] made, before its body.
pub struct Prepared {
    pub scheme: Scheme,
    /// The host, and its port if it isn't the scheme's.
    pub authority: String,
    /// The path, encoded, and a query if it has one.
    pub path_and_query: String,
    /// Headers to send with it, beyond `Host` and `Content-Length`.
    pub headers: Vec<(String, String)>,
}

/// A store the host opened: a [`Target`], reached over `wasi:http`.
pub struct Store<T>(T);

impl<T: Target> GuestStore for Store<T> {
    fn open(config: Vec<u8>) -> Result<objects::Store, String> {
        Ok(objects::Store::new(Self(T::open(&config)?)))
    }

    async fn get_many(&self, hashes: Vec<Vec<u8>>) -> Vec<Result<Vec<u8>, Error>> {
        futures::stream::iter(hashes)
            .map(|hash| async move { self.request(false, &hash, None).await })
            .buffered(PARALLEL)
            .collect()
            .await
    }

    async fn put_many(&self, objects: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<Result<(), Error>> {
        futures::stream::iter(objects)
            .map(
                |(hash, data)| async move { self.request(true, &hash, Some(data)).await.map(drop) },
            )
            .buffered(PARALLEL)
            .collect()
            .await
    }
}

impl<T: Target> Store<T> {
    /// Make one request, again if the store may have failed by chance.
    async fn request(
        &self,
        put: bool,
        hash: &[u8],
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let Ok(hash) = <&[u8; 32]>::try_from(hash) else {
            return Err(Error::Failed(format!("{}: a hash is 32 bytes", T::NAME)));
        };
        let verb = if put { "PUT" } else { "GET" };
        let mut attempt = 0;
        loop {
            attempt += 1;
            // Again each time: a signature can be for a time.
            let prepared = self.0.request(put, hash)?;
            let (message, again) = match send(put, prepared, body.clone()).await {
                Ok((status, data)) if (200..300).contains(&status) => return Ok(data),
                // Only a GET finds nothing: a store that answers a PUT
                // with 404 lacks the bucket or container.
                Ok((404, _)) if !put => return Err(Error::NotFound),
                // Not the body: it is the store's to word, and may quote
                // the request.
                Ok((status, _)) => (
                    format!("{verb}: HTTP {status}"),
                    status >= 500 || status == 429,
                ),
                // The host's refusal is its policy: asking again won't change it.
                Err(e) => {
                    let again = e != DENIED;
                    (format!("{verb}: {e}"), again)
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

/// Send one request over the host's `wasi:http`: its status and body.
async fn send(
    put: bool,
    prepared: Prepared,
    body: Option<Vec<u8>>,
) -> Result<(u16, Vec<u8>), String> {
    let headers = Fields::new();
    let set_header = |name: &str, value: String| {
        headers
            .append(name, &value.into_bytes())
            .map_err(|_| "bad header".to_string())
    };
    for (name, value) in prepared.headers {
        set_header(&name, value)?;
    }
    if let Some(body) = &body {
        set_header("content-length", body.len().to_string())?;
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
    let (request, _sent) = Request::new(headers, contents, trailers, None);
    let set = |done: Result<(), ()>| done.map_err(|()| "bad request".to_string());
    set(request.set_method(&if put { Method::Put } else { Method::Get }))?;
    set(request.set_scheme(Some(&prepared.scheme)))?;
    set(request.set_authority(Some(&prepared.authority)))?;
    set(request.set_path_with_query(Some(&prepared.path_and_query)))?;

    let writing = async move {
        if let Some((mut tx, body)) = body_tx {
            tx.write_all(body).await;
        }
    };
    let (response, ()) = futures::join!(client::send(request), writing);
    let response = response.map_err(|e| transport(&e))?;
    let status = response.get_status_code();
    let (done_tx, done) = wit_future::new(|| Ok(()));
    drop(done_tx);
    let (mut contents, trailers) = Response::consume_body(response, done);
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
    // A body cut short ends like a whole one: only this says which it was.
    trailers.await.map_err(|e| transport(&e))?;
    Ok((status, data))
}

/// What the host's refusal of a request reads as.
const DENIED: &str = "the host refused the request";

/// What went wrong below HTTP, in a few words: never the request, which
/// carries a credential.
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

/// A request's config, from JSON.
///
/// # Errors
///
/// If it isn't one. The refusal names a missing field (the plugin's name
/// for it, not the config's) and quotes nothing of the config: serde's own
/// words can, and the config holds credentials. After Tom's in #1326.
pub fn config<C: serde::de::DeserializeOwned>(name: &str, config: &[u8]) -> Result<C, String> {
    serde_json::from_slice(config).map_err(|e| {
        let (line, column) = (e.line(), e.column());
        let message = e.to_string();
        if let Some((field, _)) = message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split_once('`'))
        {
            return format!("{name}: the config has no {field}");
        }
        match e.classify() {
            serde_json::error::Category::Data => format!(
                "{name}: the config has a field of the wrong type, or one this kind of store \
                 doesn't take (line {line}, column {column})"
            ),
            _ => format!("{name}: the config is not JSON (line {line}, column {column})"),
        }
    })
}

/// Where a store's service is: what each request goes to.
#[derive(Debug)]
pub struct Endpoint {
    pub scheme: Scheme,
    /// The host, and its port if it has one.
    pub authority: String,
    /// The path below which the service is, without a slash at its end:
    /// empty for most.
    pub path: String,
}

impl Endpoint {
    /// `endpoint` as an `http` or `https` URL with a host and no user name,
    /// password, query or fragment. With `path` false, it may not have a
    /// path either.
    ///
    /// # Errors
    ///
    /// If it isn't one.
    pub fn parse(name: &str, endpoint: &str, path: bool) -> Result<Self, String> {
        let bad = || format!("{name}: endpoint is not a service URL");
        let url = url::Url::parse(endpoint).map_err(|_| bad())?;
        let plain = (path || matches!(url.path(), "" | "/"))
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none();
        let scheme = match url.scheme() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return Err(bad()),
        };
        let (true, Some(host)) = (plain, url.host_str()) else {
            return Err(bad());
        };
        Ok(Self {
            scheme,
            authority: match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            },
            path: url.path().trim_end_matches('/').to_string(),
        })
    }

    /// `http` or `https`.
    pub fn scheme_name(&self) -> &'static str {
        match self.scheme {
            Scheme::Http => "http",
            _ => "https",
        }
    }
}

/// Whether `name` can be a bucket's or a container's: one part of a URL's
/// path, which an object's name follows.
pub fn plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/')
}

/// An object's name in its store: the prefix and its hash in lowercase hex.
pub fn object_name(prefix: &str, hash: &[u8; 32]) -> String {
    format!("{prefix}{}", hex::encode(hash))
}

/// Percent-encode a path as object stores want it in a URL: everything but
/// letters, digits, `-_.~` and the slashes between its parts.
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
        let gcs = Endpoint::parse("t", "http://127.0.0.1:4443/storage/", true).unwrap();
        assert_eq!(
            (gcs.scheme_name(), gcs.authority.as_str(), gcs.path.as_str()),
            ("http", "127.0.0.1:4443", "/storage")
        );
        assert_eq!(
            Endpoint::parse("t", "https://s3.amazonaws.com/", false)
                .unwrap()
                .path,
            ""
        );
        for endpoint in [
            "s3.amazonaws.com",
            "ftp://s3.amazonaws.com",
            "https://s3.amazonaws.com/?x=1",
            "https://s3.amazonaws.com/#x",
            "https://user:pass@s3.amazonaws.com",
            "https://",
        ] {
            assert!(Endpoint::parse("t", endpoint, true).is_err(), "{endpoint}");
        }
        assert!(Endpoint::parse("t", "https://s3.amazonaws.com/bucket", false).is_err());
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        endpoint: String,
        #[serde(default)]
        prefix: String,
    }

    #[test]
    fn a_bad_config_is_named_without_quoting_it() {
        let taken = config::<Config>("t", br#"{"endpoint": "e"}"#).unwrap();
        assert_eq!((taken.endpoint.as_str(), taken.prefix.as_str()), ("e", ""));
        let refusal = |json: &str| config::<Config>("t", json.as_bytes()).unwrap_err();
        assert_eq!(
            refusal(r#"{"prefix": "hunter2"}"#),
            "t: the config has no endpoint"
        );
        let unknown = refusal(r#"{"endpoint": "e", "hunter2": 1}"#);
        assert!(
            unknown.starts_with("t: the config has a field of the wrong type"),
            "{unknown}"
        );
        assert!(!unknown.contains("hunter2"), "{unknown}");
        let wrong = refusal(r#"{"endpoint": "hunter2", "prefix": 7}"#);
        assert!(!wrong.contains("hunter2"), "{wrong}");
        assert_eq!(
            refusal("{hunter2"),
            "t: the config is not JSON (line 1, column 2)"
        );
    }

    #[test]
    fn names_are_encoded_as_paths() {
        assert_eq!(encode_path("tenant 1/a+b~"), "tenant%201/a%2Bb~");
        assert!(plain_name("disks") && !plain_name("..") && !plain_name("a/b"));
    }
}
