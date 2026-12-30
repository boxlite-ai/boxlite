"""One-shot native publication on an operator's trusted Linux builder."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile
import zipfile

from ci import candidate as builder
from release import candidate, disk_pack, image_import, images, native_image, package_cache, state

VERSION = r"manual-v[0-9]+(?:\.[0-9]+){2}(?:-rc\.[1-9][0-9]*)?"
TOOLS = ("docker", "gcloud", "guestfish", "tar", "mkfs.ext4", "dumpe2fs", "e2fsck", "modinfo")


def pins(args):
    if (args.env != "ultra" or args.managed_ultra or args.local_ultra or args.region
            or os.getenv("GITHUB_ACTIONS") or (args.verb != "pack" and os.getenv("CP_MANAGEMENT_SHA256"))
            or os.getenv("CP_OPS_ISOLATED") != "1"):
        raise ValueError("use a verified standalone cpctrl bundle with --env ultra")
    required = ["CP_OPS_SHA256", "CP_OPS_COMMIT", "CP_ULTRA_RELEASE_BUCKET", "CP_ULTRA_REGISTRY"]
    if args.verb in ("pack", "publish"):
        required.append("CP_NATIVE_RUNTIME_DIR")
        if not getattr(args, "pack_job", None) and not getattr(args, "base_version", None):
            required.append("CP_BASE_RAW")
    missing = [key for key in required if not os.getenv(key)]
    if not candidate.ULTRA_PROJECT:
        missing.append("CP_ULTRA_PROJECT")
    if missing:
        raise ValueError("missing settings " + ", ".join(missing))
    candidate.match(candidate.HASH, os.getenv("CP_OPS_SHA256"))
    sha = candidate.match("[a-f0-9]{40}", os.getenv("CP_OPS_COMMIT"))
    source = getattr(args, "source_commit", None)
    if source is not None:
        sha = candidate.match("[a-f0-9]{40}", source)
        from ci import manual_inputs
        manual_inputs.check_tool(sha)
    elif args.verb == "pack" and os.getenv("CP_MANAGEMENT_SHA256"):
        # The management VM is offline. Pin the input revision independently
        # of its tool revision. The publisher recomputes the entire receipt.
        spec = state.read(args.spec)
        sha = candidate.match("[a-f0-9]{40}", spec["programs"]["runner"]["commit"])
    tag = None
    if args.verb not in ("export-profile", "fetch-inputs"):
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


def check_disk(image, registry, *, system=False, location=None):
    name = image["path"].split("/")[-1]
    raw = images.execute("gcloud", "compute", "images", "describe", name,
                         "--project", candidate.ULTRA_PROJECT, "--format=json", stdout=subprocess.PIPE)
    image_import.check_image(json.loads(raw.stdout), candidate.ULTRA_PROJECT, name, image["id"],
                             location or image_import.location(registry), system)


def check_container(ref):
    digest = cloud_value("artifacts", "docker", "images", "describe", ref, field="image_summary.digest")
    if digest != ref.split("@")[1]:
        raise ValueError("container digest mismatch")


def verified_manifest(tag, bucket, registry, checksum, *, legacy=None, full=False, cache=None):
    # Always fetch into an empty directory. A receipt is never proof of a completed upload.
    with tempfile.TemporaryDirectory() as tmp:
        _, manifest = candidate.download(tag, checksum, tmp, environment="ultra", bucket=bucket)
        candidate.validate(manifest)
        runner = manifest["runner_next"]
        evidence = manifest["evidence"]
        if ("native_sha256" not in runner or evidence["source"] != "cpctrl"
                or evidence["commit"] != manifest["sha"] or set(evidence["programs"]) != set(builder.PROGRAMS)
                or "sha256:" + evidence["programs"]["runner"] != runner["binary_digest"]):
            raise ValueError("manual candidate identity mismatch")
        for digest in evidence["programs"].values():
            candidate.match(candidate.HASH, digest)
        origin = tag
        if "component_base" in evidence:
            base = evidence["component_base"]
            if "api_base" in evidence or (full and base["component"] != "runner"):
                raise ValueError("only a stable Runner release can serve as base")
            previous_tag = candidate.match(VERSION, base["tag"])
            legacy = base["data_location"]
            _, previous = candidate.download(previous_tag, candidate.match(candidate.HASH, base["sha256"]),
                                             Path(tmp) / "base", environment="ultra", bucket=bucket)
            candidate.check_component_base(manifest, previous)
            if base["component"] != "runner":
                origin = previous_tag
        elif "api_base" in evidence:
            if full:
                raise ValueError("use the original full native release as base")
            base = evidence["api_base"]
            origin = candidate.match(VERSION, base["tag"])
            legacy = base["data_location"]
            _, previous = candidate.download(origin, candidate.match(candidate.HASH, base["sha256"]),
                                             Path(tmp) / "base", environment="ultra", bucket=bucket)
            candidate.check_api_base(manifest, previous)
        if legacy is not None and (legacy != "us" or image_import.location(registry) != "us-east5"):
            raise ValueError("unexpected base data image location")
        if runner["package_uri"] != f"gs://{bucket}/releases/{origin}/runner-next.tar.gz":
            raise ValueError("unexpected Runner package location")
        refs = {key: manifest["images"][key] for key in ("api", "autoscaler")}
        for key, ref in refs.items():
            if not ref.startswith(f"{registry}/{key}@sha256:"):
                raise ValueError("unexpected application registry")
        # These independent reads share no mutable destination. Join every
        # worker before proceeding to the write-once build claim.
        with ThreadPoolExecutor(max_workers=4) as pool:
            checks = [pool.submit(package_cache.verify, runner, cache),
                      pool.submit(check_disk, runner["system_image"], registry, system=True),
                      pool.submit(check_disk, runner["data_image"], registry, location=legacy)]
            checks.extend(pool.submit(check_container, ref) for ref in refs.values())
            for check in checks:
                check.result()
    return manifest


def readback(tag, sha, bucket, registry, checksum, *, legacy=None, cache=None):
    manifest = verified_manifest(tag, bucket, registry, checksum, legacy=legacy, cache=cache)
    if manifest["sha"] != sha:
        raise ValueError("manual candidate identity mismatch")
    return dict(status="VERIFIED", tag=tag, sha=sha, sha256=checksum, published=True)


def publish_component(args, tag, sha, bucket, registry):
    """Publish one component without access to the host disk builder."""
    from release import component_build

    component = args.verb.removeprefix("publish-")
    base = candidate.match(VERSION, candidate.match(candidate.TAG, args.base_version))
    pin = candidate.match(candidate.HASH, args.base_sha256)
    if base == tag or not (args.preflight or args.output_dir):
        raise ValueError("a new version and private output directory are required")
    spec = state.read(args.spec)
    builder.native_inputs(spec, "manual-" + component)
    if spec["registry"] != registry:
        raise ValueError("unexpected component registry")
    cache = None
    if getattr(args, "source_commit", None) and component in ("api", "autoscaler"):
        from cpctrl import workstation
        from release import build_profile
        build_profile.private_path(args.spec)
        cache = workstation.private(workstation.private(args.spec.parent) / ".runner-cache")
    with tempfile.TemporaryDirectory() as tmp:
        programs = component_build.prepare(component, args, sha, tmp, spec)
        if component in ("api", "autoscaler"):
            builder_ready(packed=True)
        check_destination(bucket, registry)
        previous = verified_manifest(base, bucket, registry, pin, legacy=args.base_data_location, full=True, cache=cache)
        configs, migrations = component_build.verify_inputs(component, previous, spec)
        evidence = component_build.evidence(component, sha, base, pin, args.base_data_location, previous,
                                            spec, programs, os.environ["CP_OPS_SHA256"], os.environ["CP_OPS_COMMIT"])
        if args.preflight:
            return dict(status="VERIFIED", tag=tag, sha=sha, published=False, scope=component + "-only")
        args.output_dir.mkdir(mode=0o700, exist_ok=False)
        try:
            checksum = builder.publish(tag, sha, spec, previous, programs, args.output_dir,
                                       configs, migrations, evidence, reserved=True,
                                       runner_builder=images.package_builder(previous, require_change=True))
            return readback(tag, sha, bucket, registry, checksum, cache=cache)
        except (ValueError, RuntimeError, OSError, LookupError, TypeError, AttributeError, subprocess.SubprocessError):
            return dict(status="UNKNOWN", tag=tag, sha=sha, reason="inspect receipts before retrying with a new version")


def prepare(args, sha, registry, stage, *, require_base=True):
    spec = state.read(args.spec)
    builder.native_inputs(spec, "manual")
    if spec["registry"] != registry or set(spec["programs"]) != set(builder.PROGRAMS):
        raise ValueError("expected the pinned ultra registry and three program pins")
    native_image.preflight(spec, require_base=require_base)
    inventory = state.read(Path(os.environ["CP_NATIVE_RUNTIME_DIR"]) / "runtime.json")
    expected = {key: spec["native"][key] for key in native_image.INPUTS}
    if inventory != dict(commit=sha, files=expected):
        raise ValueError("runtime inventory must match the release commit and file digests")
    programs = {key: builder.binary(key, sha, spec, stage=stage, prebuilt=getattr(args, key))
                for key in builder.PROGRAMS}
    hashes = {key: spec["programs"][key]["sha256"] for key in programs}
    if len(set(hashes.values())) != len(hashes):
        raise ValueError("duplicate service binaries")
    evidence = dict(source="cpctrl", commit=sha, programs=hashes, tool=os.environ["CP_OPS_SHA256"],
                    tool_commit=os.environ["CP_OPS_COMMIT"])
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
    if args.verb == "fetch-inputs":
        from ci import manual_inputs
        try:
            return manual_inputs.fetch(sha, args.output_dir, private=True, component=getattr(args, "component", None))
        except zipfile.BadZipFile:
            raise ValueError("invalid CI archive") from None
    if args.verb == "export-profile":
        from release import build_profile
        return build_profile.export(args.spec, args.profile_file, registry)
    if args.verb.startswith("publish-"):
        return publish_component(args, tag, sha, bucket, registry)
    if args.verb == "verify":
        candidate.match(candidate.HASH, args.sha256)
        check_destination(bucket, registry)
        return readback(tag, sha, bucket, registry, args.sha256, legacy=args.base_data_location)
    if args.verb == "pack":
        builder_ready(pack=True)
        with tempfile.TemporaryDirectory() as tmp:
            spec, programs, _ = prepare(args, sha, registry, Path(tmp))
            return disk_pack.assemble(programs["runner"], args.output_dir, spec, tag, sha)
    direct = getattr(args, "pack_job", None)
    generation = getattr(args, "management_generation", None)
    zone = getattr(args, "management_zone", None)
    reuse = getattr(args, "base_version", None)
    if (reuse is None) != (getattr(args, "base_sha256", None) is None):
        raise ValueError("supply both base version and digest")
    if reuse is not None:
        candidate.match(VERSION, candidate.match(candidate.TAG, reuse))
        candidate.match(candidate.HASH, args.base_sha256)
        if reuse == tag or args.check_only:
            raise ValueError("use a distinct base version and --preflight for host reuse")
    if ((direct is None) != (generation is None)
            or (zone is not None and direct is None)
            or (direct is not None and (args.check_only or args.packed_dir is not None))
            or (direct is None and args.packed_dir is None) != (args.pack_sha256 is None)):
        raise ValueError("supply a pack source and independent digest, use preflight for remote jobs")
    if not (args.check_only or args.preflight or args.output_dir):
        raise ValueError("a new --output-dir is required for publication receipts")
    with tempfile.TemporaryDirectory() as tmp:
        spec, programs, evidence = prepare(args, sha, registry, Path(tmp), require_base=direct is None and reuse is None)
        legacy = args.base_data_location
        if legacy and (not spec.get("data_image") or image_import.location(registry) != "us-east5"):
            raise ValueError("legacy location requires a pinned data image in the ultra deployment")
        configs, migrations = candidate.snapshots()
        if not migrations or not (candidate.APPS / "Cargo.lock").is_file():
            raise ValueError("incomplete control-plane snapshots")
        remote = None
        if direct is not None:
            from release.direct_pack import ManagementJob
            remote = ManagementJob(generation, direct, candidate.ULTRA_PROJECT, bucket, tag, zone=zone)
        packed = (disk_pack.verify(args.packed_dir, args.pack_sha256, Path(tmp), spec, tag, sha, remote=remote)
                  if args.pack_sha256 is not None else None)
        if args.check_only:
            return dict(status="VERIFIED", tag=tag, sha=sha, published=False, scope="offline-inputs")
        builder_ready(packed=packed is not None or reuse is not None)
        check_destination(bucket, registry)
        if reuse is not None:
            previous = verified_manifest(reuse, bucket, registry, args.base_sha256, legacy=legacy, full=True)
            packed = builder.reuse_host(previous, spec)
            evidence["host_base"] = dict(tag=reuse, sha256=args.base_sha256)
        elif spec.get("data_image"):
            check_disk(spec["data_image"], registry, location=legacy)
        if args.preflight:
            return dict(status="VERIFIED", tag=tag, sha=sha, published=False, scope="read-only-destinations")
        folder = args.output_dir
        folder.mkdir(mode=0o700, exist_ok=False)
        try:
            checksum = builder.publish(tag, sha, spec, {}, programs, folder, configs, migrations,
                                       evidence, reserved=True, runner_builder=packed)
            return readback(tag, sha, bucket, registry, checksum, legacy=legacy)
        except (ValueError, RuntimeError, OSError, LookupError, TypeError, AttributeError, subprocess.SubprocessError):
            return dict(status="UNKNOWN", tag=tag, sha=sha,
                        reason="inspect private receipt and artifacts before retrying; never reuse this version")
