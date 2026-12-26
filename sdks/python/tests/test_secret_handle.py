"""Organization secrets through the native and synchronous Python APIs."""

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

import boxlite

pytestmark = pytest.mark.skipif(
    not hasattr(boxlite, "Boxlite"), reason="native extension not built"
)

IDENTITY = {"id": "00000000-0000-4000-8000-000000000001", "name": "bot"}
POLICY = {
    "headers": {"Authorization": "Bearer {value}"},
    "hosts": ["api.example.com"],
    "placeholder": "<BOXLITE_SECRET:bot>",
}


@pytest.fixture
def store():
    replies = {
        ("POST", "/v1/secrets"): (201, IDENTITY),
        ("GET", "/v1/secrets"): (200, {"secrets": [{**IDENTITY, **POLICY}]}),
        ("DELETE", f"/v1/secrets/{IDENTITY['id']}"): (204, None),
    }
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def _answer(self):
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length)) if length else None
            requests.append((self.command, self.path, body))
            status, reply = replies.get((self.command, self.path), (404, None))
            if self.headers.get("Authorization") != "Bearer test-token":
                status, reply = 401, None
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            if reply is not None:
                self.wfile.write(json.dumps(reply).encode())

        do_GET = do_POST = do_DELETE = _answer

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as http:
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        try:
            yield (
                boxlite.BoxliteRestOptions(
                    url=f"http://127.0.0.1:{http.server_port}",
                    credential=boxlite.ApiKeyCredential("test-token"),
                    path_prefix="boxes-only",
                ),
                replies,
                requests,
            )
        finally:
            http.shutdown()
            thread.join()


def make_secret():
    return boxlite.Secret(
        name="bot",
        value="dummy-value",
        hosts=POLICY["hosts"],
        headers=POLICY["headers"],
    )


def test_secret_handle_requires_a_credential():
    runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url="http://127.0.0.1"))
    try:
        with pytest.raises(boxlite.ConfigError):
            _ = runtime.secrets
    finally:
        runtime.close()


@pytest.mark.asyncio
async def test_secret_management(store):
    options, _, requests = store
    runtime = boxlite.Boxlite.rest(options)
    try:
        secrets = runtime.secrets
        assert isinstance(secrets, boxlite.SecretHandle)
        invalid = make_secret()
        invalid.hosts = ["https://api.example.com"]
        with pytest.raises(boxlite.InvalidArgumentError, match="hostname"):
            await secrets.create(invalid)
        assert not requests
        saved = await secrets.create(make_secret())
        assert isinstance(saved, boxlite.SecretIdentity)
        assert (saved.name, saved.id) == ("bot", IDENTITY["id"])
        assert not hasattr(saved, "value")
        [item] = await secrets.list()
        assert isinstance(item, boxlite.SecretMetadata)
        assert (item.name, item.id) == (saved.name, saved.id)
        assert item.hosts == POLICY["hosts"]
        assert item.headers == POLICY["headers"]
        assert item.placeholder == POLICY["placeholder"]
        assert not hasattr(item, "value")
        await secrets.remove(saved.id)
    finally:
        runtime.close()
    assert requests == [
        ("POST", "/v1/secrets", {**POLICY, "name": "bot", "value": "dummy-value"}),
        ("GET", "/v1/secrets", None),
        ("DELETE", f"/v1/secrets/{saved.id}", None),
    ]


def test_sync_secret_management(store):
    options, replies, requests = store
    with boxlite.SyncBoxlite.rest(options) as runtime:
        secrets = runtime.secrets
        assert isinstance(secrets, boxlite.SyncSecretHandle)
        with pytest.raises(boxlite.InvalidArgumentError):
            secrets.remove("../boxes")
        policy = make_secret()
        policy.hosts = []
        with pytest.raises(boxlite.InvalidArgumentError):
            secrets.create(policy)
        policy.hosts = ["api.example.com:443"]
        with pytest.raises(boxlite.InvalidArgumentError, match="hostname"):
            secrets.create(policy)
        assert requests == []

        saved = secrets.create(make_secret())
        assert [item.id for item in secrets.list()] == [saved.id]
        assert secrets.remove(saved.id) == ()
        replies[("POST", "/v1/secrets")] = (409, {"message": "dummy-value"})
        with pytest.raises(boxlite.AlreadyExistsError) as caught:
            secrets.create(make_secret())
        assert "dummy-value" not in str(caught.value)
    with pytest.raises(RuntimeError, match="not started"):
        secrets.create(make_secret())
    assert len(requests) == 4
