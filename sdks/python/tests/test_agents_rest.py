"""What the agent calls put on the wire, and read from it, over REST."""

import importlib.util
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

import boxlite
from boxlite.agents import AgentSendOptions

pytestmark = pytest.mark.skipif(
    importlib.util.find_spec("boxlite.boxlite") is None,
    reason="native extension not built",
)

BOX = "/v1/boxes/agent-box"
AGENT = f"{BOX}/agents/session"
MODELS = [{"id": "p/m", "name": "M", "reasoning_levels": ["low", "high"]}]
REPLIES = {
    BOX: {
        "box_id": "agent-box",
        "name": None,
        "status": "running",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "pid": 1,
        "image": "alpine:latest",
        "cpus": 1,
        "memory_mib": 512,
    },
    AGENT: {
        "id": "session",
        "agent": "opencode",
        "state": None,
        "config": {"tools": [], "mcp": []},
        "capabilities": {
            "operations": [],
            "input_kinds": [],
            "max_queued_turns": None,
            "max_pending_steering": None,
            "idempotency_retention_seconds": None,
        },
    },
    f"{AGENT}/models": {"models": MODELS},
    f"{AGENT}/turns": {
        "id": "t",
        "agent_id": "session",
        "status": "queued",
        "cursor": None,
        "result": None,
        "requests": [],
        "steering": [],
    },
}


@pytest.fixture
def server():
    posted = []

    class Handler(BaseHTTPRequestHandler):
        def reply(self):
            payload = json.dumps(REPLIES[self.path]).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = reply

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            posted.append((self.path, json.loads(body)))
            self.reply()

        def log_message(self, *args):
            pass

    http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=http.serve_forever, daemon=True)
    thread.start()
    runtime = boxlite.Boxlite.rest(
        boxlite.BoxliteRestOptions(url=f"http://127.0.0.1:{http.server_port}")
    )
    try:
        yield runtime, posted
    finally:
        runtime.close()
        http.shutdown()
        http.server_close()
        thread.join()


@pytest.mark.asyncio
async def test_send_carries_the_model_and_effort_only_when_given(server):
    runtime, posted = server
    box = await runtime.get("agent-box")
    agent = await box.agents.get("session")

    await agent.send("hi")
    await agent.send("hi", AgentSendOptions(model=None, reasoning=None))
    await agent.send("hi", AgentSendOptions(model="p/m"))
    await agent.send("hi", AgentSendOptions(model="p/m", reasoning="high"))

    assert posted == [
        (f"{AGENT}/turns", body)
        for body in (
            {"text": "hi"},
            {"text": "hi"},
            {"text": "hi", "options": {"model": "p/m"}},
            {"text": "hi", "options": {"model": "p/m", "reasoning": "high"}},
        )
    ]
    assert await agent.models() == MODELS
