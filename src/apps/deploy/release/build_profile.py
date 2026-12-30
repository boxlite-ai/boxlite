"""Private, version-independent handoff for operators using the same ultra pool."""
import base64
import hashlib
import json
import os
import subprocess
from pathlib import Path

from ci import candidate as builder
from infra import isolation
from release import candidate, native_image, state

TRUST = ("trust.json", "trust.pub", "trust.sig", "rpc-ca.crt", "https-ca.crt")
MAX_PROFILE = 128 * 1024
FIELDS = ("bucket", "image_project", "registry", "template_version", "base_raw_sha256",
          "data_image", "runtime", "compatibility", "runner", "upstream_images")


def private_path(path):
    if (os.getenv("GITHUB_ACTIONS") or not path.is_absolute() or path.resolve() != path
            or any((p / ".git").exists() for p in path.parents)):
        raise ValueError("use a private path outside Git on the operator workstation")


def validate(spec, registry, trust):
    if (spec["registry"] != registry or set(spec["data_image"]) != {"id", "path"}
            or set(spec["runner"]) != {"archive", "manifest"} or set(spec["compatibility"]) != {"minimum"}
            or not spec["native"]["profile"].get("trust_pub_sha256")):
        raise ValueError("expected a pinned ultra data image and signed trust profile")
    for value in (spec["runtime"], spec["compatibility"]["minimum"]):
        candidate.match(r"[a-zA-Z0-9._+-]{1,128}", value)
    builder.native_inputs(spec, "private-profile", trust=trust)


def export(source, output, registry):
    private_path(output)
    spec = state.read(source)
    trust = native_image.trust_directory()
    validate(spec, registry, trust)
    # Only copy stable settings and signed public material. Never copy a PKI
    # directory, local filenames, old executable pins or operator credentials.
    files = {name: base64.b64encode((trust / name).read_bytes()).decode() for name in TRUST}
    record = dict(format=1, settings={key: spec[key] for key in FIELDS},
                  profile=spec["native"]["profile"], trust=files)
    if "program_source" in spec:
        record["format"] = 2
        record["settings"]["program_source"] = spec["program_source"]
    state.publish(output, record)
    return dict(status="VERIFIED", sha256=candidate.digest(output), published=False)


def approved_pin():
    if "CP_MANUAL_PROFILE_SHA256" in os.environ:
        return candidate.match(candidate.HASH, os.environ["CP_MANUAL_PROFILE_SHA256"])
    path = Path.home() / ".boxlite-cpctrl/ultra-profile.sha256"
    if not path.exists() and not path.is_symlink():
        return None
    private_path(path)
    info = path.stat()
    if (not path.is_file() or info.st_uid != os.getuid() or info.st_mode & 0o077
            or info.st_size > 66):
        raise ValueError("unsafe local build profile pin")
    return candidate.match(candidate.HASH, path.read_text().strip())


def download(pin, account):
    """Read one immutable object. Never trust a checksum from the same bucket."""
    candidate.match(candidate.HASH, pin)
    project = candidate.match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", candidate.ULTRA_PROJECT)
    bucket = candidate.match(r"ultra-(?!mock-)[a-z0-9][a-z0-9-]{0,56}", os.environ["CP_ULTRA_RELEASE_BUCKET"])
    if os.getenv("GITHUB_ACTIONS") or isolation.PROJECT != project:
        raise ValueError("expected the operator workstation and pinned project")
    name = f"build-profiles/{pin}.json"
    uri = f"gs://{bucket}/{name}"
    flags = ["--project", project, "--account", account(), "--quiet"]
    try:
        metadata = json.loads(subprocess.check_output([
            "gcloud", "storage", "objects", "describe", uri, "--raw", "--format=json", *flags,
        ], stderr=subprocess.PIPE, timeout=60), object_pairs_hook=candidate.distinct)
        generation = candidate.match(r"[1-9][0-9]{0,19}", metadata["generation"])
        size = int(candidate.match(r"[1-9][0-9]{0,5}", metadata["size"]))
        if metadata["bucket"] != bucket or metadata["name"] != name or size > MAX_PROFILE:
            raise ValueError("unexpected profile object or size")
        # gcloud treats a range past EOF as a failed download. Pin the same
        # generation so replacement cannot change the validated size.
        raw = subprocess.check_output([
            "gcloud", "storage", "cat", f"{uri}#{generation}", f"--range=0-{size - 1}", *flags,
        ], stderr=subprocess.PIPE, timeout=60)
        if len(raw) != size:
            raise ValueError("incomplete profile download")
        return raw
    except subprocess.SubprocessError:
        raise ValueError("cannot read pinned profile, check personal gcloud login and object access") from None


def read_profile(pin, account):
    if "CP_MANUAL_PROFILE" in os.environ:
        path = Path(os.environ["CP_MANUAL_PROFILE"])
        private_path(path)
        if not path.is_file() or path.stat().st_size > MAX_PROFILE:
            raise ValueError("invalid build profile")
        raw = path.read_bytes()
    else:
        raw = download(pin, account)
    if len(raw) > MAX_PROFILE:
        raise ValueError("oversized build profile")
    if hashlib.sha256(raw).hexdigest() != candidate.match(candidate.HASH, pin):
        raise ValueError("build profile checksum mismatch")
    record = json.loads(raw, object_pairs_hook=candidate.distinct)
    fields = set(FIELDS)
    if type(record["format"]) is not int:
        raise ValueError("invalid build profile format")
    if record["format"] == 2 and record["settings"].get("program_source") == "package-v1":
        fields.add("program_source")
    elif record["format"] != 1:
        raise ValueError("unsupported build profile")
    if (set(record["settings"]) != fields
            or set(record["trust"]) != set(TRUST)):
        raise ValueError("unexpected build profile fields")
    return record


def restore(record, stage, pins):
    """Populate only the private staging directory owned by manual_inputs.fetch."""
    trust = stage / "trust"
    trust.mkdir(mode=0o700)
    for name in TRUST:
        with (trust / name).open("xb") as dest:
            dest.write(base64.b64decode(record["trust"][name], validate=True))
    spec = dict(record["settings"], programs=pins["programs"],
                native=dict(pins["native"], profile=record["profile"]))
    validate(spec, os.environ["CP_ULTRA_REGISTRY"], trust)
    state.publish(stage / "spec.json", spec)
