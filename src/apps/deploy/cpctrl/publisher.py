"""One-shot native publication on an operator's trusted Linux builder."""
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile

from ci import candidate as builder
from release import candidate, disk_pack, image_import, images, native_image, state

VERSION = r"manual-v[0-9]+(?:\.[0-9]+){2}(?:-rc\.[1-9][0-9]*)?"
TOOLS = ("docker", "gcloud", "guestfish", "tar", "mkfs.ext4", "dumpe2fs", "e2fsck", "modinfo")


def pins(args):
    if (args.env != "ultra" or args.managed_ultra or args.local_ultra or args.region
            or os.getenv("GITHUB_ACTIONS") or (args.verb != "pack" and os.getenv("CP_MANAGEMENT_SHA256"))
            or os.getenv("CP_OPS_ISOLATED") != "1"):
        raise ValueError("use a verified standalone cpctrl bundle with --env ultra")
    required = ["CP_OPS_SHA256", "CP_OPS_COMMIT", "CP_ULTRA_RELEASE_BUCKET", "CP_ULTRA_REGISTRY"]
    if args.verb in ("pack", "publish"):
        required.extend(("CP_BASE_RAW", "CP_NATIVE_RUNTIME_DIR"))
    missing = [key for key in required if not os.getenv(key)]
    if not candidate.ULTRA_PROJECT:
        missing.append("CP_ULTRA_PROJECT")
    if missing:
        raise ValueError("missing settings " + ", ".join(missing))
    candidate.match(candidate.HASH, os.getenv("CP_OPS_SHA256"))
    sha = candidate.match("[a-f0-9]{40}", os.getenv("CP_OPS_COMMIT"))
    tag = candidate.match(VERSION, candidate.match(candidate.TAG, args.version))
    if any(len(part) > 63 for part in tag.split(".")):
        raise ValueError("version segment exceeds Autoscaler limit")
    project = candidate.match("[a-z][a-z0-9-]{4,28}[a-z0-9]", candidate.ULTRA_PROJECT)
    bucket = candidate.match("ultra-(?!mock-)[a-z0-9][a-z0-9-]{0,56}", os.getenv("CP_ULTRA_RELEASE_BUCKET"))
    registry = candidate.match(rf"[a-z0-9-]+-docker\.pkg\.dev/{re.escape(project)}/ultra-(?!mock-)[a-z0-9-]+",
                               os.getenv("CP_ULTRA_REGISTRY"))
    return tag, sha, bucket, registry


def cloud_value(*args, field):
    value = images.execute("gcloud", *args, f"--format=value({field})", stdout=subprocess.PIPE)
    return value.stdout.strip()


def check_destination(bucket, registry):
    project = candidate.ULTRA_PROJECT
    number = cloud_value("projects", "describe", project, field="projectNumber")
    owner = cloud_value("storage", "buckets", "describe", "gs://" + bucket, "--raw", field="projectNumber")
    if candidate.match(r"[1-9][0-9]*", number) != owner:
        raise ValueError("release bucket belongs to a different project")
    host, _, repo = registry.split("/")
    region = host.removesuffix("-docker.pkg.dev")
    kind = cloud_value("artifacts", "repositories", "describe", repo, "--location", region,
                       "--project", project, field="format")
    if kind != "DOCKER":
        raise ValueError("expected an ultra Docker repository")


def check_disk(image, registry, *, system=False):
    name = image["path"].split("/")[-1]
    raw = images.execute("gcloud", "compute", "images", "describe", name,
                         "--project", candidate.ULTRA_PROJECT, "--format=json", stdout=subprocess.PIPE)
    image_import.check_image(json.loads(raw.stdout), candidate.ULTRA_PROJECT, name, image["id"],
                             image_import.location(registry), system)


def readback(tag, sha, bucket, registry, checksum):
    # Always fetch into an empty directory. A receipt is never proof of a completed upload.
    with tempfile.TemporaryDirectory() as tmp:
        _, manifest = candidate.download(tag, checksum, tmp, environment="ultra", bucket=bucket)
        candidate.validate(manifest)
        runner = manifest["runner_next"]
        evidence = manifest["evidence"]
        if (manifest["sha"] != sha or "native_sha256" not in runner
                or evidence["source"] != "cpctrl" or evidence["commit"] != sha
                or "sha256:" + evidence["programs"]["runner"] != runner["binary_digest"]
                or runner["package_uri"] != f"gs://{bucket}/releases/{tag}/runner-next.tar.gz"):
            raise ValueError("manual candidate identity mismatch")
        for key in ("api", "autoscaler"):
            ref = manifest["images"][key]
            if not ref.startswith(f"{registry}/{key}@sha256:"):
                raise ValueError("unexpected application registry")
            digest = cloud_value("artifacts", "docker", "images", "describe", ref, field="image_summary.digest")
            if digest != ref.split("@")[1]:
                raise ValueError("container digest mismatch")
        for key in ("system_image", "data_image"):
            check_disk(runner[key], registry, system=key == "system_image")
        archive = Path(tmp) / "runner-next.tar.gz"
        images.execute("gcloud", "storage", "cp", runner["package_uri"], archive)
        if (candidate.digest(archive) != runner["package_sha256"]
                or images.archive_digest(archive) != runner["binary_digest"]):
            raise ValueError("Runner package or binary digest mismatch")
    return dict(status="VERIFIED", tag=tag, sha=sha, sha256=checksum, published=True)


def prepare(args, sha, registry, stage):
    spec = state.read(args.spec)
    builder.native_inputs(spec, "manual")
    if spec["registry"] != registry or set(spec["programs"]) != set(builder.PROGRAMS):
        raise ValueError("expected the pinned ultra registry and three program pins")
    native_image.preflight(spec)
    inventory = state.read(Path(os.environ["CP_NATIVE_RUNTIME_DIR"]) / "runtime.json")
    expected = {key: spec["native"][key] for key in native_image.INPUTS}
    if inventory != dict(commit=sha, files=expected):
        raise ValueError("runtime inventory must match the release commit and file digests")
    programs = {key: builder.binary(key, sha, spec, stage=stage, prebuilt=getattr(args, key))
                for key in builder.PROGRAMS}
    hashes = {key: spec["programs"][key]["sha256"] for key in programs}
    if len(set(hashes.values())) != len(hashes):
        raise ValueError("duplicate service binaries")
    evidence = dict(source="cpctrl", commit=sha, programs=hashes, tool=os.environ["CP_OPS_SHA256"])
    return spec, programs, evidence


def builder_ready(*, pack=False, packed=False):
    if not packed and (platform.system() != "Linux" or platform.machine() != "x86_64"):
        raise ValueError("live publication requires a Linux x86_64 builder")
    tools = TOOLS[2:] if pack else TOOLS[:2] if packed else TOOLS
    missing = [tool for tool in tools if not shutil.which(tool)]
    if missing:
        raise ValueError("missing build tools " + ", ".join(missing))
    if pack:
        return
    images.execute("docker", "buildx", "version")
    images.execute("docker", "info")


def run(args):
    tag, sha, bucket, registry = pins(args)
    if args.verb == "verify":
        candidate.match(candidate.HASH, args.sha256)
        check_destination(bucket, registry)
        return readback(tag, sha, bucket, registry, args.sha256)
    if args.verb == "pack":
        builder_ready(pack=True)
        with tempfile.TemporaryDirectory() as tmp:
            spec, programs, _ = prepare(args, sha, registry, Path(tmp))
            return disk_pack.assemble(programs["runner"], args.output_dir, spec, tag, sha)
    if (args.packed_dir is None) != (args.pack_sha256 is None):
        raise ValueError("supply both packed directory and independent pack digest")
    if not (args.check_only or args.preflight or args.output_dir):
        raise ValueError("a new --output-dir is required for publication receipts")
    with tempfile.TemporaryDirectory() as tmp:
        spec, programs, evidence = prepare(args, sha, registry, Path(tmp))
        configs, migrations = candidate.snapshots()
        if not migrations or not (candidate.APPS / "Cargo.lock").is_file():
            raise ValueError("incomplete control-plane snapshots")
        packed = (disk_pack.verify(args.packed_dir, args.pack_sha256, Path(tmp), spec, tag, sha)
                  if args.packed_dir else None)
        if args.check_only:
            return dict(status="VERIFIED", tag=tag, sha=sha, published=False, scope="offline-inputs")
        builder_ready(packed=packed is not None)
        check_destination(bucket, registry)
        if spec.get("data_image"):
            check_disk(spec["data_image"], registry)
        if args.preflight:
            return dict(status="VERIFIED", tag=tag, sha=sha, published=False, scope="read-only-destinations")
        folder = args.output_dir
        folder.mkdir(mode=0o700, exist_ok=False)
        try:
            checksum = builder.publish(tag, sha, spec, {}, programs, folder, configs, migrations,
                                       evidence, reserved=True, runner_builder=packed)
            return readback(tag, sha, bucket, registry, checksum)
        except (ValueError, RuntimeError, OSError, LookupError, TypeError, AttributeError, subprocess.SubprocessError):
            return dict(status="UNKNOWN", tag=tag, sha=sha,
                        reason="inspect private receipt and artifacts before retrying; never reuse this version")
