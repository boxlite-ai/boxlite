"""Trusted build entry. Upload candidate bytes without changing any environment."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess

from release import candidate, images, native_image

APPS = candidate.APPS
PROGRAMS = {"api": "cp-api", "runner": "cp-runner", "autoscaler": "autoscaler-next"}


def affected(paths):
    targets = set()
    for name in paths:
        if name.startswith(("src/apps/crates/", "src/apps/Cargo.", "src/shared/", "src/deps/",
                            "Cargo.lock", "Cargo.toml", "rust-toolchain.", ".cargo/",
                            "src/apps/deploy/runner-image/", "src/apps/ci/candidate.py",
                            "src/apps/deploy/release/images.py")):
            targets.update(PROGRAMS)
        if name.startswith(("src/boxlite/", "src/vmm/", "src/guest/", "src/apps/deploy/scripts/install-runner-next",
                            "src/apps/deploy/release/native_image.py")):
            targets.add("runner")
        for component in PROGRAMS:
            if name.startswith(f"src/apps/{component}/"):
                targets.add(component)
    return targets


def reusable_runner(previous, spec):
    pins = native_image.fingerprints(spec, native_image.manifest(spec))
    runner = previous["runner_next"]
    return bool(runner.get("image_digest")) and all(runner.get(key) == value for key, value in pins.items())


def binary(component, sha, spec, *, mock=False):
    name = PROGRAMS[component]
    if mock and component in ("api", "runner"):
        name = "mock-" + component
        images.execute("make", "cp-build", "CRATE=cp-integration-tests",
                       f"CP_BUILD_ARGS=--release --bin {name}",
                       env=dict(os.environ, CP_MOCK_VERSION=spec["mock_tag"]))
        program = Path(os.getenv("CARGO_TARGET_DIR", APPS / "target")) / "release" / name
    elif (APPS / component / "src/main.rs").exists():
        images.execute("make", "cp-build", "CRATE=cp-" + component,
                       f"CP_BUILD_ARGS=--release --bin {name}")
        program = Path(os.getenv("CARGO_TARGET_DIR", APPS / "target")) / "release" / name
    else:
        # The service owner may publish a previously qualified Linux binary.
        value = spec["programs"][component]
        program = Path(value["file"])
        if value["commit"] != sha or candidate.digest(program) != value["sha256"]:
            raise ValueError(f"incorrect build provenance for {component}")
    with program.open("rb") as f:
        header = f.read(20)
    if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
        raise ValueError("expected an x86_64 Linux executable")
    return program


def compose(tag, sha, spec, previous, programs, package, configs, migrations, evidence):
    refs = dict(previous.get("images", {}))
    refs.update(spec["upstream_images"])
    refs.update(programs)
    data = dict(tag=tag, sha=sha, runner=spec["runner"], images=refs,
                runner_next=package or previous["runner_next"], configs=configs,
                migrations=migrations, compatibility=spec["compatibility"],
                dependencies={"cargo_lock": candidate.digest(APPS / "Cargo.lock"),
                              "runtime": spec["runtime"]}, evidence=evidence)
    if "mock_tag" in spec:
        data["mock_environment"] = "ultra"
    candidate.check_channel(data, "ultra" if spec.get("bucket", "").startswith("ultra-") else None, spec.get("bucket", ""))
    raw = (json.dumps(candidate.validate(data), sort_keys=True, indent=2) + "\n").encode()
    import hashlib
    checksum = hashlib.sha256(raw).hexdigest()
    candidate.parse(raw, tag, checksum)
    return raw, checksum


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def ultra_native(spec):
    """Constrain all write destinations before building or pushing the first image."""
    project = candidate.match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", candidate.ULTRA_PROJECT)
    bucket = candidate.match(r"ultra-(?!mock-)[a-z0-9](?:[a-z0-9-]{0,55}[a-z0-9])?",
                             os.environ.get("CP_ULTRA_RELEASE_BUCKET"))
    if spec["bucket"] != bucket or spec["image_project"] != project:
        raise ValueError("unexpected ultra release destination")
    candidate.match(rf"[a-z0-9-]+-docker\.pkg\.dev/{re.escape(project)}/ultra-(?!mock-)[a-z0-9-]+",
                    spec["registry"])
    if spec.get("data_image"):
        candidate.match(rf"projects/{re.escape(project)}/global/images/ultra-(?!mock-)[a-z0-9-]+",
                        spec["data_image"]["path"])
    native_image.manifest(spec)


def build(args):
    tag = candidate.match(candidate.TAG, args.tag)
    sha = git("rev-parse", "HEAD")
    if sha != args.sha or sha != git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}"):
        raise ValueError("build checkout or release tag moved")
    spec = json.loads(args.spec.read_bytes(), object_pairs_hook=candidate.distinct)
    mock = os.environ.get("CP_BUILD_CHANNEL") == "ultra-mock"
    if mock != tag.startswith("mock-") or "mock_tag" in spec:
        raise ValueError("mock tag and builder must agree")
    native = os.environ.get("CP_BUILD_CHANNEL") == "ultra-native"
    if native:
        ultra_native(spec)
    if mock:
        candidate.match(candidate.MOCK_BUCKET, spec["bucket"])
        candidate.match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", candidate.ULTRA_PROJECT)
        candidate.match(candidate.MOCK_REGISTRY, spec["registry"])
        if spec["image_project"] != candidate.ULTRA_PROJECT or spec.get("data_image") or args.previous:
            raise ValueError("mock builds must produce both disks in the isolated project scope")
        spec["mock_tag"] = tag
    elif (spec["bucket"].startswith("ultra-mock-") or "/ultra-mock-" in spec["registry"]
          or "/ultra-mock-" in (spec.get("data_image") or {}).get("path", "")):
        raise ValueError("reserved mock build destination")
    if spec["bucket"].startswith("ultra-") and spec["image_project"] != candidate.ULTRA_PROJECT:
        raise ValueError("unexpected ultra image project")
    if set(spec["upstream_images"]) != {"envoy", "otel-collector", "hyperdx"}:
        raise ValueError("only upstream services may supply prebuilt image pins")
    folder = args.output
    folder.mkdir(parents=True, exist_ok=False)
    previous, targets = {}, set(PROGRAMS)
    if args.previous:
        _, previous = candidate.download(args.previous, args.previous_sha256, folder / "previous",
                                         bucket=spec["bucket"],
                                         environment="ultra" if spec["bucket"].startswith("ultra-") else None)
        candidate.validate(previous)
        if native and any(not previous["images"][k].startswith(spec["registry"] + "/" + k + "@")
                          for k in ("api", "autoscaler")):
            raise ValueError("unexpected previous ultra registry")
        git("merge-base", "--is-ancestor", previous["sha"], sha)
        targets = affected(git("diff", "--name-only", previous["sha"], sha).splitlines())
        if "runner" not in targets and not reusable_runner(previous, spec):
            targets.add("runner")
    programs = {name: binary(name, sha, spec, mock=mock) for name in sorted(targets)}
    configs, migrations = candidate.snapshots()
    refs = {k: images.oci(v, k, spec["registry"], sha) for k, v in programs.items() if k != "runner"}
    package = images.build(programs["runner"], folder, spec, tag, sha) if "runner" in programs else None
    raw, checksum = compose(tag, sha, spec, previous, refs, package, configs, migrations, args.evidence)
    manifest = folder / "release-candidate.json"
    manifest.write_bytes(raw)
    (folder / "release-candidate.sha256").write_text(checksum + "\n")
    images.upload(manifest, f"gs://{candidate.match('[a-z0-9.-]+', spec['bucket'])}/releases/{tag}/{manifest.name}")
    # Manifests contain project-scoped object and disk references. Distribute
    # only via the private bucket, including incremental builds reusing disks.
    print(json.dumps(dict(tag=tag, sha=sha, sha256=checksum, rebuilt=sorted(targets))))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for name in ("tag", "sha", "evidence"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--previous")
    parser.add_argument("--previous-sha256")
    parser.add_argument("--spec", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    build(parser.parse_args())
