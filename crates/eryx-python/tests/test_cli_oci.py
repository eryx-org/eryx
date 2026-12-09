"""The CLI's OCI fetch (`eryx._oci`), against a stand-in registry: no network."""

import hashlib
import json

import pytest

from eryx import _oci

WASM = b"\0asm fake component"
LAYER = "sha256:" + hashlib.sha256(WASM).hexdigest()


def registry(monkeypatch, tmp_path, blob=WASM, manifest=None):
    """Serve one manifest and its blob; return the list of URLs fetched."""
    manifest = manifest if manifest is not None else json.dumps({"layers": [{"digest": LAYER}]}).encode()
    fetched = []

    def get(url, accept, token):
        fetched.append(url)
        return (blob if "/blobs/" in url else manifest), None

    monkeypatch.setattr(_oci, "_get", get)
    monkeypatch.setenv("XDG_CACHE_HOME", str(tmp_path))
    return fetched, manifest


def test_fetches_checks_and_caches(monkeypatch, tmp_path):
    fetched, _ = registry(monkeypatch, tmp_path)
    path = _oci.fetch("ghcr.io/o/cmd:1")
    assert path.read_bytes() == WASM
    assert fetched == ["https://ghcr.io/v2/o/cmd/manifests/1", f"https://ghcr.io/v2/o/cmd/blobs/{LAYER}"]
    assert _oci.fetch("ghcr.io/o/cmd:1") == path
    assert len(fetched) == 3  # the cached blob isn't fetched again


def test_layer_must_match_its_digest(monkeypatch, tmp_path):
    registry(monkeypatch, tmp_path, blob=b"tampered")
    with pytest.raises(_oci.OciError, match="doesn't match its digest"):
        _oci.fetch("ghcr.io/o/cmd:1")
    assert not list(tmp_path.rglob("*.wasm"))


def test_manifest_must_match_a_digest_ref(monkeypatch, tmp_path):
    fetched, manifest = registry(monkeypatch, tmp_path)
    good = "sha256:" + hashlib.sha256(manifest).hexdigest()
    assert _oci.fetch(f"ghcr.io/o/cmd:1@{good}").read_bytes() == WASM
    assert fetched[0] == f"https://ghcr.io/v2/o/cmd/manifests/{good}"  # the tag is only a label
    with pytest.raises(_oci.OciError, match="manifest doesn't match"):
        _oci.fetch("ghcr.io/o/cmd@sha256:" + "0" * 64)


def test_a_manifest_that_isnt_json(monkeypatch, tmp_path):
    registry(monkeypatch, tmp_path, manifest=b"<html>portal</html>")
    with pytest.raises(_oci.OciError, match="isn't an image manifest"):
        _oci.fetch("ghcr.io/o/cmd:1")


def test_token_service_must_be_https():
    with pytest.raises(_oci.OciError, match="isn't https"):
        _oci._token('Bearer realm="file:///etc/passwd",scope="x"')
