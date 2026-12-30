"""Offline disk assembly and a separate, single-object transfer on the verified management host."""
import argparse
from contextlib import ExitStack, closing, contextmanager
import gzip
import hashlib
from http.client import HTTPSConnection
import json
import os
from pathlib import Path
import platform
import pwd
import re
import shutil
import stat
import subprocess
import sys
import tarfile
from urllib.parse import parse_qsl, quote
import uuid


DEVICE = Path("/dev/disk/by-id/google-ultra-management-work")
MOUNT = Path("/var/lib/boxlite-pack")
ACCOUNT = "cppack"
GIB = 1024**3
MAX_BASE = 16 * GIB
UPLOAD_SPACE = 54 * GIB
MIN_BASE = 4 * GIB
STORAGE = "storage.googleapis.com"
SHA = "[a-f0-9]{64}"
INPUTS = {
    "version.txt", "spec.json", "base.raw",
    "services/cp-api", "services/cp-runner", "services/autoscaler-next",
    "runtime/runtime.json", "runtime/boxlite-shim", "runtime/boxlite-guest",
    "runtime/vmlinux", "runtime/guest-mke2fs", "runtime/guest-resize2fs",
    "trust/trust.json", "trust/trust.pub", "trust/trust.sig", "trust/rpc-ca.crt", "trust/https-ca.crt",
}


def require(value):
    if not value:
        raise ValueError("unverified offline packing inputs or work disk")


def tools(invoke):
    invoke("apt-get", "install", "-y", "--no-install-recommends", "guestfish", "qemu-system-x86",
           "qemu-utils", "supermin", "e2fsprogs", "tar", "acl")
    try:
        account = pwd.getpwnam(ACCOUNT)
    except KeyError:
        invoke("useradd", "--system", "--user-group", "--no-create-home", "--home-dir", MOUNT / "jobs",
               "--shell", "/usr/sbin/nologin", ACCOUNT)
        account = pwd.getpwnam(ACCOUNT)
    require(account.pw_uid != 0 and account.pw_shell == "/usr/sbin/nologin"
            and account.pw_dir == str(MOUNT / "jobs"))
    # Ubuntu restricts /boot/vmlinuz. Only the packer needs the appliance kernel.
    invoke("setfacl", "-m", f"u:{ACCOUNT}:r", "/boot/vmlinuz-" + platform.release())


def read(*args):
    return subprocess.check_output(args, timeout=20, text=True).strip()


def mount(generation, prepare):
    device = DEVICE.resolve(strict=True)
    require(stat.S_ISBLK(device.stat().st_mode))
    [disk] = json.loads(read("lsblk", "--json", "--bytes", "-o", "TYPE,SIZE,RO,MOUNTPOINTS,MAJ:MIN",
                             device))["blockdevices"]
    require(disk["type"] == "disk" and disk["size"] == 80 * GIB and not disk["ro"] and not disk.get("children"))
    MOUNT.mkdir(mode=0o755, exist_ok=True)
    require(MOUNT.resolve() == MOUNT and MOUNT.stat().st_uid == 0 and not MOUNT.stat().st_mode & 0o022)
    mount_checked_device(device, disk, generation, prepare)


def mount_checked_device(device, disk, generation, prepare):
    if not MOUNT.is_mount():
        require(not any(disk["mountpoints"]) and not any(MOUNT.iterdir()))
        signatures = read("wipefs", "--noheadings", "--output", "TYPE", device)
        if not signatures:
            # Format only a newly provisioned, empty dedicated work device.
            require(prepare)
            subprocess.run(["mkfs.ext4", "-q", "-L", "ultra-pack", "-U", generation, device],
                           timeout=120, check=True)
        else:
            require(signatures == "ext4")
        require(read("blkid", "-p", "-s", "UUID", "-o", "value", device) == generation)
        subprocess.run(["mount", "-t", "ext4", "-o", "nosuid,nodev,noexec", device, MOUNT],
                       timeout=30, check=True)
    require(read("findmnt", "-nr", "-o", "MAJ:MIN", "--mountpoint", MOUNT) == disk["maj:min"]
            and read("blkid", "-p", "-s", "UUID", "-o", "value", device) == generation)


def cache_path(folder, pin, *, create=False):
    require(isinstance(pin, str) and re.fullmatch("[0-9a-f]{64}", pin))
    cache = folder / ".base-cache"
    if create:
        cache.mkdir(mode=0o700, exist_ok=True)
    if cache.exists() or cache.is_symlink():
        info = cache.lstat()
        require(cache.resolve() == cache and stat.S_ISDIR(info.st_mode)
                and info.st_uid == os.getuid() and stat.S_IMODE(info.st_mode) == 0o700)
    return cache / (pin + ".raw")


def disk_info(path, *, cached=False):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    require(path.resolve() == path and stat.S_ISREG(info.st_mode) and info.st_nlink == 1
            and info.st_uid == os.getuid() and info.st_size <= MAX_BASE
            and (not cached or stat.S_IMODE(info.st_mode) == 0o400))
    return info


def cached_size(folder, pin):
    path = cache_path(folder, pin)
    info = disk_info(path, cached=True)
    if not info or not info.st_size:
        return 0
    with path.open("rb") as raw:
        if hashlib.file_digest(raw, "sha256").hexdigest() != pin:
            return 0
    return info.st_size


def reserved_base(size):
    return size if MIN_BASE <= size <= MAX_BASE and not size % GIB else MAX_BASE


def upload_space(size):
    # Reserve a base and its writable copy at the declared disk size.
    # Keep the full archive and scratch budget even for compact images.
    return UPLOAD_SPACE - 2 * (MAX_BASE - reserved_base(size))


def unpack(folder, source, free):
    missing = INPUTS.copy()
    digest = hashlib.sha256()
    # gzip limits decompressed output per read. tarfile's streaming inflater
    # otherwise repeatedly copies a huge buffer when a raw disk is mostly zeros.
    if hasattr(source, "peek"):
        compressed = source.peek(2).startswith(b"\x1f\x8b")
    else:
        offset = source.tell()
        compressed = source.read(2) == b"\x1f\x8b"
        source.seek(offset)
    archive = gzip.GzipFile(fileobj=source, mode="rb") if compressed else source
    with tarfile.open(mode="r|" if compressed else "r|*", fileobj=archive, bufsize=32 << 10) as stream:
        for item in stream:
            require(item.isfile() and item.name in missing and not item.issparse())
            base = item.name == "base.raw"
            cap = MAX_BASE if base else GIB
            if item.name.endswith((".json", ".txt")) or item.name.startswith("trust/"):
                cap = 1 << 20
            require(0 < item.size <= cap and (not base or free >= upload_space(item.size)))
            missing.remove(item.name)
            target = folder / item.name
            target.parent.mkdir(exist_ok=True)
            require(target.parent.resolve() == target.parent)
            with stream.extractfile(item) as src, target.open("xb") as dest:
                while chunk := src.read(1 << 20):
                    dest.write(chunk)
                    if base:
                        digest.update(chunk)
                if base:
                    dest.flush()
                    os.fsync(dest.fileno())
            require(target.stat().st_size == item.size)
    # Finish the gzip trailer check before publishing a cache entry.
    if compressed:
        padding = archive.read(1 << 20)
        require(len(padding) < 1 << 20 and not padding.strip(b"\0"))
    require(missing <= {"base.raw"})
    return None if missing else digest.hexdigest()


def upload(job, source):
    free = shutil.disk_usage(job.parent).free
    require(free >= upload_space(MIN_BASE) - MIN_BASE and job.parent.resolve() == job.parent)
    job.mkdir(mode=0o700)
    folder = job / "input"
    folder.mkdir()
    uploaded = unpack(folder, source, free)
    spec = json.loads((folder / "spec.json").read_bytes())
    require(isinstance(spec, dict))
    pin = spec.get("base_raw_sha256")
    if uploaded is None:
        size = cached_size(job.parent, pin)
        require(size and free + size >= upload_space(size))
    else:
        require(uploaded == pin)
        raw = folder / "base.raw"
        target = cache_path(job.parent, pin, create=True)
        disk_info(target, cached=True)
        require(disk_info(raw).st_size)
        # The launcher holds the exclusive host lock. Rename on the same work
        # disk so no unfinished or writable job link survives in the cache.
        raw.chmod(0o400)
        raw.replace(target)
    (job / "uploaded").touch(exist_ok=False)


def execute(job, root, pins, project):
    require((job / "uploaded").is_file() and not (job / "output").exists())
    src = job / "input"
    spec = json.loads((src / "spec.json").read_bytes())
    require(spec["bucket"] == pins["CP_RELEASE_BUCKET"])
    # A job uploaded by the previous launcher still has its own base. cpctrl
    # independently checks the input digest and the private writable copy.
    raw = src / "base.raw"
    info = disk_info(raw)
    if not info:
        raw = cache_path(job.parent, spec.get("base_raw_sha256"))
        info = disk_info(raw, cached=True)
    require(info and info.st_size)
    size = info.st_size
    reserve = upload_space(size) - reserved_base(size)
    require(shutil.disk_usage(job).free >= reserve)
    tmp = job / "tmp"
    tmp.mkdir()
    env = dict(PATH=f"{root}/venv/bin:/usr/sbin:/usr/bin:/sbin:/bin", HOME=str(tmp), USER=ACCOUNT,
               LANG="C.UTF-8", TMPDIR=str(tmp), LIBGUESTFS_CACHEDIR=str(tmp), LIBGUESTFS_BACKEND="direct",
               LIBGUESTFS_BACKEND_SETTINGS="force_tcg", CP_MANAGEMENT_SHA256=pins["CP_MANAGEMENT_SHA256"],
               CP_OPS_SHA256=pins["CP_OPS_SHA256"], CP_ULTRA_PROJECT=project, CP_ULTRA_RELEASE_BUCKET=spec["bucket"],
               CP_ULTRA_REGISTRY=spec["registry"], CP_BASE_RAW=str(raw),
               CP_NATIVE_RUNTIME_DIR=str(src / "runtime"), CP_RUNNER_TRUST_DIR=str(src / "trust"))
    command = ["target/cp-ops/cpctrl", "--env", "ultra", "--output", "json", "release", "pack",
               "--version", (src / "version.txt").read_text().strip(), "--spec", src / "spec.json",
               "--api", src / "services/cp-api", "--runner", src / "services/cp-runner",
               "--autoscaler", src / "services/autoscaler-next", "--output-dir", job / "output"]
    subprocess.run(command, cwd=root, env=env, check=True, timeout=3600, stdin=subprocess.DEVNULL)
    (job / "packed").touch(exist_ok=False)


def download(job, destination):
    require((job / "packed").is_file())
    folder = job / "output"
    names = {p.name for p in folder.iterdir()}
    required = {"pack.json", "system.tar.gz"}
    require(required <= names <= required | {"data.tar.gz"})
    with tarfile.open(mode="w|", fileobj=destination) as stream:
        for name in sorted(names):
            path = folder / name
            require(path.resolve() == path and path.is_file() and path.stat().st_nlink == 1)
            stream.add(path, arcname=name, recursive=False)


@contextmanager
def transfer_files(job, uid):
    # The two accounts cannot traverse each other's private directories. Open
    # only fixed names relative to checked directory descriptors before setuid.
    with ExitStack() as files, ExitStack() as dirs:
        def directory(name, parent=None):
            fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            dirs.callback(os.close, fd)
            info = os.fstat(fd)
            require(info.st_uid == uid and not info.st_mode & 0o022)
            return fd

        def regular(parent, name, limit):
            fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
            stream = files.enter_context(os.fdopen(fd, "rb"))
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == uid
                    and not info.st_mode & 0o022 and info.st_size <= limit)
            return stream

        root = directory(job.name, directory(job.parent))
        regular(root, "packed", 0).close()
        output = directory("output", root)
        receipt = regular(output, "pack.json", 16384)
        spec = regular(directory("input", root), "spec.json", 1 << 20)
        archive = regular(output, "system.tar.gz", MAX_BASE)
        dirs.close()
        yield receipt, spec, archive


def distinct(pairs):
    fields = dict(pairs)
    require(len(fields) == len(pairs))
    return fields


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def destination(raw, spec, bucket, project):
    record = json.loads(raw, object_pairs_hook=distinct)
    runner = spec["programs"]["runner"]
    require(record["format"] == 2 and record["storage_region"] == "us-east5"
            and spec["bucket"] == bucket and spec["image_project"] == project and spec.get("data_image")
            and re.fullmatch("ultra-(?!mock-)[a-z0-9-]{1,56}[a-z0-9]", bucket)
            and record["spec_sha256"] == hashlib.sha256(encode(spec)).hexdigest()
            and re.fullmatch(r"manual-v[0-9]+(?:\.[0-9]+){2}(?:-rc\.[1-9][0-9]*)?", record["tag"])
            and re.fullmatch("[a-f0-9]{40}", record["commit"]) and runner["commit"] == record["commit"]
            and re.fullmatch(SHA, runner["sha256"]) and re.fullmatch(SHA, record["build_sha256"])
            and set(record["files"]) == {"system.tar.gz"})
    key = encode([record["tag"], record["commit"], runner["sha256"], record["build_sha256"]])
    suffix = hashlib.sha256(key).hexdigest()[:20]
    if "program_source" in spec:
        require(spec["program_source"] == "package-v1")
        suffix = "pkg1-" + suffix
    return f"releases/{record['tag']}/ultra-runner-next-{suffix}.tar.gz", record["files"]["system.tar.gz"]


def session_path(url, bucket, name):
    prefix = f"https://{STORAGE}/upload/storage/v1/b/{bucket}/o?"
    require(url.startswith(prefix) and re.fullmatch("[A-Za-z0-9%._&=/~-]+", url[len(prefix):]))
    query = distinct(parse_qsl(url[len(prefix):], keep_blank_values=True, strict_parsing=True, max_num_fields=4))
    require(set(query) <= {"uploadType", "upload_id", "name", "ifGenerationMatch"}
            and query.get("uploadType") == "resumable" and re.fullmatch("[A-Za-z0-9_-]+", query.get("upload_id", ""))
            and query.get("name", name) == name and query.get("ifGenerationMatch", "0") == "0")
    return url.removeprefix(f"https://{STORAGE}")


def exchange(host, method, path, data, headers):
    # A direct TLS connection has no proxy discovery or redirect handling.
    with closing(HTTPSConnection(host, timeout=120)) as client:
        client.request(method, path, body=data, headers=headers)
        with client.getresponse() as response:
            require(response.status in (200, 201))
            raw = response.read(65537)
            require(len(raw) <= 65536)
            return json.loads(raw, object_pairs_hook=distinct)


def read_token(project, metadata):
    require(re.fullmatch("[a-z][a-z0-9-]{4,28}[a-z0-9]", project))
    manager = json.loads(metadata("instance/service-accounts/default/token"))["access_token"]
    require(manager and not any(c.isspace() for c in manager))
    account = f"ultra-release@{project}.iam.gserviceaccount.com"
    result = exchange("iamcredentials.googleapis.com", "POST",
                      f"/v1/projects/-/serviceAccounts/{account}:generateAccessToken",
                      encode(dict(scope=["https://www.googleapis.com/auth/devstorage.read_only"], lifetime="900s")),
                      {"Authorization": "Bearer " + manager, "Content-Type": "application/json"})
    token = result["accessToken"]
    require(token and not any(c.isspace() for c in token))
    return token


def readback(bucket, name, generation, size, checksum, token):
    path = (f"/storage/v1/b/{bucket}/o/{quote(name, safe='')}"
            f"?alt=media&generation={generation}&ifGenerationMatch={generation}")
    with closing(HTTPSConnection(STORAGE, timeout=120)) as client:
        client.request("GET", path, headers={"Authorization": "Bearer " + token})
        with client.getresponse() as response:
            require(response.status == 200 and response.getheader("x-goog-generation") == generation
                    and response.getheader("Content-Length") == str(size))
            digest = hashlib.sha256()
            count = 0
            while block := response.read(1 << 20):
                count += len(block)
                require(count <= size)
                digest.update(block)
            require(count == size and digest.hexdigest() == checksum)


def transfer(job, uid, bucket, project, metadata, source):
    account = pwd.getpwnam("cpctrl")
    require(account.pw_uid > 0 and account.pw_gid > 0 and account.pw_uid != uid)
    with transfer_files(job, uid) as (receipt, settings, archive):
        drop(account)
        request = source.read(16385)
        require(len(request) <= 16384)
        args = json.loads(request, object_pairs_hook=distinct)
        raw = receipt.read(16385)
        pin = hashlib.sha256(raw).hexdigest()
        require(set(args) == {"session", "object", "pack_sha256"} and len(raw) <= 16384 and pin == args["pack_sha256"])
        spec = json.loads(settings.read((1 << 20) + 1), object_pairs_hook=distinct)
        name, checksum = destination(raw, spec, bucket, project)
        require(name == args["object"])
        path = session_path(args["session"], bucket, name)
        size = os.fstat(archive.fileno()).st_size
        require(size and hashlib.file_digest(archive, "sha256").hexdigest() == checksum)
        archive.seek(0)
        # Single PUT using only the object capability. Never retry an uncertain
        # write or send metadata/impersonation credentials to this session.
        result = exchange(STORAGE, "PUT", path, iter(lambda: archive.read(1 << 20), b""),
                          {"Content-Length": str(size), "Content-Type": "application/octet-stream"})
        generation = result["generation"]
        require(result["bucket"] == bucket and result["name"] == name and result["size"] == str(size)
                and re.fullmatch("[1-9][0-9]{0,19}", generation))
        readback(bucket, name, generation, size, checksum, read_token(project, metadata))
        return dict(status="VERIFIED", job=job.name, bucket=bucket, object=name, generation=generation, size=size,
                    sha256=checksum, pack_sha256=pin, pack_json=raw.decode("utf-8"))


def drop(account):
    os.setgroups([])
    os.setgid(account.pw_gid)
    os.setuid(account.pw_uid)


def run(root, pins, context, metadata, *, audit=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("generation")
    parser.add_argument("instance")
    parser.add_argument("action", choices=("prepare", "cached", "upload", "run", "download", "receipt",
                                           "transfer", "clean"))
    parser.add_argument("job", nargs="?")
    args = parser.parse_args()
    prepare = args.action == "prepare"
    require(str(uuid.UUID(args.generation)) == args.generation and args.instance.isdigit()
            and metadata("instance/id") == args.instance
            and metadata("instance/attributes/cp-pack-generation") == args.generation
            and metadata("instance/machine-type").endswith("/machineTypes/e2-standard-2")
            and metadata("instance/disks/1/device-name") == "ultra-management-work")
    if args.action == "cached":
        require(args.job and re.fullmatch("[0-9a-f]{64}", args.job))
    else:
        require((prepare and args.job is None) or
                (not prepare and args.job and str(uuid.UUID(args.job)) == args.job))
    if audit:
        audit(args)
    mount(args.generation, prepare)
    account = pwd.getpwnam(ACCOUNT)
    require(account.pw_uid > 0 and account.pw_gid > 0)
    folder = MOUNT / "jobs"
    if prepare and not folder.exists():
        folder.mkdir(mode=0o700)
        os.chown(folder, account.pw_uid, account.pw_gid)
    require(folder.resolve() == folder and folder.stat().st_uid == account.pw_uid
            and folder.stat().st_mode & 0o777 == 0o700)
    if prepare:
        return
    if args.action == "transfer":
        print(json.dumps(transfer(folder / args.job, account.pw_uid, pins["CP_RELEASE_BUCKET"],
                                  context["CP_ULTRA_PROJECT"], metadata, sys.stdin.buffer)))
        return
    # Never unpack user input as root. Even the VM metadata endpoint is
    # unreachable from this namespace. cpctrl receives no deployment tokens.
    os.unshare(os.CLONE_NEWNET)
    drop(account)
    if args.action == "cached":
        print(json.dumps({"cached": bool(cached_size(folder, args.job))}))
        return
    job = folder / args.job
    require(job.resolve() == job)
    if args.action == "upload":
        upload(job, sys.stdin.buffer)
    elif args.action == "run":
        execute(job, root, pins, context["CP_ULTRA_PROJECT"])
    elif args.action == "download":
        download(job, sys.stdout.buffer)
    elif args.action == "receipt":
        with transfer_files(job, account.pw_uid) as (receipt, _, _):
            sys.stdout.buffer.write(receipt.read(16384))
    else:
        shutil.rmtree(job)
