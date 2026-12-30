"""Private, version-independent handoff for operators using the same ultra pool."""
import base64
import hashlib
import json
import os
from pathlib import Path

from ci import candidate as builder
from release import candidate, native_image, state

TRUST = ("trust.json", "trust.pub", "trust.sig", "rpc-ca.crt", "https-ca.crt")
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
    state.publish(output, record)
    return dict(status="VERIFIED", sha256=candidate.digest(output), published=False)


def restore(path, pin, stage, pins):
    """Populate only the private staging directory owned by manual_inputs.fetch."""
    private_path(path)
    if path.stat().st_size > 131072 or not path.is_file():
        raise ValueError("invalid build profile")
    raw = path.read_bytes()
    if hashlib.sha256(raw).hexdigest() != candidate.match(candidate.HASH, pin):
        raise ValueError("build profile checksum mismatch")
    record = json.loads(raw, object_pairs_hook=candidate.distinct)
    if (record["format"] != 1 or set(record["settings"]) != set(FIELDS)
            or set(record["trust"]) != set(TRUST)):
        raise ValueError("unexpected build profile fields")
    trust = stage / "trust"
    trust.mkdir(mode=0o700)
    for name in TRUST:
        with (trust / name).open("xb") as dest:
            dest.write(base64.b64decode(record["trust"][name], validate=True))
    spec = dict(record["settings"], programs=pins["programs"],
                native=dict(pins["native"], profile=record["profile"]))
    validate(spec, os.environ["CP_ULTRA_REGISTRY"], trust)
    state.publish(stage / "spec.json", spec)
