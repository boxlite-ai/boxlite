"""Real REST/API/Runner/VM E2E coverage for streaming cp and chunked uploads.

Covers the merged streaming cp stack across the full production chain:
  - Python SDK `open_copy_in` / `copy_out_stream` and `SimpleBox` over REST
  - CLI `boxlite cp` multi-chunk upload/download and `--no-overwrite`
  - API Proxy hosted `/v1/boxes/{id}/file-uploads` session lifecycle
  - Offset-mismatch recovery, cancel (`DELETE`), and SDK abort behavior
  - MCP `tools/list` boundary (upload session operations remain unexposed)

No mocks, fake native bindings, or loopback HTTP servers are used. All box
paths live under `/workspace` because guest `/tmp` is tmpfs.
"""
from __future__ import annotations

import asyncio
import contextlib
import hashlib
import io
import json
import os
import shlex
import shutil
import sys
import tarfile
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

import boxlite
from boxlite.simplebox import SimpleBox
import pytest

from conftest import drain

sys.path.insert(0, str(Path(__file__).parent.parent / "lib"))
from cli_process import run as run_cli
from e2e_auth import auth_context, request_json

BOXLITE_BIN = os.environ.get("BOXLITE_E2E_CLI", shutil.which("boxlite"))
CHUNK_SIZE_BYTES = 1024 * 1024
# Crosses three 1 MiB upload chunks with an unaligned tail.
LARGE_FILE_SIZE = 2 * 1024 * 1024 + 321 * 1024 + 137
# Strictly smaller than one 512-byte tar header block so cancellation before
# completion cannot have already streamed a complete entry header to the guest.
PARTIAL_HEADER_BYTES = 256
# Chunk size intentionally misaligned with the 1 MiB server upload chunk size.
SDK_WRITE_CHUNK_BYTES = 700 * 1024
UPLOAD_SESSION_OPERATION_IDS = frozenset({
    "createFileUpload",
    "getFileUpload",
    "appendFileUploadChunk",
    "cancelFileUpload",
    "completeFileUpload",
})


@pytest.fixture(scope="module")
def cli():
    if not BOXLITE_BIN or not Path(BOXLITE_BIN).exists():
        pytest.skip(f"boxlite CLI not found at {BOXLITE_BIN!r}")
    return BOXLITE_BIN


def _make_payload(size: int, seed: str) -> bytes:
    return hashlib.shake_128(f"boxlite-streaming-cp-{seed}".encode()).digest(size)


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _build_tar(entry_name: str, data: bytes) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tar:
        info = tarfile.TarInfo(name=entry_name)
        info.size = len(data)
        info.mode = 0o644
        tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def _extract_single_file(raw_tar: bytes, expected_name: str) -> bytes:
    with tarfile.open(fileobj=io.BytesIO(raw_tar), mode="r:") as tar:
        files = [member for member in tar.getmembers() if member.isfile()]
        assert len(files) == 1, f"expected 1 regular file in tar, got {[m.name for m in files]}"
        member = files[0]
        assert member.name.rsplit("/", 1)[-1] == expected_name, (
            f"unexpected tar entry name: {member.name!r} (expected {expected_name!r})"
        )
        stream = tar.extractfile(member)
        assert stream is not None, f"missing tar payload for {member.name!r}"
        return stream.read()


def _iter_chunks(data: bytes, chunk_size: int):
    for offset in range(0, len(data), chunk_size):
        yield data[offset : offset + chunk_size]


def _http_request(
    method: str,
    url: str,
    *,
    data: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: int = 120,
) -> tuple[int, dict[str, str], bytes]:
    req = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            resp_headers = {k.lower(): v for k, v in resp.headers.items()}
            return resp.status, resp_headers, resp.read()
    except urllib.error.HTTPError as err:
        resp_headers = {k.lower(): v for k, v in err.headers.items()}
        return err.code, resp_headers, err.read()


def _require_chunked_upload_capability() -> None:
    status, config = request_json("GET", "/v1/config")
    assert status == 200 and isinstance(config, dict), (
        f"GET /v1/config failed: status={status} body={config!r}"
    )
    caps = config.get("capabilities")
    assert isinstance(caps, dict) and caps.get("file_upload_chunks_enabled") is True, (
        "API must advertise capabilities.file_upload_chunks_enabled=true "
        "(set FILE_UPLOAD_CHUNKS_ENABLED=true) before running streaming cp E2E"
    )


async def _guest_sha256_and_size(box, path: str) -> tuple[str, int]:
    quoted = shlex.quote(path)
    ex = await box.exec("sh", ["-c", f"wc -c < {quoted} && sha256sum {quoted}"], None)
    out, err = await drain(ex)
    rc = await asyncio.wait_for(ex.wait(), timeout=60)
    assert rc.exit_code == 0, f"stat/sha256 of {path} failed: rc={rc.exit_code} err={err!r}"
    lines = [line.strip() for line in out.splitlines() if line.strip()]
    assert len(lines) == 2, f"unexpected wc/sha256 output for {path}: {out!r}"
    size = int(lines[0])
    digest = lines[1].split()[0]
    assert len(digest) == 64, f"unexpected sha256 digest for {path}: {lines[1]!r}"
    return digest, size


async def _guest_exists(box, path: str) -> bool:
    ex = await box.exec("test", ["-e", path], None)
    await drain(ex)
    rc = await asyncio.wait_for(ex.wait(), timeout=30)
    return rc.exit_code == 0


async def _assert_guest_healthy(box) -> None:
    marker = f"healthy-{uuid.uuid4().hex[:8]}"
    ex = await box.exec("echo", [marker], None)
    out, err = await drain(ex)
    rc = await asyncio.wait_for(ex.wait(), timeout=30)
    assert rc.exit_code == 0 and marker in out, (
        f"box health exec failed: rc={rc.exit_code} out={out!r} err={err!r}"
    )


def _error_code(raw: bytes) -> str | None:
    try:
        body = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if not isinstance(body, dict):
        return None
    nested = body.get("error")
    if isinstance(nested, dict) and isinstance(nested.get("code"), str):
        return nested["code"]
    if isinstance(body.get("code"), str):
        return body["code"]
    return None


@pytest.mark.e2e
def test_config_advertises_file_upload_chunks_enabled():
    """Capability precondition: hosted API must not silently fall back to legacy PUT /files."""
    _require_chunked_upload_capability()


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_sdk_streaming_large_file_roundtrip_and_early_close(box):
    """Stream a >2 MiB unaligned file in and out via Box.open_copy_in/copy_out_stream."""
    await asyncio.to_thread(_require_chunked_upload_capability)
    payload = _make_payload(LARGE_FILE_SIZE, "sdk")
    expected_sha = _sha256(payload)
    archive = _build_tar("payload.bin", payload)

    opts = boxlite.CopyOptions(recursive=True, overwrite=True, follow_symlinks=False)
    writer = await box.open_copy_in("/workspace/stream-sdk/", opts)
    for chunk in _iter_chunks(archive, SDK_WRITE_CHUNK_BYTES):
        await writer.write(chunk)
    await writer.close()

    guest_sha, guest_size = await _guest_sha256_and_size(box, "/workspace/stream-sdk/payload.bin")
    assert guest_size == LARGE_FILE_SIZE
    assert guest_sha == expected_sha

    out_stream = await box.copy_out_stream("/workspace/stream-sdk/payload.bin", opts)
    received: list[bytes] = []
    async for chunk in out_stream:
        received.append(chunk)
    await out_stream.close()

    assert len(received) > 1, f"expected multi-chunk copy_out_stream, got {len(received)} chunk(s)"
    downloaded = _extract_single_file(b"".join(received), "payload.bin")
    assert len(downloaded) == LARGE_FILE_SIZE
    assert _sha256(downloaded) == expected_sha

    # Early close after the first chunk must not hang or leave the box unusable.
    early = await box.copy_out_stream("/workspace/stream-sdk/payload.bin", opts)
    first = await asyncio.wait_for(early.__anext__(), timeout=30)
    assert len(first) > 0
    await asyncio.wait_for(early.close(), timeout=15)
    await _assert_guest_healthy(box)


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_simplebox_rest_streaming_roundtrip(rt, image):
    """SimpleBox bound to the REST runtime streams multi-chunk tar data both ways."""
    await asyncio.to_thread(_require_chunked_upload_capability)
    payload = _make_payload(LARGE_FILE_SIZE, "simplebox")
    expected_sha = _sha256(payload)
    archive = _build_tar("simple.bin", payload)

    box_id: str | None = None
    try:
        async with SimpleBox(image=image, runtime=rt, auto_remove=True) as sbox:
            box_id = sbox.id
            await sbox.copy_in_stream(
                _iter_chunks(archive, SDK_WRITE_CHUNK_BYTES),
                "/workspace/simplebox-stream/",
                overwrite=True,
            )

            received: list[bytes] = []
            async for chunk in sbox.copy_out_stream("/workspace/simplebox-stream/simple.bin"):
                received.append(chunk)

            assert len(received) > 1, (
                f"expected multi-chunk SimpleBox copy_out_stream, got {len(received)} chunk(s)"
            )
            downloaded = _extract_single_file(b"".join(received), "simple.bin")
            assert len(downloaded) == LARGE_FILE_SIZE
            assert _sha256(downloaded) == expected_sha

            early_stream = sbox.copy_out_stream("/workspace/simplebox-stream/simple.bin")
            first = await asyncio.wait_for(early_stream.__anext__(), timeout=30)
            assert len(first) > 0
            await asyncio.wait_for(early_stream.aclose(), timeout=15)
    finally:
        if box_id is not None:
            # auto_remove=True may already have removed the box; never mask the test result.
            with contextlib.suppress(Exception):
                await rt.remove(box_id, force=True)


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_cli_streaming_large_file_roundtrip(box, cli):
    """CLI `boxlite cp` uploads and downloads a >2 MiB unaligned file byte-exact."""
    await asyncio.to_thread(_require_chunked_upload_capability)
    payload = _make_payload(LARGE_FILE_SIZE, "cli")
    expected_sha = _sha256(payload)

    with tempfile.TemporaryDirectory() as tmpdir:
        src = Path(tmpdir) / "cli-large.bin"
        dst = Path(tmpdir) / "cli-large-out.bin"
        src.write_bytes(payload)

        await asyncio.to_thread(
            run_cli, cli, "cp", str(src), f"{box.id}:/workspace/cli-large.bin", timeout=120
        )
        guest_sha, guest_size = await _guest_sha256_and_size(box, "/workspace/cli-large.bin")
        assert guest_size == LARGE_FILE_SIZE
        assert guest_sha == expected_sha

        await asyncio.to_thread(
            run_cli, cli, "cp", f"{box.id}:/workspace/cli-large.bin", str(dst), timeout=120
        )
        downloaded = dst.read_bytes()
        assert len(downloaded) == LARGE_FILE_SIZE
        assert _sha256(downloaded) == expected_sha


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_no_overwrite_protection_sdk_and_cli(box, cli):
    """Verify overwrite protection on SDK streaming upload and both CLI directions."""
    await asyncio.to_thread(_require_chunked_upload_capability)

    sdk_orig = b"sdk-original-content\n"
    sdk_repl = b"sdk-replacement-content\n"
    no_ow_opts = boxlite.CopyOptions(recursive=True, overwrite=False, follow_symlinks=False)

    writer = await box.open_copy_in("/workspace/sdk-no-ow/", no_ow_opts)
    await writer.write(_build_tar("target.txt", sdk_orig))
    await writer.close()
    sha, size = await _guest_sha256_and_size(box, "/workspace/sdk-no-ow/target.txt")
    assert (sha, size) == (_sha256(sdk_orig), len(sdk_orig))

    with pytest.raises(boxlite.AlreadyExistsError):
        conflict_writer = await box.open_copy_in("/workspace/sdk-no-ow/", no_ow_opts)
        await conflict_writer.write(_build_tar("target.txt", sdk_repl))
        await conflict_writer.close()

    sha_after, size_after = await _guest_sha256_and_size(box, "/workspace/sdk-no-ow/target.txt")
    assert (sha_after, size_after) == (_sha256(sdk_orig), len(sdk_orig))

    cli_orig = b"cli-original-content\n"
    cli_repl = b"cli-replacement-content\n"
    local_existing = b"keep-local-content\n"

    with tempfile.TemporaryDirectory() as tmpdir:
        src_orig = Path(tmpdir) / "orig.txt"
        src_repl = Path(tmpdir) / "repl.txt"
        host_keep = Path(tmpdir) / "keep.txt"
        src_orig.write_bytes(cli_orig)
        src_repl.write_bytes(cli_repl)
        host_keep.write_bytes(local_existing)

        await asyncio.to_thread(
            run_cli,
            cli,
            "cp",
            "--no-overwrite",
            str(src_orig),
            f"{box.id}:/workspace/cli-no-ow.txt",
            timeout=60,
        )
        sha, size = await _guest_sha256_and_size(box, "/workspace/cli-no-ow.txt")
        assert (sha, size) == (_sha256(cli_orig), len(cli_orig))

        conflict = await asyncio.to_thread(
            run_cli,
            cli,
            "cp",
            "--no-overwrite",
            str(src_repl),
            f"{box.id}:/workspace/cli-no-ow.txt",
            timeout=60,
            check=False,
        )
        assert conflict.returncode != 0, (
            f"CLI host->box --no-overwrite unexpectedly succeeded: stdout={conflict.stdout!r}"
        )
        sha_after, size_after = await _guest_sha256_and_size(box, "/workspace/cli-no-ow.txt")
        assert (sha_after, size_after) == (_sha256(cli_orig), len(cli_orig))

        rejected = await asyncio.to_thread(
            run_cli,
            cli,
            "cp",
            "--no-overwrite",
            f"{box.id}:/workspace/cli-no-ow.txt",
            str(host_keep),
            timeout=60,
            check=False,
        )
        assert rejected.returncode != 0, (
            f"CLI box->host --no-overwrite unexpectedly succeeded: stdout={rejected.stdout!r}"
        )
        assert "box-to-host" in rejected.stderr.lower(), (
            f"unexpected CLI box->host --no-overwrite error: {rejected.stderr!r}"
        )
        assert host_keep.read_bytes() == local_existing


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_hosted_upload_session_lifecycle_and_recovery(box):
    """Exercise all 5 /file-uploads endpoints: recovery from 409 mismatch and cancel."""
    await asyncio.to_thread(_require_chunked_upload_capability)
    ctx = auth_context()
    auth_headers = ctx.auth_headers()
    create_url = ctx.url_for(ctx.v1(f"boxes/{box.id}/file-uploads"))

    payload = _make_payload(LARGE_FILE_SIZE, "session")
    expected_sha = _sha256(payload)
    archive = _build_tar("session.bin", payload)

    def create_session(dest_path: str) -> tuple[str, str]:
        status, headers, raw = _http_request(
            "POST",
            create_url,
            data=json.dumps({"path": dest_path, "overwrite": True}).encode(),
            headers={**auth_headers, "Content-Type": "application/json"},
        )
        assert status == 201, (status, raw)
        body = json.loads(raw)
        upload_id = body["upload_id"]
        assert str(uuid.UUID(upload_id)) == upload_id
        assert body["chunk_size_bytes"] == CHUNK_SIZE_BYTES
        upload_url = body["upload_url"]
        assert upload_url.endswith(f"/{upload_id}"), upload_url
        assert headers.get("location") == upload_url, (headers.get("location"), upload_url)
        return upload_id, urllib.parse.urljoin(ctx.url, upload_url)

    def get_session(session_url: str) -> tuple[dict[str, str], dict]:
        status, headers, raw = _http_request("GET", session_url, headers=auth_headers)
        assert status == 200, (status, raw)
        assert "no-store" in headers.get("cache-control", "").lower(), headers
        return headers, json.loads(raw)

    def patch_chunk(session_url: str, offset: int, chunk: bytes):
        return _http_request(
            "PATCH",
            session_url,
            data=chunk,
            headers={
                **auth_headers,
                "Content-Type": "application/octet-stream",
                "Upload-Offset": str(offset),
                "Content-Length": str(len(chunk)),
            },
        )

    # 1. Create -> chunk 0 -> wrong-offset 409 -> resume -> complete -> guest SHA-256.
    _, ok_url = await asyncio.to_thread(create_session, "/workspace/session-ok/")
    first_chunk = archive[:CHUNK_SIZE_BYTES]
    status, headers, raw = await asyncio.to_thread(patch_chunk, ok_url, 0, first_chunk)
    assert status == 204, (status, raw)
    assert headers.get("upload-offset") == str(len(first_chunk)), headers

    _, state = await asyncio.to_thread(get_session, ok_url)
    assert state["state"] == "receiving", state
    assert state["next_offset"] == len(first_chunk), state

    status, _, raw = await asyncio.to_thread(patch_chunk, ok_url, 0, first_chunk)
    assert status == 409, (status, raw)
    assert _error_code(raw) == "upload_offset_mismatch", raw

    _, state = await asyncio.to_thread(get_session, ok_url)
    assert state["state"] == "receiving", state
    assert state["next_offset"] == len(first_chunk), state

    offset = len(first_chunk)
    while offset < len(archive):
        part = archive[offset : offset + CHUNK_SIZE_BYTES]
        status, headers, raw = await asyncio.to_thread(patch_chunk, ok_url, offset, part)
        assert status == 204, (status, offset, raw)
        next_offset = offset + len(part)
        assert headers.get("upload-offset") == str(next_offset), (headers, next_offset)
        offset = next_offset

    status, _, raw = await asyncio.to_thread(
        _http_request,
        "POST",
        f"{ok_url}/complete",
        data=json.dumps({"total_bytes": len(archive)}).encode(),
        headers={**auth_headers, "Content-Type": "application/json"},
    )
    assert status == 204, (status, raw)

    _, state = await asyncio.to_thread(get_session, ok_url)
    assert state["state"] == "completed", state
    assert state["next_offset"] == len(archive), state

    guest_sha, guest_size = await _guest_sha256_and_size(box, "/workspace/session-ok/session.bin")
    assert guest_size == LARGE_FILE_SIZE
    assert guest_sha == expected_sha

    # 2. Partial tar header (< 512 bytes) -> DELETE -> cancelled terminal state.
    _, cancel_url = await asyncio.to_thread(create_session, "/workspace/session-cancel/")
    partial = archive[:PARTIAL_HEADER_BYTES]
    status, headers, raw = await asyncio.to_thread(patch_chunk, cancel_url, 0, partial)
    assert status == 204, (status, raw)
    assert headers.get("upload-offset") == str(PARTIAL_HEADER_BYTES), headers

    status, _, raw = await asyncio.to_thread(_http_request, "DELETE", cancel_url, headers=auth_headers)
    assert status == 204, (status, raw)

    _, state = await asyncio.to_thread(get_session, cancel_url)
    assert state["state"] == "cancelled", state
    assert state["next_offset"] == PARTIAL_HEADER_BYTES, state
    assert state.get("error", {}).get("code") == "upload_state_conflict", state

    status, _, raw = await asyncio.to_thread(
        patch_chunk, cancel_url, PARTIAL_HEADER_BYTES, archive[PARTIAL_HEADER_BYTES:CHUNK_SIZE_BYTES]
    )
    assert status == 409, (status, raw)

    status, _, raw = await asyncio.to_thread(
        _http_request,
        "POST",
        f"{cancel_url}/complete",
        data=json.dumps({"total_bytes": PARTIAL_HEADER_BYTES}).encode(),
        headers={**auth_headers, "Content-Type": "application/json"},
    )
    assert status == 409, (status, raw)
    assert not await _guest_exists(box, "/workspace/session-cancel/session.bin")


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_sdk_open_copy_in_abort_leaves_box_healthy(box):
    """Aborting open_copy_in after a partial header leaves no target file and a healthy box."""
    await asyncio.to_thread(_require_chunked_upload_capability)
    partial = _build_tar("aborted.bin", _make_payload(LARGE_FILE_SIZE, "abort"))[:PARTIAL_HEADER_BYTES]
    opts = boxlite.CopyOptions(recursive=True, overwrite=True, follow_symlinks=False)

    writer = await box.open_copy_in("/workspace/sdk-abort/", opts)
    await writer.write(partial)
    await writer.abort()

    class _AbortTestError(RuntimeError):
        pass

    with pytest.raises(_AbortTestError):
        async with await box.open_copy_in("/workspace/sdk-abort-exc/", opts) as exc_writer:
            await exc_writer.write(partial)
            raise _AbortTestError("simulated caller failure")

    assert not await _guest_exists(box, "/workspace/sdk-abort/aborted.bin")
    assert not await _guest_exists(box, "/workspace/sdk-abort-exc/aborted.bin")
    await _assert_guest_healthy(box)


@pytest.mark.e2e
def test_mcp_does_not_expose_file_upload_sessions(e2e_auth):
    """MCP tools/list must keep legacy uploadFiles while hiding chunked session operations."""
    mcp_url = urllib.parse.urljoin(e2e_auth.url, "/mcp")
    headers = {
        **e2e_auth.auth_headers(),
        "MCP-Protocol-Version": "2025-03-26",
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
    }

    def mcp_call(call_id: int, method: str, params: dict) -> dict:
        status, _, raw = _http_request(
            "POST",
            mcp_url,
            data=json.dumps({
                "jsonrpc": "2.0",
                "id": call_id,
                "method": method,
                "params": params,
            }).encode(),
            headers=headers,
        )
        assert status == 200, (status, raw)
        body = json.loads(raw)
        assert "error" not in body, body
        return body["result"]

    mcp_call(
        1,
        "initialize",
        {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "streaming-cp-e2e", "version": "1"},
        },
    )
    tools_result = mcp_call(2, "tools/list", {})
    tool_names = {tool["name"] for tool in tools_result.get("tools", [])}
    assert "uploadFiles" in tool_names, sorted(tool_names)
    exposed = sorted(UPLOAD_SESSION_OPERATION_IDS & tool_names)
    assert not exposed, f"chunked upload session operations exposed via MCP: {exposed}"
