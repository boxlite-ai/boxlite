"""Drive the embedded supervisor through both wire protocols with an isolated relay."""
import io
import tempfile

SOURCE = r"""
import json, os, pathlib, sys
packet = json.loads(input())
history = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / "projects" / "test"
history.mkdir(parents=True, exist_ok=True)
(history / (packet["session_id"] + ".jsonl")).touch()
prompt = packet["message"]["content"]
def send(**data):
    print(json.dumps(data), flush=True)
if prompt == "previous":
    send(type="assistant", uuid="history", message={"content":[
         dict(type="text", text="oldest " + "A" * 35000 + " bkf_private"),
         dict(type="text", text="earlier answer")]})
    send(type="result", subtype="success", result="earlier answer")
    sys.exit(0)
if prompt == "broken":
    print("{", flush=True)
    sys.exit(1)
if prompt == "authentication":
    send(type="result", subtype="error_during_execution", is_error=True, api_error_status=401)
    sys.exit(0)
if prompt == "partial":
    send(type="stream_event", api_message_id="1", event=dict(index=0, delta=dict(type="text_delta", text="partial")))
if prompt.startswith("continue") or prompt == "unsettled":
    send(type="assistant", uuid="cmd", message={"content":[dict(type="tool_use", id="file", name="Write", input={"secret":"private-tool-data"})]})
    if prompt != "unsettled":
        pathlib.Path("effect").write_text("done")
        send(type="user", message={"content":[dict(type="tool_result", tool_use_id="file", content="private-result")]})
if prompt == "terminal-error":
    send(type="result", subtype="error_during_execution", is_error=True, api_error_status=429)
else:
    send(type="system", subtype="api_retry", error_status=429, retry_delay_ms=60000)
    input()
"""

DESTINATION = r"""
import json, os, pathlib, sys
codex = sys.argv[1] == "app-server"
assert "ANTHROPIC_AUTH_TOKEN" not in os.environ and "ANTHROPIC_BASE_URL" not in os.environ
assert os.environ.get("OPENCODE_DISABLE_PROJECT_CONFIG") == "1"
native = "thread" if codex else "ses_native"
def send(**data):
    print(json.dumps(data), flush=True)
def receive(method):
    req = json.loads(input())
    assert req["method"] == method, req
    return req
def call(method, **result):
    req = receive(method)
    send(id=req["id"], result=result)
    return req["params"]
call("initialize", protocolVersion=1)
new = not pathlib.Path("native").exists()
if codex:
    receive("initialized")
    params = call("thread/start" if new else "thread/resume", thread=dict(id=native), model="new", modelProvider="boxlite")
    assert params["model"] == "new" and params["approvalPolicy"] == "untrusted"
    assert new or params["threadId"] == native
    prompt = call("turn/start", turn=dict(id="active"))["input"][0]["text"]
else:
    params = call("session/new" if new else "session/resume", sessionId=native)
    assert new or params["sessionId"] == native
    option = call("session/set_config_option", configOptions=[dict(id="model", currentValue="relay/new")])
    assert option == dict(sessionId=native, configId="model", value="relay/new")
    task = receive("session/prompt")
    prompt = task["params"]["prompt"][0]["text"]
assert params["cwd"] == os.getcwd()
pathlib.Path("native").touch()
with open("sent", "a") as f:
    print(json.dumps(prompt), file=f)
if prompt == "ambiguous":
    sys.exit(1)
if prompt in ("approve", "deny", "cancel"):
    if codex:
        send(id=9, method="item/commandExecution/requestApproval",
             params=dict(threadId=native,turnId="active",itemId="tool",command="touch file"))
    else:
        send(id=9, method="session/request_permission", params=dict(sessionId=native, toolCall=dict(title="touch file"),
             options=[dict(kind="allow_once",optionId="one"),dict(kind="reject_once",optionId="no")]))
    reply = json.loads(input())
    assert reply["id"] == 9
    result = reply["result"]
    ok = result["decision"] == "accept" if codex else result["outcome"]["optionId"] == "one"
    if ok:
        pathlib.Path("approved").write_text(prompt)
if codex:
    def event(method, **data):
        send(method=method, params=dict(threadId=native,turnId="active",**data))
    event("item/agentMessage/delta",itemId="reply",delta="ready")
    event("item/completed",item=dict(type="agentMessage",id="reply",text="ready"))
    event("turn/completed",turn=dict(id="active",status="completed"))
else:
    send(method="session/update",params=dict(sessionId=native,update=dict(sessionUpdate="agent_message_chunk",
         content=dict(type="text",text="ready"))))
    send(id=task["id"],result=dict(stopReason="cancelled" if prompt == "deny" else "end_turn"))
"""


async def exercise(agent, initial):
    global ROOT, CLI, PROGRAMS
    with tempfile.TemporaryDirectory() as directory:
        os.chdir(directory)
        ROOT = Path.cwd() / "private"
        ROOT.mkdir()
        CLI = str(ROOT / "source")
        PROGRAMS = {agent: str(ROOT / "target")}
        for path, code in [(CLI, SOURCE), (PROGRAMS[agent], DESTINATION)]:
            Path(path).write_text("#!" + sys.executable + "\n" + code)
            Path(path).chmod(0o700)
        plan = dict(agent=agent, model="new" if agent == "codex" else "relay/new")
        for name, value in [("model-key","test-grant"),("fallback-key","next-grant"),("model","original"),
                            ("fallback.json",json.dumps(plan))]:
            (ROOT / name).write_text(value)
        calls = []
        checking = asyncio.Event()
        release = asyncio.Event()
        async def relay(reader, writer):
            head = io.BytesIO(await reader.readuntil(b"\r\n\r\n"))
            method, path, _ = head.readline().split()
            headers = http.client.parse_headers(head)
            assert headers.get("Authorization") == "Bearer test-grant" and int(headers.get("Content-Length", "0")) == 0
            calls.append((method, path))
            if method == b"GET":
                if initial == "stop-before-switch":
                    checking.set()
                    await release.wait()
                target = "unknown" if initial == "mismatch" else agent
                writer.write(f"HTTP/1.0 200 OK\r\nx-boxlite-fallback: {target}\r\n\r\n".encode())
            elif initial == "revoked":
                writer.write(b"HTTP/1.0 403 Forbidden\r\n\r\n")
            elif initial == "lost-activation" and len(calls) <= 3:
                pass
            elif initial != "terminal-error" or len(calls) > 2:
                writer.write(b"HTTP/1.0 200 OK\r\n\r\n" + encode(plan))
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        async with await asyncio.start_server(relay, "127.0.0.1", 0) as server:
            (ROOT / "base").write_text("http://127.0.0.1:" + str(server.sockets[0].getsockname()[1]))
            service = Supervisor()
            session = await service.dispatch(dict(op="create", cwd=os.getcwd(), model=None))
            async def call(op, **args):
                return await service.dispatch(dict(op=op, id=session["id"], **args))

            async def send(text):
                return (await call("send", model=None, text=text, reject=False))["id"]

            async def wait(tid):
                while True:
                    changed = service.changed
                    turn = await call("turn", turn=tid)
                    if turn["result"] or turn["requests"]:
                        return turn
                    await changed.wait()

            assert (await wait(await send("previous")))["status"] == "completed"
            switching = await send(initial)
            if initial == "stop-before-switch":
                await checking.wait()
                stop = asyncio.create_task(call("interrupt", turn=switching))
                await asyncio.sleep(0)
                release.set()
                await stop
                assert (await wait(switching))["status"] == "cancelled"
                assert calls == [(b"GET", b"/v1/models")] and not Path("sent").exists()
                service.history.db.close()
                return
            if initial.startswith("continue"):
                queued = await send("approve")
            turn = await wait(switching)
            if initial == "lost-activation":
                assert turn["status"] == "failed" and not Path("sent").exists()
                service.history.db.close()
                service = Supervisor()
                assert (await wait(await send("next request")))["status"] == "completed"
                assert calls == [(b"GET", b"/v1/models")] + [(b"POST", b"/v1/fallback")] * 3
                assert "next request" in Path("sent").read_text() and initial not in Path("sent").read_text()
                service.history.db.close()
                return
            if initial in ("broken", "partial", "unsettled", "mismatch", "revoked", "authentication"):
                assert turn["status"] == "failed" and not Path("sent").exists()
                assert (b"POST", b"/v1/fallback") not in calls or initial == "revoked"
                if initial == "revoked":
                    # A policy change or early reset can reject a switch after discovery.
                    assert (await wait(await send("previous")))["status"] == "completed", "Claude still active"
                    assert calls == [(b"GET", b"/v1/models"), (b"POST", b"/v1/fallback")]
                service.history.db.close()
                return
            assert turn["status"] == "completed", (turn, calls)
            assert calls == [(b"GET", b"/v1/models")] + [(b"POST", b"/v1/fallback")] * (2 if initial == "terminal-error" else 1)
            assert (await call("get")) == dict(id=session["id"],model=plan["model"])
            if initial == "terminal-error":
                service.history.db.close()
                return
            handoff = [e for _, _, e in service.events if e["kind"] == "claude.handoff"]
            assert len(handoff) == 1 and handoff[0]["data"] == plan
            assert handoff[0]["turn"] == switching and turn["result"]["text"] == "ready"
            transcript = json.loads(Path("sent").read_text().splitlines()[0])
            file = ROOT / (session["id"] + ".jsonl")
            assert str(file) in transcript and not file.stat().st_mode & 0o077
            assert "oldest" in file.read_text() and "oldest" not in transcript
            assert "earlier answer" in transcript and "continue" in transcript and "Write" in transcript
            for leak in ("private-tool-data", "private-result", "test-grant", "next-grant", "sk-ant-hidden", "masked-value", "bkf_private"):
                assert leak not in transcript and leak not in file.read_text(), leak
            assert Path("effect").read_text() == "done"
            for prompt in ("approve", "deny", "cancel"):
                tid = queued if prompt == "approve" else await send(prompt)
                state = await wait(tid)
                rid = state["requests"][0]["id"]
                if prompt == "cancel":
                    await call("interrupt", turn=tid)
                    assert (await wait(tid))["status"] == "cancelled"
                else:
                    await call("respond", request=rid, response=dict(type="permission",approved=prompt == "approve"))
                    expected = "cancelled" if agent == "opencode" and prompt == "deny" else "completed"
                    assert (await wait(tid))["status"] == expected
                assert Path("approved").read_text() == "approve"
            assert (await wait(await send("ambiguous")))["status"] == "failed"
            service.history.db.close()
            service = Supervisor()
            assert (await wait(await send("follow-up")))["result"]["text"] == "ready"
            assert [json.loads(line) for line in Path("sent").read_text().splitlines()][1:] == [
                "approve","deny","cancel","ambiguous","follow-up"]
            assert sum(1 for i in (await call("items", size=100))["items"] if i["text"] and "Continuing with" in i["text"]) == 1
            service.history.db.close()


async def main():
    for agent in ("codex", "opencode"):
        await exercise(agent, "continue test-grant next-grant sk-ant-hidden Authorization: Bearer masked-value")
    for prompt in ("broken", "partial", "unsettled", "mismatch", "revoked", "terminal-error",
                   "authentication", "stop-before-switch", "lost-activation"):
        await exercise("codex", prompt)


asyncio.run(asyncio.wait_for(main(), 35))
