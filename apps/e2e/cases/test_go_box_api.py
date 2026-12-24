"""Run the Go driver against a tracked REST Box on dev."""

import io
import os
import subprocess
import tarfile
from pathlib import Path

import pytest

DRIVER = Path(__file__).resolve().parents[3] / "target/e2e/box-go"
pytestmark = pytest.mark.skipif(
    os.environ.get("BOXLITE_E2E_GO_BOX") != "1",
    reason="Go Box driver is built on dev only",
)


@pytest.fixture
def go_box(e2e_auth):
    if e2e_auth.auth != "api-key":
        pytest.skip("Go driver requires API-key authentication")
    assert DRIVER.is_file(), "Build the Go Box driver with make build:e2e:drivers"

    def invoke(box, operation, data=b""):
        return subprocess.run(
            [str(DRIVER), operation, box.id],
            timeout=75,
            input=data,
            check=False,
            env={**os.environ, **e2e_auth.api_key_sdk_env()},
            capture_output=True,
        )

    return invoke


async def test_go_box_commands(go_box, box):
    result = go_box(box, "commands")
    assert result.returncode == 0, result.stderr


async def test_go_box_copy_stream(go_box, box):
    payload = bytes(range(256)) * 4097
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w") as archive:
        entry = tarfile.TarInfo("stream.bin")
        entry.size = len(payload)
        archive.addfile(entry, io.BytesIO(payload))
    data = stream.getvalue()
    interrupted = go_box(box, "copy", data[:8192])
    assert interrupted.returncode != 0 and b"upload:" in interrupted.stderr
    result = go_box(box, "copy", data)
    assert result.returncode == 0, result.stderr
    with tarfile.open(fileobj=io.BytesIO(result.stdout)) as archive:
        (member,) = archive.getmembers()
        assert member.isfile()
        assert archive.extractfile(member).read() == payload
