//! An eryx object-store plugin for Google Cloud Storage.
//!
//! The request's config is JSON:
//!
//! ```json
//! {"bucket": "disks", "prefix": "tenant-1/", "access_token": "ya29...",
//!  "endpoint": "https://storage.googleapis.com"}
//! ```
//!
//! `endpoint` is optional: a regional or private endpoint's URL, or an
//! emulator's. Requests go to the XML API, `endpoint/bucket/name`, with the
//! token as `Authorization: Bearer`. The token is what keeps a disk to its
//! part of a bucket: downscope it with a Credential Access Boundary whose
//! condition names the prefix. Cloud Storage's HMAC keys, which the S3
//! plugin could use, belong to an account and can't be narrowed to a
//! prefix.

use eryx_store_http::{Endpoint, Error, Prepared, Target, encode_path, object_name, plain_name};

/// The service's URL, for a config that names no other.
const GCS_ENDPOINT: &str = "https://storage.googleapis.com";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    endpoint: Option<String>,
    bucket: String,
    #[serde(default)]
    prefix: String,
    access_token: String,
}

struct Gcs {
    endpoint: Endpoint,
    prefix: String,
    /// `Bearer` and the token.
    authorization: String,
}

struct Plugin;

impl eryx_store_http::Guest for Plugin {
    type Store = eryx_store_http::Store<Gcs>;
}

eryx_store_http::export!(Plugin);

impl Target for Gcs {
    const NAME: &'static str = "gcs";

    fn open(config: &[u8]) -> Result<Self, String> {
        Self::new(eryx_store_http::config(Self::NAME, config)?)
    }

    fn request(&self, _put: bool, hash: &[u8; 32]) -> Result<Prepared, Error> {
        Ok(Prepared {
            scheme: self.endpoint.scheme.clone(),
            authority: self.endpoint.authority.clone(),
            path_and_query: format!(
                "{}/{}",
                self.endpoint.path,
                encode_path(&object_name(&self.prefix, hash))
            ),
            headers: vec![("authorization".to_string(), self.authorization.clone())],
        })
    }
}

impl Gcs {
    fn new(config: Config) -> Result<Self, String> {
        let mut endpoint = Endpoint::parse(
            "gcs",
            config.endpoint.as_deref().unwrap_or(GCS_ENDPOINT),
            true,
        )?;
        if !plain_name(&config.bucket) {
            return Err("gcs: bucket is not a bucket's name".to_string());
        }
        // One a header can't carry would fail every request.
        let token = &config.access_token;
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("gcs: access_token is not an access token".to_string());
        }
        endpoint.path = format!("{}/{}", endpoint.path, encode_path(&config.bucket));
        Ok(Self {
            endpoint,
            prefix: config.prefix,
            authorization: format!("Bearer {token}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            endpoint: None,
            bucket: "example-bucket".to_string(),
            prefix: "tenant 1/home/".to_string(),
            access_token: "ya29.a-token".to_string(),
        }
    }

    #[test]
    fn every_request_carries_the_token() {
        let gcs = Gcs::new(config()).unwrap();
        for put in [false, true] {
            let request = gcs.request(put, &[0xab; 32]).unwrap();
            assert_eq!(request.authority, "storage.googleapis.com");
            // The bucket in the path, the name encoded, and no query.
            assert_eq!(
                request.path_and_query,
                format!("/example-bucket/tenant%201/home/{}", "ab".repeat(32))
            );
            assert_eq!(
                request.headers,
                [(
                    "authorization".to_string(),
                    "Bearer ya29.a-token".to_string()
                )]
            );
        }
    }

    #[test]
    fn an_endpoint_may_have_a_port_and_a_path() {
        let gcs = Gcs::new(Config {
            endpoint: Some("http://127.0.0.1:4443/storage/".to_string()),
            prefix: String::new(),
            ..config()
        })
        .unwrap();
        let request = gcs.request(false, &[0xcd; 32]).unwrap();
        assert_eq!(request.authority, "127.0.0.1:4443");
        assert_eq!(
            request.path_and_query,
            format!("/storage/example-bucket/{}", "cd".repeat(32))
        );
    }

    #[test]
    fn refuses_what_is_not_a_store() {
        for endpoint in [
            "storage.googleapis.com",
            "ftp://storage.googleapis.com",
            "https://storage.googleapis.com/?x=1",
            "https://user:pass@storage.googleapis.com",
            "https://",
        ] {
            let result = Gcs::new(Config {
                endpoint: Some(endpoint.to_string()),
                ..config()
            });
            assert!(result.is_err(), "{endpoint}");
        }
        for bucket in ["", "..", "a/b"] {
            let result = Gcs::new(Config {
                bucket: bucket.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{bucket}");
        }
        for token in ["", "a token", "a\nline"] {
            let Err(refusal) = Gcs::new(Config {
                access_token: token.to_string(),
                ..config()
            }) else {
                panic!("{token:?} was taken");
            };
            assert_eq!(refusal, "gcs: access_token is not an access token");
        }
    }
}
