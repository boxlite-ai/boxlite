"""Exercise the worker with a deterministic stream-json process and loopback relay."""
import http.server
import tempfile
import threading
import time

FAKE_CLI = """#!{python}
import json, os, pathlib, sys
assert sys.argv[sys.argv.index("--permission-mode") + 1] == "default"
assert sys.argv[sys.argv.index("--permission-prompt-tool") + 1] == "stdio"
assert "--dangerously-skip-permissions" not in sys.argv
msg = json.loads(input())
assert sys.argv[-1] == msg["session_id"]
config = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / "projects" / "fixture"
config.mkdir(parents=True, exist_ok=True)
saved = config / (msg["session_id"] + ".jsonl")
assert sys.argv[-2] == ("--resume" if saved.exists() else "--session-id")
saved.touch()
def send(**frame):
    print(json.dumps(frame), flush=True)
if msg["message"]["content"] in ("wait", "revoked", "reset"):
    send(type="system", subtype="api_retry", error_status=429, retry_delay_ms=60000)
    if msg["message"]["content"] == "reset":
        send(type="system", subtype="api_retry", error_status=429, retry_delay_ms=1)
        send(type="result", subtype="success", result="resumed")
        sys.exit(0)
    if msg["message"]["content"] == "revoked":
        send(type="system", subtype="api_retry", error_status=429, retry_delay_ms=30000)
    input()
    sys.exit(1)
if msg["message"]["content"] == "steer":
    send(type="stream_event", api_message_id="a", event=dict(index=0, delta=dict(type="text_delta", text="start")))
    priority = json.loads(input())
    assert priority["priority"] == "now" and priority["origin"]["kind"] == "human"
    send(type="result", subtype="error_during_execution", terminal_reason="aborted_streaming")
    send(**priority)
    send(type="system", subtype="task_started", task_id="background", is_backgrounded=True)
    send(type="result", subtype="success", result="started")
    send(type="system", subtype="task_notification", task_id="background", status="completed", summary="finished")
    send(type="result", subtype="success", result="finished")
    sys.exit(0)
send(type="assistant",uuid="agent",message={"content":[dict(type="tool_use", name="Write", input={}, id="tool-"+msg["uuid"])]})
send(type="control_request", request_id="ask-"+msg["uuid"], request=dict(subtype="can_use_tool", tool_name="Write", input={}, tool_use_id="tool-"+msg["uuid"]))
reply = json.loads(input())["response"]
assert reply["request_id"] == "ask-"+msg["uuid"]
allow = reply["response"]["behavior"] == "allow"
if allow:
    pathlib.Path("effect").write_text(msg["message"]["content"])
send(type="user", message={"content":[dict(type="tool_result", tool_use_id="tool-"+msg["uuid"], is_error=not allow, content="done")]})
send(type="stream_event", api_message_id="a", event=dict(index=0, delta=dict(type="text_delta", text="yes")))
send(type="result",subtype="success",result="yes")
"""


class Relay(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        assert self.path == "/v1/models"
        assert self.headers["Authorization"] == "Bearer synthetic"
        reset = self.server.replies.pop(0)
        self.send_response(401 if reset == "revoked" else 200)
        if type(reset) is int:
            self.send_header("x-boxlite-quota-reset", str(reset))
        self.end_headers()


async def exercise():
    service = Supervisor()
    args = dict(model="sonnet", cwd=os.getcwd())
    session = await service.dispatch(dict(op="create", **args))

    async def call(op, **kwargs):
        return await service.dispatch(dict(op=op, id=session["id"], **kwargs))

    async def rejected(code, op, **kwargs):
        try:
            await call(op, **kwargs)
        except Refused as e:
            assert str(e) == code
            return
        raise AssertionError(op)

    async def permission():
        while True:
            waiting = service.changed
            state = await call("state")
            if state["requests"]:
                return state
            assert state["active_turn_id"]
            await waiting.wait()

    async def done(tid):
        while True:
            waiting = service.changed
            turn = await call("turn", turn=tid)
            if turn["result"]:
                return turn
            await waiting.wait()

    await rejected("grant", "send", model="other", text="bad", reject=False)
    await rejected("invalid", "items", size=1, page="-1")
    assert (await call("list", size=1))["agents"][0]["id"] == session["id"]
    cursor = (await call("events"))["cursor"]
    first = await call("send", model=None, text="first", reject=False)
    state = await permission()
    assert not Path("effect").exists()
    req = state["requests"][0]["id"]
    await rejected("invalid", "respond", request=req, response=dict(type="answer", text="yes"))
    await rejected("missing", "respond", request="wrong", response=dict(type="permission", approved=True))
    await rejected("busy", "send", model=None, text="bad", reject=True)
    queued = await call("send", model=None, text="second", reject=False)
    assert queued["status"] == "queued"
    assert (await call("items", size=5))["turns"][0]["text"] == "second"
    await call("respond", request=req, response=dict(type="permission", approved=True))
    await rejected("missing", "respond", request=req, response=dict(type="permission", approved=True))
    result = await done(first["id"])
    assert result["status"] == "completed" and Path("effect").read_text() == "first"
    pending = (await permission())["requests"][0]
    await call("respond", request=pending["id"], response=dict(type="permission", approved=False))
    await done(queued["id"])
    assert Path("effect").read_text() == "first"
    events = await call("events", cursor=cursor)
    assert any(e["kind"] == "claude.text.delta" for e in events["events"])
    service.history.db.close()
    service = Supervisor()
    assert await call("get") == session
    await rejected("lost", "events", cursor=cursor)
    before = await call("items", size=1)
    older = await call("items", size=5, page=before["next_page_token"])
    assert before["items"][0]["status"] == "failed"
    assert len(older["items"]) == 3
    assert queued["id"] not in [turn["id"] for turn in older["turns"]]
    last = await call("send", model=None, text="third", reject=False)
    await permission()
    await call("interrupt", turn=last["id"])
    assert (await done(last["id"]))["status"] == "cancelled"
    assert (await call("state"))["requests"] == []
    follow = await call("send", model=None, text="steer", reject=False)
    while not any(e["kind"] == "claude.text.delta" and e["turn"] == follow["id"] for _, _, e in service.events):
        await service.changed.wait()
    receipt = await call("steer", turn=follow["id"], text="use the new instructions")
    assert (await done(follow["id"]))["result"]["text"] == "finished"
    items = (await call("items", size=5))["items"]
    assert items[0]["tool"]["output"] == "finished"
    assert items[1]["id"] == receipt["id"]
    assert items[1]["text"] == "use the new instructions"
    with http.server.HTTPServer(("127.0.0.1", 0), Relay) as relay:
        threading.Thread(target=relay.serve_forever, daemon=True).start()
        (ROOT / "base").write_text(f"http://127.0.0.1:{relay.server_port}")
        reset = int(time.time()) + 60
        relay.replies = [reset, None, reset, "revoked", reset, reset]
        resumed = await call("send", model=None, text="reset", reject=False)
        assert (await done(resumed["id"]))["result"]["text"] == "resumed"
        for text in ("wait", "revoked"):
            refused = await call("send", model=None, text=text, reject=False)
            assert (await done(refused["id"]))["status"] == "failed"
            waits = [e["data"]["resetAt"] for _, _, e in service.events
                     if e["kind"] == "claude.quota.wait" and e["turn"] == refused["id"]]
            assert waits == ([] if text == "wait" else [reset])
        for stop in ("interrupt", "replace"):
            turn = await call("send", model=None, text="wait", reject=False)
            while not any(e["kind"] == "claude.quota.wait" and e["turn"] == turn["id"]
                          and e["data"]["resetAt"] == reset for _, _, e in service.events):
                await service.changed.wait()
            if stop == "interrupt":
                await call("interrupt", turn=turn["id"])
            else:
                await rejected("busy", "send", model=None, text="bad", reject=True)
                new = await call("send", model=None, text="replacement", reject=False)
            assert (await done(turn["id"]))["status"] == "cancelled"
        assert (await permission())["active_turn_id"] == new["id"]
        await call("interrupt", turn=new["id"])
        assert relay.replies == []
        relay.shutdown()
    service.history.db.close()
    print(json.dumps(dict(state=state, result=result, page=before, events=events)))


with tempfile.TemporaryDirectory() as directory:
    os.chdir(directory)
    ROOT = Path(directory) / "private"
    ROOT.mkdir()
    RUNTIME = Path(directory) / "insecure"
    RUNTIME.mkdir()
    RUNTIME.chmod(0o755)
    try:
        connect()
    except Refused:
        pass
    else:
        raise AssertionError("A shared socket directory must not accept connections")
    CLI = str(ROOT / "claude-test")
    Path(CLI).write_text(FAKE_CLI.replace("{python}",sys.executable))
    Path(CLI).chmod(0o700)
    for name, value in [("model-key", "synthetic"), ("base", "http://localhost"), ("model", "sonnet")]:
        (ROOT / name).write_text(value)
    asyncio.run(asyncio.wait_for(exercise(), 20))
