"""Private Claude Code client and supervisor. Executed by Box exec with python3 -I."""
import asyncio
import collections
import contextlib
import fcntl
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import sys
import time
from urllib.parse import urlsplit
import uuid

ROOT = Path("/home/boxlite/.boxlite-agent")
RUNTIME = Path("/dev/shm/boxlite-claude")
CLI = "/usr/local/lib/boxlite-agent/claude"
MAX_BODY = 256 * 1024
MAX_REPLY = 2 * 1024 * 1024
MAX_WAIT_MS = 7 * 24 * 60 * 60 * 1000


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode() + b"\n"


def uid():
    return str(uuid.uuid4())


class Refused(Exception):
    pass


def require(valid, code="invalid"):
    if not valid:
        raise Refused(code)


def settings():
    try:
        key, base, model = ((ROOT / name).read_text().strip() for name in ("model-key", "base", "model"))
    except OSError:
        raise Refused("grant") from None
    require(key and base.startswith(("https://", "http://")) and model and not model.startswith("-")
            and len(model) <= 200 and not any(c.isspace() for c in model) and os.access(CLI, os.X_OK), "grant")
    return key, base, model


def relay(base, key, activate=False):
    # The relay checks membership and the Box grant without calling Anthropic.
    # Never forward the Box key across redirects.
    url = urlsplit(base)
    require(url.hostname and not (url.username or url.password or url.query or url.fragment), "grant")
    connect = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
    with contextlib.closing(connect(url.hostname, url.port, timeout=4)) as conn:
        method, path = ("POST", "/v1/fallback") if activate else ("GET", "/v1/models")
        conn.request(method, url.path.rstrip("/") + path, headers={"Authorization": "Bearer " + key})
        reply = conn.getresponse()
        if activate and reply.status in (401, 403, 409):
            return None
        require(reply.status == 200, "grant")
        if activate:
            return json.loads(reply.read(4097))
        return (reply.getheader("x-boxlite-quota-reset", ""), reply.getheader("x-boxlite-fallback"),
                reply.getheader("x-boxlite-quota-cleared") == "1")


def page(q):
    token = q.get("page")
    if token is None:
        return 2**63 - 1
    require(token.isascii() and token.isdigit() and len(token) <= 19 and 0 < int(token) < 2**63)
    return int(token)


# The CLI owns the native transcript. The index maps only admitted Box turns,
# normalized UI items and their outcomes. No pending work is replayed on boot.
class History:
    def __init__(self):
        self.db = sqlite3.connect(ROOT / "claude-index.sqlite", isolation_level=None)
        self.sql = self.db.execute
        self.db.executescript("""
            CREATE TABLE IF NOT EXISTS sessions(id TEXT UNIQUE, cwd TEXT, model TEXT);
            CREATE TABLE IF NOT EXISTS handoffs(agent TEXT PRIMARY KEY, target TEXT, model TEXT, native TEXT);
            CREATE TABLE IF NOT EXISTS turns(id TEXT UNIQUE, agent TEXT, prompt TEXT, status TEXT, answer TEXT, error TEXT);
            CREATE TABLE IF NOT EXISTS items(id TEXT, agent TEXT, turn TEXT, item BLOB, UNIQUE(agent,id));
            CREATE INDEX IF NOT EXISTS agent_items ON items(agent);
            CREATE INDEX IF NOT EXISTS turn_items ON items(turn);
            CREATE INDEX IF NOT EXISTS agent_turns ON turns(agent);
            UPDATE turns SET status='cancelled' WHERE status IN ('running','queued');
        """)

    def list(self, q):
        if q.get("page") is not None:
            require(self.sql("SELECT 1 FROM sessions WHERE rowid=?", (page(q),)).fetchone())
        rows = self.sql("SELECT rowid,id FROM sessions WHERE rowid<? ORDER BY rowid DESC LIMIT ?",
                        (page(q), q["size"] + 1)).fetchall()
        more = len(rows) > q["size"]
        entries = [dict(id=sid, agent="claude", title=None) for _, sid in rows[:q["size"]]]
        return dict(agents=entries, next_page_token=str(rows[-2][0]) if more else None)

    def items(self, sid, q):
        before = boundary = page(q)
        if q.get("page") is not None:
            require(self.sql("SELECT 1 FROM items WHERE agent=? AND rowid=?", (sid, before)).fetchone())
        turns = {}
        if q.get("page") is None:
            for tid, text in self.sql("SELECT id,prompt FROM turns WHERE agent=? AND status='queued' ORDER BY rowid DESC", (sid,)):
                turns[tid] = dict(id=tid, text=text, status="queued", error=None)
        rows = self.sql("""SELECT i.rowid,i.item,t.id,t.status,t.error FROM items i JOIN turns t ON t.id=i.turn
                           WHERE i.agent=? AND i.rowid<? ORDER BY i.rowid DESC LIMIT ?""", (sid, before, q["size"] + 1))
        items, total, token = [], 0, None
        for ordinal, raw, tid, status, error in rows:
            if len(items) == q["size"] or total + len(raw) > 1024 * 1024:
                token = str(before)
                break
            item = json.loads(raw)
            if item["status"] in ("pending", "in_progress") and status != "running":
                item["status"] = "failed"
            if tid not in turns and not self.sql("SELECT 1 FROM items WHERE turn=? AND rowid>=?", (tid, boundary)).fetchone():
                turns[tid] = dict(id=tid, status=status, text=None, error=error)
            items.append(item)
            total += len(raw)
            before = ordinal
        return dict(items=items, turns=list(turns.values()), next_page_token=token)


class Run:
    def __init__(self, service, sid, cwd, model):
        self.service, self.sql = service, service.history.sql
        self.sid, self.cwd, self.model = sid, cwd, model
        self.active = self.process = self.steering = None
        row = self.sql("SELECT target,model,native FROM handoffs WHERE agent=?", (sid,)).fetchone()
        self.target = Target(self, *row) if row else None
        self.pending = {}
        self.denied = set()
        self.background = set()
        self.cancelled = False
        self.wait_until = 0

    def state(self):
        queued = [row[0] for row in self.sql("SELECT id FROM turns WHERE agent=? AND status='queued' ORDER BY rowid", (self.sid,))]
        return dict(id=self.sid, status="busy" if self.active else "ready", cursor=None,
                    active_turn_id=self.active, queued_turn_ids=queued,
                    requests=[v[0] for v in self.pending.values()],
                    steering=[self.steering] if self.steering else [])

    def turn(self, tid):
        row = self.sql("SELECT status,answer,error FROM turns WHERE agent=? AND id=?", (self.sid, tid)).fetchone()
        require(row, "missing")
        status, answer, error = row
        state = self.state() if tid == self.active else dict(requests=[], steering=[])
        result = None
        if status in ("completed", "failed", "cancelled"):
            result = dict(turn_id=tid, status=status, outcome="answer" if answer else None, text=answer,
                          data=None, artifacts=[], usage=None, error=error)
        return dict(id=tid, agent_id=self.sid, status="waiting_input" if state["requests"] else status,
                    result=result, cursor=None, requests=state["requests"], steering=state["steering"])

    def emit(self, kind, **data):
        self.service.emit(self.sid, dict(turn=self.active, kind="claude." + kind, data=data))

    def item(self, mid, kind, text=None, tool=None, status="completed", error=None):
        require(len(mid.encode()) <= 1024)
        item = dict(id=mid, turn_id=self.active, parent_id=None, type=kind, status=status,
                    text=text, tool=tool, plan=None, error=dict(message=error) if error else None, truncated=False)
        if len(encode(item)) > 64 * 1024:
            item.update(text=text[:16000] if text else None, truncated=True)
            if tool:
                tool.update(input=None, output=None)
        self.sql("""INSERT INTO items VALUES(?,?,?,?) ON CONFLICT(agent,id)
                    DO UPDATE SET item=excluded.item WHERE turn=excluded.turn""",
                 (mid, self.sid, self.active, encode(item)))
        self.emit("item")

    def write(self, payload):
        require(self.process and self.process.returncode is None and not self.process.stdin.is_closing(), "busy")
        self.process.stdin.write(encode(payload))

    def message(self, tid, text, priority="next"):
        self.write(dict(type="user", uuid=tid, parent_tool_use_id=None, session_id=self.sid[7:],
                        priority=priority, origin=dict(kind="human"), client_composed=True,
                        message=dict(role="user", content=text)))

    def send(self, q):
        require(q["model"] in (None, self.model) and (self.target or settings()[2] == self.model), "grant")
        require(q["text"].strip() and len(encode(q["text"])) <= 100 * 1024)
        if self.active:
            count, size = self.sql("SELECT count(*),coalesce(sum(length(cast(prompt AS blob))),0) FROM turns WHERE agent=? AND status='queued'", (self.sid,)).fetchone()
            require(not q["reject"] and count < 16 and size + len(encode(q["text"])) <= 128 * 1024, "busy")
        tid = uid()
        self.sql("INSERT INTO turns VALUES(?,?,?,'queued',NULL,NULL)", (tid, self.sid, q["text"]))
        self.start_next()
        return self.turn(tid)

    def start_next(self):
        row = self.sql("SELECT id,prompt FROM turns WHERE agent=? AND status='queued' ORDER BY rowid LIMIT 1", (self.sid,)).fetchone()
        if self.active:
            return
        if not row:
            self.service.live.pop(self.sid, None)
            return
        self.active, prompt = row
        self.cancelled = False
        self.partial = False
        self.sql("UPDATE turns SET status='running' WHERE id=?", (self.active,))
        self.emit("turn.started")
        self.item(self.active, "user_message", prompt)
        self.task = asyncio.create_task(self.run(prompt))

    async def interrupt(self):
        self.cancelled = True
        self.wait_until = 0
        if self.process:
            with contextlib.suppress(ConnectionError, Refused, ProcessLookupError):
                for rid in list(self.pending):
                    self.respond(rid, dict(type="permission", approved=False))
                if self.target:
                    self.target.cancel()
                else:
                    self.process.terminate()
        task = self.task
        if not (await asyncio.wait([task], timeout=5))[0] and self.process:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(self.process.pid, signal.SIGKILL)
        await asyncio.shield(task)

    async def check_retry(self, packet, base, key):
        # Claude emits api_retry every 30s during a wait. These pulses keep the
        # Box awake only while the relay still confirms a plan reset.
        delay = packet["retry_delay_ms"]
        require(packet["error_status"] == 429 and 0 < delay <= MAX_WAIT_MS, "grant")
        # A last pulse can precede reset by milliseconds. Avoid racing the
        # model request, which reauthorizes the grant at dispatch.
        if self.wait_until and delay <= 5000:
            return
        previous = self.wait_until
        self.wait_until = time.monotonic() + delay / 1000
        header, target, cleared = await asyncio.wait_for(asyncio.to_thread(relay, base, key), 5)
        if self.wait_until > time.monotonic():
            # Polling can clear the hold before the CLI's own retry. Preserve only
            # a confirmed deadline. Waking the CLI by resending risks a second edit.
            if cleared and not header and not target:
                require(previous > time.monotonic() and self.wait_until <= previous + 2, "grant")
                self.wait_until = previous
                return
            if target and self.can_transfer():
                return plan(target)
            require(header.isascii() and header.isdigit() and len(header) <= 10, "grant")
            reset = int(header)
            remaining = reset - time.time()
            require(0 < remaining <= MAX_WAIT_MS / 1000 and self.wait_until - time.monotonic() <= remaining + 2, "grant")
            self.emit("quota.wait", resetAt=reset)

    def ask(self, packet):
        rid, req = packet["request_id"], packet["request"]
        require(req["subtype"] == "can_use_tool" and len(self.pending) < 16 and rid not in self.pending)
        require(len(encode(req)) <= 96 * 1024 and len(encode(self.pending)) < 512 * 1024)
        tool, args = req["tool_name"], req["input"]
        if tool == "AskUserQuestion":
            fields = [dict(key=f"q{i}", title=x["question"], type="array" if x.get("multiSelect") else "string",
                           custom=True, options=[dict(value=v["label"]) for v in x.get("options", [])])
                      for i, x in enumerate(args["questions"])]
            kind = dict(type="question", text=fields[0]["title"], schema=fields)
        else:
            kind = dict(type="permission", tool=tool, arguments=args)
        self.pending[rid] = (dict(id=rid, turn_id=self.active, kind=kind), req)
        self.emit("request")

    def respond(self, rid, reply):
        require(rid in self.pending, "missing")
        request, req = self.pending[rid]
        if self.target:
            self.target.respond(req, reply)
            del self.pending[rid]
            return self.turn(self.active)
        result = dict(behavior="deny", message="The user declined this tool call")
        if request["kind"]["type"] == "question" and reply["type"] == "answer":
            questions = req["input"]["questions"]
            data = reply.get("data") or {"q0": reply["text"]}
            answers = {}
            for i, question in enumerate(questions):
                value = data.get(f"q{i}")
                if isinstance(value, list) and question.get("multiSelect"):
                    require(all(isinstance(x, str) for x in value))
                    value = ", ".join(value)
                require(isinstance(value, str) and value.strip())
                answers[question["question"]] = value
            result = dict(behavior="allow", updatedInput=dict(req["input"], answers=answers))
        else:
            require(reply["type"] == "permission" and type(reply["approved"]) is bool)
            if reply["approved"]:
                require(request["kind"]["type"] == "permission")
                result = dict(behavior="allow", updatedInput=req["input"])
        result["toolUseID"] = req["tool_use_id"]
        self.write(dict(type="control_response", response=dict(subtype="success", request_id=rid, response=result)))
        if result["behavior"] == "deny":
            self.denied.add(req["tool_use_id"])
        del self.pending[rid]
        return self.turn(self.active)

    def consume(self, packet):
        kind = packet["type"]
        if kind == "control_request":
            self.ask(packet)
        elif kind == "control_cancel_request":
            self.pending.pop(packet["request_id"], None)
        elif kind == "system" and packet.get("subtype") in ("task_started", "task_progress", "task_notification"):
            task = packet.get("run_id") or packet["task_id"]
            if packet.get("is_backgrounded") and not packet.get("ambient"):
                self.background.add(task)
            ended = packet["subtype"] == "task_notification"
            if ended:
                self.background.discard(task)
            status = "completed" if packet.get("status") == "completed" else "failed"
            tool = dict(name="Task", kind="execute", title=packet.get("description"),
                        input=None, output=packet.get("summary"), changes=[])
            self.item("task:" + task, "tool_call", tool=tool, status=status if ended else "in_progress")
        elif kind == "stream_event" and not packet.get("parent_tool_use_id"):
            event = packet["event"]
            self.partial = event.get("type") != "message_stop"
            delta = event.get("delta", {})
            if delta.get("type") == "text_delta":
                mid = packet["api_message_id"] + ":" + str(event["index"])
                text = delta["text"]
                for pos in range(0, len(text), 2048):
                    self.emit("text.delta", itemId=mid, delta=text[pos:pos+2048])
        elif kind == "assistant" and not packet.get("isApiErrorMessage"):
            self.partial = False
            msg = packet["message"]
            for i, block in enumerate(msg["content"]):
                if block["type"] == "text" and not packet.get("parent_tool_use_id"):
                    self.item(packet["uuid"] + ":" + str(i), "agent_message", block["text"])
                elif block["type"] == "tool_use":
                    name = block["name"]
                    tool_kind = {"Read":"read", "Write":"edit", "Edit":"edit", "Bash":"execute", "Grep":"search", "Glob":"search"}.get(name, "other")
                    tool = dict(name=name, kind=tool_kind, title=None, input=block["input"], output=None, changes=[])
                    self.item(block["id"], "tool_call", tool=tool, status="in_progress")
        elif kind == "user":
            if self.steering and packet.get("uuid") == self.steering["id"]:
                self.item(packet["uuid"], "user_message", packet["message"]["content"])
                self.steering["status"] = "applied"
            content = packet["message"]["content"]
            for block in content if isinstance(content, list) else []:
                if block["type"] != "tool_result":
                    continue
                mid = block["tool_use_id"]
                row = self.sql("SELECT item FROM items WHERE agent=? AND turn=? AND id=?", (self.sid, self.active, mid)).fetchone()
                if row:
                    tool = json.loads(row[0])["tool"]
                    output = block.get("content", "")
                    tool["output"] = output if isinstance(output, str) else json.dumps(output)
                    error = "The user declined this tool call" if mid in self.denied else None
                    self.item(mid, "tool_call", tool=tool, status="failed" if error or block.get("is_error") else "completed", error=error)

    def can_transfer(self):
        if (self.cancelled or self.partial or self.background or self.pending or self.denied
                or (self.steering and self.steering["status"] != "applied")):
            return False
        # Even after approval there may be a tool whose outcome has not arrived.
        rows = self.sql("SELECT item FROM items WHERE agent=? AND turn=?", (self.sid, self.active))
        return all(json.loads(row[0])["status"] == "completed" for row in rows)

    async def launch(self, command, env):
        require(not self.cancelled, "busy")
        self.process = await asyncio.create_subprocess_exec(
            *command, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
            limit=4 * 1024 * 1024, env=env, cwd=self.cwd, start_new_session=True)
        require(not self.cancelled, "busy")

    async def stop(self):
        if not self.process:
            return
        with contextlib.suppress(BrokenPipeError, ConnectionError, Refused):
            for rid in list(self.pending):
                self.respond(rid, dict(type="permission", approved=False))
            self.process.stdin.close()
        try:
            await asyncio.wait_for(self.process.communicate(), 3)
        except asyncio.TimeoutError:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(self.process.pid, signal.SIGKILL)
            await self.process.wait()
        self.process = None

    async def transfer(self, config, text):
        require(self.can_transfer(), "busy")
        # EOF alone leaves Claude's retry watchdog alive until its next pulse.
        with contextlib.suppress(ProcessLookupError):
            self.process.terminate()
        await self.stop()
        require(self.can_transfer(), "busy")
        self.wait_until = 0
        self.target = Target(self, config["agent"], config["model"], None)
        return await self.continue_target(text)

    async def continue_target(self, text):
        target = self.target
        if not target.native:
            config = plan(target.agent)
            require(config["model"] == target.model, "grant")
            prompt = await asyncio.to_thread(handoff_text, self.sid, self.active, text)
            key, base, _ = settings()
            require(not self.cancelled, "busy")
            fresh = self.sql("INSERT OR IGNORE INTO handoffs VALUES(?,?,?,NULL)",
                             (self.sid, target.agent, target.model)).rowcount
            # The relay binds this operation to the original grant. A lost reply
            # may be retried, including after a restart, before sending anything.
            for attempt in range(2):
                require(not self.cancelled, "busy")
                try:
                    result = await asyncio.wait_for(asyncio.to_thread(relay, base, key, True), 5)
                    # A rejected first attempt leaves Claude available for new input.
                    # Preserve the marker on any uncertainty about activation.
                    if result is None and fresh and not attempt:
                        self.sql("DELETE FROM handoffs WHERE agent=?", (self.sid,))
                    require(result == config, "grant")
                    break
                except (http.client.HTTPException, OSError, asyncio.TimeoutError):
                    if attempt:
                        raise
            self.model = target.model
            self.sql("UPDATE sessions SET model=? WHERE id=?", (self.model, self.sid))
            self.item("handoff:" + self.sid, "agent_message", f"Claude reached its limit. Continuing with {NAMES[target.agent]}.")
            self.emit("handoff", **config)
        else:
            prompt = text
        return await target.start(prompt)

    async def claude(self, text):
        key, base, model = settings()
        require(model == self.model, "grant")
        config = ROOT / "claude"
        native = self.sid[7:]
        resume = any((config / "projects").glob("*/" + native + ".jsonl"))
        # A missing transcript after a successful turn must never silently
        # start a new conversation under the old identifier.
        require(resume or not self.sql("SELECT 1 FROM turns WHERE agent=? AND status='completed'", (self.sid,)).fetchone())
        # Only Claude can retry the unaccepted Messages call without
        # replaying the user's prompt or tools that already ran.
        env = dict(HOME=str(ROOT.parent), PATH="/usr/local/bin:/usr/bin:/bin", CLAUDE_CONFIG_DIR=str(config),
                   ANTHROPIC_AUTH_TOKEN=key, ANTHROPIC_BASE_URL=base,
                   CLAUDE_CODE_RETRY_WATCHDOG="1", CLAUDE_CODE_MAX_RETRIES="0",
                   CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS=str(MAX_WAIT_MS),
                   CLAUDE_CODE_RETRY_WATCHDOG_MAX_USAGE_LIMIT_WAIT_MS=str(MAX_WAIT_MS),
                   DISABLE_AUTOUPDATER="1", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1")
        await self.launch([CLI, "-p", "--verbose", "--input-format", "stream-json", "--output-format", "stream-json",
            "--include-partial-messages", "--replay-user-messages", "--permission-prompt-tool", "stdio",
            "--permission-mode", "default", "--setting-sources", "user", "--strict-mcp-config",
            "--model", model, "--resume" if resume else "--session-id", native], env)
        if self.cancelled:
            return
        self.message(self.active, text)
        # Steering may abort the current stream before the CLI echoes the
        # steering UUID. Its following result belongs to the same Box turn.
        settling = False
        while line := await asyncio.wait_for(self.process.stdout.readline(), 30 if settling else None):
            packet = json.loads(line)
            if packet["type"] == "system" and packet.get("subtype") == "api_retry":
                target = await self.check_retry(packet, base, key)
                if target:
                    return await self.transfer(target, text)
                continue
            self.wait_until = 0
            if packet["type"] == "result":
                if self.background and packet.get("subtype") == "success":
                    continue
                if self.steering and self.steering["status"] == "accepted" and not settling:
                    settling = True
                    continue
                if packet.get("subtype") == "success" and not packet.get("is_error"):
                    return packet.get("result", "")[:64000]
                if (packet.get("api_error_status") in (None, 429) and packet.get("is_error")
                        and (ROOT / "fallback.json").exists() and self.can_transfer()):
                    _, target, _ = await asyncio.wait_for(asyncio.to_thread(relay, base, key), 5)
                    if target:
                        return await self.transfer(plan(target), text)
                break
            self.consume(packet)
            if self.steering and self.steering["status"] == "applied":
                settling = False
        raise Refused("unavailable")

    async def run(self, text):
        status, answer = "failed", None
        try:
            answer = await (self.continue_target(text) if self.target else self.claude(text))
            status = "completed"
        except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError, AttributeError, Refused, asyncio.TimeoutError):
            # A bad or truncated stream has unknown effects. Never echo its
            # contents to the SDK or resubmit it to the model.
            if self.process:
                with contextlib.suppress(ProcessLookupError):
                    self.process.terminate()
        finally:
            self.wait_until = 0
            await self.stop()
            if self.target:
                row = self.sql("SELECT target,model,native FROM handoffs WHERE agent=?", (self.sid,)).fetchone()
                self.target = Target(self, *row) if row else None
            if self.cancelled:
                status, answer = "cancelled", None
            name = NAMES[self.target.agent] if self.target else "Claude Code"
            error = f"{name} could not complete this turn." if status == "failed" else None
            self.sql("UPDATE turns SET status=?,answer=?,error=? WHERE id=?", (status, answer, error, self.active))
            self.emit("turn.ended")
            self.active = self.process = self.steering = None
            self.pending.clear()
            self.denied.clear()
            self.background.clear()
            if not self.service.closing:
                self.start_next()


class Supervisor:
    def __init__(self):
        self.history = History()
        self.live = {}
        self.closing = False
        self.events = collections.deque(maxlen=256)
        self.changed = asyncio.Event()
        self.epoch, self.offset = uid(), 0

    def emit(self, sid, event):
        self.offset += 1
        self.events.append((self.offset, sid, event))
        self.changed.set()
        self.changed = asyncio.Event()

    async def poll(self, run, q):
        tid = q.get("turn")
        if tid:
            run.turn(tid)
        cursor = q.get("cursor")
        offset = self.offset
        if cursor:
            epoch, start = cursor.split(":")
            require(epoch == self.epoch, "lost")
            offset = int(start)
            if offset == self.offset:
                with contextlib.suppress(asyncio.TimeoutError):
                    await asyncio.wait_for(self.changed.wait(), 10)
                await asyncio.sleep(0.04)
        require(offset >= self.offset - len(self.events), "lost")
        events = []
        for index, sid, event in self.events:
            if index > offset:
                offset = index
                if sid == run.sid and (not tid or tid == event["turn"]):
                    events.append(event)
                    if len(events) == 48:
                        break
        done = bool(tid and offset == self.offset and run.turn(tid)["result"])
        return dict(cursor=f"{self.epoch}:{offset}", events=events, done=done)

    async def dispatch(self, q):
        op, sid = q["op"], q.get("id")
        sql = self.history.sql
        if op == "list":
            return self.history.list(q)
        if op == "create":
            model = settings()[2]
            require(q["model"] in (None, model), "grant")
            cwd = q.get("cwd") or "/workspace"
            require(os.path.isabs(cwd) and os.path.isdir(cwd))
            sid = "claude_" + uid()
            sql("INSERT INTO sessions VALUES(?,?,?)", (sid, cwd, model))
        row = sql("SELECT cwd,model FROM sessions WHERE id=?", (sid,)).fetchone()
        require(row, "missing")
        if op in ("create", "get"):
            return dict(id=sid, model=row[1])
        if op == "items":
            return self.history.items(sid, q)
        run = self.live.get(sid) or Run(self, sid, *row)
        if op == "state":
            return run.state()
        if op == "send":
            require(not self.closing and (sid in self.live or len(self.live) < 4), "busy")
            result = run.send(q)
            self.live[sid] = run
            if run.wait_until > time.monotonic():
                await run.interrupt()
                return run.turn(result["id"])
            return result
        if op == "turn":
            return run.turn(q["turn"])
        if op == "events":
            return await self.poll(run, q)
        if op == "respond":
            return run.respond(q["request"], q["response"])
        require(q["turn"] == run.active and run.active, "busy")
        if op == "steer":
            require(not run.target and not run.pending and not run.steering and not run.cancelled, "busy")
            require(q["text"].strip())
            receipt = dict(id=uid(), turn_id=run.active, status="accepted")
            run.message(receipt["id"], q["text"], "now")
            run.wait_until = 0
            run.steering = receipt
            return receipt
        if op == "interrupt":
            return await run.interrupt()
        raise Refused("invalid")

    async def handle(self, reader, writer):
        try:
            sock = writer.get_extra_info("socket")
            if hasattr(socket, "SO_PEERCRED"):
                import struct
                _, peer, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                require(peer == os.getuid())
            request = json.loads(await asyncio.wait_for(reader.readline(), 5))
            reply = encode(dict(ok=await asyncio.wait_for(self.dispatch(request), 20)))
            require(len(reply) <= MAX_REPLY)
        except Refused as e:
            reply = encode(dict(error=str(e)))
        except Exception:
            reply = encode(dict(error="unavailable"))
        try:
            writer.write(reply)
            await asyncio.wait_for(writer.drain(), 5)
        finally:
            writer.close()


async def serve(listener):
    service = Supervisor()
    stopping = asyncio.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, stopping.set)
    async with await asyncio.start_unix_server(service.handle, sock=listener, limit=MAX_BODY) as server:
        await stopping.wait()
        service.closing = True
        server.close()
        await asyncio.gather(*(service.dispatch(dict(op="interrupt", id=sid, turn=run.active))
                               for sid, run in service.live.items()), return_exceptions=True)


def connect():
    # Serialize boot, including stale socket removal. Bind before detaching,
    # so simultaneous callers can connect as soon as the lock is released.
    RUNTIME.mkdir(mode=0o700, exist_ok=True)
    require(not RUNTIME.is_symlink() and RUNTIME.stat().st_uid == os.getuid()
            and (RUNTIME.stat().st_mode & 0o777) == 0o700)
    path = str(RUNTIME / "v1.sock")
    client = socket.socket(socket.AF_UNIX)
    client.settimeout(24)
    with (RUNTIME / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            client.connect(path)
        except (FileNotFoundError, ConnectionRefusedError):
            with contextlib.suppress(FileNotFoundError):
                os.unlink(path)
            listener = socket.socket(socket.AF_UNIX)
            listener.bind(path)
            listener.listen()
            if os.fork() == 0:
                lock.close()
                client.close()
                os.setsid()
                with open(os.devnull, "r+b") as null:
                    for fd in range(3):
                        os.dup2(null.fileno(), fd)
                asyncio.run(serve(listener))
                os._exit(0)
            listener.close()
            client.connect(path)
    return client


if __name__ == "__main__":
    os.umask(0o077)
    if not ROOT.is_dir():
        print('{"error":"grant"}')
        sys.exit(0)
    with connect() as client:
        client.sendall(sys.stdin.buffer.readline(MAX_BODY))
        sys.stdout.buffer.write(client.makefile("rb").readline(MAX_REPLY))
