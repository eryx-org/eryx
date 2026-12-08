//! A store plugin against a real store: objects round trip through it, a
//! disk lives in it, and the store refuses a config the credential wasn't
//! made for. Not run by default: it needs a store, and a credential for it.
//! After Tom's in #1324, which ran the S3 plugin against versitygw and the
//! Azure one against Azurite.
//!
//! ```text
//! ERYX_TEST_STORE_PLUGIN=s3 \
//! ERYX_TEST_STORE_CONFIG='{"endpoint": "http://127.0.0.1:7070", "region": "us-east-1",
//!   "bucket": "eryx-disk-test", "prefix": "tests/", "access_key_id": "...",
//!   "secret_access_key": "...", "path_style": true}' \
//! ERYX_TEST_STORE_OUTSIDE='{...the same, with another prefix or bucket...}' \
//!     cargo nextest run -p eryx-server --test store_plugins_live --run-ignored only
//! ```
//!
//! The plugin is one of crates/eryx-store-plugins by kind (built on first
//! use), or the path of a component. The config is a JSON object whose
//! `prefix` the tests add one of their own to, so that each run keeps its
//! objects apart. `ERYX_TEST_STORE_OUTSIDE` is a config the credential
//! wasn't made for (another prefix, bucket or container, or a forged
//! signature), for the test that the store refuses it. The plugin may reach
//! any host and any address: point it only at a store of your own.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use bytes::Bytes;
use eryx_disk::{
    Device, Disk, DiskOptions, Geometry, Hash, ObjectError, ObjectStore, PluginObjects,
    PluginPolicy, StorePlugin,
};
use sha2::{Digest, Sha256};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set: see the top of this file"))
}

fn plugin() -> StorePlugin {
    let plugin = var("ERYX_TEST_STORE_PLUGIN");
    let component = if common::STORE_PLUGINS.contains(&plugin.as_str()) {
        common::store_plugin_component(&plugin).to_vec()
    } else {
        std::fs::read(&plugin).unwrap()
    };
    StorePlugin::new(
        &component,
        eryx_server::disks::plugin_client(),
        PluginPolicy::default(),
    )
    .unwrap()
}

/// The objects `config` (a JSON object) reaches, under a prefix of this
/// run's own below the config's.
async fn objects(config: &str, test: &str) -> PluginObjects {
    let mut config: serde_json::Value = serde_json::from_str(config).unwrap();
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let prefix = config["prefix"].as_str().unwrap_or_default().to_string();
    config["prefix"] = format!("{prefix}{test}-{run}/").into();
    plugin()
        .open(config.to_string().into_bytes())
        .await
        .unwrap()
}

/// Bytes named by their SHA-256, as every object is.
fn object(seed: u8, len: usize) -> (Hash, Bytes) {
    let data: Vec<u8> = (0..len)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed)
        .collect();
    (Sha256::digest(&data).into(), data.into())
}

#[tokio::test]
#[ignore = "needs a store and a credential for it: see the top of this file"]
async fn objects_round_trip_through_the_store() {
    let store = objects(&var("ERYX_TEST_STORE_CONFIG"), "objects").await;
    let (hash, data) = object(1, 300_000);

    assert!(matches!(store.get(&hash).await, Err(ObjectError::NotFound)));
    store.put(&hash, data.clone()).await.unwrap();
    assert_eq!(store.get(&hash).await.unwrap(), data);
    // Stored again, as an upload that is tried again may be.
    store.put(&hash, data.clone()).await.unwrap();
    // A batch, in one call each way.
    let batch: Vec<(Hash, Bytes)> = (2..12)
        .map(|seed| object(seed, 1000 * seed as usize))
        .collect();
    let stored = store.put_many(batch.clone()).await.unwrap();
    assert!(stored.iter().all(Result::is_ok), "{stored:?}");
    let fetched = store
        .get_many(batch.iter().map(|(hash, _)| *hash).collect())
        .await
        .unwrap();
    for ((_, data), got) in batch.iter().zip(fetched) {
        assert_eq!(&got.unwrap(), data);
    }
}

#[tokio::test]
#[ignore = "needs a store and a credential for it: see the top of this file"]
async fn a_disk_lives_in_the_store() {
    let store: Arc<dyn ObjectStore> =
        Arc::new(objects(&var("ERYX_TEST_STORE_CONFIG"), "disk").await);
    let geometry = Geometry {
        chunk_max: (1 << 20) + 1,
        chunk_count: 4096,
    };
    let mut disk = Disk::create(store.clone(), geometry, DiskOptions::default());
    let chunks: Vec<(u32, Bytes)> = (0..40u32)
        .map(|i| (i * 3, object(i as u8, 20_000 + 30_000 * (i as usize % 7)).1))
        .collect();
    for (index, data) in &chunks {
        disk.put(*index, data.clone()).await.unwrap();
    }
    // A megabyte and a byte: the largest chunk the disk takes.
    let largest = object(99, (1 << 20) + 1).1;
    disk.put(4095, largest.clone()).await.unwrap();
    disk.flush().await.unwrap();
    let root = disk.finish().await.unwrap().root.unwrap();

    // A second run, on a worker that has none of it.
    let mut disk = Disk::open(store, root, DiskOptions::default())
        .await
        .unwrap();
    for (index, data) in &chunks {
        assert_eq!(&disk.get(*index).await.unwrap().unwrap(), data);
    }
    assert_eq!(disk.get(4095).await.unwrap().unwrap(), largest);
    assert_eq!(disk.get(1).await.unwrap(), None);
}

#[tokio::test]
#[ignore = "needs a store and a credential for it: see the top of this file"]
async fn the_store_refuses_what_the_credential_was_not_made_for() {
    let outside = objects(&var("ERYX_TEST_STORE_OUTSIDE"), "outside").await;
    let (hash, data) = object(3, 1000);
    let refused = outside.put(&hash, data).await.unwrap_err();
    assert_eq!(refused.to_string(), "object store: PUT: HTTP 403");
    let refused = outside.get(&hash).await.unwrap_err();
    assert_eq!(refused.to_string(), "object store: GET: HTTP 403");
}
