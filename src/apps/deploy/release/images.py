"""Build the upgrade bundle and GCE system image from one executable."""
import gzip
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

from release.candidate import APPS, HASH, ULTRA_PROJECT, digest, match

SOURCE = APPS / "deploy/runner-image"


def package(binary, archive):
    with archive.open("xb") as out, gzip.GzipFile(fileobj=out, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tar:
            info = tarfile.TarInfo("runner-next")
            info.mode, info.size = 0o755, binary.stat().st_size
            with binary.open("rb") as src:
                tar.addfile(info, src)


def verify(archive, installed):
    import hashlib
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        if (len(members) != 1 or members[0].name != "runner-next" or not members[0].isfile()
                or members[0].mode != 0o755 or members[0].size <= 0):
            raise ValueError("unexpected upgrade payload")
        binary = hashlib.sha256()
        with tar.extractfile(members[0]) as program:
            for chunk in iter(lambda: program.read(1024 * 1024), b""):
                binary.update(chunk)
    if digest(installed) != binary.hexdigest():
        raise ValueError("installed executable differs from upgrade archive")
    return "sha256:" + binary.hexdigest()


def execute(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=3600, text=True, **kwargs)


def upload(path, uri):
    execute("gcloud", "storage", "cp", "--if-generation-match=0", path, uri)


def publish_disk(raw, project, name, prefix):
    name = match(r"[a-z][a-z0-9-]{1,61}[a-z0-9]", name)
    archive = raw.parent / (name + ".tar.gz")
    execute("tar", "-Sczf", archive, "-C", raw.parent, "disk.raw")
    uri = f"{prefix}/{archive.name}"
    upload(archive, uri)
    image = execute("gcloud", "compute", "images", "create", name, "--project", project,
                    "--source-uri", uri, "--format=value(id)", stdout=subprocess.PIPE)
    identifier = match(r"[1-9][0-9]*", image.stdout.strip())
    return {"path": f"projects/{project}/global/images/{name}", "id": identifier}


def build(binary, folder, spec, tag, sha):
    project = match("[a-z0-9-]+", spec["image_project"])
    prefix = "gs://" + match("[a-z0-9.-]+", spec["bucket"]) + "/releases/" + tag
    mock = "mock_tag" in spec
    disk_prefix = "ultra-mock-" if mock else "ultra-" if spec["bucket"].startswith("ultra-") else ""
    # A tag can select a different compiled mock version at the same commit.
    suffix = digest(binary)[:20] if disk_prefix else sha[:20]
    base = Path(os.environ["CP_BASE_RAW"])
    if digest(base) != match(HASH, spec["base_raw_sha256"]):
        raise ValueError("untrusted base disk")
    archive = folder / "runner-next.tar.gz"
    package(binary, archive)
    with tempfile.TemporaryDirectory(dir=folder) as work:
        raw = Path(work) / "disk.raw"
        shutil.copyfile(base, raw)
        # guestfish only sees fixed relative input paths and fixed guest paths.
        shutil.copyfile(binary, raw.parent / "runner-next")
        for name in ("runner-next.service", "runner-metadata"):
            shutil.copyfile(SOURCE / name, raw.parent / name)
        if mock:
            if project != match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", ULTRA_PROJECT):
                raise ValueError("unexpected mock image project")
            (raw.parent / "ultra-project").write_text(project)
            shutil.copyfile(SOURCE / "mock-runner-env", raw.parent / "mock-runner-env")
        shutil.copyfile(SOURCE.parent / "scripts/install-runner-next", raw.parent / "install-runner-next")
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
""" + ("""upload ultra-project /opt/boxlite/ultra-project
upload mock-runner-env /opt/boxlite/bin/mock-runner-env
chmod 0755 /opt/boxlite/bin/mock-runner-env
""" if mock else "") + "sync\n")
        execute("guestfish", "--ro", "-a", "disk.raw", "-i", "download",
                "/opt/boxlite/bin/runner-next", "verified", cwd=work)
        binary_digest = verify(archive, raw.parent / "verified")
        system = publish_disk(raw, project, disk_prefix + "runner-next-" + suffix, prefix)
    data = spec.get("data_image")
    if not data:
        with tempfile.TemporaryDirectory(dir=folder) as work:
            raw = Path(work) / "disk.raw"
            with raw.open("xb") as disk:
                disk.truncate(10 << 30)
            execute("mkfs.ext4", "-F", "-L", "boxlite-data", raw)
            data = publish_disk(raw, project, disk_prefix + "runner-data-" + suffix, prefix)
    package_uri = prefix + "/" + archive.name
    upload(archive, package_uri)
    return dict(pool="next", package_uri=package_uri, package_sha256=digest(archive),
                binary_digest=binary_digest, system_image=system, data_image=data,
                template_version=spec["template_version"])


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
