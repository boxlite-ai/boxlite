"""One offline disk assembly job on an already verified ultra management host."""
import argparse
import json
import os
from pathlib import Path
import platform
import pwd
import shutil
import stat
import subprocess
import sys
import tarfile
import uuid


DEVICE = Path("/dev/disk/by-id/google-ultra-management-work")
MOUNT = Path("/var/lib/boxlite-pack")
ACCOUNT = "cppack"
GIB = 1024**3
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


def upload(job, source):
    require(shutil.disk_usage(job.parent).free >= 54 * GIB)
    job.mkdir(mode=0o700)
    folder = job / "input"
    folder.mkdir()
    missing = INPUTS.copy()
    # Sparse raw images can inflate a single compressed block more than 1000x.
    with tarfile.open(mode="r|*", fileobj=source, bufsize=32 << 10) as stream:
        for item in stream:
            require(item.isfile() and item.name in missing and not item.issparse())
            cap = 16 * GIB if item.name == "base.raw" else GIB
            if item.name.endswith((".json", ".txt")) or item.name.startswith("trust/"):
                cap = 1 << 20
            require(0 < item.size <= cap)
            missing.remove(item.name)
            target = folder / item.name
            target.parent.mkdir(exist_ok=True)
            with target.open("xb") as dest:
                shutil.copyfileobj(stream.extractfile(item), dest, length=1 << 20)
            require(target.stat().st_size == item.size)
    require(not missing)
    (job / "uploaded").touch(exist_ok=False)


def execute(job, root, pins, project):
    require((job / "uploaded").is_file() and not (job / "output").exists())
    src = job / "input"
    spec = json.loads((src / "spec.json").read_bytes())
    require(spec["bucket"] == pins["CP_RELEASE_BUCKET"])
    tmp = job / "tmp"
    tmp.mkdir()
    env = dict(PATH=f"{root}/venv/bin:/usr/sbin:/usr/bin:/sbin:/bin", HOME=str(tmp), USER=ACCOUNT,
               LANG="C.UTF-8", TMPDIR=str(tmp), LIBGUESTFS_CACHEDIR=str(tmp), LIBGUESTFS_BACKEND="direct",
               LIBGUESTFS_BACKEND_SETTINGS="force_tcg", CP_MANAGEMENT_SHA256=pins["CP_MANAGEMENT_SHA256"],
               CP_OPS_SHA256=pins["CP_OPS_SHA256"], CP_ULTRA_PROJECT=project, CP_ULTRA_RELEASE_BUCKET=spec["bucket"],
               CP_ULTRA_REGISTRY=spec["registry"], CP_BASE_RAW=str(src / "base.raw"),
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


def run(root, pins, context, metadata):
    parser = argparse.ArgumentParser()
    parser.add_argument("generation")
    parser.add_argument("instance")
    parser.add_argument("action", choices=("prepare", "upload", "run", "download", "clean"))
    parser.add_argument("job", nargs="?")
    args = parser.parse_args()
    prepare = args.action == "prepare"
    require(str(uuid.UUID(args.generation)) == args.generation and args.instance.isdigit()
            and metadata("instance/id") == args.instance
            and metadata("instance/attributes/cp-pack-generation") == args.generation
            and metadata("instance/machine-type").endswith("/machineTypes/e2-standard-2")
            and metadata("instance/disks/1/device-name") == "ultra-management-work")
    require((prepare and args.job is None) or
            (not prepare and args.job and str(uuid.UUID(args.job)) == args.job))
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
    # Never unpack user input as root. Even the VM metadata endpoint is
    # unreachable from this namespace. cpctrl receives no deployment tokens.
    os.unshare(os.CLONE_NEWNET)
    os.setgroups([])
    os.setgid(account.pw_gid)
    os.setuid(account.pw_uid)
    job = folder / args.job
    require(job.resolve() == job)
    if args.action == "upload":
        upload(job, sys.stdin.buffer)
    elif args.action == "run":
        execute(job, root, pins, context["CP_ULTRA_PROJECT"])
    elif args.action == "download":
        download(job, sys.stdout.buffer)
    else:
        shutil.rmtree(job)
