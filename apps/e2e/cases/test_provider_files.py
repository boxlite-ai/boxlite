"""Provider file contracts over the SDK and the REST archive endpoint."""

import asyncio
import hashlib
import os
import tarfile
from urllib.request import Request, urlopen

import pytest
from conftest import drain
from preview import api

import boxlite

GUEST_FILE = "/workspace/provider-data"


async def guest(box, script):
    async with asyncio.timeout(30):
        execution = await box.exec("sh", ["-c", script])
        stdout, stderr = await drain(execution)
        assert (await execution.wait()).exit_code == 0, stderr
        return stdout


@pytest.mark.parametrize("kind", ["text", "binary", "large"])
async def test_provider_transfer(box, tmp_path, kind):
    if kind == "text":
        payload = "Hello, world!\n你好\n".encode()
    elif kind == "binary":
        payload = bytes(range(256)) * 8
    else:
        # Four 256 KiB upstream chunks plus a short final chunk.
        payload = os.urandom(4 * 256 * 1024 + 1024)
    source = tmp_path / "input"
    source.write_bytes(payload)
    await box.copy_in(str(source), GUEST_FILE)
    digest = await guest(box, f"sha256sum {GUEST_FILE}")
    assert digest.split()[0] == hashlib.sha256(payload).hexdigest()
    target = tmp_path / "deep" / "nested" / "copy"
    await box.copy_out(GUEST_FILE, str(target))
    assert target.read_bytes() == payload


@pytest.mark.parametrize("text", ["", "first\n第二行\n"], ids=["empty", "unicode"])
async def test_provider_guest_file(box, tmp_path, text):
    execution = await box.exec(
        "sh", ["-c", 'printf %s "$1" > "$2"', "sh", text, GUEST_FILE]
    )
    async with asyncio.timeout(30):
        assert await drain(execution) == ["", ""]
        assert (await execution.wait()).exit_code == 0
    target = tmp_path / "output"
    await box.copy_out(GUEST_FILE, str(target))
    assert target.read_bytes() == text.encode()


async def test_provider_missing_upload(box, tmp_path):
    with pytest.raises(boxlite.NotFoundError):
        await box.copy_in(str(tmp_path / "absent"), GUEST_FILE)
    await guest(box, f"test ! -e {GUEST_FILE}")


async def test_provider_download_integrity(box, tmp_path):
    target = tmp_path / "existing"
    original = os.urandom(2048)
    target.write_bytes(original)
    with pytest.raises(boxlite.NotFoundError):
        await box.copy_out(GUEST_FILE, str(target))
    assert target.read_bytes() == original
    await guest(box, f"printf replacement > {GUEST_FILE}")
    await box.copy_out(GUEST_FILE, str(target))
    assert target.read_bytes() == b"replacement"


async def test_provider_missing_stream(box, e2e_auth):
    response = await api(e2e_auth, "GET", f"boxes/{box.id}/files?path={GUEST_FILE}")
    assert response.status == 404


async def test_provider_download_stream(box, tmp_path, e2e_auth):
    payload = os.urandom(256 * 1024)
    source = tmp_path / "source"
    source.write_bytes(payload)
    await box.copy_in(str(source), GUEST_FILE)
    path = e2e_auth.v1(f"boxes/{box.id}/files?path={GUEST_FILE}")
    request = Request(e2e_auth.url_for(path), headers=e2e_auth.auth_headers())

    def read_downloads():
        # Close a partial response, then verify the entire next archive.
        with urlopen(request, timeout=20) as response:
            assert len(response.read(1024)) == 1024
        with (
            urlopen(request, timeout=20) as response,
            tarfile.open(fileobj=response, mode="r|*") as archive,
        ):
            entry = archive.next()
            assert entry is not None and entry.isfile()
            with archive.extractfile(entry) as stream:
                assert stream.read(len(payload) + 1) == payload
            assert archive.next() is None

    await asyncio.wait_for(asyncio.to_thread(read_downloads), timeout=50)
