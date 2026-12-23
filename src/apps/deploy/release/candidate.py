"""Read immutable candidate bytes. Changing whitespace changes the pool pointer."""
import hashlib
import json
from pathlib import Path
import re
import subprocess

APPS = Path(__file__).resolve().parents[2]
CONFIG = {
    "api": "kubernetes/manifests.py",
    "autoscaler": "kubernetes/manifests.py",
    "envoy": "envoy/config.json",
    "otel-collector": "observability/collector.yaml",
    "hyperdx": "observability/hyperdx.json",
}
IMAGE = r"[a-z0-9][a-z0-9._:/-]*@sha256:[0-9a-f]{64}"
TAG = r"[a-z0-9][a-z0-9.-]{0,127}"
HASH = r"[a-f0-9]{64}"


def match(pattern, text):
    if not isinstance(text, str) or not re.fullmatch(pattern, text):
        raise ValueError("invalid release identifier, digest or resource path")
    return text


def digest(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def distinct(pairs):
    data = dict(pairs)
    if len(data) != len(pairs):
        raise ValueError("duplicate manifest key")
    return data


def parse(raw, tag, sha256):
    if hashlib.sha256(raw).hexdigest() != match(HASH, sha256):
        raise ValueError("candidate file replaced")
    data = json.loads(raw, object_pairs_hook=distinct)
    if data["tag"] != match(TAG, tag):
        raise ValueError("candidate tag mismatch")
    match(r"[0-9a-f]{40}", data["sha"])
    for name in ("archive", "manifest"):
        match("sha256:" + HASH, data["runner"][name])
    r = data["runner_next"]
    if r["pool"] != "next":
        raise ValueError("wrong pool")
    match("sha256:" + HASH, r["binary_digest"])
    match(HASH, r["package_sha256"])
    match(r"gs://[a-z0-9.-]+/releases/[a-z0-9.-]+/runner-next\.tar\.gz", r["package_uri"])
    match(r"[a-z0-9-]+", r["template_version"])
    for image in ("system_image", "data_image"):
        match(r"projects/[a-z0-9-]+/global/images/[a-z0-9-]+", r[image]["path"])
        match(r"[1-9][0-9]*", r[image]["id"])
    if r["system_image"]["id"] == r["data_image"]["id"]:
        raise ValueError("duplicate image identity")
    return data


def download(tag, expected, directory):
    folder = Path(directory)
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / "release-candidate.json"
    if not path.exists():
        subprocess.run(["gh", "release", "download", match(TAG, tag), "--repo",
                        "boxlite-ai/boxlite", "--pattern", path.name, "--dir", folder],
                       check=True, timeout=120)
    return path, parse(path.read_bytes(), tag, expected)


def snapshots():
    return ({name: digest(APPS / "deploy" / path) for name, path in CONFIG.items()},
            {path.name: digest(path) for path in sorted((APPS / "migrations").glob("*.sql"))})


def validate(data):
    for key in CONFIG:
        match(IMAGE, data["images"][key])
        match(HASH, data["configs"][key])
    for name, checksum in data["migrations"].items():
        match(r"[0-9]+_[a-z0-9_]+\.sql", name)
        match(HASH, checksum)
    if not data["migrations"] or not data["compatibility"]["minimum"] or not data["evidence"]:
        raise ValueError("missing required checks or compatibility")
    match(HASH, data["dependencies"]["cargo_lock"])
    return data
