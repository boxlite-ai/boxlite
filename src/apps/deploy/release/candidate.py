"""Read immutable candidate bytes. Changing whitespace changes the pool pointer."""
import hashlib
import json
import os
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
ULTRA_PROJECT = os.getenv("CP_ULTRA_PROJECT", "")
MOCK_BUCKET = r"ultra-mock-[a-z0-9][a-z0-9-]*"
MOCK_REGISTRY = rf"[a-z0-9-]+-docker\.pkg\.dev/{ULTRA_PROJECT}/ultra-mock-[a-z0-9-]+"
MOCK_DISK = f"projects/{ULTRA_PROJECT}/global/images/ultra-mock-"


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


def check_channel(manifest, environment, bucket):
    """Reject mismatches between the trusted release scope and any test artifact."""
    if environment == "ultra":
        match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", ULTRA_PROJECT)
    mock = manifest["tag"].startswith("mock-")
    runner = manifest["runner_next"]
    if mock:
        if environment != "ultra" or manifest.get("mock_environment") != "ultra":
            raise ValueError("mock artifacts require ultra")
        match(MOCK_BUCKET, bucket)
        match(rf"gs://{re.escape(bucket)}/releases/{re.escape(manifest['tag'])}/runner-next\.tar\.gz",
              runner["package_uri"])
        for key in ("system_image", "data_image"):
            match(re.escape(MOCK_DISK) + r"[a-z0-9-]+", runner[key]["path"])
        for component in ("api", "autoscaler"):
            match(MOCK_REGISTRY + f"/{component}@sha256:" + HASH, manifest["images"][component])
    elif ("mock_environment" in manifest or (environment == "ultra" and bucket.startswith("ultra-mock-"))
          or runner["package_uri"].startswith("gs://ultra-mock-")
          or "/releases/mock-" in runner["package_uri"]
          or any("/global/images/ultra-mock-" in runner[k]["path"] for k in ("system_image", "data_image"))
          or any("/ultra-mock-" in v for v in manifest.get("images", {}).values())):
        raise ValueError("test artifacts cannot enter a regular release")
    if environment == "ultra" and not runner["package_uri"].startswith(
            "gs://" + match("ultra-[a-z0-9-]+", bucket) + "/releases/"):
        raise ValueError("ultra requires its own artifact bucket")
    if environment == "ultra" and not mock:
        for kind in ("system_image", "data_image"):
            match(f"projects/{ULTRA_PROJECT}/global/images/ultra-[a-z0-9-]+", runner[kind]["path"])
    return mock


def download(tag, expected, directory, *, environment=None):
    folder = Path(directory)
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / "release-candidate.json"
    mock = match(TAG, tag).startswith("mock-")
    bucket = os.environ.get("CP_RELEASE_BUCKET", "")
    if mock and environment != "ultra":
        raise ValueError("mock tag outside ultra")
    if not path.exists() and mock:
        uri = f"gs://{match(MOCK_BUCKET, bucket)}/releases/{tag}/{path.name}"
        subprocess.run(["gcloud", "storage", "cp", uri, path], check=True, timeout=120)
    elif not path.exists():
        subprocess.run(["gh", "release", "download", match(TAG, tag), "--repo",
                        "boxlite-ai/boxlite", "--pattern", path.name, "--dir", folder],
                       check=True, timeout=120)
    manifest = parse(path.read_bytes(), tag, expected)
    check_channel(manifest, environment, bucket)
    return path, manifest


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
