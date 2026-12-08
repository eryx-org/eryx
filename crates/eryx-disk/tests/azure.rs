//! `AzureSigner` and `HttpObjects` against Azure Blob Storage, or Azurite,
//! which checks shared access signatures too. Not run by default: it needs
//! one.
//!
//! ```text
//! ERYX_DISK_TEST_AZURE_ENDPOINT=http://127.0.0.1:10000/devstoreaccount1 \
//! ERYX_DISK_TEST_AZURE_CONTAINER=eryx-disk-test \
//! ERYX_DISK_TEST_AZURE_SAS='sv=...&sp=rw&...&sig=...' \
//!     cargo test -p eryx-disk --test azure -- --ignored
//! ```
//!
//! The container must exist, and the SAS let a client read and write
//! (`sp=rw`) in all of it (`sr=c`) or under `ERYX_DISK_TEST_AZURE_PREFIX`
//! (`sr=d`, with a prefix that ends in `/`; Azurite has no such SAS). The
//! tests keep their objects under that prefix, `tests/` by default, and
//! check that the SAS reaches nothing outside what it was made for.

#![cfg(feature = "http")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use bytes::Bytes;
use eryx_disk::{
    Access, AzureConfig, AzureSigner, Device, Disk, DiskOptions, Geometry, Hash, HttpObjects,
    ObjectError, ObjectRef, ObjectStore,
};

fn var(name: &str) -> String {
    std::env::var(format!("ERYX_DISK_TEST_AZURE_{name}"))
        .unwrap_or_else(|_| panic!("ERYX_DISK_TEST_AZURE_{name} is not set"))
}

/// Where a run of a test keeps its objects, under the SAS's prefix.
fn config(test: &str) -> AzureConfig {
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let prefix = std::env::var("ERYX_DISK_TEST_AZURE_PREFIX").unwrap_or("tests/".to_string());
    AzureConfig {
        endpoint: var("ENDPOINT"),
        container: var("CONTAINER"),
        prefix: format!("{prefix}{test}-{run}/"),
        sas_token: var("SAS"),
    }
}

fn objects(config: AzureConfig) -> HttpObjects {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    HttpObjects::new(
        reqwest::Client::new(),
        Arc::new(AzureSigner::new(config).unwrap()),
    )
}

/// A parameter of the SAS, such as `sr`.
fn sas_param(sas: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(sas.trim_start_matches('?').as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// `sas` with a signature that isn't its own.
fn forged(sas: &str) -> String {
    sas.trim_start_matches('?')
        .split('&')
        .map(|pair| {
            if pair.starts_with("sig=") {
                "sig=bm90LXRoZS1zaWduYXR1cmUtYXQtYWxsLWJ1dC0zMg%3D%3D"
            } else {
                pair
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Bytes named by their SHA-256, as every object is.
fn object(seed: u8, len: usize) -> (Hash, Bytes) {
    use sha2::{Digest, Sha256};
    let data: Vec<u8> = (0..len)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed)
        .collect();
    (Sha256::digest(&data).into(), data.into())
}

#[tokio::test]
#[ignore = "needs Azure Blob Storage or Azurite: see the top of this file"]
async fn objects_round_trip_through_azure() {
    let config = config("objects");
    let store = objects(config.clone());
    let (hash, data) = object(1, 300_000);

    assert!(matches!(store.get(&hash).await, Err(ObjectError::NotFound)));
    store.put(&hash, data.clone()).await.unwrap();
    assert_eq!(store.get(&hash).await.unwrap(), data);
    // Stored again, as an upload that is tried again may be.
    store.put(&hash, data.clone()).await.unwrap();
    // A batch, announced first.
    let batch: Vec<(Hash, Bytes)> = (2..12)
        .map(|seed| object(seed, 1000 * seed as usize))
        .collect();
    let puts: Vec<ObjectRef> = batch
        .iter()
        .map(|(h, data)| ObjectRef::to_put(*h, data))
        .collect();
    let gets: Vec<ObjectRef> = batch.iter().map(|(h, _)| ObjectRef::to_get(*h)).collect();
    store.prepare(Access::Put, &puts).await.unwrap();
    for (hash, data) in &batch {
        store.put(hash, data.clone()).await.unwrap();
    }
    store.prepare(Access::Get, &gets).await.unwrap();
    for (hash, data) in &batch {
        assert_eq!(&store.get(hash).await.unwrap(), data);
    }

    // The service checks the signature: with another one, the same
    // requests are refused.
    let wrong = objects(AzureConfig {
        sas_token: forged(&config.sas_token),
        ..config.clone()
    });
    let refused = wrong.get(&hash).await.unwrap_err().to_string();
    assert_eq!(refused, "object store: GET: HTTP 403");
    let refused = wrong.put(&hash, data.clone()).await.unwrap_err();
    assert_eq!(refused.to_string(), "object store: PUT: HTTP 403");

    // And what it was made for: nothing in another container, and for a
    // prefix, nothing beside it, though the names there start the same way.
    let mut outside = vec![AzureConfig {
        container: format!("{}-elsewhere", config.container),
        ..config.clone()
    }];
    if sas_param(&config.sas_token, "sr").as_deref() == Some("d") {
        let prefix = std::env::var("ERYX_DISK_TEST_AZURE_PREFIX").unwrap();
        outside.push(AzureConfig {
            prefix: format!("{}-beside/", prefix.trim_end_matches('/')),
            ..config.clone()
        });
    }
    for elsewhere in outside {
        let elsewhere = objects(elsewhere);
        let refused = elsewhere.get(&hash).await.unwrap_err().to_string();
        assert_eq!(refused, "object store: GET: HTTP 403");
        let refused = elsewhere.put(&hash, data.clone()).await.unwrap_err();
        assert_eq!(refused.to_string(), "object store: PUT: HTTP 403");
    }
}

#[tokio::test]
#[ignore = "needs Azure Blob Storage or Azurite: see the top of this file"]
async fn a_disk_lives_in_azure() {
    let store: Arc<dyn ObjectStore> = Arc::new(objects(config("disk")));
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
