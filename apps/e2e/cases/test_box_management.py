"""E2E port of `sdks/python/tests/test_box_management.py`.

Covers create/list/get/remove via the SDK, but in REST mode against
the local API. The source file uses Boxlite.default() (local FFI) —
this version uses Boxlite.rest() so a regression in the proxy
controller surfaces.
"""
from __future__ import annotations

import json
from contextlib import asynccontextmanager
from urllib.parse import urlencode

import pytest
from box_cleanup import remove_box
from boxlite.errors import AlreadyExistsError, UnsupportedError
from conftest import bound_box_lifetime, e2e_box_name, wait_for_box_state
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
        await remove_box(rt, box.id)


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
        await remove_box(rt, second.id)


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
        await remove_box(rt, box.id)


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


async def test_named_box_reuse_checks_privilege(rt, image):
    name = e2e_box_name()
    options = boxlite.BoxOptions(image=image)
    bound_box_lifetime(options)
    original, created = await rt.get_or_create(options, name=name)
    assert created, f"Unexpected existing Box {name}"
    try:
        reused, created = await rt.get_or_create(options, name=name)
        assert not created
        assert reused.id == original.id
        incompatible = boxlite.BoxOptions(
            image=image, advanced=boxlite.AdvancedBoxOptions(privileged=True),
        )
        bound_box_lifetime(incompatible)
        with pytest.raises(UnsupportedError, match="requested privileged=true"):
            await rt.get_or_create(incompatible, name=name)
    finally:
        await remove_box(rt, original.id)


@asynccontextmanager
async def started_client(rt, client_type, **options):
    # The SDK exposes client.id only after the guest has started.
    name = e2e_box_name()
    client = client_type(runtime=rt, name=name, **options)
    try:
        await client.start()
    except AlreadyExistsError:
        raise
    except BaseException:
        await remove_box(rt, name)
        raise

    box_id = client.id
    try:
        yield client
    finally:
        await remove_box(rt, box_id)


async def test_simplebox_explicit_lifecycle(rt, image):
    async with started_client(rt, boxlite.SimpleBox, image=image, auto_remove=False) as client:
        box_id = client.id
        await wait_for_box_state(rt, box_id, "running")
        await client.shutdown()
        await wait_for_box_state(rt, box_id, "stopped")


async def test_codebox_script_reads_guest_file(rt, tmp_path):
    script = tmp_path / "read.py"
    script.write_text("print(open('/tmp/result').read())\n", encoding="utf-8")
    async with started_client(rt, boxlite.CodeBox) as client:
        output = await client.run("print(open('/tmp/result', 'w').write(str(6 * 7)))")
        assert output.strip() == "2"
        assert (await client.run_script(str(script))).strip() == "42"


async def test_provider_code_after_timeout(rt):
    async with started_client(rt, boxlite.CodeBox, image="python") as client:
        output = await client.run(
            "import time; print('started', flush=True); time.sleep(30); print('late')",
            timeout=2,
        )
        assert output.splitlines() == ["started"]
        assert (await client.run("print(6 * 7)")).strip() == "42"


async def test_provider_reconnect(rt, image, e2e_auth):
    name = e2e_box_name()
    original = await rt.create(boxlite.BoxOptions(image=image), name=name)
    try:
        await wait_for_box_state(rt, original.id, "running")
        by_name = await rt.get(name)
        by_id = await rt.get(original.id)
        assert by_name.id == by_id.id == original.id
        result = await by_id.exec("printenv", ["BOXLITE_BOX_ID"], sync=True)
        assert result.exit_code == 0 and result.stdout.strip() == original.id

        for status in ["running", "stopped"]:
            query = {"status": status, "pageSize": 100}
            ids = set()
            while True:
                response = await api(e2e_auth, "GET", "boxes?" + urlencode(query))
                assert response.status == 200
                page = json.loads(response.body)
                ids.update(item["box_id"] for item in page["boxes"])
                if not page.get("next_page_token"):
                    break
                query["pageToken"] = page["next_page_token"]
            assert (original.id in ids) == (status == "running")
    finally:
        await remove_box(rt, original.id)
