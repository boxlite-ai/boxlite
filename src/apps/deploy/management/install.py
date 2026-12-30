#!/usr/bin/python3 -IB
"""Install and launch a digest-bound Linux management release without Git or Rust."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import pwd
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

ROOT = Path("/opt/boxlite-management")
STATE = Path("/var/lib/boxlite-management")
LAUNCH = Path("/usr/local/bin/cpctrl")
PACK = Path("/usr/local/bin/cp-pack-job")
LOCK = STATE / "pack.lock"
CONFIG = Path("/etc/boxlite-management.json")
BASE = "/usr/sbin:/usr/bin:/sbin:/bin"
ALLOWED = {"CP_API_CA_FILE", "CP_API_URL", "CP_ENVOY_URL", "CP_API_TOKEN", "CP_SCALER_READ_TOKEN",
           "CP_SCALER_OPS_TOKEN", "CP_SCALER_RELEASE_TOKEN",
           "CP_DATA_IMAGE", "CP_SYSTEM_IMAGE", "CP_CLICKHOUSE_IMAGE", "CP_DATABASE_URL", "CP_VALKEY_URL",
           "CP_CACHE_PROBE_IMAGE", "CP_NATIVE_DISPATCH_PORT", "CP_RUNNER_ISSUER", "CP_OPS_COST_LIMIT_USD", "REDISCLI_AUTH"}


def require(value):
    if not value:
        raise ValueError("unverified management input")


def checked(raw, expected):
    require(hashlib.sha256(raw).hexdigest() == expected)
    return raw


def metadata(path):
    class NoRedirect(HTTPRedirectHandler):
        def redirect_request(self, *args):
            return None

    req = Request("http://metadata.google.internal/computeMetadata/v1/" + path,
                  headers={"Metadata-Flavor": "Google"})
    with build_opener(ProxyHandler({}), NoRedirect()).open(req, timeout=5) as response:
        require(response.status == 200 and response.headers.get("Metadata-Flavor") == "Google")
        return response.read(4096).decode("ascii")


def context():
    project = metadata("project/project-id")
    require(re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", project)
            and metadata("instance/name") == "ultra-management"
            and re.fullmatch("projects/[0-9]+/zones/us-east5-[abc]", metadata("instance/zone"))
            and metadata("instance/service-accounts/default/email") ==
            f"ultra-management@{project}.iam.gserviceaccount.com")
    return dict(CP_ULTRA_PROJECT=project, CP_GCP_PROJECT=project, CP_ENVIRONMENT="ultra",
                CP_REGION="us-east5", CP_ULTRA_MANAGEMENT_IP=metadata("instance/network-interfaces/0/ip"))


def stage(root, source, pin, commit):
    raw = checked((source / "management.json").read_bytes(), pin)
    release = json.loads(raw)
    require(re.fullmatch("[0-9a-f]{40}", commit) and release["commit"] == commit and release["format"] == 1
            and release["platform"] == "linux-x86_64" and release["python"] == platform.python_version()
            and set(release["files"]) == {"cpctrl.tar.gz", "cp-scaler"})
    output = root / "target/cp-ops"
    output.mkdir(parents=True)
    (output / "management.json").write_bytes(raw)
    for name, digest in release["files"].items():
        (output / name).write_bytes(checked((source / name).read_bytes(), digest))
    (output / "cp-scaler").chmod(0o755)
    with tarfile.open(output / "cpctrl.tar.gz", "r:gz") as archive:
        for key in ("cpctrl", "ops.json", "src/apps/ci/ops_bundle.py"):
            item = archive.getmember(key)
            require(item.isfile() and item.size < 1 << 20)
            target = (root if key.startswith("src/") else output) / key
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(archive.extractfile(item).read())
    (output / "cpctrl").chmod(0o755)
    manifest = json.loads((output / "ops.json").read_bytes())
    deps = manifest["dependencies"]
    require(manifest["commit"] == commit and manifest["python"] == release["python"]
            and set(deps) == {"pulumi", "pulumi-random", "pulumi-gcp", "pulumi-kubernetes"}
            and all(re.fullmatch(r"[0-9]+[.][0-9]+[.][0-9]+", v) for v in deps.values()))
    return deps, dict(CP_MANAGEMENT_SHA256=pin, CP_OPS_SHA256=release["files"]["cpctrl.tar.gz"])


def invoke(*args, **options):
    subprocess.run(args, check=True, timeout=600, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **options)


def tools(root, deps, cli_pin):
    # Provider versions follow the exact SDKs in the trusted CI manifest.
    venv = root / "venv"
    invoke("/usr/bin/python3", "-m", "venv", venv)
    invoke(venv / "bin/python", "-Im", "pip", "install", "--no-cache-dir", "--only-binary=:all:",
           *(f"{name}=={version}" for name, version in deps.items()))
    with tempfile.TemporaryDirectory() as folder:
        archive = Path(folder) / "pulumi.tar.gz"
        invoke("curl", "--proto", "=https", "--proto-redir", "=https", "--max-time", "300", "-fLsS",
               "https://get.pulumi.com/releases/sdk/pulumi-v" + deps["pulumi"] + "-linux-x64.tar.gz",
               "-o", archive)
        with archive.open("rb") as stream:
            require(hashlib.file_digest(stream, "sha256").hexdigest() == cli_pin)
        with tarfile.open(archive, "r:gz") as tar:
            tar.extractall(root, filter="data")
    require((root / "pulumi/pulumi").is_file())


def system_tools():
    # Ubuntu 24.04, via ultra NAT. Only the Cloud SDK repository trusts Google's key.
    invoke("apt-get", "update")
    invoke("apt-get", "install", "-y", "curl", "ca-certificates", "gnupg", "python3-venv",
           "postgresql-client", "redis-tools", "jq", "openssh-client", "openssl")
    with tempfile.TemporaryDirectory() as folder:
        key = Path(folder) / "apt.key"
        invoke("curl", "-fsS", "https://packages.cloud.google.com/apt/doc/apt-key.gpg", "-o", key)
        invoke("gpg", "--batch", "--yes", "--dearmor", "-o", "/usr/share/keyrings/ultra-sdk.gpg", key)
    Path("/etc/apt/sources.list.d/ultra-sdk.list").write_text(
        "deb [signed-by=/usr/share/keyrings/ultra-sdk.gpg] https://packages.cloud.google.com/apt cloud-sdk main\n")
    invoke("apt-get", "update")
    invoke("apt-get", "install", "-y", "google-cloud-cli", "kubectl", "google-cloud-cli-gke-gcloud-auth-plugin")


def environment(root, pins, defaults):
    return dict(HOME=str(STATE / "home"), USER="cpctrl", LANG="C.UTF-8",
                PATH=f"{root}/venv/bin:{root}/pulumi:{BASE}", CP_STATE_ROOT=str(STATE), **pins, **defaults)


def attached(generation, instance, project, bucket):
    directory = STATE / "ultra"
    path = directory / "environment.json"
    require(path.resolve() == path and not (directory / "active.json").exists())
    record = json.loads(path.read_bytes())
    host = hashlib.sha256(instance.encode("ascii")).hexdigest()
    network = json.dumps(record["network"], sort_keys=True, separators=(",", ":")).encode()
    require(record["id"] == generation and record["environment"] == "ultra"
            and record["project"] == project and record["region"] == "us-east5"
            and record["phase"] == "ready" and record["bucket"] == bucket
            and record["owner"] == "management-" + host
            and record["handoff"] == dict(stage="attached", generation=generation, host=host,
                                          network=hashlib.sha256(network).hexdigest()))


def reuse(root, previous, deps, pins, scope):
    """Reuse only matching, root-controlled dependencies under the exclusive host lock."""
    require(re.fullmatch("[0-9a-f]{64}", previous))
    old = ROOT / previous
    require(old.resolve() == old and LAUNCH.resolve(strict=True) == PACK.resolve(strict=True) == old / "cpctrl")
    before = json.loads((old / "pins.json").read_bytes())
    require(before["CP_MANAGEMENT_SHA256"] == previous and all(
        before.get(key, pins[key]) == pins[key] for key in ("CP_MANAGEMENT_BOOT_ID", "CP_MANAGEMENT_WORK_ID")))
    require(before["CP_RELEASE_BUCKET"] == pins["CP_RELEASE_BUCKET"])
    attached(metadata("instance/attributes/cp-pack-generation"), metadata("instance/id"),
             scope["CP_ULTRA_PROJECT"], before["CP_RELEASE_BUCKET"])
    require(json.loads((old / "target/cp-ops/ops.json").read_bytes())["dependencies"] == deps)
    for name in ("venv", "pulumi"):
        source = (old / name).resolve(strict=True)
        require(source.is_relative_to(ROOT) and source.stat().st_uid == 0 and not source.stat().st_mode & 0o022)
        (root / name).symlink_to(source)
    config = old / "apps/infra/.mstage.config.json"
    info = config.lstat()
    require(config.resolve() == config and info.st_uid == 0 and not info.st_mode & 0o027)
    dest = root / config.relative_to(old)
    with os.fdopen(os.open(dest, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as stream:
        stream.write(config.read_bytes())
        os.fchown(stream.fileno(), 0, info.st_gid)
        os.fchmod(stream.fileno(), 0o640)


def activate(root, packing):
    previous = LAUNCH.readlink() if LAUNCH.is_symlink() else None
    def switch(link, target):
        staged = link.with_suffix(".next")
        staged.symlink_to(target)
        staged.replace(link)
    switch(LAUNCH, root / "cpctrl")
    if packing:
        try:
            switch(PACK, root / "cpctrl")
        except Exception:
            if previous is None:
                LAUNCH.unlink()
            else:
                switch(LAUNCH, previous)
            raise


def install():
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", type=Path, required=True, help="Local CI output directory")
    parser.add_argument("--commit", required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--pulumi-sha256")
    parser.add_argument("--upgrade-from", help="Current manifest SHA-256 on an idle shared management VM")
    parser.add_argument("--disk-ids", nargs=2, metavar=("BOOT", "WORK"))
    parser.add_argument("--bucket", required=True)
    parser.add_argument("--pack-sha256", help="Install the checked sibling pack.py on a shared host")
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    if args.pack_sha256:
        pack = checked(Path(__file__).with_name("pack.py").read_bytes(), args.pack_sha256)
    require(re.fullmatch("ultra-(?!mock-)[a-z0-9-]{1,56}[a-z0-9]", args.bucket)
            and (args.upgrade_from or re.fullmatch("[a-f0-9]{64}", args.pulumi_sha256 or "")))
    if args.disk_ids:
        require(args.pack_sha256 and len(set(args.disk_ids)) == 2
                and all(re.fullmatch("[1-9][0-9]{0,19}", v) for v in args.disk_ids))
    if not args.apply:
        print("Preview only. Install verified management tools and configure the ultra launcher.")
        return
    require(os.geteuid() == 0 and platform.system() == "Linux" and platform.machine() == "x86_64"
            and platform.freedesktop_os_release()["VERSION_ID"] == "24.04")
    scope = context()
    os.environ.clear()
    os.environ.update(PATH=BASE, HOME="/root", DEBIAN_FRONTEND="noninteractive")
    ROOT.mkdir(mode=0o755, exist_ok=True)
    require(ROOT.resolve() == ROOT and ROOT.stat().st_uid == 0 and not ROOT.stat().st_mode & 0o022)
    if args.upgrade_from:
        require(args.disk_ids and (STATE / "ultra/environment.json").is_file())
        host_lock(True)
    else:
        require(not (STATE / "ultra/environment.json").exists())
    root = ROOT / args.sha256
    require(re.fullmatch("[a-f0-9]{64}", args.sha256))
    root.mkdir(mode=0o755)
    try:
        deps, pins = stage(root, args.source, args.sha256, args.commit)
        pins.update(CP_RELEASE_BUCKET=args.bucket)
        (root / "apps/infra").mkdir(parents=True)
        if args.disk_ids:
            pins.update(CP_MANAGEMENT_BOOT_ID=args.disk_ids[0], CP_MANAGEMENT_WORK_ID=args.disk_ids[1])
        if args.upgrade_from:
            reuse(root, args.upgrade_from, deps, pins, scope)
        else:
            system_tools()
            tools(root, deps, args.pulumi_sha256)
        if not STATE.exists():
            invoke("useradd", "--system", "--user-group", "--no-create-home", "--home-dir", STATE / "home",
                   "--shell", "/usr/sbin/nologin", "cpctrl")
            STATE.mkdir(mode=0o755)
            for name in ("home", "ultra"):
                (STATE / name).mkdir(mode=0o700)
                shutil.chown(STATE / name, user="cpctrl", group="cpctrl")
        account = pwd.getpwnam("cpctrl")
        require(STATE.resolve() == STATE and STATE.stat().st_uid == 0 and not STATE.stat().st_mode & 0o022)
        if args.pack_sha256:
            (root / "pack.py").write_bytes(pack)
            if not args.upgrade_from:
                LOCK.touch(mode=0o644)
                runpy.run_path(str(root / "pack.py"))["tools"](invoke)
        env = environment(root, pins, scope)
        for name in (() if args.upgrade_from else ("gcp", "random", "kubernetes")):
            invoke(root / "pulumi/pulumi", "plugin", "install", "resource", name, "v" + deps["pulumi-" + name],
                   env=env, user=account.pw_uid, group=account.pw_gid, extra_groups=[])
        for command in (["python3", "-IB", "src/apps/ci/ops_bundle.py", "verify"],
                        ["target/cp-ops/cpctrl", "--help"]):
            invoke(*command, cwd=root, env=env, user=account.pw_uid, group=account.pw_gid, extra_groups=[])
        (root / "pins.json").write_text(json.dumps(pins))
        shutil.copyfile(__file__, root / "cpctrl")
        (root / "cpctrl").chmod(0o755)
        activate(root, args.pack_sha256)
    except Exception:
        if root / "cpctrl" not in (LAUNCH.resolve(), PACK.resolve()):
            shutil.rmtree(root)
        raise
    print("Verified management installation")


def host_lock(exclusive):
    fd = os.open(LOCK, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        require(info.st_uid == 0 and not info.st_mode & 0o022)
        fcntl.flock(fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB)
        # Preserve the lock until the verified launcher and its operation exit.
        os.set_inheritable(fd, True)
        return fd
    except Exception:
        os.close(fd)
        raise


def audit_pack(root, args):
    uid = Path("/proc/self/loginuid").read_text().strip()
    require(uid.isdecimal() and 0 < int(uid) < 2**32 - 1 and str(int(uid)) == uid)
    event = dict(time_ns=time.time_ns(), operator_uid=int(uid), package=root.name,
                 generation=args.generation, instance=args.instance, action=args.action, job=args.job)
    flags = os.O_APPEND | os.O_CREAT | os.O_WRONLY | os.O_NOFOLLOW
    with os.fdopen(os.open(STATE / "pack-audit.jsonl", flags, 0o600), "a") as stream:
        stream.write(json.dumps(event) + "\n")
        stream.flush()
        os.fsync(stream.fileno())


def admin():
    """Run only the installed access handler, under an existing personal root sudo grant."""
    require(os.getuid() == 0 and os.geteuid() == 0)
    uid = os.environ["SUDO_UID"]
    os.environ.clear()
    os.environ.update(PATH=BASE, HOME="/root", LANG="C.UTF-8")
    os.umask(0o077)
    host_lock(True)
    root = LAUNCH.resolve(strict=True).parent
    require(root.parent == ROOT and root.stat().st_uid == 0 and not root.stat().st_mode & 0o022)
    pins = json.loads((root / "pins.json").read_bytes())
    require(root.name == pins["CP_MANAGEMENT_SHA256"] and re.fullmatch("[a-f0-9]{64}", root.name))
    scope = context()
    instance = metadata("instance/id")
    attached(metadata("instance/attributes/cp-pack-generation"), instance,
             scope["CP_ULTRA_PROJECT"], pins["CP_RELEASE_BUCKET"])
    archive = root / "target/cp-ops/cpctrl.tar.gz"
    import io
    with tarfile.open(fileobj=io.BytesIO(checked(archive.read_bytes(), pins["CP_OPS_SHA256"])), mode="r:gz") as data:
        def load(name):
            member = data.getmember("src/apps/deploy/release/" + name + ".py")
            require(member.isfile() and member.size < 65536)
            handler = {"__name__": name}
            exec(compile(data.extractfile(member).read(), member.name, "exec"), handler)
            return handler
        access, discover = load("management_roles"), load("ck_discovery")
    access["admin"](root.name, instance, uid, lambda: discover["managed"](scope["CP_ULTRA_PROJECT"]))


def launch(*, packing=False):
    if not packing and sys.argv[1:] == ["access-admin"]:
        return admin()
    os.umask(0o077)
    require(os.getuid() == (0 if packing else pwd.getpwnam("cpctrl").pw_uid))
    if packing or LOCK.exists():
        host_lock(packing)
    root = LAUNCH.resolve().parent
    pins = json.loads((root / "pins.json").read_bytes())
    require(root.parent == ROOT and root.name == pins["CP_MANAGEMENT_SHA256"])
    if packing:
        require(PACK.resolve() == LAUNCH.resolve())
        os.environ.clear()
        os.environ.update(PATH=BASE, HOME="/root", LANG="C.UTF-8")
        scope = context()
        if (STATE / "ultra/environment.json").exists():
            generation = metadata("instance/attributes/cp-pack-generation")
            instance = metadata("instance/id")
            attached(generation, instance, scope["CP_ULTRA_PROJECT"], pins["CP_RELEASE_BUCKET"])
        return runpy.run_path(str(root / "pack.py"))["run"](
            root, pins, scope, metadata, audit=lambda args: audit_pack(root, args))
    env = environment(root, pins, context())
    if CONFIG.exists():
        info = CONFIG.lstat()
        require(CONFIG.resolve() == CONFIG and info.st_uid == 0 and not info.st_mode & 0o027)
        settings = json.loads(CONFIG.read_bytes())
        require(set(settings) <= ALLOWED and all(isinstance(v, str) for v in settings.values()))
        env.update(settings)
    os.chdir(root)
    os.execve("target/cp-ops/cpctrl", ["cpctrl", "--managed-ultra", *sys.argv[1:]], env)


if __name__ == "__main__":
    try:
        if Path(__file__) == LAUNCH:
            launch()
        elif Path(__file__) == PACK:
            launch(packing=True)
        else:
            os.umask(0o022)
            install()
    except Exception:
        sys.exit("Management installation or launch blocked. Check the host, pins, permissions and prerequisites.")
