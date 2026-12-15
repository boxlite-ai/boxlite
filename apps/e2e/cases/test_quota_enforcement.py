"""Reject invalid Box sizes before allocating a Box."""

import json

import pytest
from conftest import DEFAULT_IMAGE, with_bounded_lifetime
from preview import api


async def _post_box(ctx, size):
    spec = {
        "image": DEFAULT_IMAGE,
        "cpus": 1,
        "memory_mib": 256,
        "disk_size_gb": 4,
        **size,
    }
    return await api(ctx, "POST", "boxes", with_bounded_lifetime(spec))


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "size",
    [
        {"cpus": 0},
        {"cpus": 999},
        {"memory_mib": -1},
        {"memory_mib": 8_192_000_000},
        {"disk_size_gb": 99_999_999},
    ],
    ids=["zero-cpu", "cpu", "negative-memory", "memory", "disk"],
)
async def test_invalid_box_size(rt, e2e_auth, size):
    reply = await _post_box(e2e_auth, size)
    body = json.loads(reply.body)
    if body and (box_id := body.get("box_id") or body.get("boxId") or body.get("id")):
        await rt.remove(box_id, force=True)
        pytest.fail(f"invalid size created a Box: {box_id}")
    assert reply.status == 400, body
    assert body and body["code"] == "invalid_argument", body
    if "cpus" in size:
        assert "cpu" in body["message"].lower(), body
