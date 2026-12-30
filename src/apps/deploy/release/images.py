"""Build the upgrade bundle and GCE system image from one executable."""
import gzip
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

from release import host_disk, image_import, native_image
from release.candidate import APPS, HASH, ULTRA_PROJECT, digest, match

SOURCE = APPS / "deploy/runner-image"
DATA_SIZE = 10 << 30


def verify_data_disk(raw):
    """Check the whole filesystem without repairing or mounting the image."""
    if raw.is_symlink() or not raw.is_file() or raw.stat().st_size != DATA_SIZE:
        raise ValueError("unexpected data disk size")
    env = dict(os.environ, LC_ALL="C")
    info = execute("dumpe2fs", "-h", raw, stdout=subprocess.PIPE, env=env)
    fields = dict((k, v.strip()) for k, sep, v in
                  (line.partition(":") for line in info.stdout.splitlines()) if sep)
    if (fields.get("Filesystem volume name") != "boxlite-data"
            or fields.get("Filesystem state") != "clean"
            or not {"extent", "has_journal"} <= set(fields.get("Filesystem features", "").split())
            or int(fields["Block count"]) * int(fields["Block size"]) != DATA_SIZE):
        raise ValueError("unexpected data filesystem")
    execute("e2fsck", "-fn", raw, env=env, stdout=subprocess.PIPE)


def prepare_data_disk(raw):
    with raw.open("xb") as disk:
        disk.truncate(DATA_SIZE)
    execute("mkfs.ext4", "-q", "-F", "-L", "boxlite-data", raw)
    verify_data_disk(raw)


def package(binary, archive):
    with archive.open("xb") as out, gzip.GzipFile(fileobj=out, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tar:
            info = tarfile.TarInfo("runner-next")
            info.mode, info.size = 0o755, binary.stat().st_size
            with binary.open("rb") as src:
                tar.addfile(info, src)


def archive_digest(archive):
    try:
        return _archive_digest(archive)
    except (tarfile.TarError, EOFError) as error:
        raise ValueError("invalid upgrade archive") from error


def _archive_digest(archive):
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        if (len(members) != 1 or members[0].name != "runner-next" or not members[0].isfile()
                or members[0].mode != 0o755 or members[0].size <= 0):
            raise ValueError("unexpected upgrade payload")
        binary = hashlib.sha256()
        with tar.extractfile(members[0]) as program:
            for chunk in iter(lambda: program.read(1024 * 1024), b""):
                binary.update(chunk)
    return "sha256:" + binary.hexdigest()


def verify(archive, installed):
    checksum = archive_digest(archive)
    if "sha256:" + digest(installed) != checksum:
        raise ValueError("installed executable differs from upgrade archive")
    return checksum


def execute(*args, **kwargs):
    if args[0] == "guestfish" and kwargs.pop("session", False):
        return host_disk.session(args[1], kwargs["cwd"])
    if args[0] not in ("gcloud", "docker"):
        return subprocess.run(args, check=True, timeout=3600, text=True, **kwargs)
    # The CLI echoes registry, project and bucket identifiers, even on success.
    kwargs.setdefault("stdout", subprocess.DEVNULL)
    try:
        return subprocess.run(args, check=True, timeout=3600, text=True, stderr=subprocess.DEVNULL, **kwargs)
    except subprocess.SubprocessError:
        raise RuntimeError(f"{args[0]} artifact operation failed, verify private build state") from None


def upload(path, uri):
    execute("gcloud", "storage", "cp", "--if-generation-match=0", path, uri)


def publish_disk(raw, project, name, prefix, **options):
    name = match(r"[a-z][a-z0-9-]{1,61}[a-z0-9]", name)
    archive = raw.parent / (name + ".tar.gz")
    execute("tar", "-Sczf", archive, "-C", raw.parent, "disk.raw")
    return import_disk(archive, project, name, prefix, **options)


def import_disk(archive, project, name, prefix, *, region=None, folder=None):
    match(r"[a-z][a-z0-9-]{1,61}[a-z0-9]", name)
    uri = f"{prefix}/{name}.tar.gz"
    if name.startswith("ultra-runner-"):
        if not region or not folder:
            raise ValueError("missing ultra import scope")
        return image_import.publish(archive, project, name, uri, region, folder, execute, upload)
    upload(archive, uri)
    image = execute("gcloud", "compute", "images", "create", name, "--project", project,
                    "--source-uri", uri, "--format=value(id)", stdout=subprocess.PIPE)
    identifier = match(r"[1-9][0-9]*", image.stdout.strip())
    return {"path": f"projects/{project}/global/images/{name}", "id": identifier}


def install_mock(work, project):
    if project != match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", ULTRA_PROJECT):
        raise ValueError("unexpected mock image project")
    (work / "ultra-project").write_text(project)
    for name in ("runner-next.service", "runner-metadata", "mock-runner-env"):
        shutil.copyfile(SOURCE / name, work / name)
    shutil.copyfile(SOURCE.parent / "scripts/install-runner-next", work / "install-runner-next")
    execute("guestfish", "--rw", "-a", "disk.raw", "-i", cwd=work, input="""mkdir-p /opt/boxlite/bin
mkdir-p /var/lib/boxlite
mkdir-p /etc/systemd/system/multi-user.target.wants
upload runner-next /opt/boxlite/bin/runner-next
upload runner-metadata /opt/boxlite/bin/runner-metadata
upload install-runner-next /opt/boxlite/bin/install-runner-next
chmod 0755 /opt/boxlite/bin/runner-next
chmod 0755 /opt/boxlite/bin/runner-metadata
chmod 0755 /opt/boxlite/bin/install-runner-next
upload runner-next.service /etc/systemd/system/runner-next.service
ln-sf /etc/systemd/system/runner-next.service /etc/systemd/system/multi-user.target.wants/runner-next.service
upload ultra-project /opt/boxlite/ultra-project
upload mock-runner-env /opt/boxlite/bin/mock-runner-env
chmod 0755 /opt/boxlite/bin/mock-runner-env
sync
""")


def package_builder(previous, *, require_change=False):
    host = previous["runner_next"]

    def build_package(binary, folder, spec, tag, sha):
        archive = folder / "runner-next.tar.gz"
        package(binary, archive)
        uri = f"gs://{spec['bucket']}/releases/{tag}/{archive.name}"
        result = dict(host, package_uri=uri, package_sha256=digest(archive),
                      binary_digest=verify(archive, binary))
        if require_change and result["binary_digest"] == host["binary_digest"]:
            raise ValueError("unchanged Runner binary")
        upload(archive, uri)
        return result
    return build_package


def build(binary, folder, spec, tag, sha, *, offline=False):
    base = Path(os.environ["CP_BASE_RAW"])
    if base.is_symlink() or not base.is_file() or binary.is_symlink() or not binary.is_file():
        raise ValueError("expected regular disk and Runner inputs")
    project = match("[a-z0-9-]+", spec["image_project"])
    prefix = "gs://" + match("[a-z0-9.-]+", spec["bucket"]) + "/releases/" + tag
    mock = "mock_tag" in spec
    disk_prefix = "ultra-mock-" if mock else "ultra-" if spec["bucket"].startswith("ultra-") else ""
    options = {}
    if disk_prefix == "ultra-":
        options = dict(region=image_import.location(spec["registry"]), folder=folder)
    extra = {}
    if mock:
        suffix = digest(binary)[:20]
    else:
        manifest = native_image.manifest(spec)
        extra = native_image.fingerprints(spec, manifest)
        # Runtime pins can change with an unchanged Runner binary.
        key = native_image.encode([tag, sha, digest(binary), extra["build_sha256"]])
        suffix = hashlib.sha256(key).hexdigest()[:20]
    archive = folder / "runner-next.tar.gz"
    package(binary, archive)
    with tempfile.TemporaryDirectory(dir=folder) as work:
        raw = Path(work) / "disk.raw"
        shutil.copyfile(base, raw)
        if digest(raw) != match(HASH, spec["base_raw_sha256"]):
            raise ValueError("untrusted base disk")
        packaged = spec.get("program_source") == "package-v1" and not mock
        if packaged:
            extra["program_source"] = "package-v1"
        else:
            shutil.copyfile(binary, raw.parent / "runner-next")
        if mock:
            install_mock(raw.parent, project)
            execute("guestfish", "--ro", "-a", "disk.raw", "-i", "download",
                    "/opt/boxlite/bin/runner-next", "verified", cwd=work)
            binary_digest = verify(archive, raw.parent / "verified")
        else:
            files, modes = native_image.install(raw.parent, manifest, execute)
            with execute("guestfish", "--ro", cwd=raw.parent, session=True) as read:
                native_image.verify(read, files, modes)
                if packaged:
                    binary_digest = verify(archive, binary)
                else:
                    read("download /opt/boxlite/bin/runner-next verified")
                    binary_digest = verify(archive, raw.parent / "verified")
                if options:
                    host_disk.verify(raw.parent, execute, read)
            extra["image_digest"] = "sha256:" + digest(raw)
        if offline:
            execute("tar", "-Sczf", folder / "system.tar.gz", "-C", raw.parent, "disk.raw")
        else:
            name = disk_prefix + "runner-next-" + ("pkg1-" if packaged else "") + suffix
            system = publish_disk(raw, project, name, prefix, **options)
    data = spec.get("data_image")
    if not data:
        with tempfile.TemporaryDirectory(dir=folder) as work:
            raw = Path(work) / "disk.raw"
            prepare_data_disk(raw)
            if offline:
                execute("tar", "-Sczf", folder / "data.tar.gz", "-C", raw.parent, "disk.raw")
            else:
                data = publish_disk(raw, project, disk_prefix + "runner-data-" + suffix, prefix, **options)
    if offline:
        return extra
    package_uri = prefix + "/" + archive.name
    upload(archive, package_uri)
    return dict(pool="next", package_uri=package_uri, package_sha256=digest(archive),
                binary_digest=binary_digest, system_image=system, data_image=data,
                template_version=spec["template_version"], **extra)


def oci(program, component, registry, sha):
    target = match("[a-z0-9./-]+", registry) + "/" + component
    with tempfile.TemporaryDirectory() as work:
        shutil.copyfile(program, Path(work) / "program")
        metadata = Path(work) / "metadata.json"
        execute("docker", "buildx", "build", "--platform=linux/amd64", "--push",
                "--build-arg", f"COMPONENT={component}", "--metadata-file", metadata,
                "-t", f"{target}:{sha}", "-f", SOURCE / "Dockerfile", work)
        import json
        return target + "@" + match("sha256:" + HASH, json.loads(metadata.read_text())["containerimage.digest"])
