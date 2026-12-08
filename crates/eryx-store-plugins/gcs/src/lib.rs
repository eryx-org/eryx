//! An eryx object-store plugin for Google Cloud Storage.
//!
//! The request's config is JSON:
//!
//! ```json
//! {"bucket": "disks", "prefix": "tenant-1/", "access_token": "ya29....",
//!  "endpoint": "https://storage.googleapis.com"}
//! ```
//!
//! `endpoint` may be left out; another one is a regional or private
//! endpoint's, or an emulator's. Each request is a `GET` or `PUT` of
//! `endpoint/bucket/key` (Cloud Storage's XML API) made over the host's
//! `wasi:http`, with the token as `Authorization: Bearer`. Nothing is signed
//! here.
//!
//! The token is all that keeps the plugin to the disk's part of the bucket,
//! so downscope it to the prefix with a Credential Access Boundary: one rule,
//! for `//storage.googleapis.com/projects/_/buckets/BUCKET`, with the
//! permissions `inRole:roles/storage.objectUser` (for a layer,
//! `inRole:roles/storage.objectViewer`) on the condition
//! `resource.name.startsWith('projects/_/buckets/BUCKET/objects/PREFIX')`.
//! Cloud Storage counts storing an object again as deleting it, which
//! `roles/storage.objectCreator` doesn't allow. Its HMAC keys, which the S3
//! plugin could sign with, belong to an account and can't be narrowed to a
//! prefix.

use std::time::SystemTime;

use eryx_store_http::{
    Access, Endpoint, HttpStore, Request, encode_path, key, parse_config, plain_name,
};

/// Cloud Storage's own endpoint, for a config that names no other.
const ENDPOINT: &str = "https://storage.googleapis.com";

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
    https: bool,
    authority: String,
    /// What comes before an object's key in the path: the endpoint's path
    /// and the bucket.
    path: String,
    prefix: String,
    /// `Bearer` and the token.
    authorization: String,
}

impl HttpStore for Gcs {
    const KIND: &'static str = "gcs";

    fn open(config: &[u8]) -> Result<Self, String> {
        let config: Config = parse_config(config)?;
        let endpoint = config
            .endpoint
            .as_deref()
            .filter(|endpoint| !endpoint.is_empty())
            .unwrap_or(ENDPOINT);
        let endpoint = Endpoint::parse(endpoint, true)
            .ok_or_else(|| "endpoint is not a service URL".to_string())?;
        if !plain_name(&config.bucket) {
            return Err("bucket is not a bucket's name".to_string());
        }
        // One a header can't carry would fail every request.
        let token = &config.access_token;
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("access_token is not an access token".to_string());
        }
        Ok(Self {
            https: endpoint.https,
            authority: endpoint.authority,
            path: format!("{}/{}/", endpoint.path, encode_path(&config.bucket)),
            prefix: config.prefix,
            authorization: format!("Bearer {token}"),
        })
    }

    fn request(
        &self,
        _access: Access,
        hash: &[u8; 32],
        _now: SystemTime,
    ) -> Result<Request, String> {
        Ok(Request {
            https: self.https,
            authority: self.authority.clone(),
            path_and_query: format!("{}{}", self.path, encode_path(&key(&self.prefix, hash))),
            headers: vec![("authorization", self.authorization.clone())],
        })
    }
}

type Plugin = eryx_store_http::Plugin<Gcs>;
eryx_store_http::bindings::export!(Plugin with_types_in eryx_store_http::bindings);

#[cfg(test)]
mod tests {
    use super::*;

    fn open(config: &str) -> Result<Gcs, String> {
        Gcs::open(config.as_bytes())
    }

    fn request(gcs: &Gcs, access: Access, hash: [u8; 32]) -> Request {
        gcs.request(access, &hash, SystemTime::now()).unwrap()
    }

    #[test]
    fn every_request_carries_the_token() {
        let gcs = open(
            r#"{"bucket": "example-bucket", "prefix": "tenant 1/home/",
                "access_token": "ya29.a-token"}"#,
        )
        .unwrap();
        for access in [Access::Get, Access::Put] {
            let request = request(&gcs, access, [0xab; 32]);
            // The bucket in the path, the key encoded, and no query.
            assert_eq!(
                request,
                Request {
                    https: true,
                    authority: "storage.googleapis.com".to_string(),
                    path_and_query: format!("/example-bucket/tenant%201/home/{}", "ab".repeat(32)),
                    headers: vec![("authorization", "Bearer ya29.a-token".to_string())],
                }
            );
        }
    }

    #[test]
    fn an_endpoint_may_have_a_port_and_a_path() {
        let gcs = open(
            r#"{"endpoint": "http://127.0.0.1:4443/storage/", "bucket": "b",
                "access_token": "t"}"#,
        )
        .unwrap();
        let request = request(&gcs, Access::Get, [0xcd; 32]);
        assert!(!request.https);
        assert_eq!(request.authority, "127.0.0.1:4443");
        assert_eq!(
            request.path_and_query,
            format!("/storage/b/{}", "cd".repeat(32))
        );
    }

    #[test]
    fn refuses_a_config_it_cant_use_and_quotes_none_of_it() {
        let token = "ya29.the-token";
        for (config, refusal) in [
            (
                r#"{"bucket": "b"}"#.to_string(),
                "the config has no access_token",
            ),
            (
                format!(r#"{{"access_token": "{token}"}}"#),
                "the config has no bucket",
            ),
            (
                format!(r#"{{"bucket": "b", "access_token": "{token}", "region": "x"}}"#),
                "the config has a field of the wrong type, or one this kind of store doesn't take",
            ),
            (
                format!(r#"{{"bucket": "a/b", "access_token": "{token}"}}"#),
                "bucket is not a bucket's name",
            ),
            (
                format!(
                    r#"{{"bucket": "b", "endpoint": "storage.googleapis.com", "access_token": "{token}"}}"#
                ),
                "endpoint is not a service URL",
            ),
            (
                format!(
                    r#"{{"bucket": "b", "endpoint": "https://user:pass@storage.googleapis.com", "access_token": "{token}"}}"#
                ),
                "endpoint is not a service URL",
            ),
            (
                r#"{"bucket": "b", "access_token": "a token\nwith a line"}"#.to_string(),
                "access_token is not an access token",
            ),
        ] {
            let Err(error) = open(&config) else {
                panic!("{config} was taken");
            };
            assert!(error.starts_with(refusal), "{config}: {error}");
            assert!(
                !error.contains(token) && !error.contains("a line"),
                "{error}"
            );
        }
    }
}
