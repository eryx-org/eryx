//! Requests for blobs in Azure Blob Storage, with a shared access signature
//! the caller sent.
//!
//! A shared access signature (SAS) is a query string that authorizes
//! requests for the blobs of a container, or for those under a prefix (a
//! user delegation SAS with `sr=d`): it is how a part of a container is
//! handed over. Each request carries it as it was sent; nothing is signed
//! here.

use crate::http::{SignedRequest, UrlSigner, encode_path, plain_name, service_url};
use crate::objects::{Access, ObjectError, ObjectRef};

/// Where a disk's objects are in Azure Blob Storage, and the signature to
/// reach them.
///
/// Scope the signature to the prefix: it is all that stands between this
/// process and the rest of the container.
#[derive(Clone)]
pub struct AzureConfig {
    /// The account's Blob service URL: `https://ACCOUNT.blob.core.windows.net`,
    /// or Azurite's `http://127.0.0.1:10000/devstoreaccount1`.
    pub endpoint: String,
    /// The container.
    pub container: String,
    /// What comes before an object's hash in its blob name: an object's name
    /// is the prefix followed by its hash in lowercase hex. A SAS scoped to a
    /// prefix covers whole parts of a path, so end it with `/`.
    pub prefix: String,
    /// The SAS: its query string, `sv=...&sig=...`, with or without the `?`.
    pub sas_token: String,
}

impl std::fmt::Debug for AzureConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureConfig")
            .field("endpoint", &self.endpoint)
            .field("container", &self.container)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

/// Requests for blobs in Azure Blob Storage, each carrying the shared access
/// signature the caller sent.
pub struct AzureSigner {
    /// The container's URL, with a slash after it.
    container_url: String,
    prefix: String,
    /// The SAS, without its `?`.
    sas: String,
}

impl std::fmt::Debug for AzureSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureSigner")
            .field("container_url", &self.container_url)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl AzureSigner {
    /// A signer for `config`.
    ///
    /// # Errors
    ///
    /// If the endpoint is not an `http` or `https` URL with a host and
    /// without a query, the container has a slash in it, or the SAS is not
    /// a query string with a signature (`sig`).
    pub fn new(config: AzureConfig) -> Result<Self, ObjectError> {
        let Some(endpoint) = service_url(&config.endpoint) else {
            return Err(ObjectError::Failed(
                "Azure endpoint: not a service URL".to_string(),
            ));
        };
        if !plain_name(&config.container) {
            return Err(ObjectError::Failed(
                "Azure container: not a container's name".to_string(),
            ));
        }
        let sas = config
            .sas_token
            .strip_prefix('?')
            .unwrap_or(&config.sas_token);
        if !is_sas(sas) {
            return Err(ObjectError::Failed(
                "Azure SAS: not a shared access signature".to_string(),
            ));
        }
        Ok(Self {
            container_url: format!("{endpoint}/{}/", encode_path(&config.container)),
            prefix: config.prefix,
            sas: sas.to_string(),
        })
    }
}

/// Whether `sas` is a query string as it goes in a URL, with a signature.
fn is_sas(sas: &str) -> bool {
    sas.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
        && url::form_urlencoded::parse(sas.as_bytes())
            .any(|(name, value)| name == "sig" && !value.is_empty())
}

#[async_trait::async_trait]
impl UrlSigner for AzureSigner {
    async fn sign(
        &self,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<SignedRequest>, ObjectError> {
        let headers = match access {
            Access::Get => Vec::new(),
            // Azure refuses a Put Blob that doesn't say which kind of blob
            // it makes.
            Access::Put => vec![("x-ms-blob-type".to_string(), "BlockBlob".to_string())],
        };
        Ok(objects
            .iter()
            .map(|object| {
                let name = format!("{}{}", self.prefix, hex::encode(object.hash));
                SignedRequest {
                    url: format!("{}{}?{}", self.container_url, encode_path(&name), self.sas),
                    headers: headers.clone(),
                    // Its expiry is the caller's to keep: `se` says when.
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

    /// A user delegation SAS for the prefix `tenant 1/home`, as Azure's
    /// tools write one (the signature is not a real one).
    const SAS: &str = "sv=2025-07-05&sr=d&sdd=2&sp=rw&se=2026-12-08T12%3A00%3A00Z\
                       &skoid=0&sktid=0&skt=2026-12-08T00%3A00%3A00Z\
                       &ske=2026-12-09T00%3A00%3A00Z&sks=b&skv=2025-07-05\
                       &sig=bm90LWEtc2lnbmF0dXJl%2B%2F%3D";

    fn config() -> AzureConfig {
        AzureConfig {
            endpoint: "https://myaccount.blob.core.windows.net".to_string(),
            container: "disks".to_string(),
            prefix: "tenant 1/home/".to_string(),
            sas_token: SAS.to_string(),
        }
    }

    #[tokio::test]
    async fn every_request_carries_the_signature() {
        let signer = AzureSigner::new(config()).unwrap();
        let objects = [ObjectRef::to_get([0xab; 32]), ObjectRef::to_get([0x01; 32])];
        let gets = signer.sign(Access::Get, &objects).await.unwrap();
        assert_eq!(gets.len(), 2);
        // The container in the path, the name encoded, and the SAS as it
        // was sent: encoding it again would change what was signed.
        assert_eq!(
            gets[0].url,
            format!(
                "https://myaccount.blob.core.windows.net/disks/tenant%201/home/{}?{SAS}",
                "ab".repeat(32)
            )
        );
        assert!(gets[1].url.contains(&"01".repeat(32)));
        assert!(gets.iter().all(|get| get.headers.is_empty()));
        // A Put Blob makes a block blob.
        let puts = signer
            .sign(
                Access::Put,
                &[ObjectRef {
                    hash: [0xab; 32],
                    len: 7,
                }],
            )
            .await
            .unwrap();
        assert_eq!(puts[0].url, gets[0].url);
        assert_eq!(
            puts[0].headers,
            [("x-ms-blob-type".to_string(), "BlockBlob".to_string())]
        );
    }

    /// Azurite has the account in the path, and a SAS may come with the `?`
    /// it is often written with.
    #[tokio::test]
    async fn an_endpoint_may_have_a_path_and_a_sas_its_question_mark() {
        let signer = AzureSigner::new(AzureConfig {
            endpoint: "http://127.0.0.1:10000/devstoreaccount1/".to_string(),
            prefix: String::new(),
            sas_token: format!("?{SAS}"),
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
                "http://127.0.0.1:10000/devstoreaccount1/disks/{}?{SAS}",
                "cd".repeat(32)
            )
        );
    }

    #[test]
    fn refuses_what_is_not_a_store() {
        for endpoint in [
            "myaccount.blob.core.windows.net",
            "ftp://myaccount.blob.core.windows.net",
            "https://myaccount.blob.core.windows.net/?sv=1",
            "https://",
        ] {
            let result = AzureSigner::new(AzureConfig {
                endpoint: endpoint.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{endpoint}");
        }
        for container in ["", ".", "a/b"] {
            let result = AzureSigner::new(AzureConfig {
                container: container.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{container}");
        }
        for sas in [
            "",
            "?",
            "sv=2025-07-05&sr=d&sp=rw",
            "sv=2025-07-05&sig=",
            // The whole URL a portal hands out, not its query.
            &format!("https://myaccount.blob.core.windows.net/disks?{SAS} "),
            "sv=1&sig=a#b",
        ] {
            let result = AzureSigner::new(AzureConfig {
                sas_token: sas.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{sas}");
        }
    }

    #[test]
    fn debug_output_holds_no_signature() {
        let config = config();
        let printed = format!("{config:?} {:?}", AzureSigner::new(config.clone()).unwrap());
        assert!(printed.contains("myaccount"));
        assert!(!printed.contains("sig=") && !printed.contains("bm90LWEtc2lnbmF0dXJl"));
    }
}
