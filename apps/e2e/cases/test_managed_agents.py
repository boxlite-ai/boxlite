"""Opt-in hosted model calls. The named organization secret supplies OPENAI_API_KEY."""

import asyncio
import json
import os
import secrets

import boxlite
import pytest

from conftest import drain, wait_for_box_state
from e2e_auth import auth_context

ROOT = "/opt/boxlite/agents"
SECRET = os.getenv("BOXLITE_E2E_AGENT_SECRET")
pytestmark = [pytest.mark.skipif(not SECRET, reason="requires BOXLITE_E2E_AGENT_SECRET"), pytest.mark.timeout(420)]


async def execute(box, script, *args):
    command = await box.exec("sh", ["-ec", script, "probe", *args])
    stdout, _ = await drain(command)
    assert (await command.wait()).exit_code == 0
    return stdout.strip()


async def codex_pid(box):
    return await execute(box, """
        pid=$(cat "/dev/shm/boxlite-codex/boxlite.pid")
        test "$(readlink /proc/$pid/exe)" = /opt/boxlite/agents/codex/bin/codex
        curl --noproxy '*' -fsS http://127.0.0.1:47098/readyz >/dev/null
        echo "$pid"
    """)


async def completed_turn(agent, prompt):
    events = agent.events()
    try:
        await asyncio.wait_for(events.opened(), 30)
        turn = await agent.send(prompt)
        state = turn.state

        async def observe():
            async for event in events:
                if event["turn_id"] == state["id"] and event["agent_id"] == state["agent_id"]:
                    return
            pytest.fail("stream ended before a matching event")

        result, _ = await asyncio.gather(
            turn.wait(boxlite.AgentWaitOptions(timeout=150)), asyncio.wait_for(observe(), 150)
        )
        assert result["status"] == "completed"
        return state
    finally:
        await events.aclose()


@pytest.mark.parametrize("adapter", ["opencode", "codex"])
async def test_managed_agent_tools(rt, adapter):
    codex = adapter == "codex"
    box = await rt.create(boxlite.BoxOptions(
        image="ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0",
        memory_mib=2048, auto_delete=0,
        env=[("CODEX_HOME", "/home/boxlite/.codex")],
        secrets=[{"secret": SECRET}],
    ))
    try:
        await box.start()
        await execute(box, """
            grep -q ' /opt/boxlite/agents .* ro,' /proc/mounts
            test -x "$1/opencode/opencode"
            for tool in bin/codex bin/codex-code-mode-host bin/codex-exec-server codex-path/rg codex-resources/bwrap; do
                test -x "$1/codex/$tool"
            done
            test -s "$1/codex/codex-package.json"
            test ! -e "/dev/shm/boxlite-codex/boxlite.pid"
        """, ROOT)
        if codex:
            await execute(box, """
                mkdir -p "$CODEX_HOME"
                cat > "$CODEX_HOME/config.toml" <<'CONFIG'
model_provider = "test"
[model_providers.test]
name = "test"
base_url = "https://api.openai.com/v1"
env_key = "OPENAI_API_KEY"
wire_api = "responses"
CONFIG
            """)
        value = secrets.token_hex(24)
        source = "/workspace/" + secrets.token_hex(8)
        await execute(box, 'printf "%s\\n" "$2" > "$1"', source, value)
        model = os.getenv("BOXLITE_E2E_AGENT_MODEL", "gpt-5.4-mini")
        agent = await box.agents.create(adapter, boxlite.AgentCreateOptions(
            cwd="/workspace", config={"model": model if codex else "openai/" + model}
        ))
        pid = await codex_pid(box) if codex else None
        prompt = f"Run pwd, read {source}, and write the pwd output and the file content as two lines to result.txt."
        if codex:
            prompt += (" Use apply_patch to create result.txt. Then run rg --json . result.txt > search.json "
                       "using the bundled rg. Do not simulate either tool.")
        state = await completed_turn(agent, prompt)
        assert await execute(box, "cat /workspace/result.txt") == "/workspace\n" + value
        if codex:
            records = (await execute(box, "cat /workspace/search.json")).splitlines()
            matches = [r["data"]["lines"]["text"].strip() for r in map(json.loads, records) if r["type"] == "match"]
            assert matches == ["/workspace", value]
            await execute(box, """python3 - <<'CHECK'
import json, os, pathlib
sessions = pathlib.Path(os.environ["CODEX_HOME"]) / "sessions"
for path in sessions.rglob("*.jsonl"):
    for line in path.open():
        item = json.loads(line).get("payload", {})
        success = item.get("type") == "patch_apply_end" and item.get("success")
        if item.get("type") == "item_completed":
            item = item.get("item", {})
            success = item.get("type") == "FileChange" and item.get("status") == "completed"
        if success and any(pathlib.Path(name).name == "result.txt" for name in item.get("changes", {})):
            raise SystemExit(0)
raise SystemExit("no successful patch for result.txt")
CHECK""")
        auth = auth_context()
        other = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(
            url=auth.url, credential=boxlite.ApiKeyCredential(auth.token), path_prefix=auth.path_prefix
        ))
        reopened = await other.get(box.id)
        recovered = await reopened.agents.get(state["agent_id"])
        assert (await recovered.get_turn(state["id"])).state["status"] == "completed"
        if codex:
            assert await codex_pid(reopened) == pid
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        resumed = await other.get(box.id)
        await resumed.start()
        recovered = await resumed.agents.get(state["agent_id"])
        assert (await recovered.get_turn(state["id"])).state["status"] == "completed"
        if codex:
            await codex_pid(resumed)
        await completed_turn(recovered, "Read result.txt and confirm its first line.")
        if "agent.close" in recovered.capabilities["operations"]:
            await recovered.close()
    finally:
        await rt.remove(box.id, force=True)
