//! What every eryx store plugin shares.
//!
//! A store plugin is a component that exports `eryx:object-store/authorizer`
//! (eryx-server's `wit-object-store`) and imports nothing. The host names
//! each object and makes every request; a plugin turns those names into
//! requests a store will take, from a client's config. Here are the
//! bindings, the [`Authorizer`] trait that is all a plugin implements, and what
//! each needs to make a URL of a config: [`Config`], [`Endpoint`],
//! [`encode_path`].
//!
//! A plugin implements [`Authorizer`] and exports it:
//!
//! ```ignore
//! type Plugin = eryx_store_plugin::Plugin<MyStore>;
//! eryx_store_plugin::bindings::export!(Plugin with_types_in eryx_store_plugin::bindings);
//! ```

#![deny(unsafe_code)]

use std::marker::PhantomData;

/// The `eryx:object-store` bindings, and the `export!` macro a plugin
/// exports its [`Plugin`] with.
#[allow(missing_docs)]
pub mod bindings {
    // The generated glue moves bytes in and out of linear memory.
    #![allow(unsafe_code, clippy::all)]

    wit_bindgen::generate!({
        world: "eryx:object-store/store-plugin",
        path: "../../eryx-server/wit-object-store",
        pub_export_macro: true,
        export_macro_name: "export",
    });
}

use bindings::exports::eryx::object_store::authorizer as wit;

/// What a batch of requests is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Fetching objects: a `GET` of each URL.
    Get,
    /// Storing them: a `PUT` of each URL, with the object's bytes as body.
    Put,
}

impl Access {
    /// The HTTP method of a request for this.
    #[must_use]
    pub fn method(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
        }
    }
}

/// An object a request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Object {
    /// The SHA-256 of its bytes, which is its name.
    pub hash: [u8; 32],
    /// How many bytes it holds, for one about to be stored; 0 for one
    /// about to be fetched.
    pub len: u64,
}

impl Object {
    /// Its name as stores have it: the hash in lowercase hex.
    #[must_use]
    pub fn name(&self) -> String {
        hex(&self.hash)
    }
}

/// A request the store will take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedRequest {
    /// Where to send it: an `http` or `https` URL.
    pub url: String,
    /// Headers to send with it, beside `Host` and `Content-Length`.
    pub headers: Vec<(String, String)>,
    /// How long after the time it was authorized for the request can still be
    /// made, in milliseconds, if known.
    pub valid_for_ms: Option<u64>,
}

/// A store plugin: where one disk's objects are and the credential for
/// them, made from a client's config, and the requests for them.
pub trait Authorizer: Sized + 'static {
    /// The store `config` describes. A refusal must not quote the config:
    /// it goes back to the client and into the server's log.
    ///
    /// # Errors
    ///
    /// If the config doesn't describe a store this plugin reaches.
    fn open(config: &[u8]) -> Result<Self, String>;

    /// A request for each of `objects`, in the same order, to be made at
    /// `now` (seconds since the Unix epoch).
    ///
    /// # Errors
    ///
    /// If the requests can't be made. Nothing in the error may quote the
    /// config.
    fn authorize(
        &self,
        access: Access,
        objects: &[Object],
        now: u64,
    ) -> Result<Vec<AuthorizedRequest>, String>;
}

/// A [`Authorizer`] as the component exports it.
#[derive(Debug)]
pub struct Plugin<S>(PhantomData<S>);

/// A store opened by an [`Authorizer`], as the component's resource.
#[derive(Debug)]
pub struct Store<S>(S);

impl<S: Authorizer> wit::Guest for Plugin<S> {
    type Store = Store<S>;
}

impl<S: Authorizer> wit::GuestStore for Store<S> {
    fn open(config: Vec<u8>) -> Result<wit::Store, String> {
        S::open(&config).map(|store| wit::Store::new(Store(store)))
    }

    fn authorize(
        &self,
        access: wit::Access,
        objects: Vec<wit::Object>,
        now: u64,
    ) -> Result<Vec<wit::AuthorizedRequest>, String> {
        let access = match access {
            wit::Access::Get => Access::Get,
            wit::Access::Put => Access::Put,
        };
        let objects = objects
            .into_iter()
            .map(|object| {
                let hash = object
                    .hash
                    .try_into()
                    .map_err(|_| "an object's name is not 32 bytes".to_string())?;
                Ok(Object {
                    hash,
                    len: object.len,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let authorized = self.0.authorize(access, &objects, now)?;
        Ok(authorized
            .into_iter()
            .map(|request| wit::AuthorizedRequest {
                url: request.url,
                headers: request.headers,
                valid_for_ms: request.valid_for_ms,
            })
            .collect())
    }
}

/// A client's config for a store: a JSON object whose fields are read by
/// name. No refusal quotes what the config holds, as it holds credentials.
#[derive(Debug)]
pub struct Config(serde_json::Map<String, serde_json::Value>);

impl Config {
    /// `config` as a JSON object with no fields but `fields`.
    ///
    /// # Errors
    ///
    /// If it isn't one.
    pub fn parse(config: &[u8], fields: &[&str]) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_slice(config).map_err(|e| {
            format!(
                "the config is not JSON (line {}, column {})",
                e.line(),
                e.column()
            )
        })?;
        let serde_json::Value::Object(map) = value else {
            return Err("the config is not a JSON object".to_string());
        };
        if map.keys().any(|name| !fields.contains(&name.as_str())) {
            return Err(format!(
                "the config has a field this plugin doesn't take; it takes {}",
                fields.join(", ")
            ));
        }
        Ok(Self(map))
    }

    /// The string `field`, if the config has one.
    ///
    /// # Errors
    ///
    /// If `field` is there and not a string.
    pub fn string(&self, field: &str) -> Result<Option<&str>, String> {
        match self.0.get(field) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(value)) => Ok(Some(value)),
            Some(_) => Err(format!("{field} must be a string")),
        }
    }

    /// The string `field`, which the config must have and not leave empty.
    ///
    /// # Errors
    ///
    /// If it is missing, empty or not a string.
    pub fn required(&self, field: &str) -> Result<&str, String> {
        match self.string(field)? {
            Some(value) if !value.is_empty() => Ok(value),
            _ => Err(format!("{field} is required")),
        }
    }

    /// The boolean `field`, if the config has one.
    ///
    /// # Errors
    ///
    /// If `field` is there and not a boolean.
    pub fn bool(&self, field: &str) -> Result<Option<bool>, String> {
        match self.0.get(field) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(format!("{field} must be true or false")),
        }
    }

    /// The whole number `field`, if the config has one.
    ///
    /// # Errors
    ///
    /// If `field` is there and not a whole number of at least 0.
    pub fn u64(&self, field: &str) -> Result<Option<u64>, String> {
        match self.0.get(field) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{field} must be a whole number")),
        }
    }
}

/// A store's URL from a client's config, checked: `http` or `https`, a host
/// and maybe a port, and a path where one is allowed. It has no user name,
/// query or fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `http` or `https`.
    pub scheme: &'static str,
    /// The host as a client states it in `Host`: in lowercase, with the
    /// port only if it isn't the scheme's own.
    pub authority: String,
    /// What follows the host, without a slash at its end: empty, or such
    /// as `/devstoreaccount1`.
    pub path: String,
}

impl Endpoint {
    /// `endpoint` checked, with a path only if `path` allows one.
    #[must_use]
    pub fn parse(endpoint: &str, path: bool) -> Option<Self> {
        let (scheme, rest) = match endpoint.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => ("https", rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => ("http", rest),
            _ => return None,
        };
        let (authority, rest) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let rest = rest.trim_end_matches('/');
        // A path goes into every URL as it is, so it must be one already.
        let plain = rest
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\'));
        if !plain || (!path && !rest.is_empty()) {
            return None;
        }
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => {
                let (address, port) = v6.split_once(']')?;
                let ok = !address.is_empty()
                    && address.bytes().all(|b| b.is_ascii_hexdigit() || b == b':');
                (ok.then(|| format!("[{address}]"))?, port)
            }
            None => {
                let at = authority.find(':').unwrap_or(authority.len());
                let (host, port) = authority.split_at(at);
                let ok = !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
                (ok.then(|| host.to_string())?, port)
            }
        };
        let port = match port.strip_prefix(':') {
            None if port.is_empty() => None,
            Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                Some(digits.parse::<u16>().ok().filter(|port| *port != 0)?)
            }
            _ => return None,
        };
        let default = if scheme == "https" { 443 } else { 80 };
        let host = host.to_ascii_lowercase();
        let authority = match port {
            Some(port) if port != default => format!("{host}:{port}"),
            _ => host,
        };
        Some(Self {
            scheme,
            authority,
            path: rest.to_string(),
        })
    }

    /// The endpoint as a URL, without a slash at its end.
    #[must_use]
    pub fn url(&self) -> String {
        format!("{}://{}{}", self.scheme, self.authority, self.path)
    }
}

/// Whether `name` can be a bucket's or a container's: one part of a URL's
/// path, which an object's name follows.
#[must_use]
pub fn plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/')
}

/// Percent-encode a path as object stores want it in a URL: everything but
/// letters, digits, `-_.~` and the slashes between its parts.
#[must_use]
pub fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `bytes` in lowercase hex.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_held_to_a_service_url() {
        let parsed = |endpoint: &str, path: bool| Endpoint::parse(endpoint, path).map(|e| e.url());
        assert_eq!(
            parsed("https://S3.eu-west-1.AmazonAWS.com/", false).unwrap(),
            "https://s3.eu-west-1.amazonaws.com"
        );
        // A port the scheme implies is not part of the host a client sends.
        assert_eq!(
            parsed("https://storage.googleapis.com:443", false).unwrap(),
            "https://storage.googleapis.com"
        );
        assert_eq!(
            parsed("HTTP://127.0.0.1:9000", false).unwrap(),
            "http://127.0.0.1:9000"
        );
        assert_eq!(
            parsed("http://[::1]:10000", false).unwrap(),
            "http://[::1]:10000"
        );
        assert_eq!(
            parsed("http://127.0.0.1:10000/devstoreaccount1/", true).unwrap(),
            "http://127.0.0.1:10000/devstoreaccount1"
        );
        for endpoint in [
            "s3.amazonaws.com",
            "ftp://s3.amazonaws.com",
            "https://",
            "https://user:pass@s3.amazonaws.com",
            "https://s3.amazonaws.com/?x=1",
            "https://s3.amazonaws.com#x",
            "https://s3.amazonaws.com:0",
            "https://s3.amazonaws.com:99999",
            "https://s3.amazonaws.com:x",
            "https://s3 amazonaws.com",
            "https://s3.amazonaws.com/a b",
        ] {
            assert_eq!(parsed(endpoint, true), None, "{endpoint}");
        }
        assert_eq!(parsed("https://s3.amazonaws.com/bucket", false), None);
    }

    #[test]
    fn a_config_refusal_quotes_nothing_of_it() {
        let secret = "wJalrXUtnFEMI-the-secret";
        for config in [
            format!("{{\"secret\": \"{secret}\""),
            format!("[\"{secret}\"]"),
            format!("{{\"{secret}\": 1}}"),
        ] {
            let error = Config::parse(config.as_bytes(), &["secret"]).unwrap_err();
            assert!(!error.contains(secret), "{error}");
        }
        let config = Config::parse(
            format!("{{\"secret\": 7, \"flag\": \"{secret}\"}}").as_bytes(),
            &["secret", "flag"],
        )
        .unwrap();
        for error in [
            config.string("secret").unwrap_err(),
            config.bool("flag").unwrap_err(),
            config.u64("flag").unwrap_err(),
            config.required("missing").unwrap_err(),
        ] {
            assert!(!error.contains(secret) && !error.contains('7'), "{error}");
        }
    }

    #[test]
    fn paths_are_encoded_as_stores_want_them() {
        assert_eq!(encode_path("tenant 1/home/a+b"), "tenant%201/home/a%2Bb");
        assert_eq!(hex(&[0xab, 0x01]), "ab01");
        assert!(plain_name("disks") && !plain_name("a/b") && !plain_name(".."));
    }
}
