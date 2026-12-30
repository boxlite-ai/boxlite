"""Trusted build entry. Upload candidate bytes without changing any environment."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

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


def reuse_host(previous, spec):
    host = previous["runner_next"]
    if (host.get("program_source") != candidate.PROGRAM_SOURCE or not reusable_runner(previous, spec)
            or previous["compatibility"] != spec["compatibility"]
            or previous["runner"] != spec["runner"]
            or host["template_version"] != spec["template_version"]
            or (spec.get("data_image") and spec["data_image"] != host["data_image"])):
        raise ValueError("pinned package host is incompatible")
    return images.package_builder(previous)


def binary(component, sha, spec, *, mock=False, stage=None, prebuilt=None):
    name = PROGRAMS[component]
    release = Path(os.getenv("CARGO_TARGET_DIR") or APPS / "target") / "release"
    expected = None
    if prebuilt is not None:
        value = spec["programs"][component]
        if value["commit"] != sha:
            raise ValueError(f"incorrect build provenance for {component}")
        expected = candidate.match(candidate.HASH, value["sha256"])
        program = Path(prebuilt)
    elif mock and component in ("api", "runner"):
        name = "mock-" + component
        images.execute("make", "cp-build", "CRATE=cp-integration-tests",
                       f"CP_BUILD_ARGS=--release --bin {name}",
                       env=dict(os.environ, CP_MOCK_VERSION=spec["mock_tag"]))
        program = release / name
    elif (APPS / component / "src/main.rs").exists():
        images.execute("make", "cp-build", "CRATE=cp-" + component,
                       f"CP_BUILD_ARGS=--release --bin {name}")
        program = release / name
    else:
        # The service owner may publish a previously qualified Linux binary.
        value = spec.get("programs", {}).get(component)
        if not value or value.get("commit") != sha or not value.get("file"):
            raise ValueError(f"incorrect build provenance for {component}")
        program = Path(value["file"])
        expected = candidate.match(candidate.HASH, value.get("sha256"))
    try:
        if program.is_symlink() or not program.is_file():
            raise ValueError(f"missing regular build input for {component}")
        if stage is not None:
            # A private builder may replace its qualified binary during a later build.
            # Pin the exact bytes handed to both image and archive builders.
            program = Path(shutil.copyfile(program, stage / name))
        native_image.check_elf(program, packaged_runner=(
            component == "runner" and spec.get("program_source") == candidate.PROGRAM_SOURCE))
        if expected and candidate.digest(program) != expected:
            raise ValueError(f"incorrect build provenance for {component}")
    except OSError:
        raise ValueError(f"unreadable build input for {component}") from None
    return program


def compose(tag, sha, spec, previous, programs, package, configs, migrations, evidence):
    refs = dict(previous.get("images", {}))
    scoped = isinstance(evidence, dict) and ("component_base" in evidence or "api_base" in evidence)
    if scoped:
        component = evidence.get("component_base", {}).get("component", "api")
        if component in spec["upstream_images"]:
            refs[component] = spec["upstream_images"][component]
    else:
        refs.update(spec["upstream_images"])
    refs.update(programs)
    data = dict(tag=tag, sha=sha, runner=spec["runner"], images=refs,
                runner_next=package or previous["runner_next"], configs=configs,
                migrations=migrations, compatibility=spec["compatibility"],
                dependencies={"cargo_lock": candidate.digest(APPS / "Cargo.lock"),
                              "runtime": spec["runtime"]}, evidence=evidence)
    if scoped:
        # The base still describes the other binaries. The selected program's
        # lockfile digest lives in its own publication evidence.
        data["dependencies"] = previous["dependencies"]
        if "component_base" in evidence:
            candidate.check_component_base(data, previous)
        else:
            candidate.check_api_base(data, previous)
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


def ultra_native(spec, *, trust=None):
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
    native_image.manifest(spec, trust=trust)


def native_inputs(spec, evidence, *, trust=None):
    ultra_native(spec, trust=trust)
    if "mock_tag" in spec or set(spec["upstream_images"]) != {"envoy", "otel-collector", "hyperdx"}:
        raise ValueError("unexpected native image inputs")
    candidate.match(r"[a-z0-9-]+", spec["template_version"])
    if spec.get("data_image"):
        candidate.match(r"[1-9][0-9]*", spec["data_image"].get("id"))
    for key in ("archive", "manifest"):
        candidate.match("sha256:" + candidate.HASH, spec["runner"][key])
    if not spec["compatibility"]["minimum"] or not evidence:
        raise ValueError("missing required checks or compatibility")
    for ref in spec["upstream_images"].values():
        candidate.match(candidate.IMAGE, ref)
        if "/ultra-mock-" in ref:
            raise ValueError("mock image in native build")


def build(args):
    tag = candidate.match(candidate.TAG, args.tag)
    if tag.startswith("manual-v"):
        raise ValueError("reserved for manual ultra publication")
    reserved = tag.startswith("ultra-v")
    if reserved and (os.environ.get("GITHUB_EVENT_NAME") != "push"
                     or os.environ.get("GITHUB_REF") != f"refs/tags/{tag}"
                     or os.environ.get("CP_BUILD_CHANNEL") != "ultra-native" or args.previous):
        raise ValueError("ultra versions require the dedicated native tag workflow")
    sha = git("rev-parse", "HEAD")
    if sha != args.sha or sha != git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}"):
        raise ValueError("build checkout or release tag moved")
    spec = json.loads(args.spec.read_bytes(), object_pairs_hook=candidate.distinct)
    mock = os.environ.get("CP_BUILD_CHANNEL") == "ultra-mock"
    if mock != tag.startswith("mock-") or "mock_tag" in spec:
        raise ValueError("mock tag and builder must agree")
    native = os.environ.get("CP_BUILD_CHANNEL") == "ultra-native"
    if native:
        native_inputs(spec, args.evidence)
        git("diff", "--exit-code", "--quiet", sha)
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
    runner_builder = None
    if "host_base" in spec:
        # Only the protected tag builder's private specification may opt in.
        # Never accept a caller-supplied previous release for a reserved tag.
        pin = spec["host_base"]
        if not reserved or not native or set(pin) != {"tag", "sha256"} or pin["tag"] == tag:
            raise ValueError("unexpected host base")
        _, base = candidate.download(candidate.match(candidate.TAG, pin["tag"]),
                                     candidate.match(candidate.HASH, pin["sha256"]),
                                     folder / "host", environment="ultra", bucket=spec["bucket"])
        runner_builder = reuse_host(candidate.validate(base), spec)
    elif native and "runner" in targets and previous and spec.get("program_source") == candidate.PROGRAM_SOURCE:
        runner_builder = reuse_host(previous, spec)
    if native and "runner" in targets:
        native_image.preflight(spec, require_base=runner_builder is None)
    with tempfile.TemporaryDirectory(dir=folder) as staging:
        programs = {name: binary(name, sha, spec, mock=mock, stage=Path(staging) if native else None)
                    for name in sorted(targets)}
        configs, migrations = candidate.snapshots()
        if native:
            git("diff", "--exit-code", "--quiet", sha)
        checksum = publish(tag, sha, spec, previous, programs, folder, configs, migrations,
                           args.evidence, reserved=reserved, runner_builder=runner_builder)
    # Manifests contain project-scoped object and disk references. Distribute
    # only via the private bucket, including incremental builds reusing disks.
    print(json.dumps(dict(tag=tag, sha=sha, sha256=checksum, rebuilt=sorted(targets))))


def publish(tag, sha, spec, previous, programs, folder, configs, migrations, evidence, *, reserved,
            runner_builder=None):
    runner_builder = runner_builder or images.build
    if reserved:
        # Create-only claim before any image push. Never clear it on timeout.
        claim = folder / "build-claim.json"
        claim.write_text(json.dumps(dict(tag=tag, sha=sha, evidence=evidence)))
        images.upload(claim, f"gs://{spec['bucket']}/releases/{tag}/{claim.name}")
    image_tag = tag if tag.startswith("manual-v") else sha
    refs = {k: images.oci(v, k, spec["registry"], image_tag)
            for k, v in programs.items() if k != "runner"}
    package = runner_builder(programs["runner"], folder, spec, tag, sha) if "runner" in programs else None
    raw, checksum = compose(tag, sha, spec, previous, refs, package, configs, migrations, evidence)
    manifest = folder / "release-candidate.json"
    manifest.write_bytes(raw)
    (folder / "release-candidate.sha256").write_text(checksum + "\n")
    images.upload(manifest, f"gs://{candidate.match('[a-z0-9.-]+', spec['bucket'])}/releases/{tag}/{manifest.name}")
    return checksum


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for name in ("tag", "sha", "evidence"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--previous")
    parser.add_argument("--previous-sha256")
    parser.add_argument("--spec", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    try:
        build(parser.parse_args())
    except (OSError, LookupError, AttributeError, TypeError, ValueError, RuntimeError, subprocess.SubprocessError):
        sys.exit("Candidate build blocked. Check the pinned checkout, private inputs and publication state.")
