//! Objects behind URLs that carry their own authorization.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};

use crate::objects::{Access, Hash, ObjectError, ObjectRef, ObjectStore};

/// The longest a request authorized ahead of its use is kept for. A batch
/// is authorized just before it is made, so this is far more than one
/// waits; an authorizer that says its requests run out sooner is taken at
/// its word (see [`AuthorizedRequest::valid_for`]).
const KEEP: Duration = Duration::from_secs(60);
/// Tries for a request the store may have failed by chance.
const ATTEMPTS: u32 = 3;

/// One authorized request: the URL, and the headers that must be sent with
/// it.
#[derive(Clone)]
pub struct AuthorizedRequest {
    /// Where to send the request. Whoever holds this may make the request,
    /// so it is not printed.
    pub url: String,
    /// Headers to send with it: those the signature covers, beyond `Host`,
    /// or one that carries a token (`Authorization`), so they are not
    /// printed either. `Host` and `Content-Length` are not sent from here:
    /// they are the URL's and the body's.
    pub headers: Vec<(String, String)>,
    /// How long the request can be made for, from when it was authorized,
    /// if the authorizer knows. One authorized ahead of its use is kept for
    /// half of that at most, and for a minute at most either way.
    pub valid_for: Option<Duration>,
}

impl AuthorizedRequest {
    /// Whether a request authorized `age` ago can still be counted on.
    fn fresh(&self, age: Duration) -> bool {
        age < self.valid_for.map_or(KEEP, |valid| KEEP.min(valid / 2))
    }
}

impl std::fmt::Debug for AuthorizedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizedRequest").finish_non_exhaustive()
    }
}

/// Turns objects into requests the store will accept: a URL each, and the
/// headers to send with it.
///
/// A caller that keeps its storage credentials to itself presigns a URL per
/// object (S3's word), a batch at a time. One that sent a credential
/// instead has it used here: a signature made with it for each request,
/// where the store's credentials sign (S3's), or the credential itself on
/// each request, where it is a token (a Cloud Storage token, an Azure
/// SAS). eryx-server's store plugins are authorizers, each for one store's
/// protocol.
///
/// What an authorizer authorizes is all a disk can reach. One that
/// authorizes only the names it is asked for, where it keeps this disk's
/// objects, confines the disk to them. An object to store comes with its
/// length, and its name is the SHA-256 of its bytes: an authorizer that
/// signs for both (S3: `Content-Length` and `x-amz-checksum-sha256`) has
/// the store refuse anything else under that name.
#[async_trait::async_trait]
pub trait Authorizer: Send + Sync + 'static {
    /// A request for each of `objects`, in the same order: a `GET` to fetch
    /// the object ([`Access::Get`]) or a `PUT` to store it
    /// ([`Access::Put`]).
    async fn authorize(
        &self,
        access: Access,
        objects: &[ObjectRef],
    ) -> Result<Vec<AuthorizedRequest>, ObjectError>;
}

/// Objects behind URLs that carry their own authorization: `GET` to fetch
/// one, `PUT` to store one.
pub struct HttpObjects {
    client: reqwest::Client,
    authorizer: Arc<dyn Authorizer>,
    /// Requests authorized ahead of use by [`ObjectStore::prepare`].
    authorized: Mutex<HashMap<(Access, Hash), (AuthorizedRequest, Instant)>>,
    max_object_bytes: usize,
}

impl std::fmt::Debug for HttpObjects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpObjects")
            .field("max_object_bytes", &self.max_object_bytes)
            .finish_non_exhaustive()
    }
}

impl HttpObjects {
    /// Objects reached with `client` over URLs from `authorizer`.
    ///
    /// reqwest is built here without a TLS provider, and refuses to make a
    /// client until the process has one: install rustls' (for example
    /// `rustls::crypto::aws_lc_rs::default_provider().install_default()`)
    /// before `reqwest::Client::new()`.
    #[must_use]
    pub fn new(client: reqwest::Client, authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            client,
            authorizer,
            authorized: Mutex::default(),
            max_object_bytes: 64 << 20,
        }
    }

    /// Refuse to read an object longer than `bytes` (default 64 MiB): what
    /// the store sends is held in memory.
    #[must_use]
    pub fn with_max_object_bytes(mut self, bytes: usize) -> Self {
        self.max_object_bytes = bytes;
        self
    }

    fn authorized(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(Access, Hash), (AuthorizedRequest, Instant)>> {
        self.authorized.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A request authorized now for one object.
    async fn authorize(
        &self,
        access: Access,
        object: ObjectRef,
    ) -> Result<AuthorizedRequest, ObjectError> {
        let mut authorized = self.authorizer.authorize(access, &[object]).await?;
        match (authorized.pop(), authorized.is_empty()) {
            (Some(request), true) => Ok(request),
            _ => Err(ObjectError::Failed(
                "authorize: wrong number of requests".to_string(),
            )),
        }
    }

    /// Make the request for one object and return the store's answer.
    ///
    /// A request that was authorized ahead of time is used if it is still
    /// fresh. If the store refuses that one, it is authorized again and made
    /// once more: what authorized it can run out before it is used, by the
    /// store's clock if not by this one.
    async fn exchange(
        &self,
        access: Access,
        object: ObjectRef,
        build: impl Fn(&AuthorizedRequest) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ObjectError> {
        let verb = match access {
            Access::Get => "GET",
            Access::Put => "PUT",
        };
        let ahead = self.authorized().remove(&(access, object.hash));
        if let Some((authorized, at)) = ahead
            && authorized.fresh(at.elapsed())
        {
            match self.send(verb, || build(&authorized)).await {
                Err(Failure::Refused(_)) => {}
                answer => return answer.map_err(ObjectError::from),
            }
        }
        let authorized = self.authorize(access, object).await?;
        Ok(self.send(verb, || build(&authorized)).await?)
    }

    /// Send what `build` makes, again if the store fails in a way that
    /// another try may fix.
    async fn send(
        &self,
        verb: &'static str,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Failure> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let failure = match build().send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return Ok(response);
                    }
                    // Not the body: it is the store's to word, and may quote
                    // the request.
                    let message = format!("{verb}: HTTP {}", status.as_u16());
                    match status {
                        reqwest::StatusCode::NOT_FOUND => return Err(Failure::NotFound),
                        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                            return Err(Failure::Refused(message));
                        }
                        _ => {}
                    }
                    let again = status.is_server_error()
                        || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
                    (message, again)
                }
                // Not the error's own text: it includes the URL, which is a
                // credential.
                Err(e) => (format!("{verb}: {}", transport(&e)), !e.is_builder()),
            };
            match failure {
                (_, true) if attempt < ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(100 << (2 * (attempt - 1)))).await;
                }
                (message, _) => return Err(Failure::Failed(message)),
            }
        }
    }
}

/// How a request to the store failed.
enum Failure {
    /// The store has no such object.
    NotFound,
    /// The store would not take the request's authorization.
    Refused(String),
    /// Anything else.
    Failed(String),
}

impl From<Failure> for ObjectError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::NotFound => ObjectError::NotFound,
            Failure::Refused(message) | Failure::Failed(message) => ObjectError::Failed(message),
        }
    }
}

/// What went wrong below HTTP, in a word.
fn transport(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else if e.is_builder() {
        "bad request"
    } else {
        "request failed"
    }
}

fn with_headers(
    mut request: reqwest::RequestBuilder,
    authorized: &AuthorizedRequest,
) -> reqwest::RequestBuilder {
    for (name, value) in &authorized.headers {
        // The client states these itself, from the URL and the body. A
        // signature over them is checked against what it states.
        if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        request = request.header(name, value);
    }
    request
}

#[async_trait::async_trait]
impl ObjectStore for HttpObjects {
    async fn get(&self, hash: &Hash) -> Result<Bytes, ObjectError> {
        let mut response = self
            .exchange(Access::Get, ObjectRef::to_get(*hash), |authorized| {
                with_headers(self.client.get(&authorized.url), authorized)
            })
            .await?;
        let mut data = BytesMut::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if data.len() + chunk.len() <= self.max_object_bytes => {
                    data.extend_from_slice(&chunk);
                }
                Ok(Some(_)) => {
                    return Err(ObjectError::Failed("GET: object too large".to_string()));
                }
                Ok(None) => return Ok(data.freeze()),
                Err(e) => return Err(ObjectError::Failed(format!("GET: {}", transport(&e)))),
            }
        }
    }

    async fn put(&self, hash: &Hash, data: Bytes) -> Result<(), ObjectError> {
        self.exchange(Access::Put, ObjectRef::to_put(*hash, &data), |authorized| {
            // A body of known length is sent with Content-Length.
            with_headers(self.client.put(&authorized.url), authorized).body(data.clone())
        })
        .await?;
        Ok(())
    }

    async fn prepare(&self, access: Access, objects: &[ObjectRef]) -> Result<(), ObjectError> {
        if objects.is_empty() {
            return Ok(());
        }
        let requests = self.authorizer.authorize(access, objects).await?;
        if requests.len() != objects.len() {
            return Err(ObjectError::Failed(
                "authorize: wrong number of requests".to_string(),
            ));
        }
        let now = Instant::now();
        let mut authorized = self.authorized();
        authorized.retain(|_, (request, at)| request.fresh(at.elapsed()));
        for (object, request) in objects.iter().zip(requests) {
            authorized.insert((access, object.hash), (request, now));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::objects::hash;

    /// What the test server saw and holds.
    #[derive(Default)]
    struct Server {
        objects: Mutex<HashMap<String, Vec<u8>>>,
        /// Request lines and the headers the test cares about.
        seen: Mutex<Vec<String>>,
        /// Fail this many requests with a 503 first.
        fail: AtomicU64,
        /// Refuse this many requests with a 403 first.
        refuse: AtomicU64,
    }

    /// A store that keeps what is `PUT` to a path and serves it to a `GET`.
    async fn serve(server: Arc<Server>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let server = server.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    loop {
                        // One request: the head, then as many body bytes as
                        // it announces.
                        let head_end = loop {
                            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                                break at + 4;
                            }
                            let mut more = [0u8; 4096];
                            match socket.read(&mut more).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buffer.extend_from_slice(&more[..n]),
                            }
                        };
                        let head = String::from_utf8(buffer[..head_end].to_vec()).unwrap();
                        let mut lines = head.lines();
                        let line = lines.next().unwrap().to_string();
                        let mut length = 0;
                        let mut extra = String::new();
                        for header in lines {
                            let Some((name, value)) = header.split_once(':') else {
                                continue;
                            };
                            match name.to_ascii_lowercase().as_str() {
                                "content-length" => length = value.trim().parse().unwrap(),
                                "x-test" => extra = format!(" x-test={}", value.trim()),
                                _ => {}
                            }
                        }
                        while buffer.len() < head_end + length {
                            let mut more = [0u8; 4096];
                            match socket.read(&mut more).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buffer.extend_from_slice(&more[..n]),
                            }
                        }
                        let body = buffer[head_end..head_end + length].to_vec();
                        buffer.drain(..head_end + length);

                        let mut parts = line.split(' ');
                        let (method, target) = (parts.next().unwrap(), parts.next().unwrap());
                        let path = target.split('?').next().unwrap().to_string();
                        server
                            .seen
                            .lock()
                            .unwrap()
                            .push(format!("{method} {target} length={length}{extra}"));
                        let failing = server
                            .fail
                            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                            .is_ok();
                        let refusing = server
                            .refuse
                            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                            .is_ok();
                        let (status, answer) = if failing {
                            (
                                "503 Service Unavailable",
                                b"the request was for a secret".to_vec(),
                            )
                        } else if refusing || path.starts_with("/forbidden/") {
                            ("403 Forbidden", b"no".to_vec())
                        } else if method == "PUT" {
                            server.objects.lock().unwrap().insert(path, body);
                            ("200 OK", Vec::new())
                        } else {
                            match server.objects.lock().unwrap().get(&path) {
                                Some(data) => ("200 OK", data.clone()),
                                None => ("404 Not Found", b"none".to_vec()),
                            }
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
                            answer.len()
                        );
                        if socket.write_all(head.as_bytes()).await.is_err()
                            || socket.write_all(&answer).await.is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        format!("http://{address}")
    }

    /// Authorizes requests by pointing them at the test server, and counts how often it is
    /// asked.
    struct TestAuthorizer {
        base: String,
        prefix: &'static str,
        calls: AtomicU64,
        authorized: AtomicU64,
        /// How long it says its requests can be made for.
        valid_for: Option<Duration>,
    }

    #[async_trait::async_trait]
    impl Authorizer for TestAuthorizer {
        async fn authorize(
            &self,
            access: Access,
            objects: &[ObjectRef],
        ) -> Result<Vec<AuthorizedRequest>, ObjectError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.authorized
                .fetch_add(objects.len() as u64, Ordering::Relaxed);
            Ok(objects
                .iter()
                .map(|object| AuthorizedRequest {
                    url: format!(
                        "{}/{}/{}?sig={access:?}",
                        self.base,
                        self.prefix,
                        hex::encode(object.hash)
                    ),
                    headers: vec![
                        // What it was asked to authorize, as the store sees it.
                        ("x-test".to_string(), format!("{access:?}:{}", object.len)),
                        // Not sent from here: the client states its own.
                        ("Content-Length".to_string(), "1".to_string()),
                        ("host".to_string(), "elsewhere".to_string()),
                    ],
                    valid_for: self.valid_for,
                })
                .collect())
        }
    }

    /// A client. reqwest wants a TLS provider before it makes one, even
    /// one that only speaks plain HTTP.
    fn client() -> reqwest::Client {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        reqwest::Client::new()
    }

    async fn store(prefix: &'static str) -> (HttpObjects, Arc<TestAuthorizer>, Arc<Server>) {
        store_authorizing_for(prefix, None).await
    }

    /// A store whose authorizer says its requests can be made for `valid_for`.
    async fn store_authorizing_for(
        prefix: &'static str,
        valid_for: Option<Duration>,
    ) -> (HttpObjects, Arc<TestAuthorizer>, Arc<Server>) {
        let server = Arc::new(Server::default());
        let authorizer = Arc::new(TestAuthorizer {
            base: serve(server.clone()).await,
            prefix,
            calls: AtomicU64::new(0),
            authorized: AtomicU64::new(0),
            valid_for,
        });
        (
            HttpObjects::new(client(), authorizer.clone()),
            authorizer,
            server,
        )
    }

    #[tokio::test]
    async fn objects_round_trip_over_authorized_urls() {
        let (objects, authorizer, server) = store("bucket").await;
        let data = Bytes::from(vec![7u8; 5000]);
        let h = hash(&data);

        assert!(matches!(objects.get(&h).await, Err(ObjectError::NotFound)));
        objects.put(&h, data.clone()).await.unwrap();
        assert_eq!(objects.get(&h).await.unwrap(), data);

        let seen = server.seen.lock().unwrap().clone();
        let path = format!("/bucket/{}", hex::encode(h));
        assert_eq!(
            seen,
            [
                format!("GET {path}?sig=Get length=0 x-test=Get:0"),
                // The body's length is announced, and the authorizer's headers
                // sent. The authorizer was told how long the object is.
                format!("PUT {path}?sig=Put length=5000 x-test=Put:5000"),
                format!("GET {path}?sig=Get length=0 x-test=Get:0"),
            ]
        );
        // Without a batch announced, each request is authorized on its own.
        assert_eq!(authorizer.calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn a_batch_is_authorized_in_one_call() {
        let (objects, authorizer, _server) = store("bucket").await;
        let chunks: Vec<Bytes> = (0..20u8).map(|i| Bytes::from(vec![i; 100])).collect();
        let hashes: Vec<Hash> = chunks.iter().map(|c| hash(c)).collect();

        let puts: Vec<ObjectRef> = hashes
            .iter()
            .zip(&chunks)
            .map(|(h, data)| ObjectRef::to_put(*h, data))
            .collect();
        let gets: Vec<ObjectRef> = hashes.iter().map(|h| ObjectRef::to_get(*h)).collect();
        objects.prepare(Access::Put, &puts).await.unwrap();
        for (h, data) in hashes.iter().zip(&chunks) {
            objects.put(h, data.clone()).await.unwrap();
        }
        objects.prepare(Access::Get, &gets).await.unwrap();
        for (h, data) in hashes.iter().zip(&chunks) {
            assert_eq!(&objects.get(h).await.unwrap(), data);
        }
        assert_eq!(authorizer.calls.load(Ordering::Relaxed), 2);
        assert_eq!(authorizer.authorized.load(Ordering::Relaxed), 40);

        // An authorized request is used once: the next use is authorized again.
        objects.get(&hashes[0]).await.unwrap();
        assert_eq!(authorizer.calls.load(Ordering::Relaxed), 3);
        // Announcing nothing asks nothing.
        objects.prepare(Access::Get, &[]).await.unwrap();
        assert_eq!(authorizer.calls.load(Ordering::Relaxed), 3);
    }

    /// A request authorized ahead of its use may have run out by then. One the
    /// authorizer says is short-lived is not used once half its time is gone,
    /// and one the store refuses anyway is authorized again, once.
    #[tokio::test]
    async fn a_request_authorized_ahead_is_not_trusted_to_last() {
        let chunks: Vec<Bytes> = (0..3u8).map(|i| Bytes::from(vec![i; 100])).collect();
        let hashes: Vec<Hash> = chunks.iter().map(|c| hash(c)).collect();
        let gets: Vec<ObjectRef> = hashes.iter().map(|h| ObjectRef::to_get(*h)).collect();

        let (objects, authorizer, server) = store("bucket").await;
        for (h, data) in hashes.iter().zip(&chunks) {
            objects.put(h, data.clone()).await.unwrap();
        }
        let (calls, requests) = (
            || authorizer.calls.load(Ordering::Relaxed),
            || server.seen.lock().unwrap().len(),
        );
        // Used soon, a request authorized ahead is the one that is made.
        objects.prepare(Access::Get, &gets).await.unwrap();
        let (authorized, made) = (calls(), requests());
        assert_eq!(objects.get(&hashes[0]).await.unwrap(), chunks[0]);
        assert_eq!((calls(), requests()), (authorized, made + 1));
        // One that the store refuses all the same is authorized again and made
        // once more.
        server.refuse.store(1, Ordering::Relaxed);
        assert_eq!(objects.get(&hashes[1]).await.unwrap(), chunks[1]);
        assert_eq!((calls(), requests()), (authorized + 1, made + 3));
        // A request authorized just now that the store refuses is its answer.
        server.refuse.store(1, Ordering::Relaxed);
        let error = objects.get(&hashes[1]).await.unwrap_err();
        assert_eq!(error.to_string(), "object store: GET: HTTP 403");
        assert_eq!((calls(), requests()), (authorized + 2, made + 4));

        // An authorizer that gives its requests two milliseconds: past half of
        // that, one authorized ahead is not made at all. It is authorized again.
        let (objects, authorizer, server) =
            store_authorizing_for("bucket", Some(Duration::from_millis(2))).await;
        objects.put(&hashes[2], chunks[2].clone()).await.unwrap();
        objects.prepare(Access::Get, &gets).await.unwrap();
        let authorized = authorizer.calls.load(Ordering::Relaxed);
        let made = server.seen.lock().unwrap().len();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(objects.get(&hashes[2]).await.unwrap(), chunks[2]);
        assert_eq!(authorizer.calls.load(Ordering::Relaxed), authorized + 1);
        assert_eq!(server.seen.lock().unwrap().len(), made + 1);
    }

    #[tokio::test]
    async fn failures_name_the_status_and_nothing_else() {
        let (objects, _authorizer, server) = store("forbidden").await;
        let data = Bytes::from_static(b"payload");
        let h = hash(&data);
        let error = objects.put(&h, data.clone()).await.unwrap_err();
        assert_eq!(error.to_string(), "object store: PUT: HTTP 403");
        let error = objects.get(&h).await.unwrap_err();
        assert_eq!(error.to_string(), "object store: GET: HTTP 403");
        // A refusal is not tried again.
        assert_eq!(server.seen.lock().unwrap().len(), 2);

        // A server error is, and the answer's body is never quoted.
        let (objects, _authorizer, server) = store("bucket").await;
        server.fail.store(2, Ordering::Relaxed);
        objects.put(&h, data.clone()).await.unwrap();
        assert_eq!(server.seen.lock().unwrap().len(), 3);
        server.fail.store(3, Ordering::Relaxed);
        let error = objects.get(&h).await.unwrap_err();
        assert_eq!(error.to_string(), "object store: GET: HTTP 503");

        // Nothing listening: the URL, a credential, is not in the message.
        let nowhere = Arc::new(TestAuthorizer {
            base: "http://127.0.0.1:1".to_string(),
            prefix: "secret-signature",
            calls: AtomicU64::new(0),
            authorized: AtomicU64::new(0),
            valid_for: None,
        });
        let objects = HttpObjects::new(client(), nowhere);
        let error = objects.get(&h).await.unwrap_err().to_string();
        assert!(
            !error.contains("secret") && !error.contains("127.0.0.1"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_object_longer_than_allowed_is_refused() {
        let (objects, _authorizer, _server) = store("bucket").await;
        let data = Bytes::from(vec![1u8; 2000]);
        let h = hash(&data);
        objects.put(&h, data).await.unwrap();
        let objects = objects.with_max_object_bytes(1999);
        let error = objects.get(&h).await.unwrap_err();
        assert_eq!(error.to_string(), "object store: GET: object too large");
    }

    #[tokio::test]
    async fn a_disk_lives_in_an_http_store() {
        use crate::{Device, Disk, DiskOptions, Geometry};

        let (objects, authorizer, _server) = store("bucket").await;
        let objects = Arc::new(objects);
        let geometry = Geometry {
            chunk_max: 4096,
            chunk_count: 64,
        };
        let mut disk = Disk::create(objects.clone(), geometry, DiskOptions::default());
        for index in 0..16u32 {
            disk.put(index, Bytes::from(vec![index as u8; 3000]))
                .await
                .unwrap();
        }
        disk.flush().await.unwrap();
        let root = disk.finish().await.unwrap().root.unwrap();
        // The chunks in one batch, the manifest in another.
        assert_eq!(authorizer.calls.load(Ordering::Relaxed), 2);

        let mut disk = Disk::open(objects.clone(), root, DiskOptions::default())
            .await
            .unwrap();
        for index in 0..16u32 {
            let data = disk.get(index).await.unwrap().unwrap();
            assert_eq!(data, vec![index as u8; 3000]);
        }
        assert_eq!(disk.get(16).await.unwrap(), None);
    }
}
