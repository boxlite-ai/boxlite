"""Shared auth helpers for REST E2E tests.

The suite can run against the same REST path with either API-key or OIDC
bearer tokens. Python SDK bindings still expose the generic bearer slot as
`ApiKeyCredential`; the API only sees `Authorization: Bearer <token>`.
"""
from __future__ import annotations

import base64
import json
import os
import shutil
import socket
import ssl
import subprocess
import tomllib
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

DEFAULT_PROFILE = os.environ.get("BOXLITE_E2E_PROFILE", "p1")


def credentials_path() -> Path:
    if os.environ.get("BOXLITE_HOME"):
        return Path(os.environ["BOXLITE_HOME"]) / "credentials.toml"
    return Path.home() / ".boxlite" / "credentials.toml"


def load_profile(name: str | None = None, *, required: bool = True) -> dict[str, Any]:
    profile_name = name or DEFAULT_PROFILE
    path = credentials_path()
    if not path.exists():
        if required:
            raise RuntimeError(
                f"{path} missing; run apps/e2e/fixture_setup.py first"
            )
        return {}
    data = tomllib.loads(path.read_text())
    profile = data.get("profiles", {}).get(profile_name)
    if not profile:
        if required:
            raise RuntimeError(f"profile {profile_name!r} not in {path}; run fixture_setup.py")
        return {}
    return profile


@dataclass(frozen=True)
class E2EAuthContext:
    auth: str
    profile_name: str
    url: str
    token: str = field(repr=False)
    path_prefix: str

    def auth_headers(self, *, content_type: bool = False) -> dict[str, str]:
        headers = {"Authorization": f"Bearer {self.token}"}
        if content_type:
            headers["Content-Type"] = "application/json"
        return headers

    def url_for(self, path: str) -> str:
        if path.startswith("http://") or path.startswith("https://"):
            return path
        return f"{self.url.rstrip('/')}/{path.lstrip('/')}"

    def v1(self, path: str) -> str:
        path = path.lstrip("/")
        if self.path_prefix:
            return f"/v1/{self.path_prefix}/{path}"
        return f"/v1/{path}"

    def api_key_sdk_env(self) -> dict[str, str]:
        if self.auth != "api-key":
            raise RuntimeError("cross-language SDK E2E only supports AUTH=api-key today")
        return {
            "BOXLITE_E2E_URL": self.url,
            "BOXLITE_E2E_API_KEY": self.token,
            "BOXLITE_E2E_PREFIX": self.path_prefix,
        }


@lru_cache(maxsize=1)
def auth_context() -> E2EAuthContext:
    profile_name = os.environ.get("BOXLITE_E2E_PROFILE", DEFAULT_PROFILE)
    profile = load_profile(profile_name, required=False)
    auth = os.environ.get("BOXLITE_E2E_AUTH", profile.get("auth_method", "api_key"))
    auth = auth.replace("_", "-").lower()
    if auth not in ("api-key", "oidc"):
        raise RuntimeError(f"BOXLITE_E2E_AUTH must be api-key or oidc, got {auth!r}")

    url = os.environ.get("BOXLITE_E2E_API_URL") or profile.get("url")
    if not url:
        raise RuntimeError(f"profile {profile_name!r} has no url")

    env_token = None
    if auth == "api-key":
        env_token = os.environ.get("BOXLITE_E2E_API_KEY")
        token = env_token or profile.get("api_key")
        missing = "BOXLITE_E2E_API_KEY or profile.api_key"
    else:
        env_token = os.environ.get("BOXLITE_E2E_OIDC_TOKEN")
        if not env_token:
            profile = refresh_stored_oidc_profile(profile_name, profile)
        token = env_token or profile.get("access_token")
        missing = "BOXLITE_E2E_OIDC_TOKEN or profile.access_token"
    if not token:
        raise RuntimeError(f"AUTH={auth} requires {missing}")

    explicit_prefix = os.environ.get("BOXLITE_E2E_PREFIX")
    if explicit_prefix is not None:
        path_prefix = explicit_prefix
    elif os.environ.get("BOXLITE_E2E_DISCOVER_PREFIX", "1") != "0":
        path_prefix = discover_path_prefix(url, token)
    else:
        path_prefix = profile.get("path_prefix") or ""

    return E2EAuthContext(
        auth=auth,
        profile_name=profile_name,
        url=url,
        token=token,
        path_prefix=path_prefix,
    )


def refresh_stored_oidc_profile(profile_name: str, profile: dict[str, Any]) -> dict[str, Any]:
    if not profile:
        return profile
    cli = os.environ.get("BOXLITE_E2E_CLI") or shutil.which("boxlite")
    if not cli:
        raise RuntimeError(
            "AUTH=oidc with a stored profile requires the boxlite CLI so the "
            "access token can be refreshed; set BOXLITE_E2E_OIDC_TOKEN to run "
            "without the CLI"
        )

    result = subprocess.run(
        [cli, "--profile", profile_name, "auth", "whoami"],
        text=True,
        capture_output=True,
        timeout=60,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(
            "failed to refresh stored OIDC profile with `boxlite auth whoami`: "
            f"{result.stderr or result.stdout}"
        )
    return load_profile(profile_name)


class _NoIdentityRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _identity_json(url: str, token: str, path: str) -> dict[str, Any]:
    req = urllib.request.Request(
        f"{url.rstrip('/')}{path}",
        method="GET",
        headers={"Authorization": f"Bearer {token}"},
    )
    try:
        with urllib.request.build_opener(_NoIdentityRedirect()).open(req, timeout=15) as response:
            body = json.load(response)
    except urllib.error.HTTPError as exc:
        raise RuntimeError(f"GET {path} failed with HTTP {exc.code}") from None
    except (OSError, ValueError) as exc:
        raise RuntimeError(f"GET {path} failed: {type(exc).__name__}") from None
    if not isinstance(body, dict):
        raise RuntimeError(f"GET {path} returned invalid metadata")
    return body


def discover_path_prefix(url: str, token: str) -> str:
    return _identity_json(url, token, "/v1/me").get("path_prefix") or ""


def api_key_permissions(url: str, token: str) -> set[str]:
    permissions = _identity_json(url, token, "/api-keys/current").get("permissions")
    if not isinstance(permissions, list) or not all(isinstance(p, str) for p in permissions):
        raise RuntimeError("GET /api-keys/current returned invalid permissions")
    return set(permissions)


@dataclass(frozen=True)
class ApiResponse:
    """One answer from the API: the status, the lower-cased headers and the body.

    ``body`` is the decoded JSON value, ``None`` for an empty payload and
    ``{"_raw": text}`` for one that is not JSON. ``text`` is always the payload as sent.
    """

    status: int
    headers: dict[str, str]
    body: Any
    text: str

    @property
    def code(self) -> str | None:
        return self.body.get("code") if isinstance(self.body, dict) else None

    @property
    def retry_after(self) -> str | None:
        return self.headers.get("retry-after")

    def __str__(self) -> str:
        return f"HTTP {self.status} {self.text[:400]}"


@dataclass(frozen=True)
class Handshake:
    """The answer to one WebSocket upgrade request, read before any frame."""

    status: int
    headers: dict[str, str]
    body: bytes

    def __str__(self) -> str:
        return f"HTTP {self.status} {self.headers} {self.body[:400]!r}"


def request_full(
    method: str,
    path: str,
    body: dict[str, Any] | list | None = None,
    *,
    timeout: float = 30,
    authorized: bool = True,
    context: E2EAuthContext | None = None,
    follow_redirects: bool = True,
    headers: dict[str, str] | None = None,
    raw: bytes | None = None,
    token: str | None = None,
) -> ApiResponse:
    """Send one request and return the whole answer, error statuses included.

    ``path`` is what ``E2EAuthContext.url_for`` accepts. ``token`` replaces the
    context's credential; ``raw`` is sent as the payload instead of ``body``
    with the headers given, so a case can send a body that is not JSON.
    """
    ctx = context if context is not None else auth_context()
    sent = ctx.auth_headers(content_type=body is not None) if authorized else {}
    if authorized and token is not None:
        sent["Authorization"] = f"Bearer {token}"
    if body is not None:
        raw = json.dumps(body).encode()
    sent.update(headers or {})
    req = urllib.request.Request(ctx.url_for(path), method=method, headers=sent, data=raw)
    open_request = urllib.request.urlopen
    if not follow_redirects:
        open_request = urllib.request.build_opener(_NoIdentityRedirect()).open
    try:
        with open_request(req, timeout=timeout) as response:
            status, head, payload = response.status, response.headers, response.read()
    except urllib.error.HTTPError as exc:
        status, head, payload = exc.code, exc.headers, exc.read()
    text = payload.decode("utf-8", "replace")
    try:
        decoded = json.loads(payload) if payload else None
    except ValueError:
        decoded = {"_raw": text}
    return ApiResponse(status, {k.lower(): v for k, v in head.items()}, decoded, text)


def request_json(
    method: str,
    path: str,
    body: dict[str, Any] | None = None,
    *,
    timeout: int = 30,
    authorized: bool = True,
    context: E2EAuthContext | None = None,
    follow_redirects: bool = True,
) -> tuple[int, dict[str, Any] | None]:
    """Return the status and JSON body of one request; ``request_full`` adds the headers."""
    response = request_full(method, path, body, timeout=timeout, authorized=authorized,
                            context=context, follow_redirects=follow_redirects)
    return response.status, response.body


def open_upgrade(
    path: str,
    *,
    headers: dict[str, str] | None = None,
    context: E2EAuthContext | None = None,
    timeout: float = 30,
) -> tuple[socket.socket, Handshake]:
    """Send one WebSocket upgrade request; return the open stream and the answer before any frame.

    urllib has no upgrade path, so the request goes over a plain socket and the
    answer is read down to the body its headers delimit. The stream stays open,
    so an accepted upgrade is attached until the caller closes it. ``path`` is
    what ``E2EAuthContext.url_for`` accepts.
    """
    ctx = context if context is not None else auth_context()
    url = urlsplit(ctx.url_for(path))
    target = url.path or "/"
    if url.query:
        target += "?" + url.query
    sent = {
        "Host": url.netloc,
        "Connection": "Upgrade",
        "Upgrade": "websocket",
        "Sec-WebSocket-Key": base64.b64encode(os.urandom(16)).decode(),
        "Sec-WebSocket-Version": "13",
        **(headers or {}),
    }
    request = f"GET {target} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in sent.items()) + "\r\n"
    stream = socket.create_connection((url.hostname, url.port or 80), timeout=timeout)
    if url.scheme == "https":
        stream = ssl.create_default_context().wrap_socket(stream, server_hostname=url.hostname)
    stream.sendall(request.encode())
    return stream, _read_handshake(stream)


def upgrade_get(
    path: str,
    *,
    headers: dict[str, str] | None = None,
    context: E2EAuthContext | None = None,
    timeout: float = 30,
) -> Handshake:
    """Send one WebSocket upgrade request and return the answer before any frame; the stream is then closed."""
    stream, handshake = open_upgrade(path, headers=headers, context=context, timeout=timeout)
    stream.close()
    return handshake


def _read_handshake(stream: socket.socket) -> Handshake:
    """Parse one answer: the status line, the headers and the body they delimit."""
    head = b""
    while b"\r\n\r\n" not in head:
        block = stream.recv(65536)
        if not block:
            raise AssertionError(f"peer closed before the handshake headers: {head[:200]!r}")
        head += block
    lines, _, buffered = head.partition(b"\r\n\r\n")
    status_line, *fields = lines.decode("latin-1").split("\r\n")
    status = int(status_line.split()[1])
    headers = {}
    for header in fields:
        name, _, value = header.partition(":")
        headers[name.strip().lower()] = value.strip()
    return Handshake(status, headers, b"" if status == 101 else _delimited_body(stream, headers, buffered))


def _delimited_body(stream: socket.socket, headers: dict[str, str], buffered: bytes) -> bytes:
    """Read the body by Content-Length, by chunks, or until the peer closes."""
    length = headers.get("content-length")
    if length is not None:
        while len(buffered) < int(length):
            block = stream.recv(65536)
            if not block:
                break
            buffered += block
        return buffered[:int(length)]
    if headers.get("transfer-encoding", "").lower() == "chunked":
        chunks = []
        while True:
            size_line, separator, rest = buffered.partition(b"\r\n")
            while not separator:
                block = stream.recv(65536)
                if not block:
                    return b"".join(chunks)
                buffered += block
                size_line, separator, rest = buffered.partition(b"\r\n")
            size = int(size_line.split(b";")[0], 16)
            while len(rest) < size + 2:
                block = stream.recv(65536)
                if not block:
                    break
                rest += block
            if size == 0:
                return b"".join(chunks)
            chunks.append(rest[:size])
            buffered = rest[size + 2:]
    while True:
        try:
            block = stream.recv(65536)
        except OSError:
            break  # Nothing more arrived before the timeout.
        if not block:
            break
        buffered += block
    return buffered
