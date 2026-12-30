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
    management_ops_sha256: str = ""
    protocol: int = 1
    client_sha256: str = ""
    host_public_key: str = ""

    def validate(self):
        fields = (
            (r"[a-z][a-z0-9-]{4,28}[a-z0-9]", self.project),
            (r"us-east5-[abc]", self.zone),
            (r"SHA256:[a-zA-Z0-9+/]{43}", self.host_key),
            (r"ultra-(?!mock-)[a-z0-9-]{1,56}", self.bucket),
            (rf"us-east5-docker\.pkg\.dev/{re.escape(self.project)}/ultra-(?!mock-)[a-z0-9-]+", self.registry),
        )
        if (self.instance != "ultra-management" or self.api_host != "api.ultra.internal"
                or self.data_location not in ("us", "us-east5") or type(self.port) is not int
                or not 1024 <= self.port <= 65535 or type(self.protocol) is not int or self.protocol != 1
                or bool(self.management_ops_sha256) != bool(self.client_sha256)
                or any(not isinstance(v, str) or (v and not re.fullmatch("[0-9a-f]{64}", v))
                       for v in (self.management_ops_sha256, self.client_sha256))
                or not all(re.fullmatch(p, v) for p, v in fields)
                or not all(re.fullmatch("[0-9a-f]{64}", d) for d in
                           (self.ca_sha256, self.management_sha256, self.build_sha256))):
            raise ValueError("invalid ultra connection profile")
        if self.host_public_key:
            verify_key(self.host_public_key, self.host_key)
        if not self.ca_path.is_absolute() or self.ca_path.resolve() != self.ca_path:
            raise ValueError("expected an absolute CA path")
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
    ca = Path(os.getenv("CP_OPERATOR_CWD", ".")) / args.ca
    cfg = Profile(env.get("CP_ULTRA_PROJECT", ""), args.zone, "ultra-management", args.host_key,
                  "api.ultra.internal", ca.resolve(), args.ca_sha256.replace(":", "").lower(),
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
    from release import candidate
    if not (home() / "operator-profile.json").exists():
        raise ValueError("No connection profile. Run cpctrl login ultra with the approved card.")
    doc = json.loads(private_file(home() / "operator-profile.json"), object_pairs_hook=candidate.distinct)
    cfg = Profile(**dict(doc, ca_path=Path(doc["ca_path"]))).validate()
    if (cfg.client_sha256 or cfg.management_sha256) != os.environ.get("CP_TOOL_MANIFEST"):
        raise ValueError("Client version not approved. Check cpctrl version and renew the connection card.")
    if (cfg.management_ops_sha256 and cfg.management_sha256 == cfg.client_sha256
            and cfg.management_ops_sha256 != os.environ.get("CP_OPS_SHA256")):
        raise ValueError("Management and local bundle digests conflict.")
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


def verify_key(public, fingerprint):
    import base64
    blob = base64.b64decode(public, validate=True)
    if (len(blob) != 51 or not blob.startswith(b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20")
            or "SHA256:" + base64.b64encode(hashlib.sha256(blob).digest()).decode().rstrip("=") != fingerprint):
        raise ValueError("Management host key mismatch. Check the approved ED25519 fingerprint.")


def public_key(cfg, vm):
    if cfg.host_public_key:
        key = cfg.host_public_key
    else:
        try:
            keys = output("ssh-keygen", "-F", "compute." + vm, "-f",
                          str(Path.home() / ".ssh/google_compute_known_hosts"))
        except subprocess.CalledProcessError:
            raise ValueError("Verify the management host via IAP or import its approved connection card.") from None
        public = [line.split()[2] for line in keys.splitlines()
                  if not line.startswith("#") and len(line.split()) >= 3 and line.split()[1] == "ssh-ed25519"]
        if len(public) != 1:
            raise ValueError("Expected one known management ED25519 key.")
        key = public[0]
    verify_key(key, cfg.host_key)
    return key


def _identity(scope, cfg):
    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(max_workers=2) as pool:
        instance = pool.submit(output, "gcloud", "compute", "instances", "describe", cfg.instance,
                               *scope, "--zone", cfg.zone, "--format=value(id)")
        users = pool.submit(output, "gcloud", "compute", "os-login", "describe-profile", *scope,
                            "--format=json(posixAccounts)")
        try:
            vm = instance.result()
        except subprocess.SubprocessError:
            raise ValueError("Cannot verify the management VM. Check gcloud login and instance read access.") from None
        try:
            entries = json.loads(users.result())["posixAccounts"]
            user, = {item["username"] for item in entries
                     if item.get("primary") and item.get("operatingSystemType") != "WINDOWS"}
        except (subprocess.SubprocessError, LookupError, TypeError, ValueError):
            raise ValueError("Cannot resolve a single primary OS Login user. Check your personal login.") from None
    return vm, user


def _session(cfg, account, scope, keyfile, shared):
    """Reuse identity only for a live local master. Never retry a remote operation."""
    from cpctrl.workstation import private
    from release.rollout import write_record
    import stat

    cache = private(home() / "ssh")
    try:
        info = keyfile.lstat()
    except FileNotFoundError:
        raise ValueError("No local OS Login key. Complete the first verified IAP login.") from None
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("OS Login key must be a private file owned by this user.")
    key = [account, cfg.project, cfg.zone, cfg.instance, cfg.host_key, cfg.management_sha256,
           os.environ.get("CP_TOOL_MANIFEST"), info.st_ino, info.st_mtime_ns]
    name = hashlib.sha256(json.dumps(key).encode()).hexdigest()[:24]
    index = cache / (name + ".json")
    socket_path = cache / name
    # OpenSSH appends a temporary suffix when creating the socket. Long home
    # directories must still work without falling back to a shared /tmp path.
    shared = shared and len(os.fsencode(socket_path)) <= 86 and "%" not in str(socket_path)
    if shared and index.is_file() and socket_path.is_socket():
        entry = json.loads(private_file(index))
        if (0 <= time.time() - entry["verified"] < 45 and socket_path.stat().st_uid == os.getuid()
                and not socket_path.is_symlink()):
            check = subprocess.run(["ssh", "-F", "/dev/null", "-S", str(socket_path), "-O", "check", cfg.instance],
                                   timeout=3, stdin=subprocess.DEVNULL, capture_output=True)
            if check.returncode == 0:
                return entry["vm"], entry["user"], socket_path
        # Never extend an expired identity by reconnecting to an old master.
        shared = False
    vm, user = _identity(scope, cfg)
    if shared:
        write_record(index, dict(vm=vm, user=user, verified=time.time()))
    return vm, user, socket_path if shared else None


def ssh(cfg, *, share=True):
    """Use OS Login and a pinned public key. Never upload a key or modify gcloud defaults."""
    from cpctrl import workstation
    account = workstation.account(project=cfg.project)
    scope = ["--project", cfg.project, "--account", account, "--quiet"]
    keyfile = Path.home() / ".ssh/google_compute_engine"
    vm, user, control = _session(cfg, account, scope, keyfile, share)
    if not re.fullmatch("[1-9][0-9]+", vm) or not re.fullmatch("[a-zA-Z0-9_][a-zA-Z0-9_-]*", user):
        raise ValueError("Invalid management VM or OS Login user.")
    alias = "compute." + vm
    host = public_key(cfg, vm)
    line = f"{alias} ssh-ed25519 {host}\n"
    known = home() / "ssh" / (hashlib.sha256(line.encode()).hexdigest() + ".hosts")
    if not known.exists():
        try:
            with os.fdopen(os.open(known, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
                f.write(line)
        except FileExistsError:
            pass
    if private_file(known) != line:
        raise ValueError("Local SSH pin has changed.")
    proxy = shlex.join(["gcloud", "compute", "start-iap-tunnel", cfg.instance, "22",
                        "--listen-on-stdin", *scope, "--zone", cfg.zone, "--verbosity=error"])
    mux = (["-o", "ControlMaster=auto", "-o", "ControlPersist=40s", "-S", str(control)]
           if control else ["-o", "ControlMaster=no", "-S", "none"])
    return ["ssh", "-T", "-F", "/dev/null", *mux, "-o", "BatchMode=yes", "-o", "ConnectTimeout=20",
            "-o", "StrictHostKeyChecking=yes", "-o", "ForwardAgent=no", "-o", "UpdateHostKeys=no",
            "-o", "HostKeyAlgorithms=ssh-ed25519", "-o", "IdentitiesOnly=yes", "-o", "HostKeyAlias=" + alias,
            "-o", "GlobalKnownHostsFile=/dev/null", "-o", "UserKnownHostsFile=" + str(known), "-i", str(keyfile),
            "-o", "ProxyCommand=" + proxy, user + "@" + cfg.instance]


@contextmanager
def tunnel(profile):
    command = ssh(profile, share=False)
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
