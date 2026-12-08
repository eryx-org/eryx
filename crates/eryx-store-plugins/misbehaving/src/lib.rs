//! A store plugin that misbehaves as its config asks: what eryx-disk's
//! tests hold the host's limits to. Not one to use. After Tom's in #1324.
//!
//! Its config is one word:
//!
//! - `refuse-long`: refuse to open, at length and over many lines.
//! - `open-loop`, `open-trap`: never return from opening, or trap in it.
//! - `loop`, `grow`, `trap`: on a call, never return, take memory until
//!   none is left, or trap.
//! - `long-error`: fail each object at length, over many lines.
//! - `short`: answer for no objects, whatever it was asked.
//! - anything else: hold what is put, and serve it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hint::black_box;

use eryx_store_http::Error;
use eryx_store_http::bindings::exports::eryx::object_store::objects::{self, GuestStore};

struct Misbehaving {
    mode: String,
    held: RefCell<HashMap<Vec<u8>, Vec<u8>>>,
}

struct Plugin;

impl eryx_store_http::Guest for Plugin {
    type Store = Misbehaving;
}

eryx_store_http::export!(Plugin);

impl Misbehaving {
    /// Misbehave as the mode says, on a call.
    fn misbehave(&self) {
        match self.mode.as_str() {
            "loop" => loop {
                black_box(());
            },
            "grow" => {
                let mut held: Vec<Vec<u8>> = Vec::new();
                loop {
                    held.push(black_box(vec![1; 1 << 20]));
                }
            }
            "trap" => std::process::abort(),
            _ => {}
        }
    }

    fn failure(&self) -> Option<Error> {
        (self.mode == "long-error")
            .then(|| Error::Failed(format!("it failed\n{}", "x".repeat(100_000))))
    }
}

impl GuestStore for Misbehaving {
    fn open(config: Vec<u8>) -> Result<objects::Store, String> {
        let mode = String::from_utf8(config).map_err(|_| "not UTF-8".to_string())?;
        match mode.as_str() {
            "refuse-long" => Err(format!("refused\n{}", "x".repeat(100_000))),
            "open-loop" => loop {
                black_box(());
            },
            "open-trap" => std::process::abort(),
            _ => Ok(objects::Store::new(Self {
                mode,
                held: RefCell::default(),
            })),
        }
    }

    async fn get_many(&self, hashes: Vec<Vec<u8>>) -> Vec<Result<Vec<u8>, Error>> {
        self.misbehave();
        if self.mode == "short" {
            return Vec::new();
        }
        hashes
            .iter()
            .map(|hash| match self.failure() {
                Some(failure) => Err(failure),
                None => self.held.borrow().get(hash).cloned().ok_or(Error::NotFound),
            })
            .collect()
    }

    async fn put_many(&self, objects: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<Result<(), Error>> {
        self.misbehave();
        if self.mode == "short" {
            return Vec::new();
        }
        objects
            .into_iter()
            .map(|(hash, data)| match self.failure() {
                Some(failure) => Err(failure),
                None => {
                    self.held.borrow_mut().insert(hash, data);
                    Ok(())
                }
            })
            .collect()
    }
}
