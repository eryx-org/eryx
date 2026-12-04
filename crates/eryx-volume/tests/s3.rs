//! `S3Signer` and `HttpObjects` against an S3 service that checks
//! signatures. Not run by default: it needs one.
//!
//! ```text
//! ERYX_VOLUME_TEST_S3_ENDPOINT=http://127.0.0.1:4566 \
//! ERYX_VOLUME_TEST_S3_BUCKET=eryx-volume-test \
//! ERYX_VOLUME_TEST_S3_ACCESS_KEY_ID=... ERYX_VOLUME_TEST_S3_SECRET_ACCESS_KEY=... \
//!     cargo test -p eryx-volume --test s3 -- --ignored
//! ```
//!
//! The bucket must exist. `ERYX_VOLUME_TEST_S3_REGION` defaults to
//! `us-east-1`; the bucket goes in the path, as S3-compatible services want.

#![cfg(feature = "http")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use eryx_volume::{
    Access, Device, Geometry, Hash, HttpObjects, ObjectError, ObjectRef, ObjectStore, S3Config,
    S3Signer, UrlSigner, Volume, VolumeOptions,
};

fn config() -> S3Config {
    let var = |name: &str| {
        std::env::var(format!("ERYX_VOLUME_TEST_S3_{name}"))
            .unwrap_or_else(|_| panic!("ERYX_VOLUME_TEST_S3_{name} is not set"))
    };
    // Each run under a prefix of its own, as each tenant would be.
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    S3Config {
        endpoint: var("ENDPOINT"),
        region: std::env::var("ERYX_VOLUME_TEST_S3_REGION").unwrap_or("us-east-1".to_string()),
        bucket: var("BUCKET"),
        prefix: format!("tests/run {run}/"),
        access_key_id: var("ACCESS_KEY_ID"),
        secret_access_key: var("SECRET_ACCESS_KEY"),
        session_token: std::env::var("ERYX_VOLUME_TEST_S3_SESSION_TOKEN").ok(),
        path_style: true,
        expires: Duration::from_secs(300),
        bind_content: false,
    }
}

fn objects(config: S3Config) -> HttpObjects {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    HttpObjects::new(
        reqwest::Client::new(),
        Arc::new(S3Signer::new(config).unwrap()),
    )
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
#[ignore = "needs an S3 service: see the top of this file"]
async fn objects_round_trip_through_s3() {
    let config = config();
    let store = objects(config.clone());
    let (hash, data) = object(1, 300_000);

    assert!(matches!(store.get(&hash).await, Err(ObjectError::NotFound)));
    store.put(&hash, data.clone()).await.unwrap();
    assert_eq!(store.get(&hash).await.unwrap(), data);
    // A batch signed in one go.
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

    // The service checks what it is sent: with another secret the same
    // requests are refused, and a URL signed to fetch does not store.
    let wrong = objects(S3Config {
        secret_access_key: format!("{}x", config.secret_access_key),
        ..config.clone()
    });
    let refused = wrong.get(&hash).await.unwrap_err().to_string();
    assert_eq!(refused, "object store: GET: HTTP 403");
    let refused = wrong
        .put(&hash, data.clone())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refused, "object store: PUT: HTTP 403");
    let signer = S3Signer::new(config).unwrap();
    let fetch = signer
        .sign(Access::Get, &[ObjectRef::to_get(hash)])
        .await
        .unwrap()
        .remove(0);
    let status = reqwest::Client::new()
        .put(&fetch.url)
        .body(data)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 403);
}

/// A `PUT` signed for an object's bytes stores those bytes and no others:
/// what a caller that signs for a volume relies on to keep every object
/// under the name its bytes hash to, whoever holds the URL.
#[tokio::test]
#[ignore = "needs an S3 service: see the top of this file"]
async fn a_bound_put_stores_only_its_bytes() {
    let config = S3Config {
        bind_content: true,
        ..config()
    };
    let store = objects(config.clone());
    let (hash, data) = object(7, 70_000);
    store.put(&hash, data.clone()).await.unwrap();
    assert_eq!(store.get(&hash).await.unwrap(), data);

    // The same URL and headers with other bytes of the same length, and
    // with bytes of another length.
    let signer = S3Signer::new(config).unwrap();
    let (other_hash, other) = object(8, 70_000);
    assert_ne!(hash, other_hash);
    for body in [other.clone(), other.slice(..60_000)] {
        let (name, _) = object(9, 70_000);
        let signed = signer
            .sign(
                Access::Put,
                &[ObjectRef {
                    hash: name,
                    len: 70_000,
                }],
            )
            .await
            .unwrap()
            .remove(0);
        let mut request = reqwest::Client::new().put(&signed.url).body(body);
        for (header, value) in &signed.headers {
            if header != "content-length" {
                request = request.header(header, value);
            }
        }
        let status = request.send().await.unwrap().status();
        assert!(status.is_client_error(), "{status}");
        assert!(matches!(store.get(&name).await, Err(ObjectError::NotFound)));
    }
}

#[tokio::test]
#[ignore = "needs an S3 service: see the top of this file"]
async fn a_volume_lives_in_s3() {
    let store: Arc<dyn ObjectStore> = Arc::new(objects(config()));
    let geometry = Geometry {
        chunk_max: (1 << 20) + 1,
        chunk_count: 4096,
    };
    let mut volume = Volume::create(store.clone(), geometry, VolumeOptions::default());
    let chunks: Vec<(u32, Bytes)> = (0..40u32)
        .map(|i| (i * 3, object(i as u8, 20_000 + 30_000 * (i as usize % 7)).1))
        .collect();
    for (index, data) in &chunks {
        volume.put(*index, data.clone()).await.unwrap();
    }
    // A megabyte and a byte: the largest chunk the volume takes.
    let largest = object(99, (1 << 20) + 1).1;
    volume.put(4095, largest.clone()).await.unwrap();
    volume.flush().await.unwrap();
    let first = volume.finish().await.unwrap();
    assert_eq!(first.stats.object_puts, 41 + 3);
    let root = first.root.unwrap();

    // A second run, on a worker that has none of it.
    let mut volume = Volume::open(store.clone(), root, VolumeOptions::default())
        .await
        .unwrap();
    for (index, data) in &chunks {
        assert_eq!(&volume.get(*index).await.unwrap().unwrap(), data);
    }
    assert_eq!(volume.get(4095).await.unwrap().unwrap(), largest);
    assert_eq!(volume.get(1).await.unwrap(), None);
    volume.put(1, object(100, 5000).1).await.unwrap();
    volume.discard(0, 1).await.unwrap();
    volume.flush().await.unwrap();
    let second = volume.finish().await.unwrap();
    assert_eq!(second.base, Some(root));
    assert_eq!(second.stats.chunks_dirty, 2);

    let mut volume = Volume::open(store, second.root.unwrap(), VolumeOptions::default())
        .await
        .unwrap();
    assert_eq!(volume.get(0).await.unwrap(), None);
    assert_eq!(volume.get(1).await.unwrap().unwrap(), object(100, 5000).1);
    assert_eq!(&volume.get(3).await.unwrap().unwrap(), &chunks[1].1);
}
