import importlib.util
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.parse import urlencode

import pytest

native_present = importlib.util.find_spec("boxlite.boxlite") is not None
sync_present = False
if native_present:
    from boxlite import Boxlite, BoxliteRestOptions, MountOptions, SimpleBox
    from boxlite.errors import InvalidArgumentError, NotFoundError, UnsupportedError

    # greenlet is an optional dependency of the sync API. An environment with
    # the native extension but without it must skip the sync test instead of
    # failing the whole collection, as test_codebox_timeout_forwarding.py does.
    try:
        from boxlite.sync_api import SyncBoxlite, SyncSimpleBox

        sync_present = True
    except ImportError:
        pass

pytestmark = pytest.mark.skipif(not native_present, reason="native extension not built")

BOX = "runtime-mounts-box"
TARGET = "/workspace/my files & logs"
BOX_PATH = f"/v1/boxes/{BOX}"
COLLECTION = f"{BOX_PATH}/mounts"
DETAIL = f"{COLLECTION}/by-target?{urlencode({'target': TARGET})}"
START = f"{BOX_PATH}/start"
BOX_INFO = {
    "box_id": BOX,
    "status": "running",
    "image": "alpine:latest",
    "cpus": 1,
    "memory_mib": 256,
    "created_at": "2026-01-01T00:00:00Z",
    "updated_at": "2026-01-01T00:00:00Z",
    "privileged": False,  # read back before a SimpleBox may reuse the box
}


@pytest.fixture
def mount_server():
    requests = []
    record = {
        "source": "/host/project",
        "target": TARGET,
        "read_only": False,
        "state": "mounted",
    }
    config = {"capabilities": {"runtime_mounts_enabled": True}}
    replies = {
        ("GET", "/v1/config"): (200, config),
        ("GET", BOX_PATH): (200, BOX_INFO),
        ("POST", f"{BOX_PATH}/start"): (200, BOX_INFO),
        ("POST", f"{BOX_PATH}/stop"): (200, BOX_INFO),
        ("POST", COLLECTION): (201, record),
        ("GET", COLLECTION): (200, {"mounts": [record]}),
        ("GET", DETAIL): (200, record),
        ("DELETE", DETAIL): (204, None),
    }

    class Handler(BaseHTTPRequestHandler):
        def answer(self):
            size = int(self.headers.get("Content-Length", 0))
            requests.append((self.command, self.path, self.rfile.read(size).decode()))
            status, reply = replies.get((self.command, self.path), (404, {}))
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            if status != 204:
                self.wfile.write(json.dumps(reply).encode())

        do_GET = do_POST = do_DELETE = answer

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", replies, requests, record
        finally:
            server.shutdown()
            thread.join()


def fields(info):
    return (info.source, info.target, info.read_only, info.state)


def posted_mount(requests):
    [body] = [
        body
        for method, path, body in requests
        if (method, path) == ("POST", COLLECTION)
    ]
    return json.loads(body)


def routes(requests):
    """Every (method, path) the stub answered."""
    return [(method, path) for method, path, _ in requests]


def stopped_box(replies, record):
    """Make the stub answer a stopped box whose mount is only saved."""
    replies["GET", BOX_PATH] = (200, {**BOX_INFO, "status": "stopped"})
    record["state"] = "configured"


@pytest.mark.asyncio
@pytest.mark.parametrize("mount_type", [None, "bind"])
async def test_runtime_mounts_async_and_simple_box(mount_server, mount_type):
    url, replies, requests, record = mount_server
    runtime = Boxlite.rest(BoxliteRestOptions(url=url))
    box = await runtime.get(BOX)
    async with SimpleBox(
        image="alpine:latest", runtime=runtime, name=BOX, reuse_existing=True
    ) as simple:
        mount = simple.mount
        added = await mount.add(
            MountOptions(type=mount_type, source="/host/project", target=TARGET)
        )
        assert fields(added) == ("/host/project", TARGET, False, "mounted")
        assert added.managed_volume is None
        assert added.sub_path is None
        assert posted_mount(requests) == {
            "source": "/host/project",
            "target": TARGET,
            "read_only": False,
        }
        record["state"] = "detaching"
        assert (await box.mount.list())[0].state == "detaching"
        assert (await mount.get(TARGET)).state == "detaching"
        await mount.remove(TARGET)
        assert ("DELETE", DETAIL, "") in requests
        replies["GET", DETAIL] = (200, None)
        replies["GET", COLLECTION] = (200, {"mounts": []})
        assert await mount.get(TARGET) is None
        assert await mount.list() == []


@pytest.mark.skipif(not sync_present, reason="greenlet not installed")
def test_runtime_mounts_sync_and_simple_box(mount_server):
    url, replies, requests, record = mount_server
    record.update(source="/host/readonly", read_only=True)
    with SyncBoxlite.rest(BoxliteRestOptions(url=url)) as runtime:
        box = runtime.get(BOX)
        with SyncSimpleBox(
            image="alpine:latest", runtime=runtime, name=BOX, reuse_existing=True
        ) as simple:
            mount = simple.mount
            options = MountOptions(
                source="/host/readonly", target=TARGET, read_only=True
            )
            assert fields(mount.add(options)) == (
                "/host/readonly",
                TARGET,
                True,
                "mounted",
            )
            assert posted_mount(requests) == {
                "source": "/host/readonly",
                "target": TARGET,
                "read_only": True,
            }
            assert fields(mount.list()[0]) == fields(mount.get(TARGET))
            mount.remove(TARGET)
            assert ("DELETE", DETAIL, "") in requests
            replies["GET", DETAIL] = (200, None)
            assert box.mount.get(TARGET) is None


@pytest.mark.asyncio
async def test_stopped_add_saves_a_configured_mount_without_starting(mount_server):
    url, replies, requests, record = mount_server
    stopped_box(replies, record)
    runtime = Boxlite.rest(BoxliteRestOptions(url=url))
    box = await runtime.get(BOX)

    added = await box.mount.add(MountOptions(source="/host/project", target=TARGET))

    assert fields(added) == ("/host/project", TARGET, False, "configured")
    assert posted_mount(requests) == {
        "source": "/host/project",
        "target": TARGET,
        "read_only": False,
    }
    assert fields(await box.mount.get(TARGET)) == fields(added)
    assert [fields(info) for info in await box.mount.list()] == [fields(added)]
    await box.mount.remove(TARGET)
    assert ("DELETE", DETAIL, "") in requests
    replies["GET", DETAIL] = (200, None)
    replies["GET", COLLECTION] = (200, {"mounts": []})
    assert await box.mount.get(TARGET) is None
    assert await box.mount.list() == []
    assert ("POST", START) not in routes(requests)


@pytest.mark.asyncio
async def test_absent_and_unsupported_mounts_keep_their_error_classes(mount_server):
    url, replies, _, _ = mount_server
    absent = (404, {"error": {"code": "not_found", "message": "no mount"}})
    replies["GET", DETAIL] = absent
    replies["DELETE", DETAIL] = absent
    runtime = Boxlite.rest(BoxliteRestOptions(url=url))
    box = await runtime.get(BOX)

    with pytest.raises(NotFoundError, match="no mount"):
        await box.mount.get(TARGET)
    with pytest.raises(NotFoundError, match="no mount"):
        await box.mount.remove(TARGET)

    # Capabilities are static for a server, so each client reads them once.
    replies["GET", "/v1/config"] = (
        200,
        {"capabilities": {"runtime_mounts_enabled": False}},
    )
    box = await Boxlite.rest(BoxliteRestOptions(url=url)).get(BOX)
    with pytest.raises(UnsupportedError, match="runtime directory mounts"):
        await box.mount.get(TARGET)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "selector,source,mount_type",
    [
        ("my-data", None, None),
        ("7adf5f5d-9830-4424-894e-58b36e97cc87", None, None),
        ("my-data", "", None),
        ("my-data", "my-data", "volume"),
        (
            "7adf5f5d-9830-4424-894e-58b36e97cc87",
            "7adf5f5d-9830-4424-894e-58b36e97cc87",
            "volume",
        ),
    ],
)
async def test_runtime_mounts_managed_volume_add(
    mount_server, selector, source, mount_type
):
    url, replies, requests, record = mount_server
    volume_id = "7adf5f5d-9830-4424-894e-58b36e97cc87"
    record.update(source="", managed_volume=volume_id, read_only=True)
    runtime = Boxlite.rest(BoxliteRestOptions(url=url))
    box = await runtime.get(BOX)

    options = {"target": TARGET, "read_only": True}
    if mount_type is None:
        options["managed_volume"] = selector
    else:
        options["type"] = mount_type
    if source is not None:
        options["source"] = source
    added = await box.mount.add(MountOptions(**options))

    assert posted_mount(requests) == {
        "source": "",
        "managed_volume": selector,
        "target": TARGET,
        "read_only": True,
    }
    assert fields(added) == ("", TARGET, True, "mounted")
    assert added.managed_volume == volume_id
    assert added.sub_path is None
    record["sub_path"] = "team/backend"
    for entry in [(await box.mount.list())[0], await box.mount.get(TARGET)]:
        assert fields(entry) == ("", TARGET, True, "mounted")
        assert entry.managed_volume == volume_id
        assert entry.sub_path == "team/backend"
    await box.mount.remove(TARGET)
    assert ("DELETE", DETAIL, "") in requests
    replies["GET", DETAIL] = (200, None)
    assert await box.mount.get(TARGET) is None


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "options",
    [
        {"type": "unknown", "source": "/host/project"},
        {"type": "", "source": "/host/project"},
        {"type": "Bind", "source": "/host/project"},
        {"type": "volume ", "source": "my-data"},
        {"type": "bind", "source": "/host/project", "managed_volume": "my-data"},
        {"type": "volume", "source": "my-data", "managed_volume": "my-data"},
        {"type": "volume", "managed_volume": "my-data"},
        {"type": "bind"},
        {"type": "bind", "source": ""},
        {"type": "bind", "source": " \t"},
        {"type": "volume"},
        {"type": "volume", "source": ""},
        {"type": "volume", "source": " \t"},
    ],
)
async def test_typed_runtime_mounts_reject_invalid_input_before_post(
    mount_server, options
):
    url, _, requests, _ = mount_server
    runtime = Boxlite.rest(BoxliteRestOptions(url=url))
    box = await runtime.get(BOX)

    with pytest.raises(InvalidArgumentError):
        await box.mount.add(MountOptions(**options, target=TARGET))

    assert ("POST", COLLECTION) not in routes(requests)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "source,selector,status,code",
    [
        ("/host/project", "my-data", 400, "invalid_argument"),
        (None, None, 400, "invalid_argument"),
        (None, "../bad", 400, "invalid_argument"),
        (None, "missing", 404, "not_found"),
    ],
)
async def test_runtime_mounts_source_errors_keep_their_classes(
    mount_server, source, selector, status, code
):
    url, replies, requests, _ = mount_server
    replies["POST", COLLECTION] = (
        status,
        {"error": {"code": code, "message": "mount source rejected"}},
    )
    runtime = Boxlite.rest(BoxliteRestOptions(url=url))
    box = await runtime.get(BOX)
    error_class = NotFoundError if status == 404 else InvalidArgumentError

    with pytest.raises(error_class, match="mount source rejected"):
        await box.mount.add(
            MountOptions(source=source, managed_volume=selector, target=TARGET)
        )

    expected = {"source": source or "", "target": TARGET, "read_only": False}
    if selector is not None:
        expected["managed_volume"] = selector
    assert posted_mount(requests) == expected
