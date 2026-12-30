"""Personal SDK bootstrap. Keep business keys off the management VM and stdout."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import stat
import sys

from cpctrl import workstation
from release import candidate, state


def add_parser(commands):
    sdk = commands.add_parser("sdk", allow_abbrev=False, help="personal ultra SDK access")
    actions = sdk.add_subparsers(dest="verb", required=True)
    key = actions.add_parser("key", allow_abbrev=False, help="manage a local key file only")
    actions_key = key.add_subparsers(dest="action", required=True)
    for name in ("create", "digest", "forget"):
        item = actions_key.add_parser(name, allow_abbrev=False)
        item.add_argument("--name", default="default")
        if name == "forget":
            item.add_argument("--sha256", required=True, help="current digest, after server revocation")
    check = actions.add_parser("check", allow_abbrev=False, help="verify TLS and GET /v1/config")
    check.add_argument("--name", help="use with --box for an authenticated read")
    check.add_argument("--box", help="an existing, authorized Box ID")
    actions.add_parser("tunnel", allow_abbrev=False, help="keep a verified local tunnel open until Ctrl+C")


def _path(name):
    candidate.match("[a-z][a-z0-9-]{0,31}", name)
    home = workstation.private(Path.home().resolve() / ".boxlite-cpctrl")
    directory = workstation.private(home / "sdk-keys")
    if any((folder / ".git").exists() for folder in (directory, *directory.parents)):
        raise ValueError("SDK key storage must be outside Git")
    return directory / (name + ".key")


def _read(path):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o600):
            raise ValueError("expected one private SDK key file with mode 0600")
        raw = stream.read(66)
    if not re.fullmatch(rb"[a-f0-9]{64}\n", raw):
        raise ValueError("invalid SDK key file")
    return raw[:-1]


def _key(args):
    path = _path(args.name)
    if args.action == "create":
        raw = secrets.token_hex(32).encode()
        try:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        except FileExistsError:
            raise ValueError("key exists, use sdk key digest or a new name") from None
        with os.fdopen(fd, "wb") as out:
            out.write(raw + b"\n")
            out.flush()
            os.fsync(out.fileno())
        state.sync(path.parent)
    digest = hashlib.sha256(_read(path)).hexdigest()
    if args.action == "forget":
        if digest != args.sha256:
            raise ValueError("local SDK key digest mismatch")
        path.unlink()
        state.sync(path.parent)
    return dict(status="VERIFIED", sha256=digest, local_only=True,
                local_file=f"~/.boxlite-cpctrl/sdk-keys/{path.name}",
                action=args.action, server_registration_changed=False)


def _context(profile):
    # Trust only the pinned certificate. Never add the rest of a PEM bundle
    # or the machine's default trust store to this private endpoint.
    try:
        pem = profile.ca_path.read_text(encoding="ascii")
        if pem.count("-----BEGIN CERTIFICATE-----") != 1:
            raise ValueError()
        der = ssl.PEM_cert_to_DER_cert(pem)
    except (OSError, ValueError):
        raise ValueError("expected one public API CA certificate") from None
    if hashlib.sha256(der).hexdigest() != profile.ca_sha256:
        raise ValueError("API CA fingerprint mismatch")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cadata=der)
    return context


def _get(profile, context, path, key=None):
    # Connect only to the loopback tunnel. Verify the internal DNS name via
    # TLS SNI without changing system DNS, honoring proxies or following redirects.
    with socket.create_connection(("127.0.0.1", profile.port), timeout=10) as conn:
        with context.wrap_socket(conn, server_hostname=profile.api_host) as tls:
            request = f"GET {path} HTTP/1.1\r\nHost: {profile.api_host}:8443\r\nConnection: close\r\n".encode()
            if key:
                request += b"Authorization: Bearer " + key + b"\r\n"
            tls.sendall(request + b"\r\n")
            with http.client.HTTPResponse(tls) as response:
                response.begin()
                if response.status != 200:
                    raise ValueError(f"SDK API probe returned HTTP {response.status}")
                payload = response.read(1024 * 1024 + 1)
                if len(payload) > 1024 * 1024 or response.length:
                    raise ValueError("unexpected SDK API response size")
                try:
                    data = json.loads(payload, object_pairs_hook=candidate.distinct)
                except ValueError:
                    raise ValueError("invalid SDK API response") from None
    if not isinstance(data, dict):
        raise ValueError("expected an SDK API object")
    return data


def run(args, profile):
    if args.verb == "key":
        return _key(args)
    from release.operator_profile import tunnel
    key = None
    if args.verb == "check":
        if (args.name is None) != (args.box is None):
            raise ValueError("use --name and --box together")
        if args.box is not None:
            candidate.match("[a-zA-Z0-9]{12}", args.box)
            key = _read(_path(args.name))
    context = _context(profile)
    with tunnel(profile) as child:
        try:
            config = _get(profile, context, "/v1/config")
            if not isinstance(config.get("capabilities"), dict):
                raise ValueError("missing API capabilities")
            if key:
                box = _get(profile, context, "/v1/boxes/" + args.box, key)
                if box.get("box_id") != args.box:
                    raise ValueError("unexpected Box identity")
        except (OSError, http.client.HTTPException):
            raise ValueError("SDK connection failed, check tunnel and TLS identity") from None
        if args.verb == "tunnel":
            print(f"Verified SDK tunnel on local port {profile.port}. Press Ctrl+C to close.",
                  file=sys.stderr, flush=True)
            try:
                child.wait()
                raise ValueError("SDK tunnel disconnected")
            except KeyboardInterrupt:
                pass
    return dict(status="VERIFIED", tls=True, authenticated=bool(key), tunnel_closed=True)
