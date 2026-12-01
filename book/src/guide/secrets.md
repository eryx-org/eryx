# Secrets Management

Eryx provides secure secrets handling for sandboxed Python code. Secrets are never directly exposed to the sandbox — instead, Python code sees opaque placeholders, and real values are only substituted when making HTTP requests to authorized hosts.

## How It Works

1. You register a secret with a name, real value, and list of allowed hosts
2. Eryx generates a random placeholder (e.g., `ERYX_SECRET_PLACEHOLDER_a1b2c3...`)
3. The placeholder is set as an environment variable inside the sandbox
4. Python code reads and uses the placeholder like a normal value
5. When making HTTPS requests to an allowed host, Eryx transparently substitutes the real value
6. Any placeholders in stdout, stderr, or files are scrubbed to `[REDACTED]`

This design means sandboxed code **cannot** exfiltrate secrets to unauthorized hosts, even if the code is malicious.

## Python API

```python
import eryx

sandbox = eryx.Sandbox(
    secrets={
        "API_KEY": {
            "value": "sk-real-secret-key",
            "allowed_hosts": ["api.example.com"],
        },
        "TOKEN": {
            "value": "ghp-abc123",
            "allowed_hosts": ["api.github.com"],
        },
    },
    network=eryx.NetConfig(allowed_hosts=["api.example.com", "api.github.com"]),
)

result = sandbox.execute("""
import os
key = os.environ["API_KEY"]
print(f"Key is: {key}")  # Prints: Key is: [REDACTED]
""")
```

Each secret dict requires a `"value"` key and accepts an optional `"allowed_hosts"` list (defaults to `[]`), and the optional `"header"` and `"http_rules"` described in [Limiting where a secret is sent](#limiting-where-a-secret-is-sent).

## JavaScript

JavaScript sandboxes read the placeholders from `process.env`, as Python reads
`os.environ`, and use them with [`fetch`](./networking.md#fetch-in-javascript):

```javascript
const res = await fetch("https://api.github.com/user", {
    headers: { Authorization: `Bearer ${process.env.TOKEN}` },
});
console.log(process.env.TOKEN); // Prints: [REDACTED]
```

`process` only exists when the sandbox has secrets or [environment
variables](./sandboxes.md#environment-variables), and only has `env`. The
shell exports each placeholder as a variable, for its commands; with
[child network](./sandboxes.md#external-commands), their proxy substitutes the real values.

## Rust API

```rust,ignore
use eryx::{Sandbox, NetConfig};

let sandbox = Sandbox::embedded()
    .with_secret("API_KEY", "sk-real-key", vec!["api.example.com".to_string()])
    .with_network(NetConfig::default().allow_host("api.example.com"))
    .build()?;
```

The `with_secret` method takes:
- `name` — The environment variable name visible to Python
- `value` — The real secret value (never exposed to sandbox)
- `allowed_hosts` — Hosts where the real value can be sent

A secret with an empty `allowed_hosts` uses `NetConfig.allowed_hosts` instead,
but only while `allow_all_hosts` is off. A secret left with no hosts either way
is never sent anywhere, so building a sandbox with networking enabled fails.

To only send a secret in one header, build its `SecretConfig` with
`only_in_header` and add it with `with_secret_config`:

```rust,ignore
use eryx::{Sandbox, NetConfig, SecretConfig};

let sandbox = Sandbox::embedded()
    .with_secret_config(
        "API_KEY",
        SecretConfig::new("sk-real-key", vec!["api.example.com".to_string()])
            .only_in_header("X-Api-Key"),
    )
    .with_network(NetConfig::default().allow_host("api.example.com"))
    .build()?;
```

The header name is compared ignoring case. A request with the placeholder in
any other header is refused, as for a host the secret isn't allowed for.

## Limiting where a secret is sent

A secret's real value goes in any header of any request to its allowed hosts.
Many credentials need less: a Git host password only has to reach the fetch
endpoints, in `Authorization`. Two settings narrow it:

- **A header:** substitute only in that header, compared ignoring case. No
  header means any header.
- **HTTP rules:** substitute only in a request one of the secret's rules
  matches, by host, method, path and query, matched exactly as the network's
  [method, path and query rules](./networking.md#method-path-and-query-rules)
  match. They apply on top of `allowed_hosts`: a request has to be to an
  allowed host *and* match a rule, so a rule for a host outside
  `allowed_hosts` never matches. No rules means any request to an allowed
  host.

A request with the placeholder in a header or request outside them is refused,
not sent, as for a host the secret isn't allowed for: the write fails in the
sandbox (an `OSError` in Python). A secret with neither behaves as before.

```python
import eryx

git_fetch = [
    eryx.HttpRule(
        "git.example.com",
        methods=["GET"],
        paths=["/org/repo.git/info/refs"],
        queries=["service=git-upload-pack"],
    ),
    eryx.HttpRule("git.example.com", methods=["POST"], paths=["/org/repo.git/git-upload-pack"]),
]
sandbox = eryx.Sandbox(
    secrets={
        "GIT_PASSWORD": {
            "value": "hunter2",
            "allowed_hosts": ["git.example.com"],
            "header": "Authorization",
            "http_rules": git_fetch,
        },
    },
    network=eryx.NetConfig(allowed_hosts=["git.example.com"]),
)
```

git sends the password in `Authorization: Basic` credentials, which are
substituted as described above. A push (`service=git-receive-pack`, or
`POST .../git-receive-pack`) carrying the placeholder is refused, while the
network rules still decide whether a request without it may go out.

From Rust, use `SecretConfig::with_http_rules` and `only_in_header`; over
gRPC, `SecretConfig.header` and `SecretConfig.http_rules`. A rule that can't
match a request (a path with `..`, a query pattern that doesn't compile) fails
when the sandbox is built, or the gRPC request with `INVALID_ARGUMENT`.

A secret's rules only decide where its value is substituted. To refuse other
requests to the host altogether, whether or not they carry a placeholder, use
the network's HTTP rules.

A placeholder can also be the username or password of `Authorization: Basic`
credentials (as git and `requests`' `auth=(user, password)` send them): the
host decodes the base64 `user:password`, substitutes the real value under the
same host and header rules, and re-encodes it.

Each `SecretConfig` gets a new random placeholder. Where state that may hold
one outlives a sandbox (e.g. a session restored into a new sandbox for each
execution), give the secret the same one each time with
`with_placeholder`, which takes at least 32 ASCII letters, digits and
underscores. Keep it unguessable: code that knows it can have the secret
substituted without reading it.

## Host Binding

The real value is only sent to the host the connection was opened to:

- The TLS server name must be that host (ignoring case and a trailing dot);
  `wrap_socket(sock, server_hostname=...)` with any other name fails.
- A request whose `Host` header or absolute-form target names a different host
  is refused if it carries a placeholder, as is one with a malformed request
  line or a target containing whitespace, `\` or userinfo (`user@host`).
- Only the headers of requests the host can frame are substituted. A write
  that starts with an empty line, or has a malformed request line, is refused,
  and bytes that aren't a request leave the connection unparsed, with nothing
  substituted, from then on, as does a `CONNECT` or a request asking for an
  `Upgrade` once it ends. So a placeholder never reaches the server inside
  what it reads as another request's body, or a host a tunnel leads to.

## Responses

If a host a secret is allowed for sends its real value back (an echo endpoint,
or an error message quoting the key), the sandbox sees the placeholder instead.
Other hosts never receive the value, and nor does a connection whose requests
don't get values substituted (plain TCP without `allow_plaintext_secrets`), so
those responses aren't masked: a host that has the real value some other way
(it was given it outside the sandbox, say) shows it to the sandbox as it is.
That includes a value the sandbox planted itself, through another connection
that did get it substituted: a request-inspection or audit-log endpoint on the
secret's host can store it, and a connection the sandbox opens to read it back
without its first write being a request (e.g. with a space before `GET`, which
a lenient server accepts) only gets the best-effort masking of other protocols
described below. Don't allow a secret for a host that hands back what it was
sent.

Responses are masked where the sandbox's HTTP client sees the value whole:

- **Headers** are masked as one block once they've all arrived.
- **A chunked body** is masked after de-chunking, so a value split across
  chunks is masked too. It's re-chunked on the way: the body is the server's,
  masked, but the chunk sizes are eryx's.
- **Holding back:** the last bytes of a body (one less than the host's longest
  secret value) are held back so a value split across reads is whole before
  any of it reaches the sandbox. Inside a `Content-Length` body or one chunk's
  data they wait for more of it, or for its end, however long that takes, and
  in a body that ends when the connection closes, for the close. Between
  chunks they also go out after 100 ms with nothing new, so a token stream's
  events are late by at most that, and so do bytes after a `101` or a
  `CONNECT`'s `2xx` (another protocol, where nothing is substituted). They're
  held back whatever they contain, so read sizes and timing don't reveal
  whether they match a secret. A value an allowed host splits between chunks,
  or after a `101`, more than 100 ms apart, isn't masked.
- **Anything else fails closed:** on such a connection, a reply that isn't an
  HTTP/1.x response to a request the sandbox sent (another protocol, a
  response nobody asked for) or a response whose framing can't be followed
  (malformed chunks, ambiguous lengths) ends the connection: the sandbox's
  reads fail from there on, and nothing held back reaches it. (A response
  nobody asked for on an idle connection, such as a `408` before the server
  closes it, ends the stream cleanly instead.)
- **Redirects elsewhere are dropped:** a response to a request that had a
  value substituted loses a `Location` or `Content-Location` pointing at
  another scheme, host or port, as with
  [credentials](#credentials).
- **Other protocols from the start:** a connection whose first write isn't an
  HTTP request, or whose server speaks first (Postgres after `SSLRequest`,
  SMTP, Redis), never has anything substituted, now or later, so its replies
  are held back and released the same best-effort way as after a `101`
  rather than failing.

A secret without `allowed_hosts` applies to every host the sandbox may reach,
so every TLS connection then gets these HTTP-only rules. Give each secret the
`allowed_hosts` it's for.

Only verbatim copies are replaced; compressed or otherwise encoded copies are
passed through unchanged. Masking can change a body's length: a
`Content-Length` body that contains a real value reaches the sandbox with the
placeholder in its place, so its length no longer matches the header.

The sandbox picks the encoding, too: a secret allowed in `Authorization` can be
sent base64-wrapped as `Basic` credentials (e.g. `Basic b64("x:PLACEHOLDER")`),
so an allowed host that echoes request headers returns the base64 of the real
value, which isn't masked.

To also limit which endpoints a secret can reach on its host, give it
[HTTP rules](#limiting-where-a-secret-is-sent), or add
[method, path and query rules](./networking.md#method-path-and-query-rules)
for that host. Like secret substitution, they only apply to requests the host
can parse: TLS done by the sandboxed code itself isn't checked.

## Plain HTTP

Placeholders are only substituted on TLS connections (`https://`). A request over plain TCP (`http://`) is sent with the placeholder left in place, so the real value never crosses the network unencrypted.

To substitute over plain TCP as well (e.g. for a local test server), opt in on the network config:

```rust,ignore
let sandbox = Sandbox::embedded()
    .with_secret("API_KEY", "sk-real-key", vec!["localhost".to_string()])
    .with_network(NetConfig::default().allow_localhost().allow_plaintext_secrets(true))
    .build()?;
```

In Python, pass `allow_plaintext_secrets=True` to `NetConfig` (or set the attribute); over gRPC, set `network_config.allow_plaintext_secrets` (the server rejects such requests unless it was started with `--allow-plaintext-secrets`). The real value then crosses the network unencrypted, readable by anyone on the path, so only enable it for servers you trust on a network you trust. The JavaScript bindings have no secrets support, so there is nothing to opt in to.

## Output Scrubbing

By default, when secrets are configured, Eryx scrubs placeholders from all outputs:

- **stdout** — Placeholders are replaced with `[REDACTED]`
- **stderr** — Placeholders are replaced with `[REDACTED]`
- **VFS files** — Placeholders are scrubbed from file writes

### Configuring Scrub Policy

You can disable scrubbing for individual streams (useful for debugging):

**Python:**

```python
sandbox = eryx.Sandbox(
    secrets={"KEY": {"value": "secret", "allowed_hosts": ["example.com"]}},
    scrub_stdout=False,   # Disable stdout scrubbing
    scrub_stderr=True,    # Enable stderr scrubbing (default)
    scrub_files=True,     # Enable file scrubbing (default)
)
```

**Rust:**

```rust,ignore
let sandbox = Sandbox::embedded()
    .with_secret("KEY", "secret", vec!["example.com".to_string()])
    .scrub_stdout(false)   // Disable stdout scrubbing
    .scrub_stderr(true)    // Enable stderr scrubbing (default)
    .scrub_files(true)     // Enable file scrubbing (default)
    .build()?;
```

### Secrets in files

File scrubbing also applies to files the sandboxed code writes for itself, so a secret a program reads back from a file arrives as `[REDACTED]`, and the request it makes isn't authenticated. git is the common case: `git config http.extraHeader`, a token in a remote URL (which git stores in `.git/config`) and `credential.helper store` all keep the secret in a file. With file scrubbing on, hand it to git per command instead:

```sh
git -c "http.extraHeader=Authorization: Bearer $TOKEN" clone https://example.com/repo.git
# or through git's environment
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.extraHeader \
  GIT_CONFIG_VALUE_0="Authorization: Bearer $TOKEN" git -C repo fetch
```

Alternatively, turn file scrubbing off for that sandbox (`scrub_files=False`, `.scrub_files(false)`), accepting that placeholders then persist in its files.

## Credentials

Sandboxed code can instead be given a
[credential](./sandboxes.md#external-commands): headers the host adds to its
requests itself, so the sandbox never holds the secret at all, not even as a
placeholder. A shell's commands get it through the child proxy, and with
`for_script` so do the script's own requests (Python's sockets and HTTP
clients, JavaScript's `fetch`). The code needs no env var or config: it just
calls the URL.

```rust,ignore
// An access token and an ID token, which always travel together.
let credential = Credential::headers([
    ("Authorization", format!("Bearer {access_token}")),
    ("X-Id-Token", id_token),
])
.for_hosts(["api.example.com:443"])
.for_requests([HttpRule::new("api.example.com").with_paths(["/api/"])])
.for_script();
sandbox.execute_with(code, &ExecuteOptions::new().with_credential(credential)).await?;
```

Over gRPC, the same goes in `network_config.header_injections`: each a list
of `headers`, the `http_rules` they go to (at least one allow rule; a rule
naming only a host covers every request to it, and its host takes the strict
syntax `for_hosts` does, below; a [deny rule](./networking.md#deny-rules)
keeps the headers off the requests it matches) and optional `strip_headers`, for the guest
and every command (see [the gRPC server](./grpc-server.md#configuring-a-request)).
A few rules and limits worth knowing:

- **Together:** a request a credential applies to loses every header of its
  names it had, whatever their case, and gets all of its headers, so the code
  can't override them, double them or send one without the others.
- **Stripped headers:** `stripping(["X-Grafana-Id"])` (over gRPC,
  `strip_headers`) also drops headers the credential doesn't set from every
  request it applies to, such as an identity header the server would honour
  alongside the token. They're dropped even where another credential's
  headers win, so the code can never supply them to that host.
- **Scope:** `for_hosts` (required, ports allowed: `api.example.com:443`),
  then `for_paths` and `for_requests` (methods, paths and queries, matched as
  [HTTP rules](./networking.md#method-path-and-query-rules) match) narrow
  it. A request the network's HTTP rules refuse is refused whole. Secrets
  are substituted first; a header the credential sets replaces any copy,
  placeholder or not.
- **Redirects:** clients follow them with a new request, which is matched
  again: a redirect to another host, or out of the credential's paths, gets
  nothing. A redirect elsewhere can carry a credential of its own, such as a
  pre-signed download URL, so a response to a request a credential went with
  (or a secret was substituted into) loses its `Location` and
  `Content-Location` headers unless they point at the same scheme, host and
  port. The code sees the redirect's status with no target, and its client
  stops there. Same-host redirects keep working. A reference clients might
  read differently (with a backslash or a control character, or a scheme not
  followed by `//`) counts as another host. A `Refresh` header pointing
  elsewhere goes too, and a plain-HTTP request's redirect to the same host
  over HTTPS stays. Signed URLs in a response's body, or in other headers such
  as `Link`, aren't removed.

- **Precedence:** a credential given to one execution
  (`ExecuteOptions::with_credential`) wins over the sandbox's
  (`SandboxBuilder::with_credential`) where both apply to a request and set
  a header in common, so a per-request token overrides a sandbox-wide
  default; the other isn't applied at all, rather than in part. Among one
  level's own (or `header_injections`), the first given wins.
- **Only where the host can inspect:** over TLS the host does (the
  script's, or the child proxy's), or plain HTTP with `allow_plaintext()`
  (over gRPC, `allow_plaintext_secrets`). Anything else on a connection to
  one of its hosts and ports is refused, never sent without the headers: a
  plain-HTTP request it applies to, bytes that aren't an HTTP/1.1 request,
  and a request naming another host (in `Host` or an absolute-form target).
  Blind tunnels to its hosts are refused.
- **Hosts:** `for_hosts` takes exact names (`api.github.com`), IP addresses,
  or `*.` and a name of two labels or more (`*.github.com`, its subdomains
  only), each optionally with a port (`api.github.com:443`) to match only
  that port. Any other `*` (`*`, `*.*`, `github.com*`, `*github.com`) is
  refused, since it could match a host the script controls, and so is `*.`
  and a single label (`*.com`). Names are ASCII letters, digits, hyphens and
  dots: write internationalized names in punycode (`xn--…`); a path, space or
  invalid port is refused rather than never matching. eryx doesn't carry the
  public suffix list, so a wildcard under a public suffix (`*.co.uk`,
  `*.github.io`) is accepted but matches names anyone can register: avoiding
  those is up to you. Without a port, any port the network allows on a
  credential's host gets it.
- **Headers:** names are HTTP tokens, each set once, and not `Host`,
  `Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade`, `TE`,
  `Trailer`, `Keep-Alive`, `Accept-Encoding` or `Proxy-*`; values are
  non-empty, with no control characters (CR, LF, NUL); 64 KiB in all. Errors
  name the header, never its value.
- **No upgrades:** a connection to a host a command's credential applies to
  refuses `Upgrade` and `CONNECT` requests, so those hosts can't be used for
  WebSockets (or `h2c` and other upgrades) by that command, and a `101`
  response ends the connection: what follows one isn't framed, so it
  couldn't be masked.
- **Masking only hides whole, verbatim echoes** of each value (and of what
  follows its scheme, `Bearer`'s token or `Basic`'s payload, and the secret).
  A host that echoes request
  headers can hand the credential back in a form masking doesn't see: re-escaped
  (JSON's `\/` for `/`), re-encoded, or in pieces (`Range` and `If-Range` are
  dropped from every request on a connection carrying a credential, but other
  ways to slice a response remain). Don't give credentials for hosts that echo requests.
- **Output scrubbing is defence in depth, not a boundary.** The credential's
  value and the password of the proxy holding it (which a command finds in its
  `HTTPS_PROXY`) are scrubbed from stdout, stderr, traces, failure messages
  and (with `scrub_result`) results, but only verbatim: a script that gets a
  value can transform it, write it to a file, or split it across streamed
  writes. Masking the responses, and keeping the secret out of the sandbox,
  is the control.

## Best Practices

1. **Always specify `allowed_hosts`** — Without explicit hosts, the secret falls back to the network config's allowed hosts, which could be broader than intended.
2. **Scope secrets to the requests that need them** — give a secret a `header` and `http_rules` when it only has to reach some endpoints, so a host that echoes requests elsewhere never sees it.
3. **Combine with `NetConfig`** — Secrets require networking to be useful. Configure both together.
4. **Use separate secrets per service** — Each secret should have its own allowed hosts list.
5. **Don't disable scrubbing in production** — Scrubbing prevents accidental leakage through logs and output.
6. **Prefer credentials** — a script's requests and a shell's commands (git, gh, curl) can authenticate with a [credential](#credentials) the host adds itself, so the sandbox never holds even the placeholder.

## Security Model

- Placeholders are randomly generated on each sandbox creation, making them unpredictable
- Real values are only sent over TLS unless `allow_plaintext_secrets` is set
- Host verification uses the TCP connection target; the TLS server name and the HTTP `Host` header must match it
- Real values in responses are replaced with the placeholder before the sandbox reads them
- Scrubbing is applied to stdout, stderr, and VFS file writes
- Even if sandboxed code tries to print or write the placeholder, it appears as `[REDACTED]`

## Next Steps

- [Networking](./networking.md) — Configure network access policies
- [Sandboxes](./sandboxes.md) — Sandbox configuration
