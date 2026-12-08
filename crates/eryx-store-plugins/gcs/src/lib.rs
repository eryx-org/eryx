//! The Cloud Storage store plugin: requests for a disk's objects in Google
//! Cloud Storage, through its XML API (a `GET` or `PUT` of
//! `endpoint/bucket/name`), each carrying an OAuth 2.0 token the client sent
//! as `Authorization: Bearer`.
//!
//! Its config is a JSON object:
//!
//! | Field | What |
//! | --- | --- |
//! | `endpoint` | The service's URL: a regional or private endpoint's, or an emulator's. Optional, `https://storage.googleapis.com`. |
//! | `bucket` | The bucket. |
//! | `prefix` | What comes before an object's hash in its name, such as `tenant-12/home/`. Optional. |
//! | `access_token` | An OAuth 2.0 access token. |
//!
//! The token is all that keeps the server to the disk's part of the bucket,
//! so downscope it to the prefix with a Credential Access Boundary: one
//! rule, for `//storage.googleapis.com/projects/_/buckets/BUCKET`, with the
//! permissions `inRole:roles/storage.objectUser` (for a layer,
//! `inRole:roles/storage.objectViewer`) on the condition
//! `resource.name.startsWith('projects/_/buckets/BUCKET/objects/PREFIX')`.
//! Cloud Storage counts storing an object again as deleting it, which
//! `roles/storage.objectCreator` doesn't allow. Its HMAC keys, which the
//! S3 plugin could sign with, belong to an account and can't be narrowed
//! to a prefix.

#![deny(unsafe_code)]

use eryx_store_plugin::{
    Access, AuthorizedRequest, Authorizer, Config, Endpoint, Object, encode_path, plain_name,
};

/// The service's URL, for a config that names no other.
pub const GCS_ENDPOINT: &str = "https://storage.googleapis.com";
/// The fields a config may have.
const FIELDS: [&str; 4] = ["endpoint", "bucket", "prefix", "access_token"];

/// A disk's objects in Cloud Storage, and the token to reach them.
pub struct Gcs {
    /// The bucket's URL, with a slash after it.
    bucket_url: String,
    prefix: String,
    /// `Bearer` and the token.
    authorization: String,
}

impl std::fmt::Debug for Gcs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gcs")
            .field("bucket_url", &self.bucket_url)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl Authorizer for Gcs {
    fn open(config: &[u8]) -> Result<Self, String> {
        let config = Config::parse(config, &FIELDS)?;
        let endpoint = config
            .string("endpoint")?
            .filter(|endpoint| !endpoint.is_empty())
            .unwrap_or(GCS_ENDPOINT);
        let endpoint = Endpoint::parse(endpoint, true)
            .ok_or_else(|| "endpoint must be the service's URL, http or https".to_string())?;
        let bucket = config.required("bucket")?;
        if !plain_name(bucket) {
            return Err("bucket is not a bucket's name".to_string());
        }
        let token = config.required("access_token")?;
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("access_token is not a token a header can carry".to_string());
        }
        Ok(Self {
            bucket_url: format!("{}/{}/", endpoint.url(), encode_path(bucket)),
            prefix: config.string("prefix")?.unwrap_or_default().to_string(),
            authorization: format!("Bearer {token}"),
        })
    }

    fn authorize(
        &self,
        _access: Access,
        objects: &[Object],
        _now: u64,
    ) -> Result<Vec<AuthorizedRequest>, String> {
        Ok(objects
            .iter()
            .map(|object| {
                let name = format!("{}{}", self.prefix, object.name());
                AuthorizedRequest {
                    url: format!("{}{}", self.bucket_url, encode_path(&name)),
                    headers: vec![("authorization".to_string(), self.authorization.clone())],
                    // A token doesn't say when it runs out.
                    valid_for_ms: None,
                }
            })
            .collect())
    }
}

/// The plugin, as the component exports it.
#[cfg(target_arch = "wasm32")]
type Plugin = eryx_store_plugin::Plugin<Gcs>;
#[cfg(target_arch = "wasm32")]
eryx_store_plugin::bindings::export!(Plugin with_types_in eryx_store_plugin::bindings);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn open(config: &str) -> Result<Gcs, String> {
        Gcs::open(config.as_bytes())
    }

    #[test]
    fn every_request_carries_the_token() {
        let gcs = open(
            r#"{"bucket": "example-bucket", "prefix": "tenant 1/home/",
                "access_token": "ya29.a-token"}"#,
        )
        .unwrap();
        let objects = [
            Object {
                hash: [0xab; 32],
                len: 7,
            },
            Object {
                hash: [0x01; 32],
                len: 0,
            },
        ];
        for access in [Access::Get, Access::Put] {
            let requests = gcs.authorize(access, &objects, 0).unwrap();
            assert_eq!(requests.len(), 2);
            // The bucket in the path, the name encoded, and no query.
            assert_eq!(
                requests[0].url,
                format!(
                    "https://storage.googleapis.com/example-bucket/tenant%201/home/{}",
                    "ab".repeat(32)
                )
            );
            assert!(requests[1].url.ends_with(&"01".repeat(32)));
            for request in &requests {
                assert_eq!(
                    request.headers,
                    [(
                        "authorization".to_string(),
                        "Bearer ya29.a-token".to_string()
                    )]
                );
                assert_eq!(request.valid_for_ms, None);
            }
        }
    }

    #[test]
    fn an_endpoint_may_have_a_port_and_a_path() {
        let gcs = open(
            r#"{"endpoint": "http://127.0.0.1:4443/storage/", "bucket": "b",
                "access_token": "t"}"#,
        )
        .unwrap();
        let requests = gcs
            .authorize(
                Access::Get,
                &[Object {
                    hash: [0xcd; 32],
                    len: 0,
                }],
                0,
            )
            .unwrap();
        assert_eq!(
            requests[0].url,
            format!("http://127.0.0.1:4443/storage/b/{}", "cd".repeat(32))
        );
    }

    #[test]
    fn refuses_a_config_it_cant_use_and_quotes_none_of_it() {
        let token = "ya29.the-token";
        for (config, error) in [
            (r#"{"bucket": "b"}"#.to_string(), "access_token is required"),
            (
                format!(r#"{{"access_token": "{token}"}}"#),
                "bucket is required",
            ),
            (
                format!(r#"{{"bucket": "a/b", "access_token": "{token}"}}"#),
                "bucket is not a bucket's name",
            ),
            (
                format!(
                    r#"{{"bucket": "b", "endpoint": "storage.googleapis.com", "access_token": "{token}"}}"#
                ),
                "endpoint must be the service's URL",
            ),
            (
                format!(
                    r#"{{"bucket": "b", "endpoint": "https://user:pass@storage.googleapis.com", "access_token": "{token}"}}"#
                ),
                "endpoint must be the service's URL",
            ),
            (
                r#"{"bucket": "b", "access_token": "a token\nwith a line"}"#.to_string(),
                "access_token is not a token a header can carry",
            ),
        ] {
            let refused = open(&config).unwrap_err();
            assert!(refused.contains(error), "{config}: {refused}");
            assert!(
                !refused.contains(token) && !refused.contains("a line"),
                "{refused}"
            );
        }
        let gcs = open(&format!(r#"{{"bucket": "b", "access_token": "{token}"}}"#)).unwrap();
        assert!(!format!("{gcs:?}").contains(token));
    }
}
