"""Unit and loopback REST wire tests for Python SDK sync exec."""

import importlib.util
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import AsyncMock, MagicMock

import pytest

from boxlite.errors import InternalError, InvalidArgumentError, UnsupportedError
from boxlite.exec import ExecResult
from boxlite.simplebox import SimpleBox

NATIVE_MODULE_ABSENT = importlib.util.find_spec("boxlite.boxlite") is None

if not NATIVE_MODULE_ABSENT:
    import boxlite

requires_native = pytest.mark.skipif(
    NATIVE_MODULE_ABSENT, reason="native extension module not built"
)

BOX_ID = "box-sync-exec-1"
BOX = {
    "box_id": BOX_ID,
    "name": "sync-exec-rest",
    "status": "running",
    "created_at": "2026-10-01T00:00:00Z",
    "updated_at": "2026-10-01T00:00:00Z",
    "pid": None,
    "image": "alpine:latest",
    "cpus": 1,
    "memory_mib": 256,
}


@pytest.fixture
def rest_server():
    """Loopback HTTP stub for /v1/config, /v1/boxes/{id}, and /v1/boxes/{id}/exec."""
    replies: dict = {
        ("GET", "/v1/config"): (
            200,
            {
                "capabilities": {
                    "sync_exec_enabled": True,
                    "exec_user_enabled": True,
                }
            },
        ),
        ("GET", f"/v1/boxes/{BOX_ID}"): (200, BOX),
    }
    requests: list[tuple[str, str, str]] = []

    class Handler(BaseHTTPRequestHandler):
        def _answer(self):
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length).decode() if length else ""
            requests.append((self.command, self.path, body))
            status, reply = replies.get(
                (self.command, self.path), (404, {"message": "no route"})
            )
            payload = b"" if reply is None else json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST = _answer

        def log_message(self, *args):
            pass

    http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=http.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{http.server_address[1]}", replies, requests
    finally:
        http.shutdown()
        http.server_close()


class TestWrapperForwardingAndGuards:
    @pytest.mark.asyncio
    async def test_simplebox_exec_sync_requires_started(self):
        box = SimpleBox.__new__(SimpleBox)
        box._started = False
        with pytest.raises(RuntimeError, match="Box not started"):
            await box.exec("echo", "hello", sync=True)

    @pytest.mark.asyncio
    async def test_simplebox_exec_rejects_max_output_bytes_without_sync(self):
        box = SimpleBox.__new__(SimpleBox)
        box._started = True
        with pytest.raises(ValueError, match="max_output_bytes requires sync=True"):
            await box.exec("echo", "hello", max_output_bytes=4096)

    @pytest.mark.asyncio
    async def test_simplebox_exec_sync_forwards_arguments_and_returns_exec_result(self):
        sync_res = MagicMock(
            exit_code=7,
            stdout="out",
            stderr="err",
            error_message="output truncated",
            stdout_truncated=True,
            stderr_truncated=False,
        )
        native_box = MagicMock()
        native_box.exec_sync = AsyncMock(return_value=sync_res)

        box = SimpleBox.__new__(SimpleBox)
        box._started = True
        box._box = native_box

        res = await box.exec(
            "echo",
            "hello",
            "world",
            env={"FOO": "bar"},
            user="1000:1000",
            timeout=12.5,
            cwd="/tmp",
            sync=True,
            max_output_bytes=4096,
        )

        assert res == ExecResult(
            exit_code=7,
            stdout="out",
            stderr="err",
            error_message="output truncated",
            stdout_truncated=True,
            stderr_truncated=False,
        )
        native_box.exec_sync.assert_awaited_once_with(
            "echo",
            args=["hello", "world"],
            env=[("FOO", "bar")],
            user="1000:1000",
            timeout_secs=12.5,
            cwd="/tmp",
            max_output_bytes=4096,
        )

    @pytest.mark.asyncio
    async def test_simplebox_exec_default_uses_streaming(self):
        execution = MagicMock()
        execution.stdin.side_effect = RuntimeError("no stdin")
        execution.stdout.return_value = None
        execution.stderr.return_value = None
        execution.wait = AsyncMock(
            return_value=MagicMock(exit_code=0, error_message=None)
        )
        native_box = MagicMock()
        native_box.exec = AsyncMock(return_value=execution)
        native_box.exec_sync = AsyncMock()

        box = SimpleBox.__new__(SimpleBox)
        box._started = True
        box._box = native_box

        res = await box.exec("echo", "hello")
        assert res == ExecResult(exit_code=0, stdout="", stderr="")
        native_box.exec.assert_awaited_once()
        native_box.exec_sync.assert_not_called()

    def test_sync_box_exec_sync_forwards_arguments(self):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._box import SyncBox

        expected = MagicMock()
        async_box = MagicMock()
        async_box.exec_sync = AsyncMock(return_value=expected)
        runtime = MagicMock()

        sync_box = SyncBox(runtime, async_box)
        sync_box._sync_helper = MagicMock()
        sync_box._sync_helper._sync.side_effect = asyncio.run
        res = sync_box.exec_sync(
            "ls",
            args=["-la"],
            env=[("A", "1")],
            user="nobody",
            timeout_secs=5.0,
            cwd="/var",
            max_output_bytes=2048,
        )

        assert res is expected
        async_box.exec_sync.assert_awaited_once_with(
            "ls",
            args=["-la"],
            env=[("A", "1")],
            user="nobody",
            timeout_secs=5.0,
            cwd="/var",
            max_output_bytes=2048,
        )
        sync_box._sync_helper._sync.assert_called_once()

    def test_sync_simplebox_exec_sync_requires_running(self):
        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = False
        box._box = None
        with pytest.raises(RuntimeError, match="not running"):
            box.exec("echo", "hello", sync=True)

    def test_sync_simplebox_exec_rejects_max_output_bytes_without_sync(self):
        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = True
        with pytest.raises(ValueError, match="max_output_bytes requires sync=True"):
            box.exec("echo", "hello", max_output_bytes=4096)

    def test_sync_simplebox_exec_sync_forwards_arguments_and_returns_exec_result(self):
        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        sync_res = MagicMock(
            exit_code=0,
            stdout="hosts",
            stderr="",
            error_message=None,
            stdout_truncated=False,
            stderr_truncated=True,
        )
        sync_box = MagicMock()
        sync_box.exec_sync.return_value = sync_res
        runtime = MagicMock()

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = True
        box._box = sync_box
        box._runtime = runtime

        res = box.exec(
            "cat",
            "/etc/hosts",
            env={"K": "V"},
            user="root",
            timeout=10.0,
            cwd="/",
            sync=True,
            max_output_bytes=8192,
        )

        assert res == ExecResult(
            exit_code=0,
            stdout="hosts",
            stderr="",
            error_message=None,
            stdout_truncated=False,
            stderr_truncated=True,
        )
        sync_box.exec_sync.assert_called_once_with(
            "cat",
            args=["/etc/hosts"],
            env=[("K", "V")],
            user="root",
            timeout_secs=10.0,
            cwd="/",
            max_output_bytes=8192,
        )
        runtime._sync.assert_not_called()

    def test_sync_simplebox_exec_default_uses_streaming(self):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        execution = MagicMock()
        execution.stdin.side_effect = RuntimeError("no stdin")
        execution.stdout.return_value = None
        execution.stderr.return_value = None
        execution.wait = AsyncMock(
            return_value=MagicMock(exit_code=0, error_message=None)
        )
        async_box = MagicMock()
        async_box.exec = AsyncMock(return_value=execution)
        async_box.exec_sync = AsyncMock()
        sync_box = MagicMock()
        sync_box._box = async_box
        runtime = MagicMock()
        runtime._sync.side_effect = asyncio.run

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = True
        box._box = sync_box
        box._runtime = runtime

        res = box.exec("echo", "hello", sync=False)
        assert res == ExecResult(exit_code=0, stdout="", stderr="")
        async_box.exec.assert_awaited_once_with(
            "echo", ["hello"], None, user=None, timeout_secs=None, cwd=None
        )
        async_box.exec_sync.assert_not_called()

    def test_sync_simplebox_exec_sync_after_exit_and_stop(self):
        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        def make_box(runtime, *, owns_runtime: bool = False):
            box = SyncSimpleBox.__new__(SyncSimpleBox)
            box._runtime = runtime
            box._box_opts = MagicMock()
            box._owns_runtime = owns_runtime
            box._name = None
            box._reuse_existing = False
            box._box = None
            box._started = False
            box._created = None
            box._executions = None
            return box

        # 1. After __exit__, .id remains readable and exec(sync=True) raises locally.
        sync_box = MagicMock()
        sync_box.id = "box-id-123"
        sync_box._box = MagicMock()
        runtime = MagicMock()
        runtime.create.return_value = sync_box

        box = make_box(runtime)
        with box as entered:
            assert entered is box
            assert box.id == "box-id-123"

        assert box.id == "box-id-123"
        with pytest.raises(RuntimeError, match="not running"):
            box.exec("echo", "after-exit", sync=True)
        sync_box.exec_sync.assert_not_called()

        # 2. Failed __exit__ stop still marks _started=False and stops owned runtime.
        failing_box = MagicMock()
        failing_box.stop.side_effect = OSError("remote stop failed")
        owned_runtime = MagicMock()
        owned_runtime.create.return_value = failing_box

        box_owned = make_box(owned_runtime, owns_runtime=True)
        with pytest.raises(OSError, match="remote stop failed"), box_owned:
            pass
        assert box_owned._started is False
        owned_runtime.stop.assert_called_once_with()

        # 3. Failed explicit stop() keeps _started=True so exec(sync=True) still works.
        sync_res = MagicMock(
            exit_code=0,
            stdout="ok",
            stderr="",
            error_message=None,
            stdout_truncated=False,
            stderr_truncated=False,
        )
        sync_box2 = MagicMock()
        sync_box2.id = "box-id-456"
        sync_box2.exec_sync.return_value = sync_res
        sync_box2.stop.side_effect = [OSError("transient stop failure"), None]
        runtime2 = MagicMock()
        runtime2.create.return_value = sync_box2

        box2 = make_box(runtime2)
        box2.__enter__()
        with pytest.raises(OSError, match="transient stop failure"):
            box2.stop()
        assert box2._started is True
        assert box2.exec("echo", "still-running", sync=True) == ExecResult(
            exit_code=0, stdout="ok", stderr=""
        )
        sync_box2.exec_sync.assert_called_once()

        # 4. Successful stop() marks _started=False while keeping .id readable.
        box2.stop()
        assert box2.id == "box-id-456"
        with pytest.raises(RuntimeError, match="not running"):
            box2.exec("echo", "after-stop", sync=True)
        assert sync_box2.exec_sync.call_count == 1

    def test_sync_box_exec_sync_closed_loop_does_not_call_underlying_exec_sync(self):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._box import SyncBox

        closed_loop = asyncio.new_event_loop()
        closed_loop.close()
        runtime = MagicMock()
        runtime.loop = closed_loop
        runtime.dispatcher_fiber = MagicMock()
        async_box = MagicMock()

        sync_box = SyncBox(runtime, async_box)

        async def invoke_under_active_loop():
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                sync_box.exec_sync("echo", args=["hi"])

        asyncio.run(invoke_under_active_loop())
        async_box.exec_sync.assert_not_called()

    def test_sync_simplebox_exec_sync_closed_loop_does_not_call_underlying_exec_sync(
        self,
    ):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._box import SyncBox
        from boxlite.sync_api._simplebox import SyncSimpleBox

        closed_loop = asyncio.new_event_loop()
        closed_loop.close()
        box_runtime = MagicMock()
        box_runtime.loop = closed_loop
        box_runtime.dispatcher_fiber = MagicMock()
        async_box = MagicMock()
        sync_box = SyncBox(box_runtime, async_box)

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = True
        box._box = sync_box
        box._runtime = MagicMock()

        async def invoke_under_active_loop():
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                box.exec("echo", "hi", sync=True)

        asyncio.run(invoke_under_active_loop())
        async_box.exec_sync.assert_not_called()

    def test_sync_simplebox_exec_default_uses_streaming(self):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        execution = MagicMock()
        execution.stdin.side_effect = RuntimeError("no stdin")
        execution.stdout.return_value = None
        execution.stderr.return_value = None
        execution.wait = AsyncMock(
            return_value=MagicMock(exit_code=0, error_message=None)
        )
        async_box = MagicMock()
        async_box.exec = AsyncMock(return_value=execution)
        async_box.exec_sync = AsyncMock()
        sync_box = MagicMock()
        sync_box._box = async_box
        runtime = MagicMock()
        runtime._sync.side_effect = asyncio.run

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = True
        box._box = sync_box
        box._runtime = runtime

        res = box.exec("echo", "hello", sync=False)
        assert res == ExecResult(exit_code=0, stdout="", stderr="")
        async_box.exec.assert_awaited_once_with(
            "echo", ["hello"], None, user=None, timeout_secs=None, cwd=None
        )
        async_box.exec_sync.assert_not_called()

    def test_sync_simplebox_exec_sync_after_exit_and_stop(self):
        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        def make_box(runtime, *, owns_runtime: bool = False):
            box = SyncSimpleBox.__new__(SyncSimpleBox)
            box._runtime = runtime
            box._box_opts = MagicMock()
            box._owns_runtime = owns_runtime
            box._name = None
            box._reuse_existing = False
            box._box = None
            box._started = False
            box._created = None
            box._executions = None
            return box

        # 1. After __exit__, .id remains readable and exec(sync=True) raises locally.
        sync_box = MagicMock()
        sync_box.id = "box-id-123"
        sync_box._box = MagicMock()
        runtime = MagicMock()
        runtime.create.return_value = sync_box

        box = make_box(runtime)
        with box as entered:
            assert entered is box
            assert box.id == "box-id-123"

        assert box.id == "box-id-123"
        with pytest.raises(RuntimeError, match="not running"):
            box.exec("echo", "after-exit", sync=True)
        sync_box.exec_sync.assert_not_called()

        # 2. Failed __exit__ stop still marks _started=False and stops owned runtime.
        failing_box = MagicMock()
        failing_box.stop.side_effect = OSError("remote stop failed")
        owned_runtime = MagicMock()
        owned_runtime.create.return_value = failing_box

        box_owned = make_box(owned_runtime, owns_runtime=True)
        with pytest.raises(OSError, match="remote stop failed"), box_owned:
            pass
        assert box_owned._started is False
        owned_runtime.stop.assert_called_once_with()

        # 3. Failed explicit stop() keeps _started=True so exec(sync=True) still works.
        sync_res = MagicMock(
            exit_code=0,
            stdout="ok",
            stderr="",
            error_message=None,
            stdout_truncated=False,
            stderr_truncated=False,
        )
        sync_box2 = MagicMock()
        sync_box2.id = "box-id-456"
        sync_box2.exec_sync.return_value = sync_res
        sync_box2.stop.side_effect = [OSError("transient stop failure"), None]
        runtime2 = MagicMock()
        runtime2.create.return_value = sync_box2

        box2 = make_box(runtime2)
        box2.__enter__()
        with pytest.raises(OSError, match="transient stop failure"):
            box2.stop()
        assert box2._started is True
        assert box2.exec("echo", "still-running", sync=True) == ExecResult(
            exit_code=0, stdout="ok", stderr=""
        )
        sync_box2.exec_sync.assert_called_once()

        # 4. Successful stop() marks _started=False while keeping .id readable.
        box2.stop()
        assert box2.id == "box-id-456"
        with pytest.raises(RuntimeError, match="not running"):
            box2.exec("echo", "after-stop", sync=True)
        assert sync_box2.exec_sync.call_count == 1

    def test_sync_box_exec_sync_closed_loop_does_not_call_underlying_exec_sync(self):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._box import SyncBox

        closed_loop = asyncio.new_event_loop()
        closed_loop.close()
        runtime = MagicMock()
        runtime.loop = closed_loop
        runtime.dispatcher_fiber = MagicMock()
        async_box = MagicMock()

        sync_box = SyncBox(runtime, async_box)

        async def invoke_under_active_loop():
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                sync_box.exec_sync("echo", args=["hi"])

        asyncio.run(invoke_under_active_loop())
        async_box.exec_sync.assert_not_called()

    def test_sync_simplebox_exec_sync_closed_loop_does_not_call_underlying_exec_sync(
        self,
    ):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._box import SyncBox
        from boxlite.sync_api._simplebox import SyncSimpleBox

        closed_loop = asyncio.new_event_loop()
        closed_loop.close()
        box_runtime = MagicMock()
        box_runtime.loop = closed_loop
        box_runtime.dispatcher_fiber = MagicMock()
        async_box = MagicMock()
        sync_box = SyncBox(box_runtime, async_box)

        box = SyncSimpleBox.__new__(SyncSimpleBox)
        box._started = True
        box._box = sync_box
        box._runtime = MagicMock()

        async def invoke_under_active_loop():
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                box.exec("echo", "hi", sync=True)

        asyncio.run(invoke_under_active_loop())
        async_box.exec_sync.assert_not_called()


@requires_native
class TestSyncExecResultType:
    def test_constructor_defaults_and_equality(self):
        a = boxlite.SyncExecResult(0, "out", "err")
        b = boxlite.SyncExecResult(0, "out", "err", False, False, None)
        c = boxlite.SyncExecResult(
            1,
            "out",
            "err",
            stdout_truncated=True,
            stderr_truncated=False,
            error_message="failed",
        )

        assert a == b
        assert a != c
        assert a.exit_code == 0
        assert a.stdout == "out"
        assert a.stderr == "err"
        assert a.stdout_truncated is False
        assert a.stderr_truncated is False
        assert a.error_message is None
        assert "SyncExecResult" in repr(a)
        assert c.stdout_truncated is True
        assert c.error_message == "failed"

        with pytest.raises(AttributeError):
            a.exit_code = 2  # type: ignore[misc]


@requires_native
class TestSyncExecOverRest:
    @pytest.mark.asyncio
    async def test_exec_sync_success_and_wire_payload(self, rest_server):
        url, replies, requests = rest_server
        replies[("POST", f"/v1/boxes/{BOX_ID}/exec")] = (
            200,
            {
                "exit_code": 0,
                "stdout": "hello\n",
                "stderr": "",
                "stdout_truncated": False,
                "stderr_truncated": False,
                "error_message": None,
            },
        )

        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        res = await box.exec_sync(
            "echo",
            args=["hello"],
            env=[("K", "V")],
            user="1000:1000",
            timeout_secs=1.5,
            cwd="/tmp",
            max_output_bytes=2048,
        )

        assert res == boxlite.SyncExecResult(0, "hello\n", "", False, False, None)
        post_bodies = [
            json.loads(body)
            for method, path, body in requests
            if method == "POST" and path == f"/v1/boxes/{BOX_ID}/exec"
        ]
        assert len(post_bodies) == 1
        assert post_bodies[0] == {
            "command": "echo",
            "args": ["hello"],
            "env": {"K": "V"},
            "user": "1000:1000",
            "working_dir": "/tmp",
            "timeout_seconds": 1.5,
            "tty": False,
            "sync": True,
            "max_output_bytes": 2048,
        }

    @pytest.mark.asyncio
    async def test_exec_sync_nonzero_truncation_and_error_message(self, rest_server):
        url, replies, _ = rest_server
        replies[("POST", f"/v1/boxes/{BOX_ID}/exec")] = (
            200,
            {
                "exit_code": 42,
                "stdout": "partial",
                "stderr": "err",
                "stdout_truncated": True,
                "stderr_truncated": True,
                "error_message": "output truncated",
            },
        )

        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        res = await box.exec_sync("sh", args=["-c", "exit 42"])

        assert res.exit_code == 42
        assert res.stdout == "partial"
        assert res.stderr == "err"
        assert res.stdout_truncated is True
        assert res.stderr_truncated is True
        assert res.error_message == "output truncated"

    @pytest.mark.asyncio
    @pytest.mark.parametrize(
        "kwargs",
        [
            {"command": ""},
            {"command": "true", "max_output_bytes": -1},
            {"command": "true", "max_output_bytes": 0},
            {"command": "true", "max_output_bytes": 1023},
            {"command": "true", "max_output_bytes": 10_485_761},
            {"command": "true", "timeout_secs": 0.05},
            {"command": "true", "timeout_secs": 300.1},
        ],
    )
    async def test_exec_sync_rejects_invalid_arguments(self, rest_server, kwargs):
        url, _, _ = rest_server
        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        with pytest.raises(InvalidArgumentError):
            await box.exec_sync(**kwargs)

    @pytest.mark.asyncio
    @pytest.mark.parametrize("limit", [1024, 10_485_760])
    async def test_exec_sync_accepts_output_limit_boundaries(self, rest_server, limit):
        url, replies, _ = rest_server
        replies[("POST", f"/v1/boxes/{BOX_ID}/exec")] = (
            200,
            {
                "exit_code": 0,
                "stdout": "",
                "stderr": "",
                "stdout_truncated": False,
                "stderr_truncated": False,
                "error_message": None,
            },
        )
        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        res = await box.exec_sync("true", max_output_bytes=limit)
        assert res.exit_code == 0

    @pytest.mark.asyncio
    async def test_exec_sync_unsupported_when_capability_disabled(self, rest_server):
        url, replies, _ = rest_server
        replies[("GET", "/v1/config")] = (
            200,
            {"capabilities": {"sync_exec_enabled": False}},
        )

        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        with pytest.raises(UnsupportedError):
            await box.exec_sync("true")

    @pytest.mark.asyncio
    async def test_exec_sync_maps_http_408_to_internal_error(self, rest_server):
        url, replies, _ = rest_server
        replies[("POST", f"/v1/boxes/{BOX_ID}/exec")] = (
            408,
            {
                "error": {
                    "message": "execution timed out",
                    "type": "TimeoutError",
                    "code": "timeout",
                }
            },
        )

        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        with pytest.raises(InternalError, match="execution timed out"):
            await box.exec_sync("sleep", args=["10"])

    @pytest.mark.asyncio
    async def test_exec_sync_maps_http_201_to_internal_error(self, rest_server):
        url, replies, _ = rest_server
        replies[("POST", f"/v1/boxes/{BOX_ID}/exec")] = (
            201,
            {"execution_id": "exec-legacy-1"},
        )

        runtime = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(url=url))
        box = await runtime.get(BOX_ID)
        with pytest.raises(InternalError, match="201 Created"):
            await box.exec_sync("true")

    def test_sync_wrappers_closed_loop_with_active_runtime_send_no_requests(
        self, rest_server
    ):
        import asyncio

        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        url, _, requests = rest_server

        with boxlite.SyncBoxlite.rest(boxlite.BoxliteRestOptions(url=url)) as rt1:
            sync_box = rt1.get(BOX_ID)
            assert sync_box is not None
            simple_box = SyncSimpleBox.__new__(SyncSimpleBox)
            simple_box._runtime = rt1
            simple_box._box = sync_box
            simple_box._started = True

        exec_requests_before = [
            req for req in requests if req[0] == "POST" and req[1].endswith("/exec")
        ]
        assert exec_requests_before == []

        with boxlite.SyncBoxlite.rest(boxlite.BoxliteRestOptions(url=url)):
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                sync_box.exec_sync("true")
            with pytest.raises(RuntimeError):
                simple_box.exec("true", sync=True)

        async def call_inside_running_event_loop():
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                sync_box.exec_sync("true")
            with pytest.raises(RuntimeError):
                simple_box.exec("true", sync=True)

        asyncio.run(call_inside_running_event_loop())

        exec_requests_after = [
            req for req in requests if req[0] == "POST" and req[1].endswith("/exec")
        ]
        assert exec_requests_after == []

    def test_sync_simplebox_after_same_runtime_restart_rejects_with_zero_requests(
        self, rest_server
    ):
        pytest.importorskip("greenlet")
        from boxlite.sync_api._simplebox import SyncSimpleBox

        url, _, requests = rest_server

        rt = boxlite.SyncBoxlite.rest(boxlite.BoxliteRestOptions(url=url))
        rt.start()
        try:
            sync_box = rt.get(BOX_ID)
            assert sync_box is not None
            simple_box = SyncSimpleBox.__new__(SyncSimpleBox)
            simple_box._runtime = rt
            simple_box._box = sync_box
            simple_box._started = True
        finally:
            rt.stop()

        rt.start()
        try:
            with pytest.raises(RuntimeError, match="Event loop is closed"):
                simple_box.exec("true", sync=True)
        finally:
            rt.stop()

        exec_requests = [
            req for req in requests if req[0] == "POST" and req[1].endswith("/exec")
        ]
        assert exec_requests == []
