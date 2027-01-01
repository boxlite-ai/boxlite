"""Check the status and machine-readable code across hosted API boundaries."""

import base64
import json
import os
from contextlib import suppress

import pytest
from conftest import DEFAULT_IMAGE, wait_for_box_state, with_bounded_lifetime
from preview import api, http

import boxlite

pytestmark = pytest.mark.asyncio
BOGUS_ID = "00000000-0000-0000-0000-000000000000"


def assert_error(reply, status, code):
    assert reply.status == status, reply.body[:500]
    body = json.loads(reply.body)
    assert body.get("code") == code, body
    return body


@pytest.mark.parametrize(
    "fields,headers,detail",
    [
        ({"unknown_option": True}, {}, "unknown_option"),
        ({"tty": True}, {}, "tty"),
        ({"rootfs_path": "/tmp/e2e-rootfs"}, {}, "rootfs_path"),
        ({"advanced": {"capabilities": {"add": []}}}, {}, "capability policies"),
        ({}, {"Idempotency-Key": "not-a-uuid"}, "Idempotency-Key"),
    ],
)
async def test_invalid_create(rt, e2e_auth, fields, headers, detail):
    body = with_bounded_lifetime({"image": DEFAULT_IMAGE, **fields})
    reply = await http(
        e2e_auth.url_for(e2e_auth.v1("boxes")),
        "POST",
        {**e2e_auth.auth_headers(content_type=True), **headers},
        json.dumps(body).encode(),
    )
    if 200 <= reply.status < 300:
        await rt.remove(json.loads(reply.body)["box_id"], force=True)
    assert detail in assert_error(reply, 400, "invalid_argument")["message"]


@pytest.mark.parametrize(
    "raw,headers,status,code",
    [
        (b'{"image":', {}, 400, "invalid_argument"),
        (b" " * 102_400 + b"{}", {}, 413, "invalid_argument"),
        (b"{}", {"Content-Encoding": "unknown"}, 415, "unsupported"),
    ],
    ids=["malformed-json", "oversized", "unsupported-encoding"],
)
async def test_create_request_errors(e2e_auth, raw, headers, status, code):
    ctx = e2e_auth
    reply = await http(
        ctx.url_for(ctx.v1("boxes")),
        "POST",
        {**ctx.auth_headers(content_type=True), **headers},
        raw,
    )
    assert_error(reply, status, code)


@pytest.mark.parametrize("headers", [{}, {"Authorization": "Bearer invalid"}])
async def test_unauthenticated_requests(e2e_auth, headers):
    reply = await http(e2e_auth.url_for(e2e_auth.v1("boxes")), headers=headers)
    assert_error(reply, 401, "unauthenticated")
    assert reply.headers["www-authenticate"] == "Bearer"


@pytest.mark.parametrize("method", ["GET", "DELETE"])
async def test_unknown_box(e2e_auth, method):
    assert_error(await api(e2e_auth, method, f"boxes/{BOGUS_ID}"), 404, "not_found")


async def test_unknown_image(rt, e2e_auth):
    body = with_bounded_lifetime(
        {"image": "docker.io/library/alpine:e2e-missing-tag-00000000"}
    )
    reply = await api(e2e_auth, "POST", "boxes", body)
    result = json.loads(reply.body)
    try:
        assert reply.status == 422, result
        assert result.get("code") == "image_pull_failed", result
        assert result.get("boxId"), result
    finally:
        if box_id := result.get("boxId") or result.get("box_id"):
            with suppress(boxlite.NotFoundError):
                await rt.remove(box_id, force=True)


async def test_missing_execution(box, e2e_auth):
    ctx = e2e_auth
    path = f"boxes/{box.id}/executions/{BOGUS_ID}"
    assert_error(await api(ctx, "GET", path), 404, "not_found")
    reply = await http(
        ctx.url_for(ctx.v1(f"{path}/attach")),
        headers={
            **ctx.auth_headers(),
            "Connection": "Upgrade",
            "Upgrade": "websocket",
            "Sec-WebSocket-Version": "13",
            "Sec-WebSocket-Key": base64.b64encode(os.urandom(16)).decode(),
        },
    )
    assert_error(reply, 404, "not_found")
    assert reply.headers["x-boxlite-error-code"] == "not_found"


@pytest.mark.parametrize(
    "suffix,body",
    [
        ("requests/missing/respond", {"response": {"type": "permission", "approved": False}}),
        ("turns/missing/steer", {"text": "Stop after the current step."}),
        ("turns/missing/interrupt", None),
    ],
)
async def test_agent_control_rejects_missing_agent(box, e2e_auth, suffix, body):
    path = f"boxes/{box.id}/agents/{BOGUS_ID}/{suffix}"
    reply = await api(e2e_auth, "POST", path, body)
    assert reply.status == 404
    assert json.loads(reply.body)["error"]["code"] == "not_found"


async def test_duplicate_create_conflicts_but_repeated_stop_succeeds(rt, image, e2e_auth):
    ctx = e2e_auth
    name = f"e2e-err-{os.urandom(4).hex()}"
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False), name=name)
    try:
        duplicate = with_bounded_lifetime({"name": name, "image": image})
        assert_error(await api(ctx, "POST", "boxes", duplicate), 409, "already_exists")
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        reply = await api(ctx, "POST", f"boxes/{box.id}/stop", {})
        assert reply.status == 201, reply.body[:500]
        stopped = json.loads(reply.body)
        assert stopped["box_id"] == box.id
        assert stopped["status"] == "stopped"
    finally:
        await rt.remove(box.id, force=True)
