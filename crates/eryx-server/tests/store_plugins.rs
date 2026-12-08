//! Store plugins (`--disk-store-plugin`) as the server hosts them: the
//! plugins in crates/eryx-store-plugins, built on first use (which needs
//! `rustup target add wasm32-unknown-unknown`), and what the host does with
//! a plugin that isn't one, or misbehaves.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{fs_component, store_plugin, store_plugin_component};
use eryx_disk::{Access, Authorizer, ObjectRef};
use eryx_server::disks::StorePlugin;

/// 2026-12-08T12:34:56Z.
fn at() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_796_733_296)
}

/// The query parameter `name` of `url`, as it is written there.
fn param(url: &str, name: &str) -> String {
    let query = url.split_once('?').unwrap().1;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
        .unwrap()
        .to_string()
}

fn to_get(hash: u8) -> ObjectRef {
    ObjectRef::to_get([hash; 32])
}

/// The S3 plugin signs as the AWS SDK for Rust's signer (`aws-sigv4`) did
/// for the same config and the same moment, through the host: the host
/// tells it the time, and passes on what it hands back.
#[tokio::test]
async fn the_s3_plugin_signs_as_the_aws_sdk_does() {
    let plugin = store_plugin("s3").with_clock(at);
    let config = serde_json::json!({
        "endpoint": "https://s3.eu-west-1.amazonaws.com",
        "region": "eu-west-1",
        "bucket": "eryx-disks",
        "prefix": "tenants/12/home/",
        "access_key_id": "ASIAIOSFODNN7EXAMPLE",
        // AWS's published example key, not a credential.
        "secret_access_key": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", // pragma: allowlist secret
        "session_token": "FwoGZXIvYXdzEXAMPLE/token+with=chars",
    });
    let store = plugin.open(config.to_string().as_bytes()).unwrap();
    let object = |len| ObjectRef {
        hash: [0xab; 32],
        len,
    };
    for (access, len, signature) in [
        (
            Access::Get,
            0,
            "5602941cc9c10cd96b1603e9bb9f7092a9914cca331180b8bb839ebe3724d771",
        ),
        (
            Access::Put,
            7,
            "589d414727261907ce14d4a57100fe1856f26adee9864349de157cc39a541033",
        ),
    ] {
        let signed = store
            .authorize(access, &[object(len)])
            .await
            .unwrap()
            .remove(0);
        assert!(
            signed.url.starts_with(&format!(
                "https://eryx-disks.s3.eu-west-1.amazonaws.com/tenants/12/home/{}?",
                "ab".repeat(32)
            )),
            "{access:?}"
        );
        assert_eq!(param(&signed.url, "X-Amz-Signature"), signature);
        assert_eq!(
            param(&signed.url, "X-Amz-Security-Token"),
            "FwoGZXIvYXdzEXAMPLE%2Ftoken%2Bwith%3Dchars"
        );
        assert!(signed.headers.is_empty());
        assert_eq!(signed.valid_for, Some(Duration::from_secs(900)));
    }

    // As many objects as a disk's hot list can name, in one batch.
    let batch: Vec<ObjectRef> = (0..1024u32)
        .map(|i| {
            let mut hash = [0u8; 32];
            hash[..4].copy_from_slice(&i.to_le_bytes());
            ObjectRef::to_get(hash)
        })
        .collect();
    let started = Instant::now();
    let signed = store.authorize(Access::Get, &batch).await.unwrap();
    assert_eq!(signed.len(), 1024);
    assert!(signed[1023].url.contains(&hex::encode(batch[1023].hash)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

/// The Cloud Storage plugin puts its token in a header, the Azure one its
/// signature in the query; each store is an instance of its own.
#[tokio::test]
async fn the_gcs_and_azure_plugins_carry_what_the_client_sent() {
    let gcs = store_plugin("gcs");
    let open = |prefix: &str| {
        gcs.open(
            serde_json::json!({"bucket": "b", "prefix": prefix, "access_token": "ya29.t"})
                .to_string()
                .as_bytes(),
        )
        .unwrap()
    };
    let (one, two) = (open("tenant-1/"), open("tenant-2/"));
    let signed = one
        .authorize(Access::Put, &[to_get(1)])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        signed.url,
        format!(
            "https://storage.googleapis.com/b/tenant-1/{}",
            "01".repeat(32)
        )
    );
    assert_eq!(
        signed.headers,
        [("authorization".to_string(), "Bearer ya29.t".to_string())]
    );
    let other = two
        .authorize(Access::Get, &[to_get(1)])
        .await
        .unwrap()
        .remove(0);
    assert!(other.url.contains("/b/tenant-2/"), "{}", other.url);

    let azure = store_plugin("azure")
        .open(
            serde_json::json!({
                "endpoint": "http://127.0.0.1:10000/devstoreaccount1",
                "container": "disks",
                "sas_token": "?sv=2021-08-06&sr=c&sp=rw&sig=abc%2B%3D",
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let put = azure
        .authorize(
            Access::Put,
            &[ObjectRef {
                hash: [2; 32],
                len: 3,
            }],
        )
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        put.url,
        format!(
            "http://127.0.0.1:10000/devstoreaccount1/disks/{}?sv=2021-08-06&sr=c&sp=rw&sig=abc%2B%3D",
            "02".repeat(32)
        )
    );
    assert_eq!(
        put.headers,
        [("x-ms-blob-type".to_string(), "BlockBlob".to_string())]
    );
}

/// A plugin's refusal of a config is passed on, on one line and cut short.
#[test]
fn a_refusal_is_passed_on_briefly() {
    let s3 = store_plugin("s3");
    let refused = s3
        .open(br#"{"endpoint": "https://s3.amazonaws.com"}"#)
        .unwrap_err();
    assert_eq!(refused, "bucket is required");
    let misbehaving = store_plugin("misbehaving");
    assert_eq!(
        misbehaving.open(b"refuse").unwrap_err(),
        "this store is refused"
    );
    let long = misbehaving.open(b"refuse-long").unwrap_err();
    assert!(
        long.starts_with("refused x") && long.ends_with("..."),
        "{long}"
    );
    assert!(long.len() <= 515 && !long.contains('\n'), "{}", long.len());
}

/// Only a component that exports the authorizer and imports nothing is a store
/// plugin.
#[test]
fn what_is_not_a_store_plugin_is_refused() {
    let refused = |bytes: &[u8]| StorePlugin::new(bytes).unwrap_err();
    assert!(!refused(b"\0asm not really").is_empty());
    assert_eq!(
        refused(fs_component()),
        "the component exports no eryx:object-store/authorizer@0.1.0"
    );
    // The right name, and an import beside it.
    let importing = wat::parse_str(
        r#"(component
            (import "wasi:clocks/wall-clock@0.2.12" (instance (export "now" (func))))
            (instance $authorizer)
            (export "eryx:object-store/authorizer@0.1.0" (instance $authorizer)))"#,
    )
    .unwrap();
    assert_eq!(
        refused(&importing),
        "the component imports wasi:clocks/wall-clock@0.2.12, and a store plugin may import \
         nothing"
    );
    // The right name, and not the interface.
    let empty = wat::parse_str(
        r#"(component
            (instance $authorizer)
            (export "eryx:object-store/authorizer@0.1.0" (instance $authorizer)))"#,
    )
    .unwrap();
    assert!(!refused(&empty).is_empty());
    assert!(StorePlugin::new(store_plugin_component("s3")).is_ok());
}

/// What a plugin may not do: compute without end, take all the memory,
/// trap, or hand back requests the host shouldn't make. Each fails the
/// call, and one that stopped the plugin fails every later call on that
/// store, and on no other.
#[tokio::test]
async fn a_plugin_that_misbehaves_is_stopped() {
    let plugin = store_plugin("misbehaving").with_clock(at);
    let started = Instant::now();
    assert_eq!(plugin.open(b"open-loop").unwrap_err(), "it took too long");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(plugin.open(b"open-trap").unwrap_err(), "it trapped");

    // One that behaves: the host passes on what it is asked for, and the
    // time.
    let ok = plugin.open(b"ok http://127.0.0.1:9/objects").unwrap();
    let signed = ok
        .authorize(
            Access::Put,
            &[ObjectRef {
                hash: [7; 32],
                len: 42,
            }],
        )
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        signed.url,
        format!(
            "http://127.0.0.1:9/objects/{}?access=PUT&len=42&now=1796733296",
            "07".repeat(32)
        )
    );
    assert_eq!(signed.headers, [("x-test".to_string(), "1".to_string())]);
    assert_eq!(signed.valid_for, Some(Duration::from_secs(30)));

    let two = [to_get(1), to_get(2)];
    for (mode, error) in [
        ("loop", "store plugin: it took too long"),
        ("grow", "store plugin: it trapped"),
        ("trap", "store plugin: it trapped"),
        ("short", "store plugin: it made 1 requests for 2 objects"),
        (
            "file-url",
            "store plugin: it made a request that is not to an http or https URL",
        ),
        (
            "long-url",
            "store plugin: it made a request that is not to an http or https URL",
        ),
        (
            "bad-header",
            "store plugin: it made a request with headers that can't be sent",
        ),
        (
            "many-headers",
            "store plugin: it made a request with headers that can't be sent",
        ),
    ] {
        let store = plugin
            .open(format!("{mode} http://127.0.0.1:9").as_bytes())
            .unwrap();
        let started = Instant::now();
        let failed = store.authorize(Access::Get, &two).await.unwrap_err();
        assert_eq!(
            failed.to_string(),
            format!("object store: {error}"),
            "{mode}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{mode}: {:?}",
            started.elapsed()
        );
        // A plugin that stopped isn't called again; one that only handed
        // back requests the host won't make is.
        let again = store
            .authorize(Access::Get, &two)
            .await
            .unwrap_err()
            .to_string();
        if matches!(mode, "loop" | "grow" | "trap") {
            assert_eq!(
                again, "object store: store plugin: it has stopped",
                "{mode}"
            );
        } else {
            assert_eq!(again, format!("object store: {error}"), "{mode}");
        }
    }
    // Every store is an instance of its own: the one that behaves still
    // does.
    assert_eq!(ok.authorize(Access::Get, &two).await.unwrap().len(), 2);
}
