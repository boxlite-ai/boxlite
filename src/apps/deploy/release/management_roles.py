"""Root-only access handler loaded from the pinned bundle, without site imports.

The launcher already holds pack.lock exclusively. Each managed sudoers file
represents one grant. Installing the reader rule first and removing it last
makes an interrupted change detectable and resumable without guessing at
the origin of an existing UID.
"""
import grp
import ipaddress
import json
import os
from pathlib import Path
import pwd
import re
import socket
import ssl
import stat
import subprocess
import sys
import tempfile
import time

RULES = Path("/etc/sudoers.d")
CONFIG = Path("/etc/boxlite-ck.json")
AUDIT = Path("/var/lib/boxlite-management/access-audit.jsonl")
PREFIX = "boxlite-ultra-"
READER = "telemetry-reader"
ROLES = (READER, "publisher")
NAME = "[a-z_][a-z0-9_-]{0,63}"
CA_NAME = "clickhouse.ultra.svc.cluster.local"


def require(condition, message="invalid access request"):
    if not condition:
        raise ValueError(message)


def uid_ok(uid):
    return type(uid) is int and 0 < uid < 2**32-1


def owner():
    return grp.getgrnam("cpctrl").gr_gid


def owned(info, gid):
    return info.st_uid == 0 and info.st_gid == gid


def identity(user, uid, caller):
    require(uid_ok(uid) and uid != caller and re.fullmatch(NAME, user) and user != "cpctrl")
    require(pwd.getpwnam(user).pw_uid == uid and pwd.getpwuid(uid).pw_name == user,
            "OS Login name and UID do not match")
    for line in Path("/etc/passwd").read_text().splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        entry = line.split(":")
        require(len(entry) == 7 and entry[0] != user and int(entry[2]) != uid,
                "local accounts are not eligible")


def rule(user, uid, role):
    require(uid_ok(uid) and re.fullmatch(NAME, user) and role in ROLES)
    # sudo 1.9.10+ ERE argument validation, never a wildcard executable or a root grant.
    commands = (["--output json ck serve"] if role == READER else [
        "^--output json operator-view( [ a-z0-9.-]+)?$",
        "^--output json plan (api|runner|autoscaler|envoy|otel-collector|hyperdx|migrate) (deploy|rollback)"
        " --request-id [a-f0-9-]+ --release-id [a-f0-9-]+ --tag [a-z0-9.-]+ --sha256 [a-f0-9]+ --options [^;&|`<>()]+$",
        "^--output json (apply|resume) [a-f0-9-]+ --digest [a-f0-9]+ --reason [^;&|`<>()]+$",
    ])
    header = f"# cpctrl {user} {uid} {role}\n"
    return (header + "".join(f"#{uid} ALL=(cpctrl) NOPASSWD: /usr/local/bin/cpctrl {cmd}\n"
                             for cmd in commands)).encode()


def read(path, mode, gid):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        info = os.fstat(stream.fileno())
        require(owned(info, gid) and stat.S_ISREG(info.st_mode)
                and stat.S_IMODE(info.st_mode) == mode and info.st_nlink == 1 and info.st_size <= 16384,
                "unsafe management file")
        return stream.read()


def sync(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def save(path, data, gid, mode, check=None):
    require(len(data) <= 16384, "access file too large")
    with tempfile.TemporaryDirectory(prefix=".cpctrl-", dir=path.parent) as tmp:
        staged = Path(tmp) / "staged"
        with staged.open("xb") as stream:
            stream.write(data)
            stream.flush()
            os.fchown(stream.fileno(), 0, gid)
            os.fchmod(stream.fileno(), mode)
            os.fsync(stream.fileno())
        if check:
            check(staged)
        staged.replace(path)
        sync(path.parent)
        require(read(path, mode, gid) == data, "management file verification failed")


def audit(fields, outcome):
    fd = os.open(AUDIT, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_APPEND | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        require(owned(info, 0) and stat.S_ISREG(info.st_mode) and not info.st_mode & 0o077
                and info.st_nlink == 1, "unsafe access audit")
        record = json.dumps(dict(fields, outcome=outcome, time_ns=time.time_ns())) + "\n"
        require(os.write(fd, record.encode()) == len(record), "incomplete access audit")
        os.fsync(fd)
    finally:
        os.close(fd)


def begin(event):
    audit(event, "STARTED")
    event["started"] = True


def settings(instance):
    doc = json.loads(read(CONFIG, 0o640, owner()))
    require(set(doc) - {"auto"} == {"instance", "ip", "ca", "password", "uids"}
            and type(doc.get("auto", False)) is bool and re.fullmatch("[a-f0-9]{64}", doc["password"])
            and doc["instance"] == instance and isinstance(doc["uids"], list)
            and all(uid_ok(u) for u in doc["uids"]) and len(set(doc["uids"])) == len(doc["uids"]),
            "check the existing CK instance and UID list")
    return doc


def inventory(instance):
    entries = []
    readers = set(settings(instance)["uids"]) if CONFIG.exists() else set()
    for path in sorted(RULES.glob(PREFIX + "*")):
        raw = read(path, 0o440, 0)
        mark, name, uid, role = raw.decode().splitlines()[0].rsplit(" ", 3)
        uid = int(uid)
        require(mark == "# cpctrl" and path.name == f"{PREFIX}{uid}-{role}"
                and raw == rule(name, uid, role), "unexpected access file, review it manually")
        entries.append(dict(user=name, uid=uid, role=role, state=(
            "INCOMPLETE" if role == READER and uid not in readers else "MANAGED")))
        if role == READER:
            readers.discard(uid)
    entries.extend(dict(uid=uid, role=READER, state="EXTERNAL") for uid in sorted(readers))
    return dict(grants=entries, scope="Only cpctrl grants and CK UIDs. Other sudo and IAM policies are external.")


def visudo(path):
    subprocess.run(["/usr/sbin/visudo", "-c", "-f", str(path)], check=True, capture_output=True, timeout=5)


def change(req, instance, caller, event):
    user, uid, role = req["user"], req["uid"], req["role"]
    identity(user, uid, caller)
    require(role in ROLES)
    event.update(uid=uid, role=role)
    expected = rule(user, uid, role)
    path = RULES / f"{PREFIX}{uid}-{role}"
    require(not path.is_symlink(), "unmanaged access link")
    installed = path.exists()
    if installed:
        require(read(path, 0o440, 0) == expected, "unmanaged rule or UID changed")
    reader = role == READER
    doc = settings(instance) if reader else None
    has_uid = reader and uid in doc["uids"]
    require(not has_uid or installed, "unmanaged CK UID, inspect external grants first")
    grant = req["action"] == "grant"
    require(grant or installed, "no managed grant, inspect external sudo and IAM policies")
    changed = installed != grant or (reader and has_uid != grant)
    if not req["apply"] or not changed:
        return dict(uid=uid, role=role, change=changed)
    begin(event)
    if grant and not installed:
        save(path, expected, 0, 0o440, visudo)
    if reader and has_uid != grant:
        doc["uids"] = sorted(set(doc["uids"]) ^ {uid})
        save(CONFIG, json.dumps(doc).encode(), owner(), 0o640)
    if not grant:
        path.unlink()
        sync(RULES)
    require(path.exists() == grant and (not reader or (uid in settings(instance)["uids"]) == grant))
    return dict(uid=uid, role=role, change=True, scope="Managed local policy only. External grants unchanged.")


def refresh(req, instance, event, discover):
    ip = ipaddress.IPv4Address(req["ip"])
    require(any(ip in ipaddress.ip_network(n) for n in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")))
    require(type(req["auto"]) is bool)
    if req["auto"]:
        require(discover() == str(ip), "management cannot confirm the Ready Pod")
    doc = settings(instance)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.load_verify_locations(cadata=doc["ca"])
    with socket.create_connection((str(ip), 8443), timeout=5) as stream:
        with ctx.wrap_socket(stream, server_hostname=CA_NAME):
            pass
    changed = doc["ip"] != str(ip) or doc.get("auto", False) != req["auto"]
    event.update(auto=req["auto"])
    if changed and req["apply"]:
        begin(event)
        doc["ip"] = str(ip)
        if req["auto"]:
            doc["auto"] = True
        else:
            doc.pop("auto", None)
        save(CONFIG, json.dumps(doc).encode(), owner(), 0o640)
    return dict(change=changed, automatic=req["auto"])


def handle(req, manifest, instance, caller, discover=None):
    fields = {"list": set(), "grant": {"user", "role", "uid"}, "revoke": {"user", "role", "uid"},
              "refresh-ck": {"ip", "auto"}}
    action = req["action"]
    require(uid_ok(caller) and action in fields and req["manifest"] == manifest
            and type(req["apply"]) is bool and set(req) == {"manifest", "action", "apply"} | fields[action])
    event = dict(operator_uid=caller, manifest=manifest, action=action, apply=req["apply"])
    try:
        if action == "list":
            require(not req["apply"])
            result = inventory(instance)
        elif action == "refresh-ck":
            result = refresh(req, instance, event, discover)
        else:
            result = change(req, instance, caller, event)
    except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as exc:
        status = "UNKNOWN" if event.get("started") else "BLOCKED"
        audit(event, status)
        # Never return exception data from NSS, sudo, untrusted requests or the filesystem.
        return dict(action=action, apply=req["apply"], status=status,
                    reason=str(exc) if type(exc) is ValueError and str(exc).startswith(
                        ("OS Login ", "local accounts ", "unmanaged ", "no managed ", "check the existing "))
                        else "Check the login, ownership, current access list and management prerequisites")
    audit(event, "VERIFIED")
    return dict(action=action, apply=req["apply"], status="VERIFIED", **result)


def admin(manifest, instance, sudo_uid, discover):
    login = Path("/proc/self/loginuid").read_text().strip()
    require(os.geteuid() == 0 and login == sudo_uid and str(int(login)) == login and uid_ok(int(login)))
    require(RULES.resolve() == RULES and RULES.stat().st_uid == 0 and not RULES.stat().st_mode & 0o022)
    raw = sys.stdin.buffer.read(4097)
    require(len(raw) <= 4096)
    print(json.dumps(handle(json.loads(raw), manifest, instance, int(login), discover)))
