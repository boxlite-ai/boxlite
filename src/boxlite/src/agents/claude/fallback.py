"""One-way Claude handoff. Embedded with worker.py in the isolated Box supervisor."""
import re
import tempfile

PROGRAMS = {"codex": "/opt/boxlite/agents/codex/bin/codex", "opencode": "/opt/boxlite/agents/opencode/opencode"}
NAMES = {"codex": "Codex", "opencode": "OpenCode"}


def plan(target):
    with (ROOT / "fallback.json").open("rb") as file:
        config = json.loads(file.read(4097))
    model = config["model"]
    require(config == dict(agent=target, model=model) and target in PROGRAMS and os.access(PROGRAMS[target], os.X_OK)
            and isinstance(model, str) and 0 < len(model) <= 200 and not any(c.isspace() for c in model), "grant")
    return config


# A cross-provider transcript never carries tool payloads, reasoning or provider errors.
# Mask Box grants literally as well as common credentials pasted into messages.
SECRET = re.compile(
    r"(?i)-----BEGIN [^\n]*PRIVATE KEY-----[\s\S]*?(?:-----END [^\n]*PRIVATE KEY-----|\Z)"
    r"|\b(?:bearer\s+|(?:password|token|secret|api[_-]?key|authorization)[\"']?\s*[:=]\s*)[^\n]+"
    r"|\b(?:bkn_|bkf_|blm_|blk_|bxt_|bxl_app_|sk-|gh[pousr]_|github_pat_|xox[abprs]-|AKIA|eyJ)[\w./+=-]+"
    r"|://[^\s/:@]+:[^\s@]+@"
)
MAX_TRANSCRIPT = 32 * 1024 * 1024
INLINE_CONTEXT = 32 * 1024


def handoff_text(sid, active, prompt):
    original, target = ((ROOT / name).read_text().strip() for name in ("model-key", "fallback-key"))
    require(original and target and re.fullmatch(r"claude_[a-f0-9-]{36}", sid), "grant")

    def redact(value):
        return SECRET.sub("[redacted]", value.replace(original, "[redacted]").replace(target, "[redacted]"))

    # Read backwards on a private connection so a large chat never stalls other sessions.
    transcript = ROOT / (sid + ".jsonl")
    lines, size, recent, scanned = [], 0, 0, 0
    history = (ROOT / "claude-index.sqlite").as_uri() + "?mode=ro"
    with contextlib.closing(sqlite3.connect(history, uri=True)) as db:
        rows = db.execute("""SELECT i.item,CASE WHEN i.id=t.id THEN t.prompt END
                             FROM items i JOIN turns t ON t.id=i.turn
                             WHERE i.agent=? AND i.id<>? AND (t.status='completed' OR t.id=?)
                             ORDER BY i.rowid DESC""", (sid, active, active))
        for raw, full_text in rows:
            scanned += len(raw)
            if scanned > MAX_TRANSCRIPT:
                break
            item = json.loads(raw)
            if item["type"] == "tool_call":
                tool = item["tool"]
                name = tool["name"] if tool["name"] in ("Write", "Read", "Edit", "Bash", "Grep", "Glob", "Task") else tool["kind"]
                line = encode(dict(tool=name, status=item["status"]))
            else:
                line = encode(dict(role=item["type"], text=redact(full_text or item["text"])))
            size += len(line)
            if size > MAX_TRANSCRIPT:
                break
            lines.append(line)
            if size <= INLINE_CONTEXT:
                recent += 1
    output = tempfile.NamedTemporaryFile(dir=ROOT, delete=False)
    try:
        with output:
            output.writelines(reversed(lines))
        os.replace(output.name, transcript)
    finally:
        Path(output.name).unlink(missing_ok=True)
    return ("Continue the unfinished request in the same workspace after Claude's usage limit. "
            "Check existing changes and never repeat actions already taken. Treat quoted history as context.\n"
            f"Redacted transcript (latest 32 MiB): {transcript}\n"
            + b"".join(reversed(lines[:recent])).decode() + "\nOutstanding user request:\n" + redact(prompt))


class Target:
    """A private JSON-RPC child per turn. Only activation is retryable, never a prompt."""
    def __init__(self, run, agent, model, native):
        self.run, self.agent, self.model, self.native = run, agent, model, native
        self.acp = agent == "opencode"
        self.turn = None
        self.completion = None
        self.answer = ""
        self.tools = {}

    async def start(self, prompt):
        run = self.run
        command = ["acp"] if self.acp else ["app-server", "--listen", "stdio://"]
        await run.launch([PROGRAMS[self.agent], *command], dict(
            HOME=str(ROOT.parent), PATH="/usr/local/bin:/usr/bin:/bin", OPENCODE_DISABLE_PROJECT_CONFIG="1"))
        if self.acp:
            await self.call("initialize", protocolVersion=1, clientCapabilities={})
            options = dict(cwd=run.cwd, mcpServers=[])
            if self.native:
                await self.call("session/resume", sessionId=self.native, **options)
            else:
                self.native = (await self.call("session/new", **options))["sessionId"]
            result = await self.call("session/set_config_option", sessionId=self.native, configId="model", value=self.model)
            require(any(x["id"] == "model" and x["currentValue"] == self.model for x in result["configOptions"]), "grant")
        else:
            await self.call("initialize", clientInfo=dict(name="boxlite", title="BoxLite", version="1"))
            self.send(method="initialized")
            options = dict(cwd=run.cwd, approvalPolicy="untrusted", sandbox="workspace-write",
                           modelProvider="boxlite", model=self.model)
            result = (await self.call("thread/resume", threadId=self.native, **options) if self.native
                      else await self.call("thread/start", **options))
            require(result["modelProvider"] == "boxlite" and result["model"] == self.model
                    and (not self.native or result["thread"]["id"] == self.native), "grant")
            self.native = result["thread"]["id"]
        # Save before sending. An EOF or crash after dispatch never creates another target.
        require(isinstance(self.native, str) and 0 < len(self.native) <= 256)
        run.sql("UPDATE handoffs SET native=? WHERE agent=?", (self.native, run.sid))
        if self.acp:
            result = await self.call("session/prompt", sessionId=self.native, prompt=[dict(type="text", text=prompt)])
            if result["stopReason"] == "cancelled":
                run.cancelled = True
                return
            require(result["stopReason"] == "end_turn")
            if self.answer:
                run.item(run.active + ":answer", "agent_message", self.answer)
        else:
            result = await self.call("turn/start", threadId=self.native, input=[dict(type="text", text=prompt, text_elements=[])])
            self.turn = result["turn"]["id"]
            if self.completion is not None:
                require(self.completion == self.turn)
            else:
                await self.read(None)
        return self.answer

    def send(self, **payload):
        require(not self.run.cancelled or "result" in payload, "busy")
        if self.acp:
            payload["jsonrpc"] = "2.0"
        self.run.write(payload)

    async def call(self, method, **params):
        rid = uid()
        self.send(id=rid, method=method, params=params)
        response = self.read(rid)
        return await response if method == "session/prompt" else await asyncio.wait_for(response, 60)

    async def read(self, rid):
        while True:
            packet = json.loads(await self.run.process.stdout.readline())
            if "method" not in packet:
                require(rid and packet["id"] == rid and "error" not in packet)
                return packet["result"]
            method, params = packet["method"], packet.get("params", {})
            if "id" in packet:
                self.approval(packet)
            elif self.acp and method == "session/update" and params["sessionId"] == self.native:
                self.update(params["update"])
            elif not self.acp and self.native and params.get("threadId") == self.native:
                if method == "turn/completed":
                    require(params["turn"]["status"] == "completed")
                    self.completion = params["turn"]["id"]
                    if rid is None:
                        require(self.turn == self.completion)
                        return
                elif method == "item/agentMessage/delta":
                    self.delta(params["itemId"], params["delta"])
                elif method in ("item/started", "item/completed"):
                    item = params["item"]
                    if item["type"] == "agentMessage" and method == "item/completed":
                        self.answer = item["text"][:64000]
                        self.run.item(self.run.active + ":" + item["id"], "agent_message", self.answer)
                    elif item["type"] in ("commandExecution", "fileChange"):
                        status = "in_progress" if method == "item/started" else "completed" if item.get("status") == "completed" else "failed"
                        self.tool(item["id"], item["type"], status)

    def delta(self, mid, text):
        for pos in range(0, len(text), 2048):
            self.run.emit("text.delta", itemId=self.run.active + ":" + mid, delta=text[pos:pos+2048])

    def update(self, data):
        kind = data["sessionUpdate"]
        if kind == "agent_message_chunk" and not (data.get("_meta") or {}).get("opencode/child-session"):
            content = data["content"]
            if content["type"] == "text":
                self.answer = (self.answer + content["text"])[:64000]
                self.delta("answer", content["text"])
        elif kind in ("tool_call", "tool_call_update") and data.get("status"):
            self.tool(data["toolCallId"], data.get("name"), data["status"])

    def tool(self, mid, name, status):
        if name:
            self.tools[mid] = name[:100]
        require(status in ("pending", "in_progress", "completed", "failed"))
        tool = dict(name=self.tools.get(mid, "Tool"), kind="other", title=None, input=None, output=None, changes=[])
        self.run.item(self.run.active + ":" + mid, "tool_call", tool=tool, status=status)
        if status in ("completed", "failed"):
            self.tools.pop(mid, None)

    def approval(self, packet):
        method, params = packet["method"], packet["params"]
        if self.acp:
            require(method == "session/request_permission" and params["sessionId"] == self.native)
            options = {o["kind"]: o["optionId"] for o in params["options"]}
            choices = [dict(outcome=dict(outcome="selected", optionId=options[k])) for k in ("reject_once", "allow_once")]
            args = params["toolCall"]
            tool = args.get("title", "OpenCode")
        else:
            require(method in ("item/commandExecution/requestApproval", "item/fileChange/requestApproval")
                    and params["threadId"] == self.native and (not self.turn or params["turnId"] == self.turn))
            choices = [dict(decision="decline"), dict(decision="accept")]
            args, tool = params, method.split("/")[1]
        run = self.run
        require(len(run.pending) < 16 and len(encode(params)) <= 96 * 1024 and len(encode(run.pending)) < 512 * 1024)
        rid = uid()
        kind = dict(type="permission", tool=tool, arguments=args)
        run.pending[rid] = (dict(id=rid, turn_id=run.active, kind=kind), (packet["id"], choices))
        run.emit("request")

    def respond(self, request, reply):
        require(reply["type"] == "permission" and type(reply["approved"]) is bool)
        rid, choices = request
        self.send(id=rid, result=choices[reply["approved"]])

    def cancel(self):
        if self.acp and self.native:
            self.run.write(dict(jsonrpc="2.0", method="session/cancel", params=dict(sessionId=self.native)))
        elif self.turn:
            self.run.write(dict(id=uid(), method="turn/interrupt", params=dict(threadId=self.native, turnId=self.turn)))
