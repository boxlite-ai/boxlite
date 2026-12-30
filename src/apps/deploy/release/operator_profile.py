"""One private ultra connection profile. No credentials or shell evaluation."""
from contextlib import contextmanager
from dataclasses import asdict, dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import socket
import ssl
import subprocess
import time


@dataclass(frozen=True)
class Profile:
    project: str
    zone: str
    instance: str
    host_key: str
    api_host: str
    ca_path: Path
    ca_sha256: str
    port: int
    management_sha256: str
    bucket: str
    registry: str
    build_sha256: str
    data_location: str

    def validate(self):
        fields = (
            (r"[a-z][a-z0-9-]{4,28}[a-z0-9]", self.project),
            (r"us-east5-[abc]", self.zone),
            (r"SHA256:[a-zA-Z0-9+/]{43}", self.host_key),
            (r"ultra-(?!mock-)[a-z0-9-]{1,56}", self.bucket),
            (rf"us-east5-docker\.pkg\.dev/{re.escape(self.project)}/ultra-(?!mock-)[a-z0-9-]+", self.registry),
        )
        if (self.instance != "ultra-management" or self.api_host != "api.ultra.internal"
                or self.data_location not in ("us", "us-east5") or not 1024 <= self.port <= 65535
                or not all(re.fullmatch(p, v) for p, v in fields)
                or not all(re.fullmatch("[0-9a-f]{64}", d) for d in
                           (self.ca_sha256, self.management_sha256, self.build_sha256))):
            raise ValueError("invalid ultra connection profile")
        cert = self.ca_path.read_text("ascii").strip()
        if (not re.fullmatch(r"-----BEGIN CERTIFICATE-----\s+[A-Za-z0-9+/=\s]+-----END CERTIFICATE-----", cert)
                or hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert)).hexdigest() != self.ca_sha256):
            raise ValueError("API CA mismatch")
        return self

    def environment(self):
        return dict(CP_ULTRA_PROJECT=self.project, CP_ULTRA_RELEASE_BUCKET=self.bucket,
                    CP_ULTRA_REGISTRY=self.registry, CP_MANUAL_PROFILE_SHA256=self.build_sha256)


def home():
    from cpctrl.workstation import private
    return private(Path.home().resolve() / ".boxlite-cpctrl")


def private_file(path):
    if (path.resolve() != path or not path.is_file() or path.stat().st_uid != os.getuid()
            or path.stat().st_mode & 0o077 or path.stat().st_size > 16384):
        raise ValueError("expected a private, owner-only local file")
    return path.read_text()


def initialize(args):
    from release import state
    from release.rollout import write_record
    root = home()
    env = {}
    for line in private_file(root / "ultra.env").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        parts = shlex.split(line)
        if len(parts) != 2 or parts[0] != "export" or "=" not in parts[1]:
            raise ValueError("expected literal exported settings in ultra.env")
        name, value = parts[1].split("=", 1)
        if name in env:
            raise ValueError("duplicate setting")
        env[name] = value
    cfg = Profile(env.get("CP_ULTRA_PROJECT", ""), args.zone, "ultra-management", args.host_key,
                  "api.ultra.internal", args.ca.resolve(), args.ca_sha256.replace(":", "").lower(),
                  args.port, os.environ["CP_TOOL_MANIFEST"], env.get("CP_ULTRA_RELEASE_BUCKET", ""),
                  env.get("CP_ULTRA_REGISTRY", ""), env.get("CP_MANUAL_PROFILE_SHA256", ""),
                  args.data_location).validate()
    if cfg.environment() != env:
        raise ValueError("unexpected settings in ultra.env")
    path = root / "operator-profile.json"
    doc = dict(asdict(cfg), ca_path=str(cfg.ca_path))
    if args.replace:
        private_file(path)
        write_record(path, doc)
    else:
        state.publish(path, doc)
    return dict(status="VERIFIED", environment="ultra", next="cpctrl doctor ultra")


def load():
    doc = json.loads(private_file(home() / "operator-profile.json"))
    cfg = Profile(**dict(doc, ca_path=Path(doc["ca_path"]))).validate()
    if cfg.management_sha256 != os.environ.get("CP_TOOL_MANIFEST"):
        raise ValueError("installed tool changed: verify pins and run init ultra --replace")
    return cfg


def configure():
    """Set the project before importing any provider modules."""
    path = Path.home() / ".boxlite-cpctrl/operator-profile.json"
    if not path.exists():
        return
    # Full checks (including certificate validity) happen at use time. Do
    # not make an expired/replaced local profile prevent re-initialization.
    doc = json.loads(private_file(path))
    os.environ.setdefault("CP_ULTRA_PROJECT", doc["project"])


def output(*argv):
    return subprocess.check_output(argv, timeout=30, stderr=subprocess.PIPE, text=True).strip()


def ssh(cfg):
    """Use OS Login and an existing SSH key only. Never upload or replace a key."""
    from cpctrl import workstation
    account = workstation.account()
    scope = ["--project", cfg.project, "--account", account, "--quiet"]
    zone = [*scope, "--zone", cfg.zone]
    vm = output("gcloud", "compute", "instances", "describe", cfg.instance, *zone, "--format=value(id)")
    if not re.fullmatch("[1-9][0-9]+", vm):
        raise ValueError("management VM identity unknown")
    alias = "compute." + vm
    known = str(Path.home() / ".ssh/google_compute_known_hosts")
    keys = output("ssh-keygen", "-F", alias, "-f", known)
    public = [line.split()[2] for line in keys.splitlines()
              if not line.startswith("#") and len(line.split()) >= 3 and line.split()[1] == "ssh-ed25519"]
    import base64
    if (len(public) != 1 or "SHA256:" + base64.b64encode(hashlib.sha256(
            base64.b64decode(public[0], validate=True)).digest()).decode().rstrip("=") != cfg.host_key):
        raise ValueError("management host key mismatch")
    users = json.loads(output("gcloud", "compute", "os-login", "describe-profile", *scope,
                              "--format=json(posixAccounts)"))
    user, = {item["username"] for item in users["posixAccounts"]
             if item.get("primary") and item.get("operatingSystemType") != "WINDOWS"}
    if not re.fullmatch("[a-zA-Z0-9_][a-zA-Z0-9_-]*", user):
        raise ValueError("invalid OS Login user")
    proxy = shlex.join(["gcloud", "compute", "start-iap-tunnel", cfg.instance, "22",
                        "--listen-on-stdin", *zone, "--verbosity=error"])
    return ["ssh", "-T", "-F", "/dev/null", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20",
            "-o", "StrictHostKeyChecking=yes", "-o", "ForwardAgent=no", "-o", "UpdateHostKeys=no",
            "-o", "HostKeyAlgorithms=ssh-ed25519", "-o", "IdentitiesOnly=yes", "-o", "HostKeyAlias=" + alias,
            "-o", "UserKnownHostsFile=" + known, "-i", str(Path.home() / ".ssh/google_compute_engine"),
            "-o", "ProxyCommand=" + proxy, user + "@" + cfg.instance]


@contextmanager
def tunnel(profile):
    command = ssh(profile)
    addr = ("127.0.0.1", profile.port)
    with socket.socket() as check:
        check.bind(addr)
    forward = f"127.0.0.1:{profile.port}:{profile.api_host}:8443"
    with subprocess.Popen([*command[:-1], "-N", "-o", "ExitOnForwardFailure=yes", "-L", forward, command[-1]],
                          stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as child:
        try:
            deadline = time.monotonic() + 35
            while child.poll() is None and time.monotonic() < deadline:
                try:
                    conn = socket.create_connection(addr, 1)
                except OSError:
                    time.sleep(.15)
                    continue
                conn.close()
                yield child
                return
            raise RuntimeError("IAP tunnel unavailable")
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(3)
                except subprocess.TimeoutExpired:
                    child.kill()
