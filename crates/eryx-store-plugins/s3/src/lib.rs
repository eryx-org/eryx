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

use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PercentEncodingMode, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
    UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;
use eryx_store_http::{
    Access, Endpoint, HttpStore, Request, encode_path, key, parse_config, plain_name,
};

/// How long a signed request is valid: it is made at once.
const EXPIRES: Duration = Duration::from_secs(300);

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
    https: bool,
    /// The `Host` of every request: the endpoint's, with the bucket in front
    /// unless it goes in the path.
    authority: String,
    /// What comes before an object's key in the path.
    path: String,
    /// How long a signed request is valid.
    expires: Duration,
}

impl HttpStore for S3 {
    const KIND: &'static str = "s3";

    fn open(config: &[u8]) -> Result<Self, String> {
        S3::new(parse_config(config)?)
    }

    fn request(&self, access: Access, hash: &[u8; 32], now: SystemTime) -> Result<Request, String> {
        Ok(Request {
            https: self.https,
            authority: self.authority.clone(),
            path_and_query: self.presign(access.method(), &key(&self.prefix, hash), now)?,
            headers: Vec::new(),
        })
    }
}

impl S3 {
    fn new(config: Config) -> Result<Self, String> {
        let endpoint = Endpoint::parse(&config.endpoint, false)
            .ok_or_else(|| "endpoint is not a service URL".to_string())?;
        if !plain_name(&config.bucket) {
            return Err("bucket is not a bucket's name".to_string());
        }
        let (authority, path) = if config.path_style {
            (endpoint.authority, format!("/{}/", config.bucket))
        } else {
            (
                format!("{}.{}", config.bucket, endpoint.authority),
                "/".to_string(),
            )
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
            https: endpoint.https,
            authority,
            path,
            expires: EXPIRES,
        })
    }

    /// The path and query that make `method` on the object at `key`, signed
    /// as of `now`.
    fn presign(&self, method: &str, key: &str, now: SystemTime) -> Result<String, String> {
        let failed = || "the request could not be signed".to_string();
        let path = encode_path(&format!("{}{key}", self.path));
        let scheme = if self.https { "https" } else { "http" };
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
}

type Plugin = eryx_store_http::Plugin<S3>;
eryx_store_http::bindings::export!(Plugin with_types_in eryx_store_http::bindings);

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
        let path = s3.presign("GET", "test.txt", example_time()).unwrap();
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
        let path = s3.presign("GET", "test.txt", example_time()).unwrap();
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
        let get = s3
            .request(Access::Get, &[0xab; 32], example_time())
            .unwrap();
        let put = s3
            .request(Access::Put, &[0xab; 32], example_time())
            .unwrap();
        assert!(!get.https);
        assert_eq!(get.authority, "127.0.0.1:9000");
        assert!(get.headers.is_empty());
        let expected = format!("/examplebucket/tenant%201/home/{}?", "ab".repeat(32));
        assert!(get.path_and_query.starts_with(&expected), "{get:?}");
        // The session token goes with the request, and survives the URL.
        assert_eq!(
            query(&get.path_and_query)["X-Amz-Security-Token"],
            "to/ken+="
        );
        // The method is signed: a URL to fetch is not one to store.
        assert_ne!(
            query(&get.path_and_query)["X-Amz-Signature"],
            query(&put.path_and_query)["X-Amz-Signature"]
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
        for bucket in ["", "a/b", ".."] {
            let result = S3::new(Config {
                bucket: bucket.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{bucket:?}");
        }
    }
}
