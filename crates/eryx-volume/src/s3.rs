//! Signing S3 requests from credentials the caller sent.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use base64::Engine as _;

use crate::http::{SignedRequest, UrlSigner};
use crate::objects::{Access, ObjectError, ObjectRef};

/// The longest S3 lets a presigned URL live.
const MAX_EXPIRES: Duration = Duration::from_secs(7 * 24 * 3600);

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

/// Signs S3 requests itself (AWS Signature Version 4, in the query string),
/// for a caller that sends credentials instead of signed URLs.
pub struct S3Signer {
    config: S3Config,
    scheme: String,
    /// The `Host` of every request: the endpoint's, with the bucket in front
    /// unless it goes in the path.
    host: String,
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
        Ok(Self {
            scheme: endpoint.scheme().to_string(),
            host,
            path,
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

    /// The URL that makes `method` on the object at `key` valid from `now`,
    /// for a request that carries `headers` (lowercase names, with their
    /// values) beside `Host`.
    fn presign(
        &self,
        method: &str,
        key: &str,
        headers: &[(String, String)],
        now: SystemTime,
    ) -> String {
        let (date, time) = timestamp(now);
        let scope = format!("{date}/{}/s3/aws4_request", self.config.region);
        let expires = self.config.expires.min(MAX_EXPIRES).as_secs().max(1);
        let path = encode(&format!("{}{key}", self.path), true);

        // The headers the signature covers, as S3 sorts them: by name.
        let mut signed: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        signed.push(("host", &self.host));
        signed.sort_unstable();
        let names: Vec<&str> = signed.iter().map(|(name, _)| *name).collect();
        let names = names.join(";");
        let canonical: String = signed
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();

        // In the order S3 sorts them: by name.
        let mut query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={date}T{time}Z&X-Amz-Expires={expires}",
            encode(&format!("{}/{scope}", self.config.access_key_id), false),
        );
        if let Some(token) = &self.config.session_token {
            query.push_str("&X-Amz-Security-Token=");
            query.push_str(&encode(token, false));
        }
        query.push_str("&X-Amz-SignedHeaders=");
        query.push_str(&encode(&names, false));

        let request = format!("{method}\n{path}\n{query}\n{canonical}\n{names}\nUNSIGNED-PAYLOAD");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{date}T{time}Z\n{scope}\n{}",
            hex::encode(Sha256::digest(request.as_bytes()))
        );
        let mut key = hmac(
            format!("AWS4{}", self.config.secret_access_key).as_bytes(),
            date.as_bytes(),
        );
        for part in [self.config.region.as_str(), "s3", "aws4_request"] {
            key = hmac(&key, part.as_bytes());
        }
        let signature = hex::encode(hmac(&key, to_sign.as_bytes()));
        format!(
            "{}://{}{path}?{query}&X-Amz-Signature={signature}",
            self.scheme, self.host
        )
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
        Ok(objects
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
                SignedRequest {
                    url: self.presign(method, &key, &headers, now),
                    headers,
                    valid_for: Some(self.config.expires.min(MAX_EXPIRES)),
                }
            })
            .collect())
    }
}

fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    // HMAC takes a key of any length, so this never falls back.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else {
        return [0; 32];
    };
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// Percent-encode as Signature Version 4 wants: everything but letters,
/// digits and `-_.~`, and `/` too unless it separates a path.
fn encode(s: &str, path: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b'/' if path => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `now` in UTC as `YYYYMMDD` and `HHMMSS`.
fn timestamp(now: SystemTime) -> (String, String) {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86400, secs % 86400);
    // Days since 1970-01-01 to a date in the Gregorian calendar, by Howard
    // Hinnant's `civil_from_days`, for dates after the epoch.
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted / 146_097, shifted % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (
        format!("{year:04}{month:02}{day:02}"),
        format!("{:02}{:02}{:02}", rest / 3600, rest % 3600 / 60, rest % 60),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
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

    /// The example in "Authenticating Requests: Using Query Parameters (AWS
    /// Signature Version 4)" of the Amazon S3 API reference.
    #[test]
    fn signs_the_published_example() {
        let signer = S3Signer::new(config()).unwrap();
        assert_eq!(
            signer.presign("GET", "test.txt", &[], example_time()),
            "https://examplebucket.s3.amazonaws.com/test.txt\
             ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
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
        let start = format!(
            "http://127.0.0.1:9000/examplebucket/tenant%201/grot/{}?X-Amz-Algorithm=",
            "ab".repeat(32)
        );
        assert!(gets[0].url.starts_with(&start), "{}", gets[0].url);
        assert!(gets[1].url.contains(&"01".repeat(32)));
        // The token is sent, encoded, between Expires and SignedHeaders.
        assert!(
            gets[0].url.contains(
                "&X-Amz-Expires=86400&X-Amz-Security-Token=to%2Fken%2B%3D&X-Amz-SignedHeaders=host&"
            ),
            "{}",
            gets[0].url
        );
        // The method is signed: a URL to fetch is not one to store.
        let signature = |url: &str| url.rsplit_once("X-Amz-Signature=").unwrap().1.to_string();
        assert_ne!(signature(&gets[0].url), signature(&puts[0].url));
        assert_eq!(signature(&gets[0].url).len(), 64);
        assert!(gets[0].headers.is_empty());
        assert!(puts[0].headers.is_empty());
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
        assert!(
            put.url
                .contains("&X-Amz-SignedHeaders=content-length%3Bhost%3Bx-amz-checksum-sha256&"),
            "{}",
            put.url
        );
        let signature = |url: &str| url.rsplit_once("X-Amz-Signature=").unwrap().1.to_string();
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
        assert!(
            get.url.contains("&X-Amz-SignedHeaders=host&"),
            "{}",
            get.url
        );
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
    fn formats_dates() {
        let at = |secs: u64| timestamp(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0), ("19700101".to_string(), "000000".to_string()));
        assert_eq!(
            at(951_782_400),
            ("20000229".to_string(), "000000".to_string())
        );
        assert_eq!(
            at(1_709_251_199),
            ("20240229".to_string(), "235959".to_string())
        );
        assert_eq!(
            at(1_796_390_645),
            ("20261204".to_string(), "132405".to_string())
        );
        assert_eq!(
            at(4_102_444_800),
            ("21000101".to_string(), "000000".to_string())
        );
    }

    #[test]
    fn a_long_expiry_is_cut_to_what_s3_allows() {
        let signer = S3Signer::new(S3Config {
            expires: Duration::from_secs(30 * 24 * 3600),
            ..config()
        })
        .unwrap();
        assert!(
            signer
                .presign("GET", "k", &[], example_time())
                .contains("&X-Amz-Expires=604800&")
        );
    }
}
