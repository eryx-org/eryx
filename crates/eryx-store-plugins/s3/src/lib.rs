//! The S3 store plugin: requests for a disk's objects in S3, or a store
//! that speaks its protocol, signed with AWS Signature Version 4 in the
//! query string, from credentials the client sent.
//!
//! Its config is a JSON object:
//!
//! | Field | What |
//! | --- | --- |
//! | `endpoint` | The service's URL, without a bucket or a path: `https://s3.eu-west-1.amazonaws.com`, `http://minio:9000`. |
//! | `region` | The region requests are signed for, such as `eu-west-1`. |
//! | `bucket` | The bucket. |
//! | `prefix` | What comes before an object's hash in its key, such as `tenant-12/home/`. Optional. |
//! | `access_key_id`, `secret_access_key` | The credentials. |
//! | `session_token` | For temporary credentials. Optional. |
//! | `path_style` | Put the bucket in the path (`endpoint/bucket/key`) rather than the host name (`bucket.endpoint/key`), as stores other than AWS's usually want. Optional, false. |
//! | `expires_secs` | How long a signed request stays valid, at most seven days. Optional, 900. |
//!
//! The credentials are all that keeps the server to the disk's part of the
//! bucket, so make them temporary and narrow them to the prefix: with AWS,
//! a role assumed with a session policy that allows `s3:GetObject` and
//! `s3:PutObject` on `arn:aws:s3:::BUCKET/PREFIX*` and nothing else (for a
//! layer, `s3:GetObject` alone).

#![deny(unsafe_code)]

use eryx_store_plugin::{
    Access, AuthorizedRequest, Authorizer, Config, Endpoint, Object, encode_path, hex, plain_name,
};
use sha2::{Digest, Sha256};

/// How long a signed request stays valid, unless the config says.
const DEFAULT_EXPIRES: u64 = 15 * 60;
/// The longest S3 lets a presigned URL live.
const MAX_EXPIRES: u64 = 7 * 24 * 3600;
/// The fields a config may have.
const FIELDS: [&str; 9] = [
    "endpoint",
    "region",
    "bucket",
    "prefix",
    "access_key_id",
    "secret_access_key",
    "session_token",
    "path_style",
    "expires_secs",
];

/// A disk's objects in S3, and the credentials to reach them.
pub struct S3 {
    /// The scheme and the host of every request.
    origin: String,
    /// The host, as the request states it and as it is signed.
    host: String,
    /// What comes before an object's key in the path: `/`, or `/bucket/`.
    path: String,
    prefix: String,
    region: String,
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    expires: u64,
}

impl std::fmt::Debug for S3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3")
            .field("origin", &self.origin)
            .field("path", &self.path)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

/// A time as Signature Version 4 writes it.
struct Date {
    /// `YYYYMMDD`, for the credential's scope.
    day: String,
    /// `YYYYMMDDTHHMMSSZ`.
    time: String,
}

impl Date {
    /// `seconds` since the Unix epoch, in UTC.
    fn from_unix(seconds: u64) -> Self {
        let (days, second) = (seconds / 86400, seconds % 86400);
        let (year, month, day) = civil_from_days(days);
        let day = format!("{year:04}{month:02}{day:02}");
        let time = format!(
            "{day}T{:02}{:02}{:02}Z",
            second / 3600,
            second / 60 % 60,
            second % 60
        );
        Self { day, time }
    }
}

/// The year, month and day `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`, for days on or after the epoch).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Percent-encode a query's name or value as Signature Version 4 wants
/// it: everything but letters, digits and `-_.~`.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Whether `bucket` can be the first label of a host name.
fn host_name(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
}

/// Whether `value` can go in a credential's scope, which `/` separates.
fn scope_part(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
}

impl S3 {
    /// The URL that makes `method` on the object at `key` valid at `date`,
    /// with the key `signing_key` derived for that day.
    fn presign(&self, method: &str, key: &str, date: &Date, signing_key: &[u8; 32]) -> String {
        let path = encode_path(&format!("{}{key}", self.path));
        let scope = format!("{}/{}/s3/aws4_request", date.day, self.region);
        let mut query = vec![
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string()),
            (
                "X-Amz-Credential",
                format!("{}/{scope}", self.access_key_id),
            ),
            ("X-Amz-Date", date.time.clone()),
            ("X-Amz-Expires", self.expires.to_string()),
            ("X-Amz-SignedHeaders", "host".to_string()),
        ];
        if let Some(token) = &self.session_token {
            query.push(("X-Amz-Security-Token", token.clone()));
        }
        query.sort_by_key(|(name, _)| *name);
        let query: Vec<String> = query
            .iter()
            .map(|(name, value)| format!("{name}={}", encode(value)))
            .collect();
        let query = query.join("&");
        // A signature in the query string doesn't cover the body.
        let canonical = format!(
            "{method}\n{path}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            self.host
        );
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
            date.time,
            hex(&Sha256::digest(canonical.as_bytes()))
        );
        let signature = hex(&hmac(signing_key, to_sign.as_bytes()));
        format!("{}{path}?{query}&X-Amz-Signature={signature}", self.origin)
    }

    /// The key requests on `day` are signed with.
    fn signing_key(&self, day: &str) -> [u8; 32] {
        let secret = format!("AWS4{}", self.secret_access_key);
        let key = hmac(secret.as_bytes(), day.as_bytes());
        let key = hmac(&key, self.region.as_bytes());
        let key = hmac(&key, b"s3");
        hmac(&key, b"aws4_request")
    }
}

impl Authorizer for S3 {
    fn open(config: &[u8]) -> Result<Self, String> {
        let config = Config::parse(config, &FIELDS)?;
        let endpoint = Endpoint::parse(config.required("endpoint")?, false).ok_or_else(|| {
            "endpoint must be the service's URL, http or https, without a path".to_string()
        })?;
        let bucket = config.required("bucket")?;
        let path_style = config.bool("path_style")?.unwrap_or(false);
        // In a path the bucket is one part of it; in a host name, a label.
        let (host, path) = if path_style {
            if !plain_name(bucket) {
                return Err("bucket is not a bucket's name".to_string());
            }
            (endpoint.authority.clone(), format!("/{bucket}/"))
        } else {
            if !host_name(bucket) {
                return Err(
                    "bucket can't be in a host name: it takes lowercase letters, digits, \
                     `-` and `.` (or set path_style)"
                        .to_string(),
                );
            }
            (format!("{bucket}.{}", endpoint.authority), "/".to_string())
        };
        let region = config.required("region")?;
        let access_key_id = config.required("access_key_id")?;
        if !scope_part(region) {
            return Err("region is not a region's name".to_string());
        }
        if !scope_part(access_key_id) {
            return Err("access_key_id is not an access key's ID".to_string());
        }
        Ok(Self {
            origin: format!("{}://{host}", endpoint.scheme),
            host,
            path,
            prefix: config.string("prefix")?.unwrap_or_default().to_string(),
            region: region.to_string(),
            access_key_id: access_key_id.to_string(),
            secret_access_key: config.required("secret_access_key")?.to_string(),
            session_token: config
                .string("session_token")?
                .filter(|token| !token.is_empty())
                .map(str::to_string),
            expires: config
                .u64("expires_secs")?
                .unwrap_or(DEFAULT_EXPIRES)
                .clamp(1, MAX_EXPIRES),
        })
    }

    fn authorize(
        &self,
        access: Access,
        objects: &[Object],
        now: u64,
    ) -> Result<Vec<AuthorizedRequest>, String> {
        let date = Date::from_unix(now);
        let signing_key = self.signing_key(&date.day);
        Ok(objects
            .iter()
            .map(|object| {
                let key = format!("{}{}", self.prefix, object.name());
                AuthorizedRequest {
                    url: self.presign(access.method(), &key, &date, &signing_key),
                    headers: Vec::new(),
                    valid_for_ms: Some(self.expires * 1000),
                }
            })
            .collect())
    }
}

/// The plugin, as the component exports it.
#[cfg(target_arch = "wasm32")]
type Plugin = eryx_store_plugin::Plugin<S3>;
#[cfg(target_arch = "wasm32")]
eryx_store_plugin::bindings::export!(Plugin with_types_in eryx_store_plugin::bindings);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// AWS's published example key, not a credential.
    const EXAMPLE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"; // pragma: allowlist secret

    fn open(config: &str) -> Result<S3, String> {
        S3::open(config.as_bytes())
    }

    /// A URL without its query, and the query's parameters as they are
    /// written in it.
    fn parts(url: &str) -> (String, BTreeMap<String, String>) {
        let (base, query) = url.split_once('?').unwrap();
        let query = query
            .split('&')
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap();
                (name.to_string(), value.to_string())
            })
            .collect();
        (base.to_string(), query)
    }

    #[test]
    fn hmac_is_rfc_4231s() {
        // Test case 2.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than a block.
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn dates_are_utc() {
        let time = |seconds: u64| Date::from_unix(seconds).time;
        assert_eq!(time(0), "19700101T000000Z");
        assert_eq!(time(951_782_400), "20000229T000000Z");
        assert_eq!(time(1_369_353_600), "20130524T000000Z");
        assert_eq!(time(1_796_733_296), "20261208T123456Z");
        assert_eq!(time(4_102_444_799), "20991231T235959Z");
    }

    /// The example in "Authenticating Requests: Using Query Parameters (AWS
    /// Signature Version 4)" of the Amazon S3 API reference: the same URL,
    /// parameter for parameter, and the same signature.
    #[test]
    fn signs_the_published_example() {
        let s3 = open(&format!(
            r#"{{"endpoint": "https://s3.amazonaws.com", "region": "us-east-1",
                "bucket": "examplebucket", "access_key_id": "AKIAIOSFODNN7EXAMPLE",
                "secret_access_key": "{EXAMPLE_SECRET}", "expires_secs": 86400}}"#
        ))
        .unwrap();
        let date = Date::from_unix(1_369_353_600);
        let url = s3.presign("GET", "test.txt", &date, &s3.signing_key(&date.day));
        let (base, query) = parts(&url);
        assert_eq!(base, "https://examplebucket.s3.amazonaws.com/test.txt");
        let expected: BTreeMap<String, String> = [
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            (
                "X-Amz-Credential",
                "AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request",
            ),
            ("X-Amz-Date", "20130524T000000Z"),
            ("X-Amz-Expires", "86400"),
            ("X-Amz-SignedHeaders", "host"),
            (
                "X-Amz-Signature",
                "aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404",
            ),
        ]
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        assert_eq!(query, expected);
    }

    /// The same signatures as the AWS SDK for Rust's signer (`aws-sigv4`)
    /// makes for these configs, with temporary credentials and with a
    /// store that wants the bucket in the path.
    #[test]
    fn signs_as_the_aws_sdk_does() {
        let at = 1_796_733_296; // 2026-12-08T12:34:56Z
        let object = |len| Object {
            hash: [0xab; 32],
            len,
        };
        let temporary = open(&format!(
            r#"{{"endpoint": "https://s3.eu-west-1.amazonaws.com", "region": "eu-west-1",
                "bucket": "eryx-disks", "prefix": "tenants/12/home/",
                "access_key_id": "ASIAIOSFODNN7EXAMPLE", "secret_access_key": "{EXAMPLE_SECRET}",
                "session_token": "FwoGZXIvYXdzEXAMPLE/token+with=chars"}}"#
        ))
        .unwrap();
        let path_style = open(
            r#"{"endpoint": "http://127.0.0.1:9000", "region": "us-east-1", "bucket": "disks",
                "prefix": "tenant 7/home/", "access_key_id": "minioadmin",
                "secret_access_key": "minioadmin", "path_style": true}"#,
        )
        .unwrap();
        for (s3, access, len, base, signature) in [
            (
                &temporary,
                Access::Get,
                0,
                "https://eryx-disks.s3.eu-west-1.amazonaws.com/tenants/12/home/",
                "5602941cc9c10cd96b1603e9bb9f7092a9914cca331180b8bb839ebe3724d771",
            ),
            (
                &temporary,
                Access::Put,
                7,
                "https://eryx-disks.s3.eu-west-1.amazonaws.com/tenants/12/home/",
                "589d414727261907ce14d4a57100fe1856f26adee9864349de157cc39a541033",
            ),
            (
                &path_style,
                Access::Get,
                0,
                "http://127.0.0.1:9000/disks/tenant%207/home/",
                "1867269a2f717efb0eace83be8992987a9048613ec00f87140e168c5b9d6ee5b",
            ),
            (
                &path_style,
                Access::Put,
                7,
                "http://127.0.0.1:9000/disks/tenant%207/home/",
                "8d58e3f96088e4023ab24da080e93fdc76d5fc78264b14c6a0c8972954a1d0e1",
            ),
        ] {
            let signed = s3.authorize(access, &[object(len)], at).unwrap().remove(0);
            let (url_base, query) = parts(&signed.url);
            assert_eq!(url_base, format!("{base}{}", "ab".repeat(32)));
            assert_eq!(query["X-Amz-Signature"], signature, "{access:?} {url_base}");
            assert_eq!(query["X-Amz-Date"], "20261208T123456Z");
            assert!(signed.headers.is_empty());
            assert_eq!(signed.valid_for_ms, Some(900_000));
        }
        // The token goes with the request, encoded.
        let signed = temporary.authorize(Access::Get, &[object(0)], at).unwrap();
        assert_eq!(
            parts(&signed[0].url).1["X-Amz-Security-Token"],
            "FwoGZXIvYXdzEXAMPLE%2Ftoken%2Bwith%3Dchars"
        );
    }

    #[test]
    fn an_expiry_is_kept_to_what_s3_allows() {
        let expires = |seconds: u64| {
            let s3 = open(&format!(
                r#"{{"endpoint": "https://s3.amazonaws.com", "region": "r", "bucket": "b",
                    "access_key_id": "k", "secret_access_key": "s", "expires_secs": {seconds}}}"#
            ))
            .unwrap();
            let signed = s3.authorize(
                Access::Get,
                &[Object {
                    hash: [0; 32],
                    len: 0,
                }],
                0,
            );
            parts(&signed.unwrap()[0].url).1["X-Amz-Expires"].clone()
        };
        assert_eq!(expires(30 * 24 * 3600), "604800");
        assert_eq!(expires(0), "1");
        assert_eq!(expires(900), "900");
    }

    #[test]
    fn refuses_a_config_it_cant_use_and_quotes_none_of_it() {
        let secret = "the-secret-access-key";
        let config = |edit: &str| {
            let base = format!(
                r#""endpoint": "https://s3.amazonaws.com", "region": "eu-west-1",
                   "bucket": "eryx-disks", "access_key_id": "AKIDEXAMPLE",
                   "secret_access_key": "{secret}""#
            );
            format!("{{{base}{edit}}}")
        };
        assert!(open(&config("")).is_ok());
        for (edit, error) in [
            (
                r#", "endpoint": "s3.amazonaws.com""#,
                "endpoint must be the service's URL",
            ),
            (
                r#", "endpoint": "https://s3.amazonaws.com/bucket""#,
                "endpoint must be the service's URL",
            ),
            (
                r#", "bucket": "Eryx_Disks""#,
                "bucket can't be in a host name",
            ),
            (
                r#", "bucket": "a/b", "path_style": true"#,
                "bucket is not a bucket's name",
            ),
            (r#", "region": "eu/west""#, "region is not a region's name"),
            (r#", "region": """#, "region is required"),
            (
                r#", "path_style": "yes""#,
                "path_style must be true or false",
            ),
            (
                r#", "expires_secs": -1"#,
                "expires_secs must be a whole number",
            ),
            (
                r#", "acces_key_id": "x""#,
                "a field this plugin doesn't take",
            ),
        ] {
            let refused = open(&config(edit)).unwrap_err();
            assert!(refused.contains(error), "{edit}: {refused}");
            assert!(!refused.contains(secret), "{refused}");
        }
        let printed = format!("{:?}", open(&config("")).unwrap());
        assert!(printed.contains("AKIDEXAMPLE") && !printed.contains(secret));
    }
}
