//! `GcsSigner` and `HttpObjects` against Cloud Storage, with tokens
//! downscoped to a prefix as a client makes them for a server. Not run by
//! default: it needs a bucket, and a token that may read and write in it.
//!
//! ```text
//! ERYX_DISK_TEST_GCS_BUCKET=eryx-disk-test \
//! ERYX_DISK_TEST_GCS_TOKEN=$(gcloud auth print-access-token) \
//!     cargo test -p eryx-disk --test gcs -- --ignored
//! ```
//!
//! Each test has Google's Security Token Service downscope the token to a
//! prefix of its own (a Credential Access Boundary), and checks that what it
//! makes reaches that prefix and nothing beside it.
//! `ERYX_DISK_TEST_GCS_ENDPOINT` names an endpoint other than Cloud
//! Storage's.

#![cfg(feature = "http")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use bytes::Bytes;
use eryx_disk::{
    Access, Device, Disk, DiskOptions, GCS_ENDPOINT, GcsConfig, GcsSigner, Geometry, Hash,
    HttpObjects, ObjectError, ObjectRef, ObjectStore,
};

fn var(name: &str) -> String {
    std::env::var(format!("ERYX_DISK_TEST_GCS_{name}"))
        .unwrap_or_else(|_| panic!("ERYX_DISK_TEST_GCS_{name} is not set"))
}

/// A prefix for one run of a test, as each tenant would have one.
fn prefix(test: &str) -> String {
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("tests/{test}-{run}/")
}

fn client() -> reqwest::Client {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    reqwest::Client::new()
}

/// The test's token downscoped to the objects under `prefix`, with no more
/// than `role` allows: what a client hands a server for one disk.
async fn downscope(role: &str, prefix: &str) -> String {
    let bucket = var("BUCKET");
    let boundary = serde_json::json!({
        "accessBoundary": {
            "accessBoundaryRules": [{
                "availablePermissions": [format!("inRole:{role}")],
                "availableResource": format!("//storage.googleapis.com/projects/_/buckets/{bucket}"),
                "availabilityCondition": {
                    "expression": format!(
                        "resource.name.startsWith('projects/_/buckets/{bucket}/objects/{prefix}')"
                    ),
                },
            }],
        },
    });
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        )
        .append_pair(
            "subject_token_type",
            "urn:ietf:params:oauth:token-type:access_token",
        )
        .append_pair(
            "requested_token_type",
            "urn:ietf:params:oauth:token-type:access_token",
        )
        .append_pair("subject_token", &var("TOKEN"))
        .append_pair("options", &boundary.to_string())
        .finish();
    let response = client()
        .post("https://sts.googleapis.com/v1/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.bytes().await.unwrap();
    assert!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&body)
    );
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

/// The objects under `prefix`, reached with `token`.
fn objects(prefix: &str, token: String) -> HttpObjects {
    let config = GcsConfig {
        endpoint: std::env::var("ERYX_DISK_TEST_GCS_ENDPOINT")
            .unwrap_or_else(|_| GCS_ENDPOINT.to_string()),
        bucket: var("BUCKET"),
        prefix: prefix.to_string(),
        access_token: token,
    };
    HttpObjects::new(client(), Arc::new(GcsSigner::new(config).unwrap()))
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
#[ignore = "needs Cloud Storage: see the top of this file"]
async fn objects_round_trip_through_cloud_storage() {
    let prefix = prefix("objects");
    let token = downscope("roles/storage.objectUser", &prefix).await;
    let store = objects(&prefix, token.clone());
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

    // The token reaches nothing beside its prefix, though the names there
    // start the same way.
    let beside = objects(&format!("{}-beside/", prefix.trim_end_matches('/')), token);
    let refused = beside.put(&hash, data.clone()).await.unwrap_err();
    assert_eq!(refused.to_string(), "object store: PUT: HTTP 403");
    let refused = beside.get(&hash).await.unwrap_err();
    assert_eq!(refused.to_string(), "object store: GET: HTTP 403");

    // One for a layer reads, and stores nothing.
    let reader = objects(
        &prefix,
        downscope("roles/storage.objectViewer", &prefix).await,
    );
    assert_eq!(reader.get(&hash).await.unwrap(), data);
    let (other, other_data) = object(99, 1000);
    let refused = reader.put(&other, other_data).await.unwrap_err();
    assert_eq!(refused.to_string(), "object store: PUT: HTTP 403");

    // And a token Cloud Storage doesn't take is refused.
    let unknown = objects(&prefix, "ya29.not-a-token".to_string());
    let refused = unknown.get(&hash).await.unwrap_err().to_string();
    assert!(
        refused == "object store: GET: HTTP 401" || refused == "object store: GET: HTTP 403",
        "{refused}"
    );
}

#[tokio::test]
#[ignore = "needs Cloud Storage: see the top of this file"]
async fn a_disk_lives_in_cloud_storage() {
    let prefix = prefix("disk");
    let token = downscope("roles/storage.objectUser", &prefix).await;
    let store: Arc<dyn ObjectStore> = Arc::new(objects(&prefix, token));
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
    disk.flush().await.unwrap();
    let root = disk.finish().await.unwrap().root.unwrap();

    // A second run, on a worker that has none of it.
    let mut disk = Disk::open(store, root, DiskOptions::default())
        .await
        .unwrap();
    for (index, data) in &chunks {
        assert_eq!(&disk.get(*index).await.unwrap().unwrap(), data);
    }
    assert_eq!(disk.get(1).await.unwrap(), None);
}
