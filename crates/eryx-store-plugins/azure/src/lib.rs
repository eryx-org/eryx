//! An eryx object-store plugin for Azure Blob Storage.
//!
//! The request's config is JSON:
//!
//! ```json
//! {"endpoint": "https://myaccount.blob.core.windows.net", "container": "disks",
//!  "prefix": "tenant-1/", "sas_token": "sv=...&sig=..."}
//! ```
//!
//! `endpoint` is the account's Blob service, or Azurite's
//! `http://127.0.0.1:10000/devstoreaccount1`. `sas_token` is a shared access
//! signature (SAS): its query string, with or without the `?` before it.
//! Each request is a `GET` or `PUT` of the blob `endpoint/container/key`
//! made over the host's `wasi:http`, with the SAS as its query, as the client
//! sent it. Nothing is signed here.
//!
//! The SAS is all that keeps the plugin to the disk's part of the
//! container, so make it short-lived and scope it to the prefix: a user
//! delegation SAS for the directory the prefix names (`sr=d`, with `sdd` its
//! number of segments, 2 for `tenant-12/home/`) with the permissions `rw`
//! (for a layer, `r`). A directory SAS covers whole segments, so end the
//! prefix with `/`.

use std::time::SystemTime;

use eryx_store_http::{
    Access, Endpoint, HttpStore, Request, encode_path, key, parse_config, plain_name,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    endpoint: String,
    container: String,
    #[serde(default)]
    prefix: String,
    sas_token: String,
}

struct Azure {
    https: bool,
    authority: String,
    /// What comes before a blob's name in the path: the endpoint's path and
    /// the container.
    path: String,
    prefix: String,
    /// The SAS, without its `?`.
    sas: String,
}

/// Whether `sas` is a query string as it goes in a URL, with a signature.
fn is_sas(sas: &str) -> bool {
    sas.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~%!$&'()*+,;=:@/".contains(&b))
        && sas
            .split('&')
            .any(|pair| pair.strip_prefix("sig=").is_some_and(|sig| !sig.is_empty()))
}

impl HttpStore for Azure {
    const KIND: &'static str = "azure";

    fn open(config: &[u8]) -> Result<Self, String> {
        let config: Config = parse_config(config)?;
        let endpoint = Endpoint::parse(&config.endpoint, true)
            .ok_or_else(|| "endpoint is not a service URL".to_string())?;
        if !plain_name(&config.container) {
            return Err("container is not a container's name".to_string());
        }
        let sas = config
            .sas_token
            .strip_prefix('?')
            .unwrap_or(&config.sas_token);
        if !is_sas(sas) {
            return Err(
                "sas_token is not a shared access signature's query string (sv=...&sig=...)"
                    .to_string(),
            );
        }
        Ok(Self {
            https: endpoint.https,
            authority: endpoint.authority,
            path: format!("{}/{}/", endpoint.path, encode_path(&config.container)),
            prefix: config.prefix,
            sas: sas.to_string(),
        })
    }

    fn request(
        &self,
        access: Access,
        hash: &[u8; 32],
        _now: SystemTime,
    ) -> Result<Request, String> {
        let headers = match access {
            Access::Get => Vec::new(),
            // Azure won't guess which kind of blob a `PUT` makes.
            Access::Put => vec![("x-ms-blob-type", "BlockBlob".to_string())],
        };
        Ok(Request {
            https: self.https,
            authority: self.authority.clone(),
            // The SAS as it was sent: encoding it again would change what
            // was signed.
            path_and_query: format!(
                "{}{}?{}",
                self.path,
                encode_path(&key(&self.prefix, hash)),
                self.sas
            ),
            headers,
        })
    }
}

type Plugin = eryx_store_http::Plugin<Azure>;
eryx_store_http::bindings::export!(Plugin with_types_in eryx_store_http::bindings);

#[cfg(test)]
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

    fn request(azure: &Azure, access: Access, hash: [u8; 32]) -> Request {
        azure.request(access, &hash, SystemTime::now()).unwrap()
    }

    #[test]
    fn every_request_carries_the_signature() {
        let azure = open(&config(
            "https://myaccount.blob.core.windows.net",
            "tenant 1/home/",
            SAS,
        ))
        .unwrap();
        let get = request(&azure, Access::Get, [0xab; 32]);
        // The container in the path, the name encoded, and the SAS as it
        // was sent.
        assert_eq!(
            get,
            Request {
                https: true,
                authority: "myaccount.blob.core.windows.net".to_string(),
                path_and_query: format!("/disks/tenant%201/home/{}?{SAS}", "ab".repeat(32)),
                headers: Vec::new(),
            }
        );
        // A blob that is stored is a block blob.
        let put = request(&azure, Access::Put, [0xab; 32]);
        assert_eq!(put.path_and_query, get.path_and_query);
        assert_eq!(put.headers, [("x-ms-blob-type", "BlockBlob".to_string())]);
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
        let get = request(&azure, Access::Get, [0xcd; 32]);
        assert!(!get.https);
        assert_eq!(get.authority, "127.0.0.1:10000");
        assert_eq!(
            get.path_and_query,
            format!("/devstoreaccount1/disks/{}?{SAS}", "cd".repeat(32))
        );
    }

    #[test]
    fn refuses_a_config_it_cant_use_and_quotes_none_of_it() {
        let endpoint = "https://myaccount.blob.core.windows.net";
        for (config, refusal) in [
            (
                config("myaccount.blob.core.windows.net", "", SAS),
                "endpoint is not a service URL",
            ),
            (
                config(&format!("{endpoint}/?sv=1"), "", SAS),
                "endpoint is not a service URL",
            ),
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
                config(endpoint, "", &format!("{endpoint}/disks?{SAS}")),
                "sas_token is not a shared access signature",
            ),
            (
                config(endpoint, "", &format!("{SAS}#x")),
                "sas_token is not a shared access signature",
            ),
            (
                format!(
                    r#"{{"endpoint": "{endpoint}", "container": "a/b", "sas_token": "{SAS}"}}"#
                ),
                "container is not a container's name",
            ),
            (
                format!(r#"{{"endpoint": "{endpoint}", "sas_token": "{SAS}"}}"#),
                "the config has no container",
            ),
        ] {
            let Err(error) = open(&config) else {
                panic!("{config} was taken");
            };
            assert!(error.starts_with(refusal), "{config}: {error}");
            assert!(!error.contains("bm90LWEtc2lnbmF0dXJl"), "{error}");
        }
    }
}
