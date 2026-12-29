#!/usr/bin/python3
"""Prepare a native Runner on a private GCE VM. Never install or replace a binary."""
import argparse
from contextlib import closing
import fcntl
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import platform
import random
import re
import socket
import sqlite3
import ssl
import stat
import subprocess
import tempfile
import time
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener
import uuid


ROOT = Path("/opt/boxlite")
ROOT_UID = 0
DATA = Path("/var/lib/boxlite")
DEVICE = Path("/dev/disk/by-id/google-data")
BOOT_BINDING = Path("/var/lib/boxlite-native.binding")
RUN = Path("/run/boxlite")
TLS = Path("/etc/boxlite/tls")
CGROUP = Path("/sys/fs/cgroup/boxlite")
HOST_TOOLS = Path("/usr/sbin")
AUDIENCE = "https://api.{environment}.internal/runner"
ISSUER_HOST = "autoscaler.ultra.internal"
ISSUER_PORT = 8443
ISSUER = f"https://{ISSUER_HOST}:{ISSUER_PORT}"
ISSUE_PATH = "/internal/runner/certificate/issue"
TRUST_FILES = ("trust.json", "trust.sig", "trust.pub", "rpc-ca.crt", "https-ca.crt")
UNIT = "/etc/systemd/system/runner-next.service"
FILES = {UNIT, "/opt/boxlite/bin/native_boot.py", "/opt/boxlite/bin/install-runner-next",
         "/opt/boxlite/runtime/guest-mke2fs", "/opt/boxlite/runtime/guest-resize2fs"}
ARTIFACTS = {"shim": "/opt/boxlite/runtime/boxlite-shim", "guest": "/opt/boxlite/runtime/boxlite-guest",
             "kernel": "/opt/boxlite/kernel/vmlinux"}


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def fields(data, names):
    require(isinstance(data, dict) and data.keys() == set(names), "invalid native configuration fields")


def validate_profile(profile):
    optional = set()
    if isinstance(profile, dict) and "trust_pub_sha256" in profile:
        optional.add("trust_pub_sha256")
        pin = profile["trust_pub_sha256"]
        require(isinstance(pin, str) and re.fullmatch("[0-9a-f]{64}", pin), "invalid trust signing key pin")
    fields(profile, {"audience", "api_port", "listen_port", "capabilities", "queue",
                     "reserved_cpu_milli", "reserved_mem_mib", "results", "events"} | optional)
    require(profile["audience"] == AUDIENCE, "invalid identity audience template")
    for name in ("api_port", "listen_port", "queue", "reserved_cpu_milli", "reserved_mem_mib"):
        limit = 65535 if name.endswith("_port") else (1 << 31) - 1
        minimum = 0 if name.startswith("reserved_") else 1
        require(type(profile[name]) is int and minimum <= profile[name] <= limit, "invalid " + name)
    require(profile["api_port"] >= 1024 and profile["api_port"] not in (8080, 8443),
            "invalid private API dispatch port")
    caps = profile["capabilities"]
    require(isinstance(caps, list) and caps and all(
        isinstance(c, str) and re.fullmatch(r"[a-z][a-z0-9_.-]{0,62}", c) for c in caps)
        and len(set(caps)) == len(caps), "invalid native capabilities")
    for name in ("results", "events"):
        fields(profile[name], {"items", "bytes", "age_seconds"})
        require(all(type(v) is int and 0 < v < 1 << 53 for v in profile[name].values()),
                "invalid backlog budget")


def trusted(path, executable=False):
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid == ROOT_UID and not info.st_mode & 0o022
            and info.st_size > 0 and (not executable or info.st_mode & stat.S_IXUSR),
            "untrusted native file " + path.name)


def public_pem(text, kind="CERTIFICATE"):
    require(isinstance(text, str) and re.fullmatch(
        rf"-----BEGIN {kind}-----\r?\n[A-Za-z0-9+/=\r\n]+-----END {kind}-----\r?\n?", text),
        "expected one public PEM block")
    return text.rstrip() + "\n"


def trust_digests(directory, pin):
    """Same detached signature and public-only input checks on the builder and VM."""
    hashes = {}
    for filename in TRUST_FILES:
        path = directory / filename
        info = path.lstat()
        require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= 16384, "invalid trust file")
        hashes[filename] = hashlib.sha256(path.read_bytes()).hexdigest()
    require(hashes["trust.pub"] == pin, "untrusted signing key")
    public_pem((directory / "trust.pub").read_text(), "PUBLIC KEY")
    try:
        subprocess.check_output(["openssl", "dgst", "-sha256", "-verify", directory / "trust.pub",
                                 "-signature", directory / "trust.sig", directory / "trust.json"],
                                stderr=subprocess.PIPE, timeout=5)
    except subprocess.CalledProcessError:
        raise ValueError("invalid trust signature") from None
    expected = dict(env="ultra", issuer=ISSUER, rpc_ca_sha256=hashes["rpc-ca.crt"],
                    https_ca_sha256=hashes["https-ca.crt"])
    require(json.loads((directory / "trust.json").read_bytes()) == expected, "wrong signed trust configuration")
    require(hashes["rpc-ca.crt"] != hashes["https-ca.crt"], "independent RPC and HTTPS roots required")
    for filename in ("rpc-ca.crt", "https-ca.crt"):
        ca = directory / filename
        public_pem(ca.read_text())
        check = subprocess.check_output(["openssl", "x509", "-in", ca, "-noout", "-ext", "basicConstraints"],
                                        timeout=5)
        require(b"CA:TRUE" in check, "expected a CA certificate")
    return hashes


def verify_runtime(pin=None):
    descriptor = ROOT / "native.json"
    trusted(descriptor)
    raw = descriptor.read_bytes()
    if pin is not None:
        require(hashlib.sha256(raw).hexdigest() == pin, "wrong native image configuration")
    config = json.loads(raw)
    fields(config, {"schema", "journal", "compatibility_sha256", "profile", "files", *ARTIFACTS})
    require(re.fullmatch("[0-9a-f]{64}", config["compatibility_sha256"]), "invalid host compatibility pin")
    require(type(config["schema"]) is int and config["schema"] == 1
            and type(config["journal"]) is int and config["journal"] == 3,
            "unsupported native runtime or journal")
    validate_profile(config["profile"])
    trust = {"/opt/boxlite/trust/" + name for name in TRUST_FILES} if "trust_pub_sha256" in config["profile"] else set()
    fields(config["files"], FILES | trust)
    hashes = {path: config[name] for name, path in ARTIFACTS.items()}
    for name, checksum in (hashes | config["files"]).items():
        path = Path(name)
        trusted(path, name not in (UNIT, ARTIFACTS["kernel"]) and name not in trust)
        digest = hashlib.sha256()
        with path.open("rb") as src:
            for chunk in iter(lambda: src.read(1024 * 1024), b""):
                digest.update(chunk)
        require(digest.hexdigest() == checksum, "native runtime checksum mismatch " + path.name)
    return config["profile"]


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def metadata(path):
    # Neither proxies nor HTTP redirects may receive metadata request headers.
    url = "http://metadata.google.internal/computeMetadata/v1/" + path
    request = Request(url, headers={"Metadata-Flavor": "Google"})
    with build_opener(ProxyHandler({}), NoRedirect()).open(request, timeout=5) as response:
        require(response.status == 200 and response.headers.get("Metadata-Flavor") == "Google",
                "untrusted GCE metadata")
        raw = response.read(16385)
        require(0 < len(raw) <= 16384, "invalid GCE metadata length")
        return raw.decode("ascii")


def private_ip(address):
    ip = ipaddress.IPv4Address(address)
    require(any(ip in ipaddress.IPv4Network(cidr) for cidr in
                ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")), "expected a private VM address")
    return str(ip)


def reachable(host, port):
    records = socket.getaddrinfo(host, port, socket.AF_INET, socket.SOCK_STREAM)
    addresses = {private_ip(entry[4][0]) for entry in records}
    require(len(addresses) == 1, "expected a single stable private endpoint")
    address = addresses.pop()
    with socket.create_connection((address, port), timeout=5):
        return f"{address}:{port}"


def runner_id(environment, project, zone, instance):
    # Same length-prefixed UUIDv8 as api/src/backend/registration.rs.
    digest = hashlib.sha256()
    for part in (environment, project, zone, instance):
        raw = part.encode("ascii")
        digest.update(len(raw).to_bytes(8, "big") + raw)
    value = bytearray(digest.digest()[:16])
    value[6] = value[6] & 0x0f | 0x80
    value[8] = value[8] & 0x3f | 0x80
    return str(uuid.UUID(bytes=bytes(value)))


def instance_identity(read):
    env = read("instance/attributes/boxlite-environment")
    project = read("project/project-id")
    zone = read("instance/zone").split("/")[-1]
    instance = read("instance/id")
    require(env in ("ultra", "dev", "stage", "prod") and re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", project)
            and re.fullmatch(r"[a-z0-9-]+[0-9]-[a-z]", zone) and re.fullmatch(r"[1-9][0-9]{0,19}", instance)
            and int(instance) < 1 << 64, "invalid GCE instance identity")
    scope = "ultra" if env == "ultra" else "cp-" + env
    name = read("instance/name")
    prefix = "ultra-next-" if env == "ultra" else "next-"
    require(re.fullmatch(prefix + r"[a-z0-9-]+-[0-9]{4}", name) and
            read("instance/service-accounts/default/email") == f"{scope}-runner@{project}.iam.gserviceaccount.com",
            "wrong pool or service identity")
    return env, project, zone, instance, name


def machine(read, profile):
    env, project, zone, instance, name = instance_identity(read)
    ip = private_ip(read("instance/network-interfaces/0/ip"))
    digest = read("instance/attributes/boxlite-image-digest")
    require(re.fullmatch(r"sha256:[0-9a-f]{64}", digest), "invalid image digest")

    def endpoint(key, scheme, host):
        value = read("instance/attributes/boxlite-" + key)
        prefix = f"{scheme}://{host}.{env}.internal:"
        port = value.removeprefix(prefix)
        require(value.startswith(prefix) and re.fullmatch("[1-9][0-9]{0,4}", port)
                and int(port) <= 65535, "invalid private " + key + " endpoint")
        return value, int(port)

    api, http_port = endpoint("api", "https", "api")
    envoy, redis_port = endpoint("envoy", "redis", "envoy")
    otlp, _ = endpoint("otlp", "http", "otel")
    require(http_port != profile["api_port"], "dispatch needs a distinct API port")
    dispatch = reachable(f"api.{env}.internal", profile["api_port"])
    reachable(f"envoy.{env}.internal", redis_port)
    host = dict(domain=name, api_url=api, proxy_url="", supports_privileged=False,
                nested_virtualization_enabled=True, data_disk_provider="gce", data_disk_project=project,
                data_disk_zone=zone, data_disk_name="data", data_disk_type="hyperdisk-balanced",
                reserved_cpu_milli=profile["reserved_cpu_milli"], reserved_mem_mib=profile["reserved_mem_mib"])
    config = dict(environment=env, runner_id=runner_id(env, project, zone, instance), image_digest=digest,
                  data_dir=str(DATA), cgroup_parent=str(CGROUP), host=host, api=dispatch,
                  listen=f"{ip}:{profile['listen_port']}")
    config.update({k: profile[k] for k in ("capabilities", "results", "events", "queue")})
    return config, dict(BOXLITE_RUNTIME_DIR=f"{ROOT / 'runtime'}:{HOST_TOOLS}", VMM_KERNEL=ARTIFACTS["kernel"],
                        RUNNER_REDIS_URL=envoy, CP_OTLP_URL=otlp)


def rpc_directory():
    info = TLS.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == ROOT_UID and not info.st_mode & 0o022,
            "untrusted RPC directory")


def rpc_key():
    rpc_directory()
    key = TLS / "rpc.key"
    trusted(key)
    require(not key.stat().st_mode & 0o077, "private RPC key required")
    return key


def install_new(path, payload):
    """Publish a fully synced file without replacing a concurrent winner."""
    with tempfile.TemporaryDirectory(dir=path.parent) as stage:
        tmp = Path(stage) / path.name
        synced_create(tmp, payload)
        os.link(tmp, path)
        sync_directory(path.parent)


def request_rpc_cert(read=metadata):
    """Only the public CSR leaves the VM. Retries must keep the same private key."""
    env, project, zone, instance, _ = instance_identity(read)
    require(env == "ultra", "certificate request restricted to ultra")
    name = f"{runner_id(env, project, zone, instance)}.runner.{env}.internal"
    TLS.mkdir(mode=0o700, parents=True, exist_ok=True)
    rpc_directory()
    key = TLS / "rpc.key"
    if not os.path.lexists(key):
        require(not os.path.lexists(TLS / "rpc.crt"), "existing certificate has no key")
        # Generate in memory and create exclusively. Never overwrite a provisioned key.
        raw = subprocess.check_output(["openssl", "genpkey", "-algorithm", "EC",
                                       "-pkeyopt", "ec_paramgen_curve:prime256v1"], timeout=10)
        install_new(key, raw)
    return subprocess.check_output(["openssl", "req", "-new", "-key", rpc_key(), "-passin", "pass:",
                                    "-subj", f"/CN={name}", "-addext", f"subjectAltName=DNS:{name}"],
                                   text=True, timeout=10)


def verify_rpc_cert(identity, env, cert=None, ca=None):
    # A failed Rust TLS load after bind_disk leaves an incomplete first-boot journal.
    # Require the same single DNS SAN and both roles before touching the data volume.
    key = rpc_key()
    cert, ca = cert or TLS / "rpc.crt", ca or TLS / "rpc-ca.crt"
    trusted(cert)
    trusted(ca)
    ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER).load_cert_chain(cert, key, password=b"")
    san = subprocess.check_output(["openssl", "x509", "-in", cert, "-noout", "-ext", "subjectAltName"],
                                  text=True, timeout=10)
    require(san.partition("\n")[2].strip() == f"DNS:{identity}.runner.{env}.internal",
            "wrong Runner RPC identity")
    for purpose in ("sslclient", "sslserver"):
        subprocess.check_output(["openssl", "verify", "-trusted", ca, "-untrusted", cert,
                                 "-purpose", purpose, cert], timeout=10)


def issue_request(identity, read):
    # ECDSA requests may change on every signature. Persist the original bytes
    # before network I/O so a lost response cannot trigger another issuance.
    path = TLS / "rpc-issue.json"
    if not os.path.lexists(path):
        request = dict(request_id=str(uuid.uuid4()), csr=request_rpc_cert(read), runner_id=identity)
        install_new(path, json.dumps(request).encode("ascii"))
    trusted(path)
    request = json.loads(path.read_bytes())
    fields(request, {"request_id", "csr", "runner_id"})
    key = rpc_key()
    rid = request["request_id"]
    require(request["runner_id"] == identity and str(uuid.UUID(rid, version=4)) == rid,
            "foreign certificate request")
    csr = request["csr"].encode("ascii")
    pub = subprocess.check_output(["openssl", "req", "-noout", "-pubkey"], input=csr)
    require(pub == subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-passin", "pass:"]),
            "certificate request key mismatch")
    der = subprocess.check_output(["openssl", "req", "-outform", "DER"], input=csr)
    audience = f"{ISSUER}{ISSUE_PATH}/{rid}/{hashlib.sha256(der).hexdigest()}"
    return dict(request_id=rid, csr=request["csr"], operation="issue"), audience


def issuer_address():
    records = socket.getaddrinfo(ISSUER_HOST, ISSUER_PORT, socket.AF_INET, socket.SOCK_STREAM)
    addresses = {private_ip(row[4][0]) for row in records}
    require(len(addresses) == 1, "expected a single private issuer endpoint")
    return addresses.pop(), ISSUER_PORT


def submit_issue(context, payload):
    # Resolve once, validate the route and verify the configured DNS SAN.
    # No proxy environment, fallback CA bundle or HTTP redirects.
    with closing(http.client.HTTPSConnection(ISSUER_HOST, ISSUER_PORT, timeout=12, context=context)) as conn:
        with socket.create_connection(issuer_address(), timeout=12) as sock:
            conn.sock = context.wrap_socket(sock, server_hostname=ISSUER_HOST)
            require(conn.sock.getpeercert().get("subjectAltName") == (("DNS", ISSUER_HOST),),
                    "unexpected issuer HTTPS identity")
            conn.request("POST", ISSUE_PATH, json.dumps(payload).encode("ascii"),
                         {"Content-Type": "application/json"})
            with conn.getresponse() as response:
                if response.status in (429, 503):
                    raise ConnectionError("issuer busy")
                require(response.status == 200, f"certificate request rejected ({response.status})")
                data = response.read(32769)
    require(0 < len(data) <= 32768, "invalid certificate response size")
    return json.loads(data)


def fetch_certificate(request, audience, read, ca):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.hostname_checks_common_name = False
    context.load_verify_locations(cafile=ca)
    path = "instance/service-accounts/default/identity?" + urlencode(dict(audience=audience, format="full"))
    for attempt in range(3):
        try:
            token = read(path)
            require(re.fullmatch(r"[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+", token),
                    "invalid issuer identity proof")
            return submit_issue(context, dict(request, identity_token=token))
        except ssl.SSLError:
            raise ValueError("issuer TLS verification failed") from None
        except (OSError, http.client.HTTPException):
            if attempt == 2:
                raise ConnectionError("certificate issuer unavailable") from None
            time.sleep(random.uniform(0.5, 1.0) * (2 ** attempt))


def verify_issue(result, identity, env, root):
    fields(result, {"certificate", "certificate_chain", "issuer_id", "serial_number", "expires_at"})
    leaf = public_pem(result["certificate"])
    issuer = public_pem(result["certificate_chain"])
    require(result["issuer_id"] == hashlib.sha256(ssl.PEM_cert_to_DER_cert(issuer)).hexdigest(),
            "wrong certificate issuer")
    details = subprocess.check_output(["openssl", "x509", "-noout", "-serial", "-enddate",
                                       "-ext", "extendedKeyUsage"], input=leaf, text=True)
    serial, expiry, *usage = details.splitlines()
    require(result["serial_number"] == format(int(serial.removeprefix("serial="), 16), "x")
            and type(result["expires_at"]) is int
            and result["expires_at"] == ssl.cert_time_to_seconds(expiry.removeprefix("notAfter=")),
            "wrong certificate serial or expiry")
    for purpose in ("TLS Web Client Authentication", "TLS Web Server Authentication"):
        require(purpose in " ".join(usage), "missing RPC certificate purpose")
    chain = (leaf + issuer).encode("ascii")
    with tempfile.TemporaryDirectory(dir=TLS) as stage:
        candidate = Path(stage) / "rpc.crt"
        intermediate = Path(stage) / "issuer.crt"
        synced_create(intermediate, issuer.encode("ascii"))
        # Chain verification may bypass an unused intermediate when a leaf
        # was signed directly by the root. Require the reported issuer too.
        subprocess.check_output(["openssl", "verify", "-trusted", intermediate, "-partial_chain"],
                                input=leaf, text=True, timeout=5)
        synced_create(candidate, chain)
        verify_rpc_cert(identity, env, candidate, root)
    return chain


def ensure_rpc_cert(identity, env, profile, read=metadata):
    if "trust_pub_sha256" not in profile:
        return verify_rpc_cert(identity, env)
    require(env == "ultra", "automatic certificates restricted to ultra")
    trust = ROOT / "trust"
    trust_digests(trust, profile["trust_pub_sha256"])
    root = trust / "rpc-ca.crt"
    TLS.mkdir(mode=0o700, parents=True, exist_ok=True)
    rpc_directory()
    ca, cert = TLS / "rpc-ca.crt", TLS / "rpc.crt"
    if os.path.lexists(ca):
        trusted(ca)
        require(ca.read_bytes() == root.read_bytes(), "unexpected RPC trust root")
    if not os.path.lexists(cert):
        require(not os.path.lexists(BOOT_BINDING), "missing certificate on bound Runner")
        request, audience = issue_request(identity, read)
        result = fetch_certificate(request, audience, read, trust / "https-ca.crt")
        chain = verify_issue(result, identity, env, root)
        if not os.path.lexists(ca):
            install_new(ca, root.read_bytes())
        install_new(cert, chain)
    verify_rpc_cert(identity, env)


def check_disk_tools():
    # The guest helpers have different names. The host disk builder uses
    # RuntimeBinaryFinder, which does not search the shell's PATH.
    for name in ("mke2fs", "debugfs"):
        require(not os.path.lexists(ROOT / "runtime" / name), "shadowed host disk tool")
        trusted(HOST_TOOLS / name, executable=True)


def prepare_cgroup():
    # systemd accounting can leave controllers disabled for a sibling of
    # system.slice. Enable only the missing ones on this dedicated host.
    required = {"cpu", "memory", "pids"}
    reason = "writable BoxLite cgroup v2 required"
    parent = CGROUP.parent
    try:
        available = (parent / "cgroup.controllers").read_text().split()
        require(required.issubset(available), reason)
        control = parent / "cgroup.subtree_control"
        missing = required.difference(control.read_text().split())
        if missing:
            control.write_text(" ".join("+" + name for name in sorted(missing)))
        CGROUP.mkdir(exist_ok=True)
        require(not CGROUP.is_symlink() and os.access(CGROUP, os.W_OK) and
                required.issubset((CGROUP / "cgroup.controllers").read_text().split()), reason)
    except OSError as error:
        raise ValueError(reason) from error


def check_host():
    require(platform.system() == "Linux" and platform.machine() == "x86_64", "Linux x86_64 required")
    with open("/dev/kvm", "r+b", buffering=0) as kvm:
        require(fcntl.ioctl(kvm, 0xAE00) == 12, "KVM API unavailable")
    prepare_cgroup()
    for path in (CGROUP / "cpu.stat", CGROUP / "memory.current",
                 Path("/proc/pressure/cpu"), Path("/proc/pressure/memory")):
        require(path.read_text().strip(), "missing Runner sampling counters")
    trusted(ROOT / "bin/runner-next", executable=True)
    check_disk_tools()


def mount_data():
    require(DEVICE.is_block_device() and DATA.is_dir() and not DATA.is_symlink(), "missing data volume")
    if not DATA.is_mount():
        require(not any(DATA.iterdir()), "unexpected files under Runner mount")
        subprocess.run(["mount", "-t", "ext4", str(DEVICE), str(DATA)], check=True)
    source, fs = subprocess.check_output(
        ["findmnt", "-no", "SOURCE,FSTYPE", "--mountpoint", str(DATA)], text=True).split()
    require(fs == "ext4" and os.path.samefile(source, DEVICE), "wrong Runner volume")


def synced_create(path, payload):
    with path.open("xb") as file:
        os.fchmod(file.fileno(), 0o600)
        file.write(payload)
        file.flush()
        os.fsync(file.fileno())
    sync_directory(path.parent)


def sync_directory(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def inspect_disk(identity):
    # Every clone of the preformatted disk has the same filesystem UUID.
    # Keep one random binding on each volume to detect replacing either one.
    binding = DATA / ".native-binding"
    marker, db = DATA / "runner.disk", DATA / "runner.sqlite"
    if not os.path.lexists(BOOT_BINDING):
        for entry in DATA.iterdir():
            require(entry.name == "lost+found" and not entry.is_symlink() and entry.is_dir()
                    and not any(entry.iterdir()), "unexpected nonempty data volume")
        return None
    for path in (BOOT_BINDING, binding, marker, db):
        require(path.is_file() and not path.is_symlink(), "incomplete Runner identity or journal")
    saved = BOOT_BINDING.read_bytes()
    disk_id = marker.read_text()
    require(saved == binding.read_bytes() == f"{identity} {disk_id}".encode("ascii")
            and str(uuid.UUID(disk_id)) == disk_id, "wrong Runner volume binding")
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        actual = conn.execute("SELECT runner_id, schema_version FROM host_meta WHERE id=1").fetchone()
        require(actual == (identity, 3), "wrong Runner journal owner or schema")
    return disk_id


def bind_disk(identity):
    disk_id = str(uuid.uuid4())
    payload = f"{identity} {disk_id}".encode("ascii")
    synced_create(BOOT_BINDING, payload)
    synced_create(DATA / ".native-binding", payload)
    return disk_id


def capacity():
    # A successful write is stronger than access(W_OK) for the root service.
    with tempfile.TemporaryFile(dir=DATA) as tmp:
        tmp.write(b"probe")
        tmp.flush()
        os.fsync(tmp.fileno())
    disk = os.statvfs(DATA)
    cpu = sum(1 for line in Path("/proc/stat").read_text().splitlines() if re.match(r"cpu[0-9]+ ", line))
    total = re.search(r"^MemTotal:\s+([0-9]+) kB$", Path("/proc/meminfo").read_text(), re.MULTILINE)
    require(total and cpu and disk.f_blocks > 0, "missing native capacity")
    return dict(cpu_milli=cpu * 1000, mem_mib=int(total[1]) // 1024, disk_bytes=disk.f_blocks * disk.f_frsize)


def configure(read=metadata):
    profile = verify_runtime(read("instance/attributes/boxlite-native-sha256"))
    check_host()
    config, env = machine(read, profile)
    ensure_rpc_cert(config["runner_id"], config["environment"], profile, read)
    mount_data()
    disk_id = inspect_disk(config["runner_id"])
    subprocess.run(["resize2fs", str(DEVICE)], check=True)
    config.update(capacity())
    require(config["cpu_milli"] > profile["reserved_cpu_milli"]
            and config["mem_mib"] > profile["reserved_mem_mib"], "insufficient native capacity")

    # Only the API can verify the signed proof and authorize registration.
    query = urlencode(dict(audience=profile["audience"].format(environment=config["environment"]), format="full"))
    proof = read("instance/service-accounts/default/identity?" + query)
    require(re.fullmatch(r"[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+", proof), "invalid identity proof")
    config["identity_proof"] = list(proof.encode("ascii"))
    RUN.mkdir(mode=0o700, exist_ok=True)
    require(not RUN.is_symlink() and RUN.stat().st_uid == ROOT_UID and RUN.stat().st_mode & 0o077 == 0,
            "insecure runtime directory")
    config["disk_identity"] = disk_id or bind_disk(config["runner_id"])
    for name, body in (("runner.json", json.dumps(config)), ("runner.env", "".join(f"{k}={v}\n" for k, v in env.items()))):
        with tempfile.TemporaryDirectory(dir=RUN) as work:
            tmp = Path(work) / name
            synced_create(tmp, body.encode("ascii"))
            os.replace(tmp, RUN / name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify-runtime", action="store_true")
    mode.add_argument("--request-rpc-cert", action="store_true")
    args = parser.parse_args()
    if args.verify_runtime:
        verify_runtime()
    elif args.request_rpc_cert:
        print(request_rpc_cert(), end="")
    else:
        configure()
