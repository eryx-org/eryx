//! What `mount` is given and what `commit` returns, as JSON. Both are the
//! plugin's own: the host passes them between the plugin and whoever mounted
//! it, and never reads them.
//!
//! The config:
//!
//! ```json
//! {"root": "<64 hex digits>" | null, "geometry": {"chunk_max": 1048577, "chunk_count": 65536},
//!  "hot": [0, 1, 7], "stage_bytes": 67108864, "max_chunks": 1048576, "max_chunk_bytes": 4194305}
//! ```
//!
//! Every field may be left out, and an empty config (`{}`, or no bytes at
//! all) is a new disk with the defaults. `geometry` is only for a new disk.
//! The outcome: `{"root": "<hex>" | null, "base": "<hex>" | null, "hot":
//! [...], "stats": {...}}`, where a `null` root means nothing changed.

use eryx_diskfs::Geometry;
use serde::{Deserialize, Serialize};

use crate::disk::{self, Key, Outcome, Stats};

/// A new disk's geometry when the config gives none: 64 GiB in chunks of
/// 1 MiB, plus the byte eryx-diskfs keeps for a chunk's encoding.
pub const GEOMETRY: Geometry = Geometry {
    chunk_max: (1 << 20) + 1,
    chunk_count: 65536,
};

/// A mount's config, parsed.
#[derive(Debug)]
pub struct Config {
    /// The version to open; `None` for a new disk.
    pub root: Option<Key>,
    /// A new disk's geometry.
    pub geometry: Geometry,
    /// How to open the disk. Whether it is read-only is the mount's to say.
    pub options: disk::Options,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    root: Option<String>,
    geometry: Option<RawGeometry>,
    #[serde(default)]
    hot: Vec<u32>,
    stage_bytes: Option<u64>,
    max_chunks: Option<u32>,
    max_chunk_bytes: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGeometry {
    chunk_max: u32,
    chunk_count: u32,
}

impl Config {
    /// Parse a config.
    ///
    /// # Errors
    ///
    /// If it isn't JSON of the shape above, or the root isn't a key.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let raw: Raw = if bytes.is_empty() {
            Raw::default()
        } else {
            serde_json::from_slice(bytes).map_err(|e| format!("bad disk config: {e}"))?
        };
        let defaults = disk::Options::default();
        Ok(Self {
            root: raw.root.as_deref().map(key_from_hex).transpose()?,
            geometry: raw.geometry.map_or(GEOMETRY, |g| Geometry {
                chunk_max: g.chunk_max,
                chunk_count: g.chunk_count,
            }),
            options: disk::Options {
                read_only: false,
                // More than the address space is no limit at all.
                stage_bytes: raw.stage_bytes.map_or(defaults.stage_bytes, |n| {
                    usize::try_from(n).unwrap_or(usize::MAX)
                }),
                max: Geometry {
                    chunk_max: raw.max_chunk_bytes.unwrap_or(defaults.max.chunk_max),
                    chunk_count: raw.max_chunks.unwrap_or(defaults.max.chunk_count),
                },
                hot: raw.hot,
            },
        })
    }
}

#[derive(Serialize)]
struct RawOutcome<'a> {
    root: Option<String>,
    base: Option<String>,
    hot: &'a [u32],
    stats: &'a Stats,
}

/// What a commit returns: the outcome as JSON.
///
/// # Errors
///
/// If it can't be written as JSON, which it always can.
pub fn outcome_json(outcome: &Outcome) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&RawOutcome {
        root: outcome.root.as_ref().map(hex),
        base: outcome.base.as_ref().map(hex),
        hot: &outcome.hot,
        stats: &outcome.stats,
    })
    .map_err(|e| e.to_string())
}

fn hex(key: &Key) -> String {
    key.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn key_from_hex(text: &str) -> Result<Key, String> {
    let bad = || format!("not a disk root: {text:?}");
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if pairs.len() != 32 || !rest.is_empty() {
        return Err(bad());
    }
    let digit = |b: &u8| char::from(*b).to_digit(16).ok_or_else(bad);
    let mut key = [0; 32];
    for (byte, [high, low]) in key.iter_mut().zip(pairs) {
        *byte = (digit(high)? << 4 | digit(low)?) as u8;
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_config_is_a_new_disk_with_the_defaults() {
        for empty in [&b""[..], b"{}"] {
            let config = Config::parse(empty).unwrap();
            assert_eq!(config.root, None);
            assert_eq!(config.geometry, GEOMETRY);
            assert_eq!(config.options.max, disk::Options::default().max);
            assert_eq!(config.options.stage_bytes, 64 << 20);
        }
    }

    #[test]
    fn parses_every_field() {
        let root = "ab".repeat(32);
        let json = format!(
            r#"{{"root": "{root}", "geometry": {{"chunk_max": 4097, "chunk_count": 16}},
                "hot": [3, 1], "stage_bytes": 1024, "max_chunks": 99, "max_chunk_bytes": 5000}}"#
        );
        let config = Config::parse(json.as_bytes()).unwrap();
        assert_eq!(config.root, Some([0xab; 32]));
        assert_eq!(config.geometry.chunk_count, 16);
        assert_eq!(config.options.hot, [3, 1]);
        assert_eq!(config.options.stage_bytes, 1024);
        assert_eq!(
            config.options.max,
            Geometry {
                chunk_max: 5000,
                chunk_count: 99
            }
        );
        assert_eq!(Config::parse(br#"{"root": null}"#).unwrap().root, None);
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        for bad in [
            &br#"{"roots": null}"#[..],
            br#"{"geometry": {"chunk_max": 1, "chunk_count": 1, "x": 1}}"#,
            br#"{"root": "abc"}"#,
            format!(r#"{{"root": "+{}"}}"#, "a".repeat(63)).as_bytes(),
            b"[]",
            b"not json",
        ] {
            assert!(
                Config::parse(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn the_outcome_names_keys_in_hex() {
        let outcome = Outcome {
            root: Some([1; 32]),
            base: None,
            hot: vec![4],
            stats: Stats::default(),
        };
        let json: serde_json::Value =
            serde_json::from_slice(&outcome_json(&outcome).unwrap()).unwrap();
        assert_eq!(json["root"], "01".repeat(32));
        assert_eq!(json["base"], serde_json::Value::Null);
        assert_eq!(json["hot"], serde_json::json!([4]));
        assert_eq!(json["stats"]["rounds"], 0);
        // What a commit returns opens the next mount.
        let next = format!(r#"{{"root": {}}}"#, json["root"]);
        assert_eq!(Config::parse(next.as_bytes()).unwrap().root, Some([1; 32]));
    }
}
