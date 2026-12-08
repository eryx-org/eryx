//! A store plugin that misbehaves as its config asks: what eryx-server's
//! tests hold the host's limits to. Not one to use.
//!
//! Its config is one word, and a base URL after it for `ok`:
//!
//! - `ok BASE`: a request for each object, `BASE/NAME?access=..&len=..&now=..`,
//!   with an `x-test` header.
//! - `refuse`, `refuse-long`: refuse to open, briefly or at length.
//! - `open-loop`, `open-trap`: never return from opening, or trap in it.
//! - `loop`, `grow`, `trap`: on signing, never return, take memory until
//!   none is left, or trap.
//! - `short`: a request fewer than it was asked for.
//! - `file-url`, `bad-header`, `long-url`, `many-headers`: requests the
//!   host must not make.

#![deny(unsafe_code)]

use std::hint::black_box;

use eryx_store_plugin::{Access, Object, SignedRequest, Signer};

/// A store that does what its config said.
#[derive(Debug)]
pub struct Misbehaving {
    mode: String,
    base: String,
}

impl Signer for Misbehaving {
    fn open(config: &[u8]) -> Result<Self, String> {
        let config = std::str::from_utf8(config).map_err(|_| "not UTF-8".to_string())?;
        let (mode, base) = config.split_once(' ').unwrap_or((config, ""));
        match mode {
            "refuse" => Err("this store is refused".to_string()),
            "refuse-long" => Err(format!("refused\n{}", "x".repeat(100_000))),
            "open-loop" => loop {
                black_box(());
            },
            "open-trap" => std::process::abort(),
            _ => Ok(Self {
                mode: mode.to_string(),
                base: base.to_string(),
            }),
        }
    }

    fn sign(
        &self,
        access: Access,
        objects: &[Object],
        now: u64,
    ) -> Result<Vec<SignedRequest>, String> {
        let request = |object: &Object| SignedRequest {
            url: format!(
                "{}/{}?access={}&len={}&now={now}",
                self.base,
                object.name(),
                access.method(),
                object.len
            ),
            headers: vec![("x-test".to_string(), "1".to_string())],
            valid_for_ms: Some(30_000),
        };
        let mut signed: Vec<SignedRequest> = objects.iter().map(request).collect();
        match self.mode.as_str() {
            "loop" => loop {
                black_box(());
            },
            "grow" => {
                // Memory taken, not written, so that the limit on memory
                // is reached before the one on fuel.
                let mut held: Vec<Vec<u8>> = Vec::new();
                loop {
                    held.push(black_box(Vec::with_capacity(1 << 20)));
                }
            }
            "trap" => std::process::abort(),
            "short" => {
                signed.pop();
            }
            "file-url" => signed[0].url = "file:///etc/passwd".to_string(),
            "bad-header" => {
                signed[0].headers = vec![("x-test".to_string(), "a\r\nb: c".to_string())]
            }
            "long-url" => signed[0].url = format!("http://127.0.0.1/{}", "a".repeat(1 << 20)),
            "many-headers" => {
                signed[0].headers = (0..1000)
                    .map(|i| (format!("x-{i}"), "1".to_string()))
                    .collect();
            }
            _ => {}
        }
        Ok(signed)
    }
}

/// The plugin, as the component exports it.
#[cfg(target_arch = "wasm32")]
type Plugin = eryx_store_plugin::Plugin<Misbehaving>;
#[cfg(target_arch = "wasm32")]
eryx_store_plugin::bindings::export!(Plugin with_types_in eryx_store_plugin::bindings);
