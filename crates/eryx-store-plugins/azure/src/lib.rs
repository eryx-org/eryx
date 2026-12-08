//! The Azure Blob Storage store plugin: requests for a disk's objects as
//! blobs, each carrying a shared access signature (SAS) the client sent.
//!
//! Its config is a JSON object:
//!
//! | Field | What |
//! | --- | --- |
//! | `endpoint` | The account's Blob service URL: `https://ACCOUNT.blob.core.windows.net`, or Azurite's `http://127.0.0.1:10000/devstoreaccount1`. |
//! | `container` | The container. |
//! | `prefix` | What comes before an object's hash in its blob name, such as `tenant-12/home/`. Optional. |
//! | `sas_token` | The SAS: its query string, `sv=...&sig=...`, with or without the `?` before it. |
//!
//! A SAS is a query string that authorizes requests for a container's
//! blobs, or for those under a prefix. It is all that keeps the server to
//! the disk's part of the container, so make it short-lived and scope it to
//! the prefix: a user delegation SAS for the prefix (`sr=d`, with `sdd` its
//! number of path segments, 2 for `tenant-12/home/`) with the permissions
//! `rw` (for a layer, `r`). A prefix-scoped SAS covers whole path segments,
//! so end the prefix with `/`.

#![deny(unsafe_code)]

use eryx_store_plugin::{
    Access, AuthorizedRequest, Authorizer, Config, Endpoint, Object, encode_path, plain_name,
};

/// The fields a config may have.
const FIELDS: [&str; 4] = ["endpoint", "container", "prefix", "sas_token"];

/// A disk's objects in Azure Blob Storage, and the signature to reach them.
pub struct Azure {
    /// The container's URL, with a slash after it.
    container_url: String,
    prefix: String,
    /// The SAS, without its `?`.
    sas: String,
}

impl std::fmt::Debug for Azure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Azure")
            .field("container_url", &self.container_url)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

/// Whether `sas` is a query string as it goes in a URL, with a signature.
fn is_sas(sas: &str) -> bool {
    sas.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
        && sas
            .split('&')
            .any(|pair| pair.strip_prefix("sig=").is_some_and(|sig| !sig.is_empty()))
}

impl Authorizer for Azure {
    fn open(config: &[u8]) -> Result<Self, String> {
        let config = Config::parse(config, &FIELDS)?;
        let endpoint = Endpoint::parse(config.required("endpoint")?, true)
            .ok_or_else(|| "endpoint must be the service's URL, http or https".to_string())?;
        let container = config.required("container")?;
        if !plain_name(container) {
            return Err("container is not a container's name".to_string());
        }
        let sas = config.required("sas_token")?;
        let sas = sas.strip_prefix('?').unwrap_or(sas);
        if !is_sas(sas) {
            return Err(
                "sas_token is not a shared access signature's query string (sv=...&sig=...)"
                    .to_string(),
            );
        }
        Ok(Self {
            container_url: format!("{}/{}/", endpoint.url(), encode_path(container)),
            prefix: config.string("prefix")?.unwrap_or_default().to_string(),
            sas: sas.to_string(),
        })
    }

    fn authorize(
        &self,
        access: Access,
        objects: &[Object],
        _now: u64,
    ) -> Result<Vec<AuthorizedRequest>, String> {
        let headers = match access {
            Access::Get => Vec::new(),
            // Azure refuses a Put Blob that doesn't say which kind of blob
            // it makes.
            Access::Put => vec![("x-ms-blob-type".to_string(), "BlockBlob".to_string())],
        };
        Ok(objects
            .iter()
            .map(|object| {
                let name = format!("{}{}", self.prefix, object.name());
                AuthorizedRequest {
                    url: format!("{}{}?{}", self.container_url, encode_path(&name), self.sas),
                    headers: headers.clone(),
                    // Its expiry is the caller's to keep: `se` says when.
                    valid_for_ms: None,
                }
            })
            .collect())
    }
}

/// The plugin, as the component exports it.
#[cfg(target_arch = "wasm32")]
type Plugin = eryx_store_plugin::Plugin<Azure>;
#[cfg(target_arch = "wasm32")]
eryx_store_plugin::bindings::export!(Plugin with_types_in eryx_store_plugin::bindings);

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

    fn config(endpoint: &str, prefix: &str, sas: &str) -> String {
        format!(
            r#"{{"endpoint": "{endpoint}", "container": "disks", "prefix": "{prefix}",
                "sas_token": "{sas}"}}"#
        )
    }

    fn open(config: &str) -> Result<Azure, String> {
        Azure::open(config.as_bytes())
    }

    #[test]
    fn every_request_carries_the_signature() {
        let azure = open(&config(
            "https://myaccount.blob.core.windows.net",
            "tenant 1/home/",
            SAS,
        ))
        .unwrap();
        let get = |hash| Object { hash, len: 0 };
        let gets = azure
            .authorize(Access::Get, &[get([0xab; 32]), get([0x01; 32])], 0)
            .unwrap();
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
        let puts = azure
            .authorize(
                Access::Put,
                &[Object {
                    hash: [0xab; 32],
                    len: 7,
                }],
                0,
            )
            .unwrap();
        assert_eq!(puts[0].url, gets[0].url);
        assert_eq!(
            puts[0].headers,
            [("x-ms-blob-type".to_string(), "BlockBlob".to_string())]
        );
    }

    /// Azurite has the account in the path, and a SAS may come with the `?`
    /// it is often written with.
    #[test]
    fn an_endpoint_may_have_a_path_and_a_sas_its_question_mark() {
        let azure = open(&config(
            "http://127.0.0.1:10000/devstoreaccount1/",
            "",
            &format!("?{SAS}"),
        ))
        .unwrap();
        let requests = azure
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
            format!(
                "http://127.0.0.1:10000/devstoreaccount1/disks/{}?{SAS}",
                "cd".repeat(32)
            )
        );
    }

    #[test]
    fn refuses_a_config_it_cant_use_and_quotes_none_of_it() {
        let endpoint = "https://myaccount.blob.core.windows.net";
        for (config, error) in [
            (config("myaccount.blob.core.windows.net", "", SAS), "endpoint must be"),
            (config(&format!("{endpoint}/?sv=1"), "", SAS), "endpoint must be"),
            (
                config(endpoint, "", "sv=2025-07-05&sr=d&sp=rw"),
                "sas_token is not a shared access signature",
            ),
            (
                config(endpoint, "", "sv=2025-07-05&sig="),
                "sas_token is not a shared access signature",
            ),
            // The whole URL a portal hands out, not its query.
            (
                config(endpoint, "", &format!("{endpoint}/disks?{SAS} ")),
                "sas_token is not a shared access signature",
            ),
            (
                config(endpoint, "", &format!("{SAS}#x")),
                "sas_token is not a shared access signature",
            ),
            (
                r#"{"endpoint": "https://a.blob.core.windows.net", "container": "a/b", "sas_token": "sig=x"}"#
                    .to_string(),
                "container is not a container's name",
            ),
        ] {
            let refused = open(&config).unwrap_err();
            assert!(refused.contains(error), "{config}: {refused}");
            assert!(!refused.contains("bm90LWEtc2lnbmF0dXJl"), "{refused}");
        }
        let azure = open(&config(endpoint, "", SAS)).unwrap();
        let printed = format!("{azure:?}");
        assert!(printed.contains("myaccount") && !printed.contains("sig="));
    }
}
