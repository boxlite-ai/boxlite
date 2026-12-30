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


PROGRAM_SOURCE = "package-v1"
PACKAGE_IMAGE = "ultra-runner-next-pkg1-"
COMPONENTS = {*CONFIG, "runner", "migrate"}


def check_source(image, source):
    name = image.rsplit("/", 1)[-1]
    if source is None:
        if name.startswith(PACKAGE_IMAGE):
            raise ValueError("package image requires program metadata")
        return
    match(PROGRAM_SOURCE, source)
    match(PACKAGE_IMAGE + "[a-f0-9]{20}", name)


def check_native(runner, mock):
    # Pre-native release records remain readable during recovery. A partial
    # new record must never take the legacy path.
    pins = {"native_sha256", "build_sha256", "image_digest"}
    check_source(runner.get("system_image", {}).get("path", ""), runner.get("program_source"))
    if "program_source" in runner and (mock or runner["program_source"] != PROGRAM_SOURCE
                                       or not pins.issubset(runner)):
        raise ValueError("unverified package host")
    if pins.isdisjoint(runner):
        return
    if mock or not pins.issubset(runner):
        raise ValueError("incompatible or incomplete native Runner pins")
    match(HASH, runner["native_sha256"])
    match(HASH, runner["build_sha256"])
    match("sha256:" + HASH, runner["image_digest"])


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
    check_native(r, tag.startswith("mock-"))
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
    check_native(runner, mock)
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
    if "program_source" in runner and environment != "ultra":
        raise ValueError("package hosts require ultra")
    if environment == "ultra" and not mock:
        for kind in ("system_image", "data_image"):
            match(f"projects/{ULTRA_PROJECT}/global/images/ultra-[a-z0-9-]+", runner[kind]["path"])
    return mock


def download(tag, expected, directory, *, environment=None, bucket=None):
    from infra import isolation
    managed = isolation.managed()
    if managed and (environment != "ultra" or tag.startswith("mock-") or not os.getenv("CP_RELEASE_BUCKET")):
        raise ValueError("management host requires private native artifacts")
    folder = Path(directory)
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / "release-candidate.json"
    mock = match(TAG, tag).startswith("mock-")
    if bucket is None:
        bucket = os.environ.get("CP_RELEASE_BUCKET", "")
    if mock and environment != "ultra":
        raise ValueError("mock tag outside ultra")
    if mock or environment == "ultra" or bucket:
        match(MOCK_BUCKET if mock else r"[a-z0-9][a-z0-9.-]*[a-z0-9]", bucket)
        if mock != bucket.startswith("ultra-mock-") or (environment == "ultra") != bucket.startswith("ultra-"):
            raise ValueError("release bucket outside requested channel")
    if not path.exists() and bucket:
        uri = f"gs://{bucket}/releases/{tag}/{path.name}"
        try:
            subprocess.run(["gcloud", "storage", "cp", uri, path], check=True, timeout=120,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except subprocess.SubprocessError:
            raise RuntimeError("private candidate download failed") from None
    elif not path.exists():
        subprocess.run(["gh", "release", "download", match(TAG, tag), "--repo",
                        "boxlite-ai/boxlite", "--pattern", path.name, "--dir", folder],
                       check=True, timeout=120)
    manifest = parse(path.read_bytes(), tag, expected)
    if "native_sha256" in manifest["runner_next"]:
        if not bucket or not manifest["runner_next"]["package_uri"].startswith(f"gs://{bucket}/releases/"):
            raise ValueError("native release requires its private artifact bucket")
    check_channel(manifest, environment, bucket)
    if managed:
        validate_managed(manifest, bucket)
    return path, manifest


def validate_managed(manifest, bucket):
    """Require immutable application images from the same dedicated ultra repository."""
    validate(manifest)
    runner = manifest["runner_next"]
    if (bucket != os.environ["CP_RELEASE_BUCKET"] or check_channel(manifest, "ultra", bucket)
            or "native_sha256" not in runner):
        raise ValueError("native candidate required for management host")
    prefix = rf"[a-z0-9-]+-docker\.pkg\.dev/{re.escape(ULTRA_PROJECT)}/ultra-(?!mock-)[a-z0-9-]+"
    repos = set()
    for app in ("api", "autoscaler"):
        image = match(prefix + f"/{app}@sha256:" + HASH, manifest["images"][app])
        repos.add(image.rsplit("/", 1)[0])
    if len(repos) != 1:
        raise ValueError("mixed application repositories")


def check_api_base(manifest, previous):
    """Only an API image can differ from the digest-pinned full release."""
    validate(previous)
    evidence = manifest["evidence"]
    origin = previous["evidence"]
    if (manifest["tag"] == previous["tag"] or evidence["api_base"]["tag"] != previous["tag"]
            or "api_base" in origin or evidence["source"] != "cpctrl" or origin["source"] != "cpctrl"
            or origin["commit"] != previous["sha"] or evidence["commit"] != manifest["sha"]
            or "native_sha256" not in previous["runner_next"]
            or any(manifest[key] != previous[key] for key in
                   ("runner_next", "runner", "dependencies", "configs", "migrations", "compatibility"))
            or manifest["images"] != dict(previous["images"], api=manifest["images"]["api"])
            or any(evidence["programs"][k] != origin["programs"][k] for k in ("runner", "autoscaler"))):
        raise ValueError("API publication changed a pinned dependency")


def check_component_base(manifest, previous):
    """Reconstruct the permitted delta; no unrelated pins may change."""
    validate(previous)
    evidence = manifest["evidence"]
    base = evidence["component_base"]
    component = base["component"]
    origin = previous["evidence"]
    if (component not in COMPONENTS or manifest["tag"] == previous["tag"]
            or base["tag"] != previous["tag"] or "api_base" in evidence or "api_base" in origin
            or origin.get("component_base", {}).get("component", "runner") != "runner"
            or evidence["source"] != "cpctrl" or origin["source"] != "cpctrl"
            or origin["commit"] != previous["sha"] or evidence["commit"] != manifest["sha"]
            or "native_sha256" not in previous["runner_next"]
            or any(manifest[k] != previous[k] for k in ("runner", "compatibility", "dependencies"))):
        raise ValueError("invalid component release base")
    programs = dict(origin["programs"])
    refs, configs = dict(previous["images"]), dict(previous["configs"])
    migrations = previous["migrations"]
    runner = dict(previous["runner_next"])
    if component in programs:
        programs[component] = match(HASH, evidence["programs"][component])
    if component in CONFIG:
        refs[component] = manifest["images"][component]
        configs[component] = manifest["configs"][component]
    if component == "migrate":
        if not migrations.items() <= manifest["migrations"].items():
            raise ValueError("migration history changed")
        migrations = manifest["migrations"]
    if component == "runner":
        if (runner.get("program_source") != PROGRAM_SOURCE
                or runner["binary_digest"] == "sha256:" + programs["runner"]):
            raise ValueError("Runner release requires a compatible package host and a new program")
        runner.update(binary_digest="sha256:" + programs["runner"],
                      package_sha256=manifest["runner_next"]["package_sha256"],
                      package_uri=runner["package_uri"].rsplit("/", 2)[0] + "/" + manifest["tag"] + "/runner-next.tar.gz")
    if (evidence["programs"] != programs or manifest["images"] != refs or manifest["configs"] != configs
            or manifest["runner_next"] != runner or manifest["migrations"] != migrations):
        raise ValueError("component publication changed an unrelated input")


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
