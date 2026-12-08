# Store plugins

What eryx-server reaches a disk's objects through: each plugin knows one
object store's protocol, and what a credential for it looks like, so the
server knows neither. A plugin is a WebAssembly component that exports
`eryx:object-store/authorizer`
([`object-store.wit`](../eryx-server/wit-object-store/object-store.wit))
and imports nothing. It is told the names of the objects the server wants
(the SHA-256 of their bytes) and turns each into a request the store will
take, a URL and its headers, from the config the client sent for the disk:
it authorizes it. Only S3's credentials sign each request; a Cloud Storage
token or an Azure shared access signature goes on each request as the
client sent it. The server makes the requests, and checks every object it
fetches against its name. [`docs/disks.md`](../../docs/disks.md#store-plugins) says why the
line is drawn there.

These are not part of eryx's crates: nothing in the server links them, and
it builds without them.

| Plugin | Store | The credential it takes |
| --- | --- | --- |
| [`s3`](s3/src/lib.rs) | S3, and stores that speak its protocol | S3 credentials, which it signs each request with (Signature Version 4) |
| [`gcs`](gcs/src/lib.rs) | Google Cloud Storage, through its XML API | An OAuth 2.0 token, sent as `Authorization: Bearer` |
| [`azure`](azure/src/lib.rs) | Azure Blob Storage | A shared access signature, added to each blob's URL |

`misbehaving` is the server's tests' plugin that does what a plugin may
not. It is not one to load.

## Building and loading

```sh
mise run build-store-plugins     # crates/eryx-store-plugins/target/components/{s3,gcs,azure}.wasm
eryx-server --disk-store-plugin s3=crates/eryx-store-plugins/target/components/s3.wasm
```

A request's disk then names the plugin and gives it its config:
`Disk.plugin = {name: "s3", config: <the JSON below, as bytes>}`. The name
is the server's to choose, and is what `GetInfoResponse.disk_store_plugins`
lists.

## Configs

Each plugin's config is a JSON object; a field it doesn't take is refused.
An object's name in the store is `prefix` followed by its hash in
lowercase hex. End `prefix` with `/`.

The credential in a config is all that keeps the server to the disk's part
of the store: make it short-lived, and narrow it to the prefix with the
store's own means, as below. Minting it is the client's; the server only
uses it. A layer's credential need only read.

**`s3`**: `endpoint` (the service's URL, without a bucket or a path:
`https://s3.eu-west-1.amazonaws.com`, `http://minio:9000`), `region`,
`bucket`, `prefix`, `access_key_id`, `secret_access_key`, and optionally
`session_token`, `path_style` (the bucket in the path rather than the host
name, as stores other than AWS's usually want) and `expires_secs` (900).
With AWS, assume a role with a session policy that allows `s3:GetObject` and
`s3:PutObject` on `arn:aws:s3:::BUCKET/PREFIX*` and nothing else (for a
layer, `s3:GetObject` alone).

```json
{"endpoint": "https://s3.eu-west-1.amazonaws.com", "region": "eu-west-1",
 "bucket": "disks", "prefix": "tenants/12/home/",
 "access_key_id": "ASIA...", "secret_access_key": "...", "session_token": "..."}
```

**`gcs`**: `bucket`, `prefix`, `access_token`, and optionally `endpoint`
(`https://storage.googleapis.com`). Downscope the token with a [Credential
Access Boundary](https://cloud.google.com/iam/docs/downscoping-short-lived-credentials):
one rule, for `//storage.googleapis.com/projects/_/buckets/BUCKET`, with
the permissions `inRole:roles/storage.objectUser` (for a layer,
`inRole:roles/storage.objectViewer`) on the condition
`resource.name.startsWith('projects/_/buckets/BUCKET/objects/PREFIX')`.
`roles/storage.objectCreator` isn't enough: Cloud Storage counts storing an
object again as deleting it. A downscoped token lasts as long as the token
it was made from. Cloud Storage's HMAC keys, which the `s3` plugin could
sign with, belong to an account and can't be narrowed to a prefix.

**`azure`**: `endpoint` (the account's Blob service URL:
`https://ACCOUNT.blob.core.windows.net`, or Azurite's
`http://127.0.0.1:10000/devstoreaccount1`), `container`, `prefix`, and
`sas_token` (the shared access signature's query string, with or without
its `?`). Make it a [user delegation
SAS](https://learn.microsoft.com/en-us/rest/api/storageservices/create-user-delegation-sas)
for the prefix (`sr=d`, with `sdd` its number of path segments: 3 for
`tenants/12/home/`) with the permissions `rw` (for a layer, `r`). A SAS for
the container (`sr=c`) reaches every disk in it.

## Writing one

A plugin implements `eryx_store_plugin::Authorizer`, from [`common`](common):
`open` makes a store of a config, and `authorize` a request for each object, at
the time it is given. It exports it:

```rust
type Plugin = eryx_store_plugin::Plugin<MyStore>;
eryx_store_plugin::bindings::export!(Plugin with_types_in eryx_store_plugin::bindings);
```

and is built for `wasm32-unknown-unknown`, then made a component
(`wasm-tools component new`), so that it imports nothing. What the server
holds a plugin to:

- **It imports nothing.** One that does isn't loaded.
- **A refusal goes back to the client and into the server's log**, so it
  must never quote the config, which holds a credential. The server keeps
  it to one line of 512 bytes.
- **Each store is an instance of its own**, opened for one disk in one
  request, with 64 MiB of memory. Opening may take some 20 million
  instructions, and authorizing a batch 20 million and 2 million more an
  object; a plugin past that is stopped, and its store fails.
- **It hands back one request per object**, in order, to an `http` or
  `https` URL, with headers that can be sent.

## Tests

`cargo test --manifest-path crates/eryx-store-plugins/Cargo.toml` runs the
plugins' own tests natively: `s3`'s against AWS's published example and the
AWS SDK's signer. eryx-server's `tests/store_plugins.rs` runs them as the
server does, and `tests/store_plugins_live.rs` (ignored by default) against
a real store.
