"""E2E port of `sdks/python/tests/test_box_management.py`.

Covers create/list/get/remove via the SDK, but in REST mode against
the local API. The source file uses Boxlite.default() (local FFI) —
this version uses Boxlite.rest() so a regression in the proxy
controller surfaces.
"""
from __future__ import annotations

import json
from urllib.parse import urlencode

import pytest
from network_fixtures import eventually_status, prepare, ready, service_box
from preview import api

import boxlite


@pytest.mark.smoke
@pytest.mark.asyncio
async def test_create_named_box(rt, image):
    """Box created with an explicit name carries it through to
    get_info."""
    name = "e2e-test-box"
    box = await rt.create(
        boxlite.BoxOptions(image=image, auto_remove=True), name=name,
    )
    try:
        info = await rt.get_info(box.id)
        assert info is not None
        assert getattr(info, "name", "") == name, (
            f"name not propagated: got {getattr(info,'name',None)!r}"
        )
    finally:
        await rt.remove(box.id, force=True)


@pytest.mark.asyncio
async def test_list_info_includes_created_box(rt, image, box, e2e_auth):
    second = await rt.create(boxlite.BoxOptions(image=image, auto_remove=True))
    try:
        infos = await rt.list_info()
        ids = {info.id for info in infos}
        assert len(ids) == len(infos), "box inventory returned duplicate IDs"
        expected = {box.id, second.id}
        assert expected <= ids
        # Force a page boundary even when the test organization starts empty.
        query = {"pageSize": 1}
        seen = set()
        while True:
            reply = await api(e2e_auth, "GET", "boxes?" + urlencode(query))
            assert reply.status == 200
            page = json.loads(reply.body)
            assert 0 < len(page["boxes"]) <= query["pageSize"]
            for item in page["boxes"]:
                assert item["box_id"] not in seen, "repeated Box across inventory pages"
                seen.add(item["box_id"])
            if expected <= seen:
                break
            assert page.get("next_page_token"), "inventory ended before both Boxes appeared"
            query = {"pageSize": 100, "pageToken": page["next_page_token"]}
    finally:
        await rt.remove(second.id, force=True)


@pytest.mark.asyncio
async def test_box_options_env_propagates_through_rest(rt, image):
    box = await rt.create(
        boxlite.BoxOptions(
            image=image, auto_remove=True,
            env=[("BOXLITE_E2E_MARKER", "yes-its-there")],
        ),
    )
    try:
        # Don't trust serialization round-trip — just exec and check
        # the env var is visible inside the VM. This proves
        # client → API → runner → guest env wiring.
        from conftest import drain
        import asyncio
        ex = await box.exec("sh", ["-c", "echo $BOXLITE_E2E_MARKER"], None)
        out, _ = await drain(ex)
        await asyncio.wait_for(ex.wait(), timeout=30)
        assert "yes-its-there" in out, (
            f"env from BoxOptions did not reach the guest: {out!r}"
        )
    finally:
        await rt.remove(box.id, force=True)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("inbound_mode", "expected_status"),
    [("enabled", 200), ("disabled", (403, 404))],
)
async def test_box_options_inbound_mode_controls_preview_access(
    rt,
    image,
    inbound_mode,
    expected_status,
):
    async with service_box(rt, image) as (box, marker):
        tunnel = await prepare(box)
        await ready(tunnel.uri(), marker)
        await box.network.update_inbound(boxlite.InboundNetworkSpec(mode=inbound_mode))
        await eventually_status(tunnel.uri(), "http", expected_status)
