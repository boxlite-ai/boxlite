"""Offline Runner image assembly and pinned handoff to the publishing workstation."""
import hashlib
import json
from pathlib import Path
import shutil

from release import candidate, images, native_image, image_import


def _identity(spec, tag, sha):
    # The remote builder and publishing workstation must agree on private
    # settings and every file installed by their independent tool bundles.
    return dict(format=2, tag=tag, commit=sha, storage_region=image_import.location(spec["registry"]),
                spec_sha256=hashlib.sha256(native_image.encode(spec)).hexdigest(),
                **native_image.fingerprints(spec, native_image.manifest(spec)))


def _files(spec):
    return ("system.tar.gz",) if spec.get("data_image") else ("system.tar.gz", "data.tar.gz")


def assemble(binary, folder, spec, tag, sha):
    folder.mkdir(mode=0o700, parents=True, exist_ok=False)
    expected = _identity(spec, tag, sha)
    actual = images.build(binary, folder, spec, tag, sha, offline=True)
    if any(expected[k] != actual[k] for k in ("native_sha256", "build_sha256")):
        raise ValueError("Runner inputs changed during disk assembly")
    (folder / "runner-next.tar.gz").unlink()
    receipt = folder / "pack.json"
    receipt.write_bytes(native_image.encode(dict(
        expected, image_digest=actual["image_digest"],
        files={name: candidate.digest(folder / name) for name in _files(spec)})))
    return dict(status="VERIFIED", tag=tag, sha=sha, sha256=candidate.digest(receipt), published=False)


def verify(directory, pin, stage, spec, tag, sha, *, remote=None):
    """Return a publication callback over private copies verified before the claim."""
    names = _files(spec)
    if remote is not None:
        if directory is not None or names != ("system.tar.gz",):
            raise ValueError("direct transfer requires a pinned existing data image")
        raw = remote.receipt()
    else:
        if (directory.is_symlink() or not directory.is_dir()
                or {p.name for p in directory.iterdir()} != {*names, "pack.json"}):
            raise ValueError("unexpected pack directory")
        for name in ("pack.json", *names):
            source = directory / name
            if source.is_symlink() or not source.is_file() or not source.stat().st_size:
                raise ValueError("expected regular pack input")
        path = directory / "pack.json"
        if path.stat().st_size > 16384:
            raise ValueError("oversized pack receipt")
        raw = path.read_bytes()
    if len(raw) > 16384:
        raise ValueError("oversized pack receipt")
    if hashlib.sha256(raw).hexdigest() != candidate.match(candidate.HASH, pin):
        raise ValueError("pack receipt digest mismatch")
    record = json.loads(raw, object_pairs_hook=candidate.distinct)
    expected = _identity(spec, tag, sha)
    if (set(record) != {*expected, "files", "image_digest"} or not expected.items() <= record.items()
            or set(record["files"]) != set(names)):
        raise ValueError("pack source mismatch")
    image_digest = candidate.match("sha256:" + candidate.HASH, record["image_digest"])
    for name in names:
        candidate.match(candidate.HASH, record["files"][name])
        if remote is not None:
            continue
        target = Path(shutil.copyfile(directory / name, stage / name))
        if candidate.digest(target) != record["files"][name]:
            raise ValueError("packed disk digest mismatch")

    def publish(binary, folder, inputs, version, commit):
        if inputs != spec or version != tag or commit != sha:
            raise ValueError("pack identity changed")
        prefix = f"gs://{spec['bucket']}/releases/{tag}"
        key = native_image.encode([tag, sha, candidate.digest(binary), expected["build_sha256"]])
        suffix = hashlib.sha256(key).hexdigest()[:20]
        project = spec["image_project"]
        options = dict(region=expected["storage_region"], folder=folder)
        source = {"program_source": spec["program_source"]} if "program_source" in spec else {}
        name = "ultra-runner-next-" + ("pkg1-" if source else "") + suffix
        if remote is None:
            system = images.import_disk(stage / names[0], project, name, prefix, **options)
        else:
            uri = prefix + "/" + name + ".tar.gz"
            checksum = record["files"][names[0]]
            system = image_import.import_verified(
                project, name, uri, options["region"], folder, images.execute, checksum,
                lambda: remote.transfer(uri, raw, checksum))
        data = spec.get("data_image") or images.import_disk(
            stage / names[1], project, "ultra-runner-data-" + suffix, prefix, **options)
        archive = folder / "runner-next.tar.gz"
        images.package(binary, archive)
        uri = prefix + "/" + archive.name
        digest = images.verify(archive, binary)
        images.upload(archive, uri)
        return dict(pool="next", package_uri=uri, package_sha256=candidate.digest(archive),
                    binary_digest=digest, system_image=system, data_image=data,
                    template_version=spec["template_version"], image_digest=image_digest,
                    native_sha256=expected["native_sha256"], build_sha256=expected["build_sha256"], **source)
    return publish
