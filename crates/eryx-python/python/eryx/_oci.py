"""Fetch a WASI command component from an OCI registry, for `--shell-command`.

A command is a single-layer Wasm artifact, as `wkg oci push` writes it. The
layer's sha256 is checked, and the `.wasm` is cached under its digest.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

_MANIFEST_TYPES = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"


class OciError(Exception):
    """A command couldn't be fetched from its registry."""


def _cache_dir() -> Path:
    base = os.environ.get("XDG_CACHE_HOME") or os.path.join(os.path.expanduser("~"), ".cache")
    return Path(base) / "eryx" / "oci"


def parse_ref(ref: str) -> tuple[str, str, str]:
    """Split ``host/repo:tag`` or ``host/repo@sha256:<hex>`` into (host, repo, reference)."""
    host, sep, rest = ref.partition("/")
    if not sep or not rest or ("." not in host and ":" not in host and host != "localhost"):
        raise OciError(f"invalid OCI reference '{ref}', expected HOST/REPO:TAG or HOST/REPO@sha256:<hex>")
    if "@" in rest:
        repo, _, reference = rest.partition("@")
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", reference):
            raise OciError(f"invalid digest in '{ref}'")
    else:
        repo, _, reference = rest.rpartition(":")
        if not repo or "/" in reference:
            raise OciError(f"'{ref}' has no tag; give :TAG or @sha256:<hex>")
    return host, repo, reference


def _token(challenge: str) -> str:
    """Get an anonymous bearer token for a `WWW-Authenticate: Bearer ...` challenge."""
    params = dict(re.findall(r'(\w+)="([^"]*)"', challenge))
    if not challenge.lower().startswith("bearer") or "realm" not in params:
        raise OciError(f"registry wants authentication this CLI doesn't do: {challenge}")
    query = urllib.parse.urlencode({k: v for k, v in params.items() if k in ("service", "scope")})
    try:
        with urllib.request.urlopen(f"{params['realm']}?{query}", timeout=30) as resp:
            body = json.load(resp)
    except urllib.error.HTTPError as exc:
        raise OciError(f"no anonymous access to {params.get('scope', 'the repository')} (HTTP {exc.code}): it doesn't exist, or needs credentials") from None
    return body.get("token") or body["access_token"]


def _get(url: str, accept: str, token: str | None) -> tuple[bytes, str | None]:
    """GET url, returning (body, token): fetches a token on a 401 and retries."""
    headers = {"Accept": accept}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=60) as resp:
            return resp.read(), token
    except urllib.error.HTTPError as exc:
        if exc.code != 401 or token:
            raise OciError(f"{url}: HTTP {exc.code} {exc.reason}") from None
        return _get(url, accept, _token(exc.headers.get("WWW-Authenticate", "")))


def fetch(ref: str) -> Path:
    """Fetch the command at ``ref`` and return the path of its cached ``.wasm``."""
    host, repo, reference = parse_ref(ref)
    base = f"https://{host}/v2/{repo}"
    try:
        manifest_bytes, token = _get(f"{base}/manifests/{reference}", _MANIFEST_TYPES, None)
    except (urllib.error.URLError, OSError) as exc:
        raise OciError(f"{ref}: {exc}") from None
    if reference.startswith("sha256:") and "sha256:" + hashlib.sha256(manifest_bytes).hexdigest() != reference:
        raise OciError(f"{ref}: manifest doesn't match its digest")
    layers = json.loads(manifest_bytes).get("layers", [])
    if len(layers) != 1:
        raise OciError(f"{ref}: expected one layer (a Wasm component), found {len(layers)}")
    digest = layers[0]["digest"]
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise OciError(f"{ref}: unsupported layer digest {digest}")

    path = _cache_dir() / f"{digest.removeprefix('sha256:')}.wasm"
    if path.is_file():
        return path
    try:
        blob, _ = _get(f"{base}/blobs/{digest}", "*/*", token)
    except (urllib.error.URLError, OSError) as exc:
        raise OciError(f"{ref}: {exc}") from None
    if "sha256:" + hashlib.sha256(blob).hexdigest() != digest:
        raise OciError(f"{ref}: layer doesn't match its digest {digest}")
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        tmp.write(blob)
    os.replace(tmp.name, path)
    return path
