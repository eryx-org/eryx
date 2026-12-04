//! Signing S3 requests from credentials the caller sent.
//!
//! The signing itself is the AWS SDK's (`aws-sigv4`). What is here is where
//! an object is: the URL its key makes, and the headers a request for it
//! carries.

use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PercentEncodingMode, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
    UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;
use base64::Engine as _;

use crate::http::{SignedRequest, UrlSigner};
use crate::objects::{Access, ObjectError, ObjectRef};

/// The longest S3 lets a presigned URL live.
const MAX_EXPIRES: Duration = Duration::from_secs(7 * 24 * 3600);
/// The shortest a presigned URL can be asked to live.
const MIN_EXPIRES: Duration = Duration::from_secs(1);

/// Where a volume's objects are in S3, and the credentials to reach them.
///
/// Scope the credentials to the prefix: they are all that stands between
/// this process and the rest of the bucket.
#[derive(Clone)]
pub struct S3Config {
    /// The service's URL, without a bucket: `https://s3.us-east-1.amazonaws.com`
    /// or `http://127.0.0.1:9000`.
    pub endpoint: String,
    /// The region requests are signed for, such as `us-east-1`.
    pub region: String,
    /// The bucket.
    pub bucket: String,
    /// What comes before an object's hash in its key: an object's key is the
    /// prefix followed by its hash in lowercase hex.
    pub prefix: String,
    /// The access key ID.
    pub access_key_id: String,
    /// The secret access key.
    pub secret_access_key: String,
    /// The session token, for temporary credentials.
    pub session_token: Option<String>,
    /// Put the bucket in the path (`endpoint/bucket/key`) instead of the
    /// host name (`bucket.endpoint/key`). Stores other than AWS's usually
    /// want this.
    pub path_style: bool,
    /// How long a signed request stays valid. S3 allows at most seven days.
    pub expires: Duration,
    /// Sign each `PUT` for the bytes it stores: their length, and their
    /// SHA-256 as `x-amz-checksum-sha256`, which is the object's name. The
    /// store then refuses any other bytes under that name, from whoever
    /// holds the URL. Stores that don't know the checksum header ignore it.
    pub bind_content: bool,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("access_key_id", &self.access_key_id)
            .field("path_style", &self.path_style)
            .field("expires", &self.expires)
            .field("bind_content", &self.bind_content)
            .finish_non_exhaustive()
    }
}

/// Signs S3 requests here (AWS Signature Version 4, in the query string),
/// for a caller that sends credentials instead of signed URLs.
pub struct S3Signer {
    config: S3Config,
    credentials: Credentials,
    /// The scheme and the `Host` of every request: the endpoint's, with the
    /// bucket in front unless it goes in the path.
    origin: String,
    /// What comes before an object's key in the path.
    path: String,
    clock: Box<dyn Fn() -> SystemTime + Send + Sync>,
}

impl std::fmt::Debug for S3Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Signer")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl S3Signer {
    /// A signer for `config`.
    ///
    /// # Errors
    ///
    /// If the endpoint is not an `http` or `https` URL with a host and
    /// nothing after it.
    pub fn new(config: S3Config) -> Result<Self, ObjectError> {
        let bad = || ObjectError::Failed("S3 endpoint: not a service URL".to_string());
        let endpoint = url::Url::parse(&config.endpoint).map_err(|_| bad())?;
        let plain = matches!(endpoint.path(), "" | "/")
            && endpoint.query().is_none()
            && endpoint.fragment().is_none();
        let (true, "http" | "https", Some(host)) = (plain, endpoint.scheme(), endpoint.host_str())
        else {
            return Err(bad());
        };
        // A port the scheme implies is not part of the Host a client sends.
        let authority = match endpoint.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        let (host, path) = if config.path_style {
            (authority, format!("/{}/", config.bucket))
        } else {
            (format!("{}.{authority}", config.bucket), "/".to_string())
        };
        let credentials = Credentials::new(
            &config.access_key_id,
            &config.secret_access_key,
            config.session_token.clone(),
            None,
            "eryx-volume",
        );
        Ok(Self {
            origin: format!("{}://{host}", endpoint.scheme()),
            path,
            credentials,
            config,
            clock: Box::new(SystemTime::now),
        })
    }

    /// Sign as of the time `clock` returns, not the system's. For tests.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// How long a request signed here can be made for.
    fn expires(&self) -> Duration {
        self.config.expires.clamp(MIN_EXPIRES, MAX_EXPIRES)
    }

    /// The URL that makes `method` on the object at `key` valid from `now`,
    /// for a request that carries `headers` (lowercase names, with their
    /// values) beside `Host`.
    fn presign(
        &self,
        method: &str,
        key: &str,
        headers: &[(String, String)],
        now: SystemTime,
    ) -> Result<String, ObjectError> {
        // Not the signer's own words: they may quote what was signed.
        let failed = || ObjectError::Failed("S3: the request could not be signed".to_string());
        let path = encode_path(&format!("{}{key}", self.path));
        let url = format!("{}{path}", self.origin);

        let mut settings = SigningSettings::default();
        settings.signature_location = SignatureLocation::QueryParams;
        settings.expires_in = Some(self.expires());
        // As S3 wants its paths: as they are sent, neither encoded a second
        // time nor tidied.
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let identity = self.credentials.clone().into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.config.region)
            .name("s3")
            .time(now)
            .settings(settings)
            .build()
            .map_err(|_| failed())?
            .into();
        let signable = SignableRequest::new(
            method,
            url.as_str(),
            headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
            // A signature in the query string doesn't cover the body.
            SignableBody::UnsignedPayload,
        )
        .map_err(|_| failed())?;
        let (instructions, _signature) =
            sign(signable, &params).map_err(|_| failed())?.into_parts();
        let mut request = http::Request::builder()
            .method(method)
            .uri(url.as_str())
            .body(())
            .map_err(|_| failed())?;
        instructions.apply_to_request_http1x(&mut request);
        Ok(request.uri().to_string())
    }
}

#[async_trait::async_trait]
impl UrlSigner for S3Signer {
    async fn sign(
        &self,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        let method = match access {
            Access::Get => "GET",
            Access::Put => "PUT",
        };
        let now = (self.clock)();
        objects
            .iter()
            .map(|object| {
                let headers = match access {
                    Access::Put if self.config.bind_content => vec![
                        ("content-length".to_string(), object.len.to_string()),
                        (
                            "x-amz-checksum-sha256".to_string(),
                            base64::engine::general_purpose::STANDARD.encode(object.hash),
                        ),
                    ],
                    _ => Vec::new(),
                };
                let key = format!("{}{}", self.config.prefix, hex::encode(object.hash));
                Ok(SignedRequest {
                    url: self.presign(method, &key, &headers, now)?,
                    headers,
                    valid_for: Some(self.expires()),
                })
            })
            .collect()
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::UNIX_EPOCH;

    use super::*;

    fn config() -> S3Config {
        S3Config {
            endpoint: "https://s3.amazonaws.com".to_string(),
            region: "us-east-1".to_string(),
            bucket: "examplebucket".to_string(),
            prefix: String::new(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            // AWS's published example key, not a credential.
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(), // pragma: allowlist secret
            session_token: None,
            path_style: false,
            expires: Duration::from_secs(86400),
            bind_content: false,
        }
    }

    /// 2013-05-24T00:00:00Z, the time of AWS's example.
    fn example_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_369_353_600)
    }

    /// A signed URL without its query, and the query's parameters, decoded.
    fn parts(url: &str) -> (String, BTreeMap<String, String>) {
        let parsed = url::Url::parse(url).unwrap();
        let query = parsed
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        (url.split('?').next().unwrap().to_string(), query)
    }

    /// The example in "Authenticating Requests: Using Query Parameters (AWS
    /// Signature Version 4)" of the Amazon S3 API reference: the same URL,
    /// parameter for parameter, and the same signature.
    #[test]
    fn signs_the_published_example() {
        let signer = S3Signer::new(config()).unwrap();
        let url = signer
            .presign("GET", "test.txt", &[], example_time())
            .unwrap();
        let (base, query) = parts(&url);
        assert_eq!(base, "https://examplebucket.s3.amazonaws.com/test.txt");
        let expected = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            (
                "X-Amz-Credential",
                "AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request",
            ),
            ("X-Amz-Date", "20130524T000000Z"),
            ("X-Amz-Expires", "86400"),
            ("X-Amz-SignedHeaders", "host"),
            (
                "X-Amz-Signature",
                "aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404",
            ),
        ];
        let expected: BTreeMap<String, String> = expected
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        assert_eq!(query, expected);
    }

    #[tokio::test]
    async fn signs_a_request_for_each_hash() {
        let signer = S3Signer::new(S3Config {
            endpoint: "http://127.0.0.1:9000/".to_string(),
            prefix: "tenant 1/grot/".to_string(),
            session_token: Some("to/ken+=".to_string()),
            path_style: true,
            ..config()
        })
        .unwrap()
        .with_clock(example_time);
        let objects = [
            ObjectRef {
                hash: [0xab; 32],
                len: 7,
            },
            ObjectRef {
                hash: [0x01; 32],
                len: 9,
            },
        ];

        let gets = signer.sign(Access::Get, &objects).await.unwrap();
        let puts = signer.sign(Access::Put, &objects).await.unwrap();
        assert_eq!(gets.len(), 2);
        // The bucket in the path, the port in the host, the key encoded.
        let (base, query) = parts(&gets[0].url);
        assert_eq!(
            base,
            format!(
                "http://127.0.0.1:9000/examplebucket/tenant%201/grot/{}",
                "ab".repeat(32)
            )
        );
        assert!(gets[1].url.contains(&"01".repeat(32)));
        // The session token goes with the request, and survives the URL.
        assert_eq!(query["X-Amz-Security-Token"], "to/ken+=");
        assert_eq!(query["X-Amz-Expires"], "86400");
        assert_eq!(query["X-Amz-SignedHeaders"], "host");
        // The method is signed: a URL to fetch is not one to store.
        let signature = |url: &str| parts(url).1["X-Amz-Signature"].clone();
        assert_ne!(signature(&gets[0].url), signature(&puts[0].url));
        assert_eq!(signature(&gets[0].url).len(), 64);
        assert!(gets[0].headers.is_empty());
        assert!(puts[0].headers.is_empty());
        // And the signer says how long its requests are good for.
        assert_eq!(gets[0].valid_for, Some(Duration::from_secs(86400)));
    }

    /// With `bind_content`, a `PUT` is signed for the object's length and
    /// hash: the headers come back to be sent, and a URL signed for other
    /// bytes has another signature.
    #[tokio::test]
    async fn binds_a_put_to_its_bytes() {
        let signer = S3Signer::new(S3Config {
            bind_content: true,
            ..config()
        })
        .unwrap()
        .with_clock(example_time);
        let object = ObjectRef {
            hash: [0xab; 32],
            len: 7,
        };

        let put = signer.sign(Access::Put, &[object]).await.unwrap().remove(0);
        assert_eq!(
            put.headers,
            [
                ("content-length".to_string(), "7".to_string()),
                (
                    "x-amz-checksum-sha256".to_string(),
                    // 32 bytes of 0xab, in base64.
                    "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s=".to_string()
                ),
            ]
        );
        let signed = |url: &str| parts(url).1["X-Amz-SignedHeaders"].clone();
        assert_eq!(
            signed(&put.url),
            "content-length;host;x-amz-checksum-sha256"
        );
        let signature = |url: &str| parts(url).1["X-Amz-Signature"].clone();
        for other in [
            ObjectRef { len: 8, ..object },
            ObjectRef {
                hash: [0xac; 32],
                ..object
            },
        ] {
            let other = signer.sign(Access::Put, &[other]).await.unwrap().remove(0);
            assert_ne!(signature(&put.url), signature(&other.url));
        }
        // Fetching is not bound to anything: there is nothing to send.
        let get = signer.sign(Access::Get, &[object]).await.unwrap().remove(0);
        assert!(get.headers.is_empty());
        assert_eq!(signed(&get.url), "host");
    }

    #[test]
    fn refuses_an_endpoint_that_is_not_a_service_url() {
        for endpoint in [
            "s3.amazonaws.com",
            "ftp://s3.amazonaws.com",
            "https://s3.amazonaws.com/bucket",
            "https://s3.amazonaws.com/?x=1",
            "https://",
        ] {
            let result = S3Signer::new(S3Config {
                endpoint: endpoint.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{endpoint}");
        }
    }

    #[test]
    fn debug_output_holds_no_secret() {
        let config = S3Config {
            session_token: Some("the-session-token".to_string()),
            ..config()
        };
        let printed = format!("{config:?} {:?}", S3Signer::new(config.clone()).unwrap());
        assert!(printed.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!printed.contains("wJalrXUtnFEMI") && !printed.contains("the-session-token"));
    }

    #[test]
    fn an_expiry_is_kept_to_what_s3_allows() {
        let expires = |expires: Duration| {
            let signer = S3Signer::new(S3Config {
                expires,
                ..config()
            })
            .unwrap();
            let url = signer.presign("GET", "k", &[], example_time()).unwrap();
            parts(&url).1["X-Amz-Expires"].clone()
        };
        assert_eq!(expires(Duration::from_secs(30 * 24 * 3600)), "604800");
        assert_eq!(expires(Duration::ZERO), "1");
        assert_eq!(expires(Duration::from_secs(900)), "900");
    }
}
