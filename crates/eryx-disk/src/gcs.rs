//! Requests for objects in Google Cloud Storage, with a token the caller
//! sent.
//!
//! Through the XML API: a `GET` or `PUT` of `endpoint/bucket/name`, with the
//! token as `Authorization: Bearer`. The token is what keeps a disk to its
//! part of a bucket: an OAuth 2.0 access token downscoped with a Credential
//! Access Boundary whose condition names the prefix. HMAC keys, which the
//! XML API takes as AWS signatures ([`S3Signer`](crate::S3Signer) makes
//! them), belong to an account and can't be narrowed to a prefix.

use crate::http::{SignedRequest, UrlSigner, encode_path, plain_name, service_url};
use crate::objects::{Access, ObjectError, ObjectRef};

/// The service's URL, for a caller that names no other.
pub const GCS_ENDPOINT: &str = "https://storage.googleapis.com";

/// Where a disk's objects are in Cloud Storage, and the token to reach them.
///
/// Downscope the token to the prefix: it is all that stands between this
/// process and the rest of the bucket.
#[derive(Clone)]
pub struct GcsConfig {
    /// The service's URL, without a bucket: [`GCS_ENDPOINT`], a regional or
    /// private endpoint's, or an emulator's.
    pub endpoint: String,
    /// The bucket.
    pub bucket: String,
    /// What comes before an object's hash in its name: an object's name is
    /// the prefix followed by its hash in lowercase hex.
    pub prefix: String,
    /// An OAuth 2.0 access token, sent with every request.
    pub access_token: String,
}

impl std::fmt::Debug for GcsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcsConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

/// Requests for objects in Cloud Storage, each carrying the token the
/// caller sent. Nothing is signed here.
pub struct GcsSigner {
    /// The bucket's URL, with a slash after it.
    bucket_url: String,
    prefix: String,
    /// `Bearer` and the token.
    authorization: String,
}

impl std::fmt::Debug for GcsSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcsSigner")
            .field("bucket_url", &self.bucket_url)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl GcsSigner {
    /// A signer for `config`.
    ///
    /// # Errors
    ///
    /// If the endpoint is not an `http` or `https` URL with a host and
    /// without a query, or the bucket has a slash in it.
    pub fn new(config: GcsConfig) -> Result<Self, ObjectError> {
        let Some(endpoint) = service_url(&config.endpoint) else {
            return Err(ObjectError::Failed(
                "Cloud Storage endpoint: not a service URL".to_string(),
            ));
        };
        if !plain_name(&config.bucket) {
            return Err(ObjectError::Failed(
                "Cloud Storage bucket: not a bucket's name".to_string(),
            ));
        }
        Ok(Self {
            bucket_url: format!("{endpoint}/{}/", encode_path(&config.bucket)),
            prefix: config.prefix,
            authorization: format!("Bearer {}", config.access_token),
        })
    }
}

#[async_trait::async_trait]
impl UrlSigner for GcsSigner {
    async fn sign(
        &self,
        _access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        Ok(objects
            .iter()
            .map(|object| {
                let name = format!("{}{}", self.prefix, hex::encode(object.hash));
                SignedRequest {
                    url: format!("{}{}", self.bucket_url, encode_path(&name)),
                    headers: vec![("authorization".to_string(), self.authorization.clone())],
                    // A token doesn't say when it runs out.
                    valid_for: None,
                }
            })
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn config() -> GcsConfig {
        GcsConfig {
            endpoint: GCS_ENDPOINT.to_string(),
            bucket: "example-bucket".to_string(),
            prefix: "tenant 1/home/".to_string(),
            access_token: "ya29.a-token".to_string(),
        }
    }

    #[tokio::test]
    async fn every_request_carries_the_token() {
        let signer = GcsSigner::new(config()).unwrap();
        let objects = [
            ObjectRef {
                hash: [0xab; 32],
                len: 7,
            },
            ObjectRef::to_get([0x01; 32]),
        ];
        for access in [Access::Get, Access::Put] {
            let signed = signer.sign(access, &objects).await.unwrap();
            assert_eq!(signed.len(), 2);
            // The bucket in the path, the name encoded, and no query.
            assert_eq!(
                signed[0].url,
                format!(
                    "https://storage.googleapis.com/example-bucket/tenant%201/home/{}",
                    "ab".repeat(32)
                )
            );
            assert!(signed[1].url.ends_with(&"01".repeat(32)));
            for request in &signed {
                assert_eq!(
                    request.headers,
                    [(
                        "authorization".to_string(),
                        "Bearer ya29.a-token".to_string()
                    )]
                );
                assert_eq!(request.valid_for, None);
            }
        }
    }

    #[tokio::test]
    async fn an_endpoint_may_have_a_port_and_a_path() {
        let signer = GcsSigner::new(GcsConfig {
            endpoint: "http://127.0.0.1:4443/storage/".to_string(),
            prefix: String::new(),
            ..config()
        })
        .unwrap();
        let signed = signer
            .sign(Access::Get, &[ObjectRef::to_get([0xcd; 32])])
            .await
            .unwrap();
        assert_eq!(
            signed[0].url,
            format!(
                "http://127.0.0.1:4443/storage/example-bucket/{}",
                "cd".repeat(32)
            )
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
            let result = GcsSigner::new(GcsConfig {
                endpoint: endpoint.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{endpoint}");
        }
        for bucket in ["", "..", "a/b"] {
            let result = GcsSigner::new(GcsConfig {
                bucket: bucket.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{bucket}");
        }
    }

    #[test]
    fn debug_output_holds_no_token() {
        let config = config();
        let printed = format!("{config:?} {:?}", GcsSigner::new(config.clone()).unwrap());
        assert!(printed.contains("example-bucket"));
        assert!(!printed.contains("ya29"));
    }
}
