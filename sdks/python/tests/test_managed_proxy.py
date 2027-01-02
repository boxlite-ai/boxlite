"""Guarded creation crosses async and sync SDK entry points."""

import importlib.util
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

import boxlite
from boxlite.errors import InvalidArgumentError, ManagedCreateError
from boxlite.sync_api import SyncBoxlite

pytestmark = pytest.mark.skipif(
    importlib.util.find_spec("boxlite.boxlite") is None,
    reason="native extension not built",
)


@pytest.fixture
def managed_cloud():
    writes = []

    class Handler(BaseHTTPRequestHandler):
        def reply(self, status, body):
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            if self.path == "/v1/boxes/office-box":
                self.reply(
                    200,
                    {
                        "box_id": "office-box",
                        "image": "alpine",
                        "cpus": 1,
                        "memory_mib": 512,
                        "status": "running",
                        "created_at": "2026-07-14T00:00:00Z",
                        "updated_at": "2026-07-14T00:00:00Z",
                        "network": {
                            "outbound": {
                                "mode": "enabled",
                                "proxy": "office",
                                "udp": "blocked",
                            },
                            "inbound": {"mode": "disabled"},
                        },
                    },
                )
                return
            if self.path != "/v1/config":
                self.reply(404, {})
                return
            self.reply(200, {"capabilities": {"outbound_proxy_registry_enabled": True}})

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            outbound = body["network"].get("outbound", {})
            writes.append(
                (
                    self.path,
                    outbound.get("proxy", "omitted"),
                    outbound.get("udp", "omitted"),
                )
            )
            self.reply(408, {"boxId": "existing-box"})

        def do_PUT(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            writes.append((self.path, body))
            self.reply(200, {"mode": "enabled", **body})

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield (
                boxlite.BoxliteRestOptions(
                    url=f"http://127.0.0.1:{server.server_port}"
                ),
                writes,
            )
        finally:
            server.shutdown()
            worker.join()


def test_managed_proxy_replacement_checks_identity_before_transport(managed_cloud):
    rest, writes = managed_cloud
    credential = boxlite.ProxyCredential("example", "placeholder")
    registration_id = "4071a5f8-fa8d-436e-a628-2f69c0ef491a"
    with SyncBoxlite.rest(rest) as runtime:
        registry = runtime.outbound_proxies()
        with pytest.raises(TypeError, match="registration_id"):
            registry.remove("office")
        with pytest.raises(InvalidArgumentError, match="registration ID"):
            registry.remove("office", "invalid")
        with pytest.raises(boxlite.errors.BoxliteError, match="HTTPS"):
            registry.remove("office", registration_id)
        with pytest.raises(boxlite.errors.BoxliteError, match="HTTPS"):
            registry.update(
                "office", clear_credential=True, registration_id=registration_id
            )
        with pytest.raises(InvalidArgumentError, match="registration ID and URL"):
            registry.update(
                "office", credential=credential, registration_id=registration_id
            )
        with pytest.raises(boxlite.errors.BoxliteError, match="HTTPS"):
            registry.update(
                "office",
                credential=credential,
                registration_id=registration_id,
                url="https://proxy.example",
            )
    assert writes == []


@pytest.mark.asyncio
async def test_managed_proxy_async_create_keeps_admitted_box(managed_cloud):
    rest, writes = managed_cloud
    runtime = boxlite.Boxlite.rest(rest)
    try:
        with pytest.raises(ManagedCreateError) as failed:
            await runtime.create(boxlite.BoxOptions(image="alpine"), proxy="outbound")
        assert (
            failed.value.admission,
            failed.value.http_status,
            failed.value.box_id,
        ) == ("admitted", 408, "existing-box")
        assert writes == [("/v1/boxes", "outbound", "omitted")]
        with pytest.raises(ManagedCreateError):
            await runtime.create(
                boxlite.BoxOptions(image="alpine"), proxy="outbound", udp="proxy"
            )
        assert writes[-1] == ("/v1/boxes", "outbound", "proxy")
    finally:
        runtime.close()


def test_managed_proxy_sync_create_omits_unset_proxy(managed_cloud):
    rest, writes = managed_cloud
    with SyncBoxlite.rest(rest) as runtime, pytest.raises(ManagedCreateError) as failed:
        runtime.create(boxlite.BoxOptions(image="alpine"), proxy=None)
    assert failed.value.box_id == "existing-box"
    assert writes == [("/v1/boxes", "omitted", "omitted")]


def test_managed_proxy_sync_udp_requires_proxy(managed_cloud):
    rest, writes = managed_cloud
    options = boxlite.BoxOptions(image="alpine")
    with SyncBoxlite.rest(rest) as runtime:
        with pytest.raises(ManagedCreateError, match="requires"):
            runtime.create(options, proxy=None, udp="proxy")
        with pytest.raises(ManagedCreateError):
            runtime.create(options, proxy="office", udp="blocked")
    assert writes == [("/v1/boxes", "office", "blocked")]


def test_managed_proxy_udp_only_changes_with_rules(managed_cloud):
    rest, writes = managed_cloud
    with SyncBoxlite.rest(rest) as runtime:
        network = runtime.get("office-box").network
        assert network.managed_proxy_status() == {"proxy": "office", "udp": "blocked"}
        rules = boxlite.OutboundNetworkSpec(mode="enabled")
        with pytest.raises(TypeError):
            network.update_outbound(rules, proxy=None)
        assert network.update_outbound(proxy="office")["state"] == "accepted"
        assert network.update_outbound(proxy=None)["state"] == "accepted"
        network.update_outbound(rules)
        network.update_outbound(rules, udp="proxy")
    path = "/v1/boxes/office-box/network/outbound"
    assert writes == [
        (path, {"proxy": "office"}),
        (path, {"proxy": None}),
        (path, {"mode": "enabled", "allow_net": []}),
        (path, {"mode": "enabled", "allow_net": [], "udp": "proxy"}),
    ]
