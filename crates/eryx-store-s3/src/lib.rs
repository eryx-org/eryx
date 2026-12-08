//! An eryx object-store plugin for S3, or any store that speaks its protocol.
//!
//! The request's config is JSON:
//!
//! ```json
//! {"endpoint": "https://s3.eu-west-1.amazonaws.com", "region": "eu-west-1",
//!  "bucket": "disks", "prefix": "tenant-1/",
//!  "access_key_id": "...", "secret_access_key": "...", "session_token": "...",
//!  "path_style": false}
//! ```
//!
//! Each request is signed here (SigV4, in the query string) and made over the
//! host's `wasi:http`, which decides where a plugin may connect.

mod bindings {
    wit_bindgen::generate!({
        path: "../eryx-disk/wit/object-store.wit",
        world: "store-plugin",
    });
}

use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PercentEncodingMode, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
    UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;
use futures::StreamExt as _;
use wasip3::http::client;
use wasip3::http::types::{ErrorCode, Fields, Method, Request, Response, Scheme};
use wasip3::wit_bindgen::StreamResult;
use wasip3::{wit_future, wit_stream};

use bindings::exports::eryx::object_store::objects::{self, Error};

/// How long a signed request is valid: it is made at once.
const EXPIRES: Duration = Duration::from_secs(300);
/// Tries for a request the store may have failed by chance.
const ATTEMPTS: u32 = 3;
/// Requests in flight at once, per call.
const PARALLEL: usize = 16;
/// The longest object fetched. The host has its own limit.
const MAX_OBJECT_BYTES: usize = 64 << 20;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    endpoint: String,
    region: String,
    bucket: String,
    #[serde(default)]
    prefix: String,
    access_key_id: String,
    secret_access_key: String,
    #[serde(default)]
    session_token: Option<String>,
    #[serde(default)]
    path_style: bool,
}

struct S3 {
    region: String,
    prefix: String,
    credentials: Credentials,
    scheme: Scheme,
    /// The `Host` of every request: the endpoint's, with the bucket in front
    /// unless it goes in the path.
    authority: String,
    /// What comes before an object's key in the path.
    path: String,
    /// How long a signed request is valid.
    expires: Duration,
}

struct Plugin;

impl objects::Guest for Plugin {
    type Store = S3;
}

impl objects::GuestStore for S3 {
    fn open(config: Vec<u8>) -> Result<objects::Store, String> {
        // Not serde's words: they can quote the config.
        let config: Config = serde_json::from_slice(&config)
            .map_err(|e| format!("s3: the config is not valid ({:?})", e.classify()))?;
        Ok(objects::Store::new(S3::new(config)?))
    }

    async fn get_many(&self, hashes: Vec<Vec<u8>>) -> Vec<Result<Vec<u8>, Error>> {
        futures::stream::iter(hashes)
            .map(|hash| async move { self.request(Method::Get, &hash, None).await })
            .buffered(PARALLEL)
            .collect()
            .await
    }

    async fn put_many(&self, objects: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<Result<(), Error>> {
        futures::stream::iter(objects)
            .map(|(hash, data)| async move {
                self.request(Method::Put, &hash, Some(data)).await.map(drop)
            })
            .buffered(PARALLEL)
            .collect()
            .await
    }
}

impl S3 {
    fn new(config: Config) -> Result<Self, String> {
        let bad = || "s3: endpoint is not a service URL".to_string();
        let endpoint = url::Url::parse(&config.endpoint).map_err(|_| bad())?;
        let plain = matches!(endpoint.path(), "" | "/")
            && endpoint.query().is_none()
            && endpoint.fragment().is_none()
            && endpoint.username().is_empty()
            && endpoint.password().is_none();
        let scheme = match endpoint.scheme() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return Err(bad()),
        };
        let (true, Some(host)) = (plain, endpoint.host_str()) else {
            return Err(bad());
        };
        if config.bucket.is_empty() || config.bucket.contains('/') {
            return Err("s3: bucket is not a bucket's name".to_string());
        }
        let authority = match endpoint.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        let (authority, path) = if config.path_style {
            (authority, format!("/{}/", config.bucket))
        } else {
            (format!("{}.{authority}", config.bucket), "/".to_string())
        };
        Ok(Self {
            credentials: Credentials::new(
                &config.access_key_id,
                &config.secret_access_key,
                config.session_token,
                None,
                "eryx-store-s3",
            ),
            region: config.region,
            prefix: config.prefix,
            scheme,
            authority,
            path,
            expires: EXPIRES,
        })
    }

    /// The path and query that make `method` on the object `hash`, signed
    /// as of `now`.
    fn presign(&self, method: &str, hash: &[u8], now: SystemTime) -> Result<String, Error> {
        let key = format!("{}{}", self.prefix, hex::encode(hash));
        self.presign_key(method, &key, now)
    }

    /// The path and query that make `method` on the object at `key`, signed
    /// as of `now`.
    fn presign_key(&self, method: &str, key: &str, now: SystemTime) -> Result<String, Error> {
        let failed = || Error::Failed("s3: the request could not be signed".to_string());
        let path = encode_path(&format!("{}{key}", self.path));
        let scheme = match self.scheme {
            Scheme::Http => "http",
            _ => "https",
        };
        let url = format!("{scheme}://{}{path}", self.authority);

        let mut settings = SigningSettings::default();
        settings.signature_location = SignatureLocation::QueryParams;
        settings.expires_in = Some(self.expires);
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let identity = self.credentials.clone().into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(now)
            .settings(settings)
            .build()
            .map_err(|_| failed())?
            .into();
        let signable = SignableRequest::new(
            method,
            url.as_str(),
            std::iter::empty(),
            SignableBody::UnsignedPayload,
        )
        .map_err(|_| failed())?;
        let (instructions, _) = sign(signable, &params).map_err(|_| failed())?.into_parts();
        let mut request = http::Request::builder()
            .method(method)
            .uri(url.as_str())
            .body(())
            .map_err(|_| failed())?;
        instructions.apply_to_request_http1x(&mut request);
        request
            .uri()
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .ok_or_else(failed)
    }

    /// Make one request, again if the store may have failed by chance.
    async fn request(
        &self,
        method: Method,
        hash: &[u8],
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        if hash.len() != 32 {
            return Err(Error::Failed("s3: a hash is 32 bytes".to_string()));
        }
        let verb = match method {
            Method::Get => "GET",
            _ => "PUT",
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            let path = self.presign(verb, hash, SystemTime::now())?;
            let (message, again) = match self.send(method.clone(), path, body.clone()).await {
                Ok((status, data)) if (200..300).contains(&status) => return Ok(data),
                Ok((404, _)) => return Err(Error::NotFound),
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

    /// Send one request over the host's `wasi:http`: its status and body.
    async fn send(
        &self,
        method: Method,
        path: String,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>), String> {
        let headers = Fields::new();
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
        let (request, _sent) = Request::new(headers, contents, trailers, None);
        let set = |done: Result<(), ()>| done.map_err(|()| "bad request".to_string());
        set(request.set_method(&method))?;
        set(request.set_scheme(Some(&self.scheme)))?;
        set(request.set_authority(Some(&self.authority)))?;
        set(request.set_path_with_query(Some(&path)))?;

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
}

/// What the host's refusal of a request reads as.
const DENIED: &str = "the host refused the request";

/// What went wrong below HTTP, in a few words: never the request, which
/// carries a signature.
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

/// Percent-encode a path as S3 wants it in a URL: everything but letters,
/// digits, `-_.~` and the slashes between its parts.
fn encode_path(path: &str) -> String {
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

bindings::export!(Plugin with_types_in bindings);

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::UNIX_EPOCH;

    use super::*;

    fn config() -> Config {
        Config {
            endpoint: "https://s3.amazonaws.com".to_string(),
            region: "us-east-1".to_string(),
            bucket: "examplebucket".to_string(),
            prefix: String::new(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            // AWS's published example key, not a credential.
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(), // pragma: allowlist secret
            session_token: None,
            path_style: false,
        }
    }

    /// 2013-05-24T00:00:00Z, the time of AWS's example.
    fn example_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_369_353_600)
    }

    /// A signed path's query parameters, decoded.
    fn query(path: &str) -> BTreeMap<String, String> {
        url::Url::parse(&format!("http://h{path}"))
            .unwrap()
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    }

    /// AWS's example request, with this plugin's 300 s expiry.
    #[test]
    fn signs_as_s3_wants() {
        let s3 = S3::new(config()).unwrap();
        assert_eq!(s3.authority, "examplebucket.s3.amazonaws.com");
        let path = s3.presign_key("GET", "test.txt", example_time()).unwrap();
        assert!(path.starts_with("/test.txt?"), "{path}");
        let query = query(&path);
        assert_eq!(query["X-Amz-Algorithm"], "AWS4-HMAC-SHA256");
        assert_eq!(
            query["X-Amz-Credential"],
            "AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request"
        );
        assert_eq!(query["X-Amz-Date"], "20130524T000000Z");
        assert_eq!(query["X-Amz-Expires"], "300");
        assert_eq!(query["X-Amz-SignedHeaders"], "host");
        assert_eq!(query["X-Amz-Signature"].len(), 64);
    }

    /// The example in "Authenticating Requests: Using Query Parameters (AWS
    /// Signature Version 4)" of the Amazon S3 API reference, with its
    /// expiry: the published signature.
    #[test]
    fn signs_the_published_example() {
        let mut s3 = S3::new(config()).unwrap();
        s3.expires = Duration::from_secs(86400);
        let path = s3.presign_key("GET", "test.txt", example_time()).unwrap();
        assert_eq!(
            query(&path)["X-Amz-Signature"],
            "aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn a_key_is_the_prefix_and_the_hash_in_the_bucket_path() {
        let s3 = S3::new(Config {
            endpoint: "http://127.0.0.1:9000/".to_string(),
            prefix: "tenant 1/home/".to_string(),
            session_token: Some("to/ken+=".to_string()),
            path_style: true,
            ..config()
        })
        .unwrap();
        assert_eq!(s3.authority, "127.0.0.1:9000");
        let get = s3.presign("GET", &[0xab; 32], example_time()).unwrap();
        let put = s3.presign("PUT", &[0xab; 32], example_time()).unwrap();
        let expected = format!("/examplebucket/tenant%201/home/{}?", "ab".repeat(32));
        assert!(get.starts_with(&expected), "{get}");
        // The session token goes with the request, and survives the URL.
        assert_eq!(query(&get)["X-Amz-Security-Token"], "to/ken+=");
        // The method is signed: a URL to fetch is not one to store.
        assert_ne!(
            query(&get)["X-Amz-Signature"],
            query(&put)["X-Amz-Signature"]
        );
    }

    #[test]
    fn refuses_an_endpoint_that_is_not_a_service_url() {
        for endpoint in [
            "s3.amazonaws.com",
            "ftp://s3.amazonaws.com",
            "https://s3.amazonaws.com/bucket",
            "https://s3.amazonaws.com/?x=1",
            "https://user:pass@s3.amazonaws.com",
            "https://",
        ] {
            let result = S3::new(Config {
                endpoint: endpoint.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{endpoint}");
        }
        for bucket in ["", "a/b"] {
            let result = S3::new(Config {
                bucket: bucket.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{bucket:?}");
        }
    }
}
