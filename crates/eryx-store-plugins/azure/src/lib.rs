//! An eryx object-store plugin for Azure Blob Storage.
//!
//! The request's config is JSON:
//!
//! ```json
//! {"endpoint": "https://ACCOUNT.blob.core.windows.net", "container": "disks",
//!  "prefix": "tenant-1/", "sas_token": "sv=...&sig=..."}
//! ```
//!
//! `endpoint` is the account's Blob service URL (Azurite's is
//! `http://127.0.0.1:10000/devstoreaccount1`). `sas_token` is a shared
//! access signature's query string, with or without its `?`: each request
//! carries it as it was sent, and nothing is signed here. It is what keeps a
//! disk to its part of a container: a user delegation SAS scoped to the
//! prefix (`sr=d`), which covers whole parts of a path, so end the prefix
//! with `/`.

use eryx_store_http::{Endpoint, Error, Prepared, Target, encode_path, object_name, plain_name};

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
    endpoint: Endpoint,
    prefix: String,
    /// The SAS, without its `?`.
    sas: String,
}

struct Plugin;

impl eryx_store_http::Guest for Plugin {
    type Store = eryx_store_http::Store<Azure>;
}

eryx_store_http::export!(Plugin);

impl Target for Azure {
    const NAME: &'static str = "azure";

    fn open(config: &[u8]) -> Result<Self, String> {
        Self::new(eryx_store_http::config(Self::NAME, config)?)
    }

    fn request(&self, put: bool, hash: &[u8; 32]) -> Result<Prepared, Error> {
        Ok(Prepared {
            scheme: self.endpoint.scheme.clone(),
            authority: self.endpoint.authority.clone(),
            path_and_query: format!(
                "{}/{}?{}",
                self.endpoint.path,
                encode_path(&object_name(&self.prefix, hash)),
                self.sas
            ),
            // Azure refuses a Put Blob that doesn't say which kind of blob
            // it makes.
            headers: if put {
                vec![("x-ms-blob-type".to_string(), "BlockBlob".to_string())]
            } else {
                Vec::new()
            },
        })
    }
}

impl Azure {
    fn new(config: Config) -> Result<Self, String> {
        let mut endpoint = Endpoint::parse("azure", &config.endpoint, true)?;
        if !plain_name(&config.container) {
            return Err("azure: container is not a container's name".to_string());
        }
        let sas = config
            .sas_token
            .strip_prefix('?')
            .unwrap_or(&config.sas_token);
        if !is_sas(sas) {
            return Err(
                "azure: sas_token is not a shared access signature's query string \
                 (sv=...&sig=...)"
                    .to_string(),
            );
        }
        endpoint.path = format!("{}/{}", endpoint.path, encode_path(&config.container));
        Ok(Self {
            endpoint,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A user delegation SAS for the prefix `tenant 1/home`, as Azure's
    /// tools write one (the signature is not a real one).
    const SAS: &str = "sv=2025-07-05&sr=d&sdd=2&sp=rw&se=2026-12-08T12%3A00%3A00Z\
                       &skoid=0&sktid=0&skt=2026-12-08T00%3A00%3A00Z\
                       &ske=2026-12-09T00%3A00%3A00Z&sks=b&skv=2025-07-05\
                       &sig=bm90LWEtc2lnbmF0dXJl%2B%2F%3D";

    fn config() -> Config {
        Config {
            endpoint: "https://myaccount.blob.core.windows.net".to_string(),
            container: "disks".to_string(),
            prefix: "tenant 1/home/".to_string(),
            sas_token: SAS.to_string(),
        }
    }

    #[test]
    fn every_request_carries_the_signature() {
        let azure = Azure::new(config()).unwrap();
        let get = azure.request(false, &[0xab; 32]).unwrap();
        assert_eq!(get.authority, "myaccount.blob.core.windows.net");
        // The container in the path, the name encoded, and the SAS as it
        // was sent: encoding it again would change what was signed.
        assert_eq!(
            get.path_and_query,
            format!("/disks/tenant%201/home/{}?{SAS}", "ab".repeat(32))
        );
        assert!(get.headers.is_empty());
        // A Put Blob makes a block blob.
        let put = azure.request(true, &[0xab; 32]).unwrap();
        assert_eq!(put.path_and_query, get.path_and_query);
        assert_eq!(
            put.headers,
            [("x-ms-blob-type".to_string(), "BlockBlob".to_string())]
        );
    }

    /// Azurite has the account in the path, and a SAS may come with the `?`
    /// it is often written with.
    #[test]
    fn an_endpoint_may_have_a_path_and_a_sas_its_question_mark() {
        let azure = Azure::new(Config {
            endpoint: "http://127.0.0.1:10000/devstoreaccount1/".to_string(),
            prefix: String::new(),
            sas_token: format!("?{SAS}"),
            ..config()
        })
        .unwrap();
        let request = azure.request(false, &[0xcd; 32]).unwrap();
        assert_eq!(request.authority, "127.0.0.1:10000");
        assert_eq!(
            request.path_and_query,
            format!("/devstoreaccount1/disks/{}?{SAS}", "cd".repeat(32))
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
            let result = Azure::new(Config {
                endpoint: endpoint.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{endpoint}");
        }
        for container in ["", ".", "a/b"] {
            let result = Azure::new(Config {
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
            let result = Azure::new(Config {
                sas_token: sas.to_string(),
                ..config()
            });
            assert!(result.is_err(), "{sas}");
        }
    }
}
